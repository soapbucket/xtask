//! Content identity. HEAD is checked for drift but never fed into a key.
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use proc_macro2::{Delimiter, TokenStream, TokenTree};
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use crate::check::{BatchRunner as _, DocReaders, Runner as _, Step, SystemRunner, WorkspaceGraph};

// Bump on any change to inputs, filters, ownership or accepted evidence.
pub(super) const REVISION: u32 = 4;

fn hex(hash: Sha256) -> String {
    let mut result = String::with_capacity(64);
    for byte in &hash.finalize() {
        let _written = write!(result, "{byte:02x}");
    }
    result
}

pub(super) fn digest(value: &impl serde::Serialize) -> String {
    let mut hash = Sha256::new();
    hash.update(b"xtask-test-cache\0");
    hash.update(REVISION.to_be_bytes());
    // All callers use strings, integers, sorted maps and sequences. JSON strings
    // are escaped, so even arbitrary path and argument boundaries are distinct.
    let Ok(encoded) = serde_json::to_vec(value) else {
        return String::new();
    };
    hash.update(encoded.len().to_be_bytes());
    hash.update(encoded);
    hex(hash)
}

pub(super) fn executable(path: &Path) -> Option<String> {
    let meta = path.symlink_metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let mut hash = Sha256::new();
    hash.update(b"xtask-test-file\0");
    hash.update((meta.permissions().mode() & 0o111).to_be_bytes());
    hash.update(meta.len().to_be_bytes());
    let mut file = fs::File::open(path).ok()?;
    let mut buffer = [0_u8; 16384];
    loop {
        use std::io::Read as _;
        let n = file.read(&mut buffer).ok()?;
        if n == 0 {
            break;
        }
        hash.update(buffer.get(..n)?);
    }
    Some(hex(hash))
}

#[derive(Default)]
struct Files(BTreeMap<String, String>);

impl Files {
    fn tree(&mut self, root: &Path, name: &str) -> Option<String> {
        if let Some(hit) = self.0.get(name) {
            return Some(hit.clone());
        }
        let relative = Path::new(name);
        if name.is_empty()
            || relative.starts_with("target")
            || relative.starts_with(".git")
            || relative
                .components()
                .any(|c| !matches!(c, Component::Normal(_)))
        {
            return None;
        }
        let path = root.join(relative);
        // Check intermediate components too, including a dangling link.
        for parent in relative.ancestors().skip(1) {
            match root.join(parent).symlink_metadata() {
                Ok(m) if !m.is_dir() => return None,
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return None,
                _ => {}
            }
        }
        let hash = match path.symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => digest(&("absent", name)),
            Ok(m) if m.is_file() => digest(&("file", name, executable(&path)?)),
            Ok(m) if m.is_dir() => {
                let mut children = BTreeMap::new();
                for item in fs::read_dir(path).ok()? {
                    let child = item.ok()?.path();
                    if child.file_name().is_some_and(|n| n == "target")
                        && child.parent()?.join("Cargo.toml").is_file()
                    {
                        continue;
                    }
                    let child = child.strip_prefix(root).ok()?.to_str()?;
                    children.insert(child.to_owned(), self.tree(root, child)?);
                }
                digest(&("directory", name, children))
            }
            _ => return None,
        };
        self.0.insert(name.to_owned(), hash.clone());
        Some(hash)
    }
}

fn relative_input(parent: &Path, path: &str) -> Option<String> {
    let mut resolved = parent.to_path_buf();
    for part in Path::new(path).components() {
        match part {
            Component::Normal(n) => resolved.push(n),
            Component::ParentDir => {
                if !resolved.pop() {
                    return None;
                }
            }
            Component::CurDir => {}
            Component::Prefix(_) | Component::RootDir => return None,
        }
    }
    Some(resolved.to_str()?.to_owned())
}

// A fixture helper can bind a subdirectory before walking back up to the
// workspace. Only use an immutable binding in this block with a known base.
fn bound_directory(prefix: &[TokenTree], dir: &str) -> Option<String> {
    let [
        earlier @ ..,
        TokenTree::Ident(receiver),
        TokenTree::Punct(dot),
    ] = prefix
    else {
        return None;
    };
    if dot.as_char() != '.' {
        return None;
    }
    let start = earlier.windows(2).rposition(|pair| {
        matches!(pair, [TokenTree::Ident(keyword), TokenTree::Ident(name)]
            if keyword == "let" && name == receiver)
    })?;
    let statement = earlier.get(start..)?;
    let end = statement
        .iter()
        .position(|token| matches!(token, TokenTree::Punct(p) if p.as_char() == ';'))?;
    let syn::Stmt::Local(local) =
        syn::parse2(statement.get(..=end)?.iter().cloned().collect()).ok()?
    else {
        return None;
    };
    let syn::Expr::MethodCall(join) = *local.init?.expr else {
        return None;
    };
    let syn::Expr::Call(constructor) = *join.receiver else {
        return None;
    };
    let syn::Expr::Path(function) = *constructor.func else {
        return None;
    };
    let mut parts = function.path.segments.iter().rev();
    let method = &parts.next()?.ident;
    let ty = &parts.next()?.ident;
    if !(ty == "Path" && method == "new" || ty == "PathBuf" && method == "from") {
        return None;
    }
    let syn::Expr::Macro(env) = constructor.args.first()? else {
        return None;
    };
    let syn::Expr::Lit(syn::ExprLit {
        lit: syn::Lit::Str(path),
        ..
    }) = join.args.first()?
    else {
        return None;
    };
    if join.method != "join"
        || !env.mac.path.is_ident("env")
        || env.mac.parse_body::<syn::LitStr>().ok()?.value() != "CARGO_MANIFEST_DIR"
    {
        return None;
    }
    relative_input(Path::new(dir), &path.value())
}

// Normalize the forms the scope graph does not recognize (include! and a
// manifest-relative concat!) and let it resolve ordinary literals and
// directory prefixes for every target, including benches and examples.
fn include_input(source: &Path, dir: &str, body: TokenStream) -> Option<String> {
    let mut origin = source.to_owned();
    let (literal, suffix) = if let Ok(mac) = syn::parse2::<syn::Macro>(body.clone()) {
        if !mac.path.is_ident("concat") {
            return None;
        }
        let mut pieces = mac.tokens.into_iter().peekable();
        let manifest = matches!(pieces.peek(), Some(TokenTree::Ident(id)) if id == "env");
        if manifest {
            let env = syn::parse2::<syn::Macro>(pieces.by_ref().take(3).collect()).ok()?;
            if env.parse_body::<syn::LitStr>().ok()?.value() != "CARGO_MANIFEST_DIR"
                || !matches!(pieces.next(), Some(TokenTree::Punct(p)) if p.as_char() == ',')
            {
                return None;
            }
            origin = Path::new(dir).join("Cargo.toml");
        }
        let piece = syn::parse2::<syn::LitStr>(pieces.next()?.into())
            .ok()?
            .value();
        let path = if manifest {
            piece.strip_prefix('/')?.to_owned()
        } else {
            piece
        };
        (path, pieces.collect::<TokenStream>())
    } else {
        (
            syn::parse2::<syn::LitStr>(body).ok()?.value(),
            TokenStream::new(),
        )
    };
    // The scope graph clamps paths at the root. Cache inputs must stay inside it.
    relative_input(origin.parent()?, &literal)?;
    if literal.contains(['"', '\\', '\n', '\r']) {
        return None;
    }
    let invocation = if suffix.is_empty() {
        format!("include_bytes!(\"{literal}\")")
    } else if literal.contains('/') {
        format!("include_bytes!(concat!(\"{literal}\"{suffix}))")
    } else {
        return None;
    };
    let mut refs = crate::check::include_refs(&origin, &invocation);
    if refs.len() != 1 {
        return None;
    }
    refs.pop_first()
}

fn embedded(root: &Path, dir: &str, files: &Files, inputs: &mut BTreeSet<String>) -> Option<()> {
    fn scan(
        tokens: TokenStream,
        source: &Path,
        dir: &str,
        inputs: &mut BTreeSet<String>,
    ) -> Option<()> {
        let tokens = tokens.into_iter().collect::<Vec<_>>();
        let mut iter = tokens.iter().enumerate().peekable();
        while let Some((index, token)) = iter.next() {
            match token {
                TokenTree::Group(g) if g.delimiter() == Delimiter::Bracket => {
                    let mut attr = g.stream().into_iter();
                    if matches!(attr.next(), Some(TokenTree::Ident(i)) if i == "path")
                        && matches!(attr.next(), Some(TokenTree::Punct(p)) if p.as_char() == '=')
                    {
                        let path = syn::parse2::<syn::LitStr>(attr.collect()).ok()?.value();
                        inputs.insert(relative_input(source.parent()?, &path)?);
                    } else {
                        scan(g.stream(), source, dir, inputs)?;
                    }
                }
                TokenTree::Group(g) => scan(g.stream(), source, dir, inputs)?,
                TokenTree::Ident(id) if id == "join" => {
                    if let Some((_, TokenTree::Group(g))) = iter.peek()
                        && let Ok(lit) = syn::parse2::<syn::LitStr>(g.stream())
                        && lit.value().starts_with("../")
                    {
                        let bound = bound_directory(tokens.get(..index)?, dir);
                        let path = relative_input(
                            Path::new(bound.as_deref().unwrap_or(dir)),
                            &lit.value(),
                        )?;
                        if !path.is_empty() {
                            inputs.insert(path);
                        }
                    }
                }
                TokenTree::Ident(id)
                    if matches!(
                        id.to_string().as_str(),
                        "include" | "include_str" | "include_bytes"
                    ) && matches!(iter.peek(),Some((_, TokenTree::Punct(p))) if p.as_char()=='!') =>
                {
                    iter.next()?;
                    let (_, TokenTree::Group(group)) = iter.next()? else {
                        return None;
                    };
                    inputs.insert(include_input(source, dir, group.stream())?);
                }
                TokenTree::Ident(_) | TokenTree::Punct(_) | TokenTree::Literal(_) => {}
            }
        }
        Some(())
    }
    for name in files
        .0
        .keys()
        .filter(|s| s.strip_suffix(".rs").is_some() && Path::new(s).starts_with(dir))
    {
        let text = fs::read_to_string(root.join(name)).ok()?;
        // Corpus helpers also build names dynamically from seeds and target IDs.
        if text.contains("fuzz/") {
            inputs.insert("fuzz".into());
        }
        if text.contains("include")
            || text.contains("path") && text.contains('#')
            || text.contains("join") && text.contains("../")
        {
            scan(text.parse().ok()?, Path::new(name), dir, inputs)?;
        }
    }
    Some(())
}

pub(super) fn sources(
    root: &Path,
    graph: &WorkspaceGraph,
    readers: &DocReaders,
    common: &str,
) -> Option<BTreeMap<String, String>> {
    if graph.crates.is_empty() {
        return None;
    }
    let mut files = Files::default();
    let mut own = BTreeMap::new();
    for node in &graph.crates {
        let mut inputs = BTreeSet::from([node.dir.clone()]);
        if files.tree(root, &node.dir).is_none()
            || embedded(root, &node.dir, &files, &mut inputs).is_none()
        {
            continue;
        }
        if let Some(refs) = readers.by_crate.get(&node.name) {
            inputs.extend(refs.iter().cloned());
        }
        let hashes = inputs
            .into_iter()
            .map(|name| files.tree(root, &name))
            .collect::<Option<Vec<_>>>();
        if let Some(hashes) = hashes {
            own.insert(node.name.as_str(), (digest(&hashes), &node.deps));
        }
    }
    let mut result = BTreeMap::new();
    for node in &graph.crates {
        let mut stack = vec![node.name.as_str()];
        let mut closure = BTreeMap::new();
        while let Some(name) = stack.pop() {
            if closure.contains_key(name) {
                continue;
            }
            let Some((hash, deps)) = own.get(name) else {
                closure.clear();
                break;
            };
            closure.insert(name, hash);
            stack.extend(deps.iter().map(String::as_str));
        }
        if closure.is_empty() {
            continue;
        }
        // Some packages' own tests walk their sibling crates (`packages.cache_sibling_walkers`).
        // Only their own tests perform these walks, so keep this input out of the dependency
        // closure of downstream packages.
        let walkers = &crate::config::active().packages.cache_sibling_walkers;
        let parent = Path::new(&node.dir)
            .parent()
            .and_then(Path::to_str)
            .unwrap_or_default();
        let siblings = match walkers
            .contains(&node.name)
            .then(|| files.tree(root, parent))
        {
            Some(None) => continue,
            walked => walked.flatten(),
        };
        result.insert(node.name.clone(), digest(&(common, closure, siblings)));
    }
    Some(result)
}

/// The installed nextest's `--version` text, part of every key. No pin is needed (#6163): the key
/// changes with the installed version, so a result from another nextest is never reused.
fn nextest_id(root: &Path, cargo: &str) -> Option<String> {
    String::from_utf8(output(root, cargo, &["nextest", "--version"])?).ok()
}

fn output(root: &Path, program: &str, args: &[&str]) -> Option<Vec<u8>> {
    let out = Command::new(program)
        .args(args)
        .current_dir(root)
        .env("CARGO_NET_OFFLINE", "true")
        .output()
        .ok()?;
    out.status.success().then_some(out.stdout)
}

#[derive(Default, PartialEq, Eq)]
pub(super) struct Snapshot {
    pub head: String,
    pub crates: BTreeMap<String, String>,
    pub packages: BTreeMap<String, String>,
    pub directories: BTreeMap<PathBuf, String>,
    pub builds: BTreeMap<String, String>,
}

fn selection(step: &Step) -> Vec<&str> {
    let mut it = step.args.iter().map(String::as_str);
    let mut args = Vec::new();
    while let Some(arg) = it.next() {
        match arg {
            "--" => break,
            "--workspace" | "--all-features" | "--no-default-features" => args.push(arg),
            "-p" | "--exclude" | "--features" | "--target" => {
                args.push(arg);
                if let Some(value) = it.next() {
                    args.push(value);
                }
            }
            _ => {}
        }
    }
    args
}

pub(super) fn cargo_inputs(
    root: &Path,
    steps: &[Step],
    cargo: &str,
    graph: &WorkspaceGraph,
    snapshot: &mut Snapshot,
) -> Option<()> {
    let mut seen: BTreeMap<Vec<&str>, String> = BTreeMap::new();
    for step in steps {
        let args = selection(step);
        let build = if let Some(build) = seen.get(&args) {
            String::clone(build)
        } else {
            let mut meta = vec!["metadata", "--format-version", "1", "--locked", "--offline"];
            for pair in args.windows(2) {
                if let ["--features", features] = pair {
                    meta.extend(["--features", *features]);
                }
            }
            let value: Value = serde_json::from_slice(&output(root, cargo, &meta)?).ok()?;
            for pkg in value.get("packages")?.as_array()? {
                if !pkg.get("source")?.is_null() {
                    continue;
                }
                let name = pkg.get("name")?.as_str()?;
                let node = graph.crates.iter().find(|n| n.name == name)?;
                if root.join(&node.dir).join("Cargo.toml")
                    != Path::new(pkg.get("manifest_path")?.as_str()?)
                {
                    return None;
                }
                if !crate::config::active()
                    .packages
                    .build_script_ok
                    .iter()
                    .any(|ok| ok == name)
                    && pkg.get("targets")?.as_array()?.iter().any(|t| {
                        t.pointer("/kind/0").and_then(Value::as_str) == Some("custom-build")
                    })
                {
                    return None;
                }
                snapshot
                    .directories
                    .insert(PathBuf::from(&node.dir), name.to_owned());
                snapshot
                    .packages
                    .insert(pkg.get("id")?.as_str()?.to_owned(), name.to_owned());
            }
            // metadata resolves the workspace. tree applies the exact package
            // selection, including exclusions and dev/build feature unification.
            let mut tree = vec![
                "tree",
                "--offline",
                "--locked",
                "--prefix",
                "none",
                "--format",
                "{p} {f}",
                "--edges",
                "normal,build,dev",
            ];
            tree.extend(args.iter().copied());
            let features = output(root, cargo, &tree)?;
            let build = digest(&(
                value.pointer("/resolve/nodes")?,
                String::from_utf8(features).ok()?,
            ));
            seen.insert(args, build.clone());
            build
        };
        snapshot.builds.insert(step.name.to_owned(), build);
    }
    Some(())
}

fn environment() -> Option<BTreeMap<String, String>> {
    let mut vars = BTreeMap::new();
    for (name, value) in std::env::vars_os() {
        let name = name.to_str()?;
        let config = crate::config::active();
        if name.starts_with(&config.env("TEST_"))
            || name == config.env("OWNER_RUN")
            || config
                .product
                .as_ref()
                .and_then(|p| p.test_env.as_deref())
                .is_some_and(|env| env == name)
            || matches!(
                name,
                "UPDATE_CORPUS"
                    | "CARGO_BUILD_TARGET"
                    | "RUSTC"
                    | "RUSTDOC"
                    | "RUSTC_WORKSPACE_WRAPPER"
                    | "CARGO_BUILD_RUSTC"
                    | "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER"
            )
        {
            return None;
        }
        if matches!(
            name,
            "_" | "PWD"
                | "OLDPWD"
                | "SHLVL"
                | "TERM"
                | "CARGO_MAKEFLAGS"
                | "MAKEFLAGS"
                | "INVOCATION_ID"
                | "SYSTEMD_EXEC_PID"
                | "JOURNAL_STREAM"
                | "SSH_CONNECTION"
                | "SSH_CLIENT"
                | "SSH_TTY"
        ) {
            continue;
        }
        if name == "RUSTC_WRAPPER"
            || name == "CARGO_BUILD_RUSTC_WRAPPER"
            || (name.starts_with("CARGO_TARGET_") && name.ends_with("_LINKER"))
        {
            let tool = Path::new(&value);
            let absolute = if tool.is_absolute() {
                tool.to_owned()
            } else {
                std::env::split_paths(&std::env::var_os("PATH")?)
                    .map(|dir| dir.join(tool))
                    .find(|p| p.is_file())?
            };
            vars.insert(
                format!("tool:{name}"),
                executable(&absolute.canonicalize().ok()?)?,
            );
        }
        vars.insert(name.to_owned(), digest(&value.as_encoded_bytes()));
    }
    Some(vars)
}

impl Snapshot {
    pub(super) fn collect(root: &Path, steps: &[Step]) -> Option<Self> {
        let mut runner = SystemRunner {
            root: root.to_path_buf(),
        };
        if runner.dirty().ok()? {
            return None;
        }
        let mut snapshot = Self {
            head: runner.head().ok()?,
            ..Self::default()
        };
        if !super::evidence::valid_head(&snapshot.head) {
            return None;
        }
        let graph = runner.graph().ok()?;
        let readers = runner.doc_readers(&graph).ok()?;
        let mut files = Files::default();
        let extra = &crate::config::active().paths.cache_inputs;
        for path in [
            "Cargo.toml",
            "Cargo.lock",
            "rust-toolchain.toml",
            ".cargo",
            ".config",
        ]
        .into_iter()
        .chain(extra.iter().map(String::as_str))
        {
            files.tree(root, path)?;
        }
        let home = std::env::var_os("CARGO_HOME")
            .map(PathBuf::from)
            .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".cargo")))?;
        for config in [home]
            .into_iter()
            .chain(root.ancestors().skip(1).map(|p| p.join(".cargo")))
        {
            for name in ["config", "config.toml"] {
                if config.join(name).try_exists().ok()? {
                    return None;
                }
            }
        }
        let env = environment()?;
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
        cargo_inputs(root, steps, &cargo, &graph, &mut snapshot)?;
        let rust = output(root, "rustc", &["-vV"])?;
        let cargo_id = output(root, &cargo, &["-Vv"])?;
        let doc = output(root, "rustdoc", &["-Vv"])?;
        let nextest = nextest_id(root, &cargo)?;
        let common = digest(&(files.0, env, rust, cargo_id, doc, nextest));
        snapshot.crates = sources(root, &graph, &readers, &common)?;
        Some(snapshot)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::check::graph_from_manifests;
    use std::io::Write as _;

    fn graph() -> WorkspaceGraph {
        graph_from_manifests(
            &[
                ("leaf", "[dev-dependencies]\nleft = '1'"),
                (
                    "left",
                    "[dependencies]\nalias = { package = 'leaf', version = '1' }",
                ),
                ("right", "[build-dependencies]\nleaf = '1'"),
                (
                    "top",
                    "[target.'cfg(unix)'.dependencies]\nleft = '1'\nright = '1'",
                ),
                ("other", ""),
            ]
            .map(|(name, deps)| {
                (
                    name.to_owned(),
                    format!("[package]\nname = '{name}'\n{deps}"),
                )
            }),
        )
        .unwrap()
    }

    #[test]
    fn leaf_edit_invalidates_only_reverse_dependencies() {
        let tmp = crate::tempdir::TempDir::with_prefix("diamond").unwrap();
        let root = tmp.path();
        let graph = graph();
        for node in &graph.crates {
            fs::create_dir(root.join(&node.dir)).unwrap();
        }
        let leaf = root.join("leaf/lib.rs");
        fs::File::create(&leaf)
            .unwrap()
            .write_all(b"fn old() {}")
            .unwrap();
        let keys = |head: &str| Snapshot {
            head: head.repeat(40),
            crates: sources(root, &graph, &DocReaders::default(), "common").unwrap(),
            ..Snapshot::default()
        };
        let before = keys("a");
        assert_eq!(before.crates, keys("b").crates);
        fs::File::create(leaf)
            .unwrap()
            .write_all(b"fn new() {}")
            .unwrap();
        let after = keys("c");
        for (name, digest) in &before.crates {
            assert_eq!(
                Some(digest) == after.crates.get(name),
                name == "other",
                "{name}"
            );
        }
    }

    #[test]
    fn workspace_walks_track_non_dependencies_only_for_the_readers() {
        let tmp = crate::tempdir::TempDir::with_prefix("sibling-inputs").unwrap();
        let root = tmp.path();
        let graph = graph_from_manifests(&["fable", "harbor", "ember", "wisp", "consumer"].map(
            |name| {
                let dir = format!("crates/{name}");
                fs::create_dir_all(root.join(&dir).join("src")).unwrap();
                let mut manifest = format!("[package]\nname = '{name}'\n");
                if name == "consumer" {
                    manifest.push_str("[dependencies]\nfable = '1'\n");
                }
                (dir, manifest)
            },
        ))
        .unwrap();
        let snapshot = || sources(root, &graph, &DocReaders::default(), "common").unwrap();
        let file = root.join("crates/wisp/src/frame.rs");
        let write = |bytes: &[u8]| fs::File::create(&file).unwrap().write_all(bytes).unwrap();
        write(b"fn original() {}");
        let before = snapshot();
        write(b"fn edited() {}");
        let after = snapshot();
        for reader in ["fable", "harbor", "ember", "wisp"] {
            assert_ne!(before[reader], after[reader], "{reader}");
        }
        assert_eq!(before["consumer"], after["consumer"]);

        std::os::unix::fs::symlink("missing", root.join("crates/untracked")).unwrap();
        let incomplete = snapshot();
        for reader in ["fable", "harbor", "ember"] {
            assert!(!incomplete.contains_key(reader), "{reader}");
        }
        assert_eq!(after["consumer"], incomplete["consumer"]);
    }

    #[test]
    fn include_inputs_resolve_from_source_or_manifest_and_stay_in_the_workspace() {
        let resolve = |args: &str| {
            include_input(
                Path::new("crates/leaf/benches/read.rs"),
                "crates/leaf",
                args.parse().unwrap(),
            )
        };
        assert_eq!(
            resolve(r#""../fixture""#).as_deref(),
            Some("crates/leaf/fixture")
        );
        assert_eq!(
            resolve(r#"concat!("../../../shared/seed-", id)"#).as_deref(),
            Some("shared")
        );
        assert_eq!(
            resolve(r#"concat!(env!("CARGO_MANIFEST_DIR"), "/../../shared/seed")"#).as_deref(),
            Some("shared/seed")
        );
        assert!(resolve(r#""../../../../outside""#).is_none());
        assert!(resolve(r#"concat!(env!("OUT_DIR"), "/file")"#).is_none());
    }

    #[test]
    fn workspace_sources_cover_every_package() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut runner = SystemRunner { root: root.clone() };
        let graph = crate::check::Runner::graph(&mut runner).unwrap();
        let readers = crate::check::Runner::doc_readers(&mut runner, &graph).unwrap();
        let keys = sources(&root, &graph, &readers, "workspace").unwrap();
        let missing = graph
            .crates
            .iter()
            .filter(|node| !keys.contains_key(&node.name))
            .map(|node| &node.name)
            .collect::<Vec<_>>();
        assert!(missing.is_empty(), "missing source keys for {missing:?}");
    }

    #[test]
    fn joins_from_fixture_directories_track_the_resolved_input() {
        let tmp = crate::tempdir::TempDir::with_prefix("nested-join").unwrap();
        let root = tmp.path();
        let graph = graph();
        fs::create_dir_all(root.join("leaf/tests/fixtures")).unwrap();
        fs::create_dir(root.join("shared")).unwrap();
        let source = root.join("leaf/tests/it.rs");
        let write_source = |path: &str| {
            let code = format!(
                r#"fn read() {{
                    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
                    let _ = dir.join("{path}");
                }}"#
            );
            fs::File::create(&source)
                .unwrap()
                .write_all(code.as_bytes())
                .unwrap();
        };
        let snapshot = || sources(root, &graph, &DocReaders::default(), "same").unwrap();
        write_source("../../../shared");
        let before = snapshot();
        assert!(before.contains_key("leaf"));
        drop(fs::File::create(root.join("shared/seed")).unwrap());
        let after = snapshot();
        for name in ["leaf", "left", "right", "top"] {
            assert!(after.contains_key(name));
            assert_ne!(before.get(name), after.get(name));
        }
        assert_eq!(before.get("other"), after.get("other"));
        write_source("../../../../shared");
        assert!(!snapshot().contains_key("leaf"));
    }

    #[test]
    fn external_modules_and_runtime_corpora_invalidate_their_readers() {
        let tmp = crate::tempdir::TempDir::with_prefix("external-inputs").unwrap();
        let root = tmp.path();
        let graph = graph();
        for node in &graph.crates {
            fs::create_dir(root.join(&node.dir)).unwrap();
        }
        for dir in ["leaf/tests", "fuzz/corpus/leaf", "shared"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        let write = |path: &str, bytes: &[u8]| {
            fs::File::create(root.join(path))
                .unwrap()
                .write_all(bytes)
                .unwrap();
        };
        write(
            "leaf/tests/it.rs",
            br#"
            #[path = "../../shared/target.rs"]
            mod target;
            fn corpus() {
                let _ = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fuzz/corpus/leaf");
                let _ = Path::new(env!("CARGO_MANIFEST_DIR")).join("../shared/data");
            }
        "#,
        );
        let readers = crate::check::scan_doc_readers(root, &graph).unwrap();
        let snapshot = || sources(root, &graph, &readers, "common").unwrap();
        for path in ["shared/target.rs", "shared/data", "fuzz/corpus/leaf/seed"] {
            write(path, b"fn a() {}");
            let old = snapshot();
            assert!(old.contains_key("leaf"));
            write(path, b"fn b() {}");
            let new = snapshot();
            for name in ["leaf", "left", "right", "top"] {
                assert_ne!(old.get(name), new.get(name), "{path} {name}");
            }
            assert_eq!(old.get("other"), new.get("other"));
            fs::remove_file(root.join(path)).unwrap();
            assert_ne!(new.get("leaf"), snapshot().get("leaf"));
        }
        std::os::unix::fs::symlink("missing", root.join("shared/target.rs")).unwrap();
        assert!(!snapshot().contains_key("leaf"));
    }

    /// #6163 C6: the key needs no nextest pin. With every tool listed as `"*"`, the installed
    /// nextest's version still keys the cache, and another version gives another key.
    #[test]
    fn the_key_needs_no_nextest_pin() {
        let tmp = crate::tempdir::TempDir::with_prefix("nextest-id").unwrap();
        let root = tmp.path();
        fs::create_dir(root.join(".config")).unwrap();
        fs::File::create(root.join(".config/tools.toml"))
            .unwrap()
            .write_all(b"[pr]\ncargo-nextest = \"*\"\n")
            .unwrap();
        let id = |version: &str| {
            let cargo = root.join(format!("cargo-{version}"));
            fs::File::create(&cargo)
                .unwrap()
                .write_all(format!("#!/bin/sh\necho 'cargo-nextest {version}'\n").as_bytes())
                .unwrap();
            fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755)).unwrap();
            nextest_id(root, cargo.to_str().unwrap())
        };
        let first = id("0.9.150").unwrap();
        assert!(first.contains("cargo-nextest 0.9.150"), "{first}");
        assert_ne!(id("0.9.151"), Some(first));
    }

    #[test]
    fn every_effective_input_changes_the_key_or_disables_reuse() {
        let tmp = crate::tempdir::TempDir::with_prefix("inputs").unwrap();
        let root = tmp.path();
        let mut files = Files::default();
        assert_ne!(files.tree(root, "fixtures"), None);
        let hash = || Files::default().tree(root, "fixtures");
        let absent = hash();
        fs::create_dir(root.join("fixtures")).unwrap();
        let empty = hash();
        assert_ne!(absent, empty);
        let file = root.join("fixtures/data");
        drop(fs::File::create(&file).unwrap());
        let added = hash();
        assert_ne!(added, empty);
        fs::set_permissions(&file, fs::Permissions::from_mode(0o700)).unwrap();
        assert_ne!(hash(), added);
        fs::remove_file(&file).unwrap();
        assert_eq!(hash(), empty);
        std::os::unix::fs::symlink("missing", file).unwrap();
        assert!(hash().is_none());
        assert!(files.tree(root, "../outside").is_none());
        let graph = graph();
        for node in &graph.crates {
            fs::create_dir(root.join(&node.dir)).unwrap();
        }
        let readers = DocReaders {
            by_crate: BTreeMap::from([("leaf".to_owned(), BTreeSet::from(["docs".to_owned()]))]),
        };
        let snapshot = || sources(root, &graph, &readers, "same").unwrap();
        fs::create_dir(root.join("docs")).unwrap();
        let original = snapshot();
        let fixture = root.join("docs/new.md");
        fs::File::create(&fixture)
            .unwrap()
            .write_all(b"fixture")
            .unwrap();
        let edited = snapshot();
        assert_ne!(original.get("top"), edited.get("top"));
        assert_eq!(original.get("other"), edited.get("other"));
        fs::remove_file(fixture).unwrap();
        assert_eq!(snapshot(), original);
        let node = root.join("serverd");
        fs::File::create(&node)
            .unwrap()
            .write_all(b"first")
            .unwrap();
        let staged = executable(&node);
        fs::File::create(&node)
            .unwrap()
            .write_all(b"second")
            .unwrap();
        assert_ne!(staged, executable(&node));
        for name in [
            "Cargo.lock",
            "Cargo.toml",
            "rust-toolchain.toml",
            "nextest.toml",
            "heavy-tests.toml",
        ] {
            fs::File::create(root.join(name))
                .unwrap()
                .write_all(b"first")
                .unwrap();
            let old = Files::default().tree(root, name);
            fs::File::create(root.join(name))
                .unwrap()
                .write_all(b"second")
                .unwrap();
            assert_ne!(old, Files::default().tree(root, name));
        }
        let base = [
            "lock",
            "config",
            "toolchain",
            "profile",
            "features",
            "filter",
            "target",
            "staged",
        ];
        for i in 0..base.len() {
            let mut changed = base;
            *changed.get_mut(i).unwrap() = "changed";
            assert_ne!(digest(&base), digest(&changed));
        }
        assert_ne!(digest(&["a", "bc"]), digest(&["ab", "c"]));
    }

    #[test]
    fn suite_keys_bind_arguments_build_and_staged_node() {
        use super::super::{Execution, Inventory, Session};
        use crate::check::drive::cargo_step;
        let tmp = crate::tempdir::TempDir::with_prefix("suite-keys").unwrap();
        let mut session = Session::fixture(tmp.path()).unwrap();
        session.scratch = Some(crate::tempdir::TempDir::with_prefix("nimbus").unwrap());
        let node = session.node().unwrap();
        let exec = Execution {
            root: tmp.path(),
            node: Some(&node),
            start: std::time::Instant::now(),
            deadline: None,
        };
        let step = cargo_step(
            "test",
            &["nextest", "run", "--workspace", "--profile", "pr"],
            None,
        );
        let cases = Inventory::from([("ember".into(), [("ember".into(), "case".into())].into())]);
        session
            .snapshot
            .crates
            .insert("ember".into(), "source".into());
        session
            .snapshot
            .builds
            .insert("test".into(), "first".into());
        assert!(session.keys(&exec, &step, &cases).is_none());
        fs::File::create(&node).unwrap().write_all(b"one").unwrap();
        let keys = |s: &Session, command: &Step| s.keys(&exec, command, &cases).unwrap();
        let initial = keys(&session, &step);
        session.verify().unwrap();
        assert!(initial.contains_key("ember"));
        for pair in [
            ["-E", "all()"],
            ["--features", "extra"],
            ["--target", "other"],
            ["--retries", "1"],
        ] {
            let mut changed = step.clone();
            changed.args.extend(pair.map(String::from));
            assert_ne!(initial, keys(&session, &changed));
        }
        let mut profile = step.clone();
        *profile.args.last_mut().unwrap() = "other".into();
        assert_ne!(initial, keys(&session, &profile));
        session
            .snapshot
            .builds
            .insert("test".into(), "second".into());
        let rebuilt = keys(&session, &step);
        assert_ne!(initial, rebuilt);
        fs::File::create(&node).unwrap().write_all(b"two").unwrap();
        session.verify().unwrap();
        assert_eq!(
            session.pending.lock().unwrap().rejection,
            Some("inputs changed during the run")
        );
        assert_ne!(rebuilt, keys(&session, &step));
    }
}
