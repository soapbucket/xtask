//! The workspace crate graph and the docs and API paths each crate's sources name.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

/// One workspace crate: its name, its directory relative to the root and its workspace deps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrateNode {
    /// Package name.
    pub name: String,
    /// Directory relative to the workspace root, with `/` separators.
    pub dir: String,
    /// Names of the workspace crates this crate depends on.
    pub deps: Vec<String>,
    /// Whether the manifest declares a `testing` feature.
    pub testing: bool,
    /// Whether `[package.metadata.gate] tier = "train"` limits dependent PR scope to clippy.
    pub train_only: bool,
}

/// The workspace crates and their dependency edges.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceGraph {
    /// Every crate.
    pub crates: Vec<CrateNode>,
}

fn train_only(dir: &str, manifest: &toml::Table) -> Result<bool, String> {
    let tier = manifest
        .get("package")
        .and_then(|v| v.get("metadata"))
        .and_then(|v| v.get("gate"))
        .and_then(|v| v.get("tier"));
    match tier {
        None => Ok(false),
        Some(value) if value.as_str() == Some("train") => Ok(true),
        Some(value) => Err(format!(
            "{dir}/Cargo.toml: package.metadata.gate.tier must be \"train\", got {value:?}"
        )),
    }
}

/// Builds the graph from `(directory, Cargo.toml text)` pairs.
///
/// A dependency counts when it resolves to another workspace crate: any dependency list or
/// dependency table (`[dependencies.x]`, `target` sections and dev and build kinds included),
/// with `package = "..."` renames honoured and quoted keys unquoted. A `path` dependency that
/// resolves to no workspace crate is refused, so an unread form fails the gate instead of
/// silently shrinking its scope. A vendored crate outside `crates/` therefore comes in through
/// `[patch]` or `workspace = true`, not a direct `path`.
///
/// # Errors
///
/// Returns a message when a manifest cannot be parsed, has no `package.name`, names a path
/// dependency that is not a workspace crate, has an invalid gate tier, or depends on a
/// train-only crate without itself being train-only.
pub fn graph_from_manifests(manifests: &[(String, String)]) -> Result<WorkspaceGraph, String> {
    let mut parsed = Vec::with_capacity(manifests.len());
    for (dir, text) in manifests {
        let table: toml::Table = toml::from_str(text).map_err(|e| {
            format!(
                "{dir}/Cargo.toml: cannot read manifest: {e} (package.metadata.gate.tier unread)"
            )
        })?;
        parsed.push((dir, table));
    }
    let mut names = Vec::with_capacity(parsed.len());
    for (dir, table) in &parsed {
        let package = match table.get("package") {
            Some(v) => v.as_table().ok_or_else(|| {
                format!(
                    "{dir}/Cargo.toml: package must be a table, got {}",
                    v.type_str()
                )
            })?,
            None => return Err(format!("{dir}/Cargo.toml has no package.name")),
        };
        let name = match package.get("name") {
            Some(v) => v.as_str().ok_or_else(|| {
                format!(
                    "{dir}/Cargo.toml: package.name must be a string, got {}",
                    v.type_str()
                )
            })?,
            None => return Err(format!("{dir}/Cargo.toml has no package.name")),
        };
        names.push(name.to_owned());
    }
    let mut crates = Vec::with_capacity(parsed.len());
    for ((dir, table), name) in parsed.iter().zip(&names) {
        let mut deps = BTreeSet::new();
        for entry in
            crate::manifest::dep_tables(table).map_err(|e| format!("{dir}/Cargo.toml: {e}"))?
        {
            let resolved = entry.package.unwrap_or(entry.local);
            if names.contains(&resolved) {
                if &resolved != name {
                    deps.insert(resolved);
                }
            } else if entry.path {
                return Err(format!(
                    "{dir}/Cargo.toml: path dependency {resolved} is not a workspace crate"
                ));
            }
        }
        let testing = match table.get("features") {
            None => false,
            Some(v) => v
                .as_table()
                .ok_or_else(|| {
                    format!(
                        "{dir}/Cargo.toml: features must be a table, got {}",
                        v.type_str()
                    )
                })?
                .contains_key("testing"),
        };
        crates.push(CrateNode {
            name: name.clone(),
            dir: (*dir).clone(),
            deps: deps.into_iter().collect(),
            testing,
            train_only: train_only(dir, table)?,
        });
    }
    for krate in crates.iter().filter(|c| !c.train_only) {
        if let Some(dep) = crates
            .iter()
            .find(|c| c.train_only && krate.deps.contains(&c.name))
        {
            return Err(format!(
                "{} depends on train-only crate {}; only crates with package.metadata.gate.tier = \"train\" may do so",
                krate.name, dep.name
            ));
        }
    }
    Ok(WorkspaceGraph { crates })
}

/// The docs and API paths each crate names in its `src` or `tests`, so a changed path selects the
/// crates whose sources name it. An entry that is a directory (a walk over `docs/formats`) covers
/// every file under it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DocReaders {
    /// Crate name to the normalized `docs/...`, `api/...` and `clients/...` paths its sources name,
    /// and the other crates' `tests` or `benches` directories they name.
    pub by_crate: BTreeMap<String, BTreeSet<String>>,
}

impl DocReaders {
    /// The table without its bare directory entries (`docs`, `api`, `clients`, `experiments`), which record a
    /// path built at run time and so match every file.
    #[must_use]
    pub fn without_dynamic(&self) -> Self {
        let by_crate = self
            .by_crate
            .iter()
            .map(|(name, refs)| {
                let paths = &crate::config::active().paths;
                let kept = refs
                    .iter()
                    .filter(|r| {
                        !paths.doc_ref_markers.contains(r) && paths.experiments.as_ref() != Some(r)
                    })
                    .cloned()
                    .collect::<BTreeSet<_>>();
                (name.clone(), kept)
            })
            .collect();
        Self { by_crate }
    }

    /// The crates that name `path` or a directory above it.
    pub(super) fn crates_reading(&self, path: &Path) -> Vec<String> {
        let path = path.to_string_lossy();
        self.by_crate
            .iter()
            .filter(|(_, refs)| {
                refs.iter().any(|r| {
                    path == r.as_str()
                        || path
                            .strip_prefix(r.as_str())
                            .is_some_and(|rest| rest.starts_with('/'))
                })
            })
            .map(|(name, _)| name.clone())
            .collect()
    }
}

/// The `docs/...`, `api/...` and `clients/...` paths a source text names, with `../` prefixes dropped.
/// A literal cut by a format placeholder (`docs/formats/{page}.md`) yields its directory.
/// For `docs`, `api` and `clients`, only a literal whose whole value is path-shaped counts;
/// prose that mentions a page does not select a crate. `.join("docs")` and its API/client forms
/// record a dynamic directory. A path named only in a comment is not a read (D374).
#[must_use]
pub fn doc_refs(text: &str) -> BTreeSet<String> {
    code_refs(&strip_comments(text))
}

/// [`doc_refs`] on text whose comments are already blanked.
fn code_refs(text: &str) -> BTreeSet<String> {
    let paths = &crate::config::active().paths;
    let mut found = BTreeSet::new();
    for marker in &paths.path_markers {
        path_refs(text, marker, &mut found);
    }
    if paths.doc_ref_markers.iter().any(|marker| {
        text.contains(&format!("{marker}/")) || text.contains(&format!("\"{marker}\""))
    }) && let Ok(tokens) = text.parse()
    {
        literal_refs(tokens, &mut found);
    }
    // Root files have no directory to mark.
    for file in &paths.ref_files {
        if text.contains(file.as_str()) {
            found.insert(file.clone());
        }
    }
    found
}

fn path_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || "_-./{}".contains(c)
}

fn path_refs(text: &str, marker: &str, found: &mut BTreeSet<String>) {
    let prefix = format!("{marker}/");
    for (start, _) in text.match_indices(&prefix) {
        if text
            .get(..start)
            .and_then(|before| before.chars().next_back())
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            continue;
        }
        let rest: String = text
            .get(start + prefix.len()..)
            .unwrap_or_default()
            .chars()
            .take_while(|c| path_char(*c))
            .collect();
        let rest = match rest.split_once('{') {
            Some((head, _)) => head.rsplit_once('/').map_or("", |(dir, _)| dir),
            None => rest.as_str(),
        };
        let rest = rest.trim_end_matches(['.', '/']);
        found.insert(if rest.is_empty() {
            marker.to_owned()
        } else {
            format!("{marker}/{rest}")
        });
    }
}

// A raw string can itself contain quotes or an entire Rust example. Token boundaries
// keep it intact. Only consecutive literal joins extend the same path.
fn literal_refs(tokens: proc_macro2::TokenStream, found: &mut BTreeSet<String>) {
    use proc_macro2::TokenTree;

    let mut tokens = tokens.into_iter().peekable();
    let mut joined = String::new();
    while let Some(token) = tokens.next() {
        if matches!(&token, TokenTree::Punct(dot) if dot.as_char() == '.')
            && tokens
                .next_if(|next| matches!(next, TokenTree::Ident(name) if name == "join"))
                .is_some()
            && let Some(TokenTree::Group(group)) = tokens.peek()
            && let Some(part) = syn::parse2::<syn::LitStr>(group.stream())
                .ok()
                .map(|arg| arg.value())
                .filter(|part| part.chars().all(path_char))
        {
            drop(tokens.next());
            if !joined.is_empty() {
                joined.push('/');
            }
            joined.push_str(part.trim_end_matches('/'));
            continue;
        }
        if !joined.is_empty() {
            doc_paths(&joined, found);
            joined.clear();
        }
        match token {
            TokenTree::Group(group) => literal_refs(group.stream(), found),
            TokenTree::Literal(literal) => {
                let raw = literal.to_string();
                if raw.contains('/')
                    && let Ok(lit) = syn::parse_str::<syn::LitStr>(&raw)
                {
                    doc_paths(&lit.value(), found);
                }
            }
            TokenTree::Ident(_) | TokenTree::Punct(_) => {}
        }
    }
    if !joined.is_empty() {
        doc_paths(&joined, found);
    }
}

fn doc_paths(value: &str, found: &mut BTreeSet<String>) {
    let markers = &crate::config::active().paths.doc_ref_markers;
    if markers.iter().any(|marker| marker == value) {
        found.insert(value.to_owned());
    }
    if value.chars().all(path_char) {
        for marker in markers {
            path_refs(value, marker, found);
        }
    }
}

/// `text` with every Rust comment blanked to spaces, so a path a comment names is not read as
/// code. String, raw string and char literals are kept whole, so a `//` inside a literal starts no
/// comment; block comments nest as in Rust. An `r` right before `"` or `#"` starts a raw string,
/// since Rust 2021 refuses any other identifier glued to a literal (`br"` and `cr"` included).
fn strip_comments(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let at = |i: usize| chars.get(i).copied();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while let Some(c) = at(i) {
        let next = at(i + 1);
        if c == '/' && next == Some('/') {
            while at(i).is_some_and(|c| c != '\n') {
                out.push(' ');
                i += 1;
            }
        } else if c == '/' && next == Some('*') {
            let mut depth = 0_usize;
            while let Some(c) = at(i) {
                let pair = (c, at(i + 1));
                let step = if pair == ('/', Some('*')) {
                    depth += 1;
                    2
                } else if pair == ('*', Some('/')) {
                    depth = depth.saturating_sub(1);
                    2
                } else {
                    1
                };
                for _ in 0..step {
                    out.push(' ');
                    i += 1;
                }
                if depth == 0 {
                    break;
                }
            }
        } else {
            // A literal is copied whole: its end is the first index past it.
            let raw_hashes = (c == 'r')
                .then(|| chars.iter().skip(i + 1).take_while(|c| **c == '#').count())
                .filter(|n| at(i + 1 + n) == Some('"'));
            let end = if let Some(n) = raw_hashes {
                let close: Vec<char> = std::iter::once('"')
                    .chain(std::iter::repeat_n('#', n))
                    .collect();
                let body = i + 2 + n;
                (body..chars.len())
                    .find(|j| chars.get(*j..j + close.len()) == Some(close.as_slice()))
                    .map_or(chars.len(), |j| j + close.len())
            } else if c == '"' {
                let mut j = i + 1;
                while let Some(d) = at(j).filter(|d| *d != '"') {
                    j += if d == '\\' { 2 } else { 1 };
                }
                j + 1
            } else if c == '\'' && next == Some('\\') {
                (i + 3..chars.len())
                    .find(|j| at(*j) == Some('\''))
                    .map_or(chars.len(), |j| j + 1)
            } else if c == '\'' && at(i + 2) == Some('\'') {
                i + 3
            } else {
                i + 1
            };
            let end = end.min(chars.len());
            out.extend(chars.get(i..end).unwrap_or_default());
            i = end;
        }
    }
    out
}

/// The root-relative paths a source file embeds with `include_str!` or `include_bytes!`, resolved
/// from the file's directory. A `concat!` whose first piece is a literal yields that piece's
/// directory, so the whole directory counts as read. Comments are ignored. `source` is relative
/// to the root.
#[must_use]
pub fn include_refs(source: &Path, text: &str) -> BTreeSet<String> {
    code_include_refs(source, &strip_comments(text))
}

fn code_include_refs(source: &Path, text: &str) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let dir = source.parent().unwrap_or_else(|| Path::new(""));
    for macro_name in ["include_str!", "include_bytes!"] {
        for piece in text.split(macro_name).skip(1) {
            let rest = piece.trim_start();
            let Some(rest) = rest.strip_prefix('(') else {
                continue;
            };
            let rest = rest.trim_start();
            let (rest, concat) = match rest.strip_prefix("concat!") {
                Some(r) => (
                    r.trim_start().strip_prefix('(').unwrap_or(r).trim_start(),
                    true,
                ),
                None => (rest, false),
            };
            let Some(rest) = rest.strip_prefix('"') else {
                continue;
            };
            let Some(literal) = rest.split('"').next() else {
                continue;
            };
            let mut parts: Vec<&str> = Vec::new();
            let joined = dir.join(literal);
            for comp in joined.components() {
                match comp {
                    std::path::Component::ParentDir => {
                        parts.pop();
                    }
                    std::path::Component::Normal(n) => {
                        if let Some(n) = n.to_str() {
                            parts.push(n);
                        }
                    }
                    std::path::Component::Prefix(_)
                    | std::path::Component::RootDir
                    | std::path::Component::CurDir => {}
                }
            }
            let mut resolved = parts.join("/");
            if concat {
                // The literal is a prefix of the path: keep its directory.
                resolved = match literal.rfind('/') {
                    Some(i) if !literal.ends_with('/') => {
                        let end = resolved.len().saturating_sub(literal.len() - i);
                        resolved.get(..end).unwrap_or("").to_owned()
                    }
                    _ => resolved.trim_end_matches('/').to_owned(),
                };
            }
            if !resolved.is_empty() {
                found.insert(resolved);
            }
        }
    }
    found
}

/// Scans `crates/*/{src,tests,build.rs}` under `root` for the docs, API and client paths each crate names.
///
/// It also records `<dir>/tests` or `<dir>/benches` of another crate whose directory name and
/// `/tests` or `/benches` appear outside a comment (a `#[path]` module, a fixture path): a Rust
/// file there is then read by this crate too, so a tests-only diff selects it. The match is a
/// plain substring, so a longer name ending in the same word (`objectstore/tests`) also counts.
///
/// # Errors
///
/// Returns a message when a source directory cannot be read or a Rust source is not a regular,
/// readable UTF-8 file. A skipped source could hide a reader, so the caller widens the scope.
pub fn scan_doc_readers(root: &Path, graph: &WorkspaceGraph) -> Result<DocReaders, String> {
    let workers = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(graph.crates.len())
        .clamp(1, 8);
    scan_doc_readers_with_workers(root, graph, workers)
}

fn scan_doc_readers_with_workers(
    root: &Path,
    graph: &WorkspaceGraph,
    workers: usize,
) -> Result<DocReaders, String> {
    let next_crate = AtomicUsize::new(0);
    let scan = || {
        let mut batch = Vec::new();
        loop {
            let index = next_crate.fetch_add(1, Ordering::Relaxed);
            let Some(krate) = graph.crates.get(index) else {
                break;
            };
            batch.push((
                index,
                &krate.name,
                scan_crate_doc_readers(root, graph, krate),
            ));
        }
        batch
    };
    let mut scans = std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for _ in 1..workers {
            if let Ok(handle) = std::thread::Builder::new().spawn_scoped(scope, scan) {
                handles.push(handle);
            }
        }
        let mut scans = scan();
        let mut worker_failed = false;
        for handle in handles {
            match handle.join() {
                Ok(batch) => scans.extend(batch),
                Err(_payload) => worker_failed = true,
            }
        }
        if worker_failed {
            Err("doc reader scan worker panicked".to_owned())
        } else {
            Ok(scans)
        }
    })?;

    // Original graph order decides which source error or repeated crate name wins.
    scans.sort_unstable_by_key(|(index, _, _)| *index);
    let mut readers = DocReaders::default();
    for (_, name, refs) in scans {
        let refs = refs?;
        if !refs.is_empty() {
            readers.by_crate.insert(name.clone(), refs);
        }
    }
    Ok(readers)
}

fn scan_crate_doc_readers(
    root: &Path,
    graph: &WorkspaceGraph,
    krate: &CrateNode,
) -> Result<BTreeSet<String>, String> {
    fn walk(
        root: &Path,
        dir: &Path,
        others: &[(String, String)],
        refs: &mut BTreeSet<String>,
    ) -> Result<(), String> {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            // A crate with no `tests` directory has nothing to scan there.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(format!("{}: {e}", dir.display())),
        };
        for entry in entries {
            let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
            let path = entry.path();
            let kind = entry
                .file_type()
                .map_err(|e| format!("{}: {e}", path.display()))?;
            // A symlink could loop or point outside the crate; fail wide rather than follow it.
            if kind.is_symlink() {
                return Err(format!("{}: symlink in scanned sources", path.display()));
            }
            if kind.is_dir() {
                walk(root, &path, others, refs)?;
            } else if path.extension().is_some_and(|e| e == "rs") {
                let relative = path.strip_prefix(root).ok();
                if !kind.is_file() {
                    return Err(format!("{}: not a regular source file", path.display()));
                }
                let text = std::fs::read_to_string(&path)
                    .map_err(|e| format!("{}: {e}", path.display()))?;
                let code = strip_comments(&text);
                let literal_refs = code_refs(&code);
                refs.extend(literal_refs);
                refs.extend(
                    others
                        .iter()
                        .filter(|(needle, _)| code.contains(needle.as_str()))
                        .map(|(_, entry)| entry.clone()),
                );
                if let Some(relative) = relative {
                    refs.extend(code_include_refs(relative, &code));
                }
            }
        }
        Ok(())
    }
    let mut refs = BTreeSet::new();
    let others: Vec<(String, String)> = graph
        .crates
        .iter()
        .filter(|other| other.name != krate.name)
        .flat_map(|other| {
            let name = other.dir.rsplit('/').next().unwrap_or(&other.dir);
            ["tests", "benches"]
                .map(|sub| (format!("{name}/{sub}"), format!("{}/{sub}", other.dir)))
        })
        .collect();
    for sub in ["src", "tests"] {
        walk(root, &root.join(&krate.dir).join(sub), &others, &mut refs)?;
    }
    // Keep missing and unreadable build scripts optional. Follow symlinks to regular scripts.
    let build = root.join(&krate.dir).join("build.rs");
    if build.is_file()
        && let Ok(text) = std::fs::read_to_string(&build)
    {
        let code = strip_comments(&text);
        refs.extend(code_include_refs(
            &Path::new(&krate.dir).join("build.rs"),
            &code,
        ));
        // Other build inputs keep their existing include-only selection rule.
        refs.extend(
            code_refs(&code)
                .into_iter()
                .filter(|path| matches!(path.split('/').next(), Some("docs" | "api" | "clients"))),
        );
    }
    Ok(refs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    #[test]
    fn selector_returns_first_source_error_in_graph_order() -> Result<(), String> {
        let tmp = crate::tempdir::TempDir::new().map_err(|e| e.to_string())?;
        let root = tmp.path();
        let crates: Vec<_> = ["zebra", "alpha"]
            .map(|name| CrateNode {
                name: name.into(),
                dir: name.into(),
                deps: Vec::new(),
                testing: false,
                train_only: false,
            })
            .into();
        for krate in &crates {
            let dir = root.join(&krate.dir).join("src");
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            std::fs::File::create(dir.join("bad.rs"))
                .and_then(|mut file| file.write_all(&[0xff]))
                .map_err(|e| e.to_string())?;
        }
        let graph = WorkspaceGraph { crates };
        let first = root.join("zebra").join("src").join("bad.rs");
        let outcome = scan_doc_readers_with_workers(root, &graph, 2);
        match outcome {
            Err(message) if message.starts_with(first.to_string_lossy().as_ref()) => {}
            outcome => return Err(format!("expected the first source error, got {outcome:?}")),
        }
        Ok(())
    }
}
