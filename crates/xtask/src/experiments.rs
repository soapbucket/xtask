//! The experiment list: metadata read from each `experiments/<name>/README.md`.
//!
//! Experiment crates sit outside the Cargo workspace as one-off studies (#4133). Each experiment
//! README says what the folder is in its header block (the lines before its first `## ` heading):
//! `Status: live` (built and tested by `cargo xtask check pr` when the PR touches
//! `experiments/<name>/`; compiled when the PR changes a file its sources `include!`, and by
//! `check batch` when the batch changes a file it reaches through path dependencies, #6176) or
//! an archived status (result frozen at a commit, verified by `cargo xtask check batch` via
//! `git cat-file -e`), plus an optional `Lang: python` line. There is no shared
//! list to edit, so two PRs that each add an experiment touch no common file (#3103).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

/// The experiments folder, relative to the root: the manifest's `paths.experiments`.
#[must_use]
pub fn dir() -> &'static str {
    crate::config::active()
        .paths
        .experiments
        .as_deref()
        .unwrap_or("experiments")
}

/// One experiment folder and its README header metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Experiment {
    /// Folder name under `experiments/`.
    pub name: String,
    /// Whether the experiment is live (`Status: live`), checked when its folder or a file its
    /// build reads changes in `check pr`.
    pub live: bool,
    /// Whether the experiment is a Python study with no crate to build.
    pub python: bool,
    /// The commit an archived experiment reruns from; `None` for a live one or an archived one
    /// that has a `note` instead.
    pub sha: Option<String>,
    /// Why no commit builds an archived experiment; `None` when it has a `sha` or is live.
    pub note: Option<String>,
}

/// Whether `sha` is 7 to 40 lowercase hex characters, the shape of an abbreviated or full commit.
fn valid_sha(sha: &str) -> bool {
    (7..=40).contains(&sha.len()) && sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The lines of a README before its first level-two heading: the header block that carries the
/// status, language and index lines.
pub(crate) fn header(readme: &str) -> impl Iterator<Item = &str> {
    readme.lines().take_while(|line| !line.starts_with("## "))
}

/// The text after `key` on the first header line that starts with it.
pub(crate) fn field<'a>(readme: &'a str, key: &str) -> Option<&'a str> {
    header(readme).find_map(|line| line.strip_prefix(key))
}

/// Parses one experiment README into its entry.
///
/// The first `Status:` line is one of `Status: live`, `Status: archived at <sha>; rerun from that
/// commit` (7 to 40 lowercase hex characters) or, when no commit builds it, `Status: archived;
/// no commit builds it: <note>`. A live Python study carries `Lang: python`: it stays live for
/// its results but has no crate for `check pr` to build. A live Rust study needs a `Cargo.toml`
/// (`has_manifest`). A
/// line the gate cannot read is refused rather than skipped.
///
/// # Errors
///
/// Returns a message naming the README and the bad line.
pub fn parse_readme(name: &str, readme: &str, has_manifest: bool) -> Result<Experiment, String> {
    let bad = |why: String| format!("{}/{name}/README.md: {why}", dir());
    let status = field(readme, "Status: ")
        .ok_or_else(|| bad("needs a `Status:` line before its first section".to_owned()))?;
    let (live, sha, note) = if status == "live" {
        (true, None, None)
    } else if let Some(rest) = status.strip_prefix("archived at ") {
        let sha = rest
            .strip_suffix("; rerun from that commit")
            .filter(|sha| valid_sha(sha))
            .ok_or_else(|| {
                bad(format!(
                    "bad status `{status}`: want `archived at <7 to 40 lowercase hex>; rerun from that commit`"
                ))
            })?;
        (false, Some(sha.to_owned()), None)
    } else if let Some(note) = status.strip_prefix("archived; no commit builds it: ") {
        if note.trim().is_empty() {
            return Err(bad(
                "an archived status with no sha needs the build error".to_owned()
            ));
        }
        (false, None, Some(note.to_owned()))
    } else {
        return Err(bad(format!("unknown status `{status}`")));
    };
    let python = match field(readme, "Lang: ") {
        None => false,
        Some("python") => true,
        Some(other) => return Err(bad(format!("unknown lang `{other}`"))),
    };
    if live && !python && !has_manifest {
        return Err(bad(
            "is live but has no Cargo.toml; add `Lang: python` or archive it".to_owned(),
        ));
    }
    Ok(Experiment {
        name: name.to_owned(),
        live,
        python,
        sha,
        note,
    })
}

/// The folders Git lists files in under `experiments/`, tracked or new but not ignored, so an
/// ignored `target/` left behind by a build or by an older branch is not an experiment, while a
/// folder nobody has staged yet is. Returns the tracked paths relative to the root.
///
/// # Errors
///
/// Returns a message when git fails.
pub fn tracked(root: &Path) -> Result<Vec<String>, String> {
    let output = std::process::Command::new("git")
        .args([
            "--literal-pathspecs",
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
            "--",
            &format!("{}/", dir()),
        ])
        .current_dir(root)
        .output()
        .map_err(|e| format!("git ls-files: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "git ls-files {}/: {}",
            dir(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .split('\0')
        .filter(|p| !p.is_empty())
        .map(str::to_owned)
        .collect())
}

/// What one folder's README says, or the first problem with it.
pub type Scanned = Result<Experiment, String>;

/// Reads every folder in `tracked` (paths relative to the root) in name order.
#[must_use]
pub fn scan(root: &Path, tracked: &[String]) -> Vec<(String, Scanned)> {
    let mut folders: Vec<&str> = tracked
        .iter()
        .filter_map(|path| path.strip_prefix(dir())?.strip_prefix('/')?.split_once('/'))
        .map(|(folder, _)| folder)
        .collect();
    folders.sort_unstable();
    folders.dedup();
    let folder_root = root.join(dir());
    folders
        .into_iter()
        .map(|name| {
            let folder = folder_root.join(name);
            let scanned = std::fs::read_to_string(folder.join("README.md"))
                .map_err(|e| format!("{}/{name}/README.md: {e}", dir()))
                .and_then(|readme| {
                    parse_readme(name, &readme, folder.join("Cargo.toml").is_file())
                });
            (name.to_owned(), scanned)
        })
        .collect()
}

/// Every experiment, read from its README, in name order.
///
/// # Errors
///
/// Returns the first folder's problem, or a git failure.
pub fn read_all(root: &Path) -> Result<Vec<Experiment>, String> {
    scan(root, &tracked(root)?)
        .into_iter()
        .map(|(_, scanned)| scanned)
        .collect()
}

/// Reads a file relative to the root; `None` when it does not exist.
pub(crate) type ReadFile<'a> = dyn FnMut(&str) -> Result<Option<String>, String> + 'a;

/// The experiments whose build reads a changed file outside their own folder (#6176), split by
/// how the file reaches them. Each list is in name order, each experiment with the first such
/// file in `changed` order.
#[derive(Debug, Default)]
pub(crate) struct Reached {
    /// Reached directly: the file is named in `include!`, `include_str!`, `include_bytes!` or
    /// `#[path = ...]` by the experiment's own sources, or by a source those name in turn.
    /// `check pr` compiles these.
    pub(crate) direct: Vec<(String, PathBuf)>,
    /// Reached through cargo path dependencies: a file under one of them (followed transitively,
    /// except `tests/`, `benches/`, `examples/` and `*.md`), the root `Cargo.toml` when a
    /// dependency lies outside the experiments folder, or a file a dependency's sources inside
    /// the experiments folder name the same way. `check batch` compiles these, whether or not
    /// the experiment is also reached directly.
    pub(crate) dependency: Vec<(String, PathBuf)>,
}

/// The experiments a changed file reaches (#6176), directly and through cargo path dependencies.
///
/// `files` lists the experiment `*.rs`, `Cargo.toml` and `Cargo.lock` files under [`dir`]. An
/// experiment is a candidate when both its `Cargo.toml` and `Cargo.lock` are listed; the caller
/// filters by status. A referenced file counts even when it is missing.
///
/// # Errors
///
/// Returns a message when a file cannot be read or a manifest does not parse.
pub(crate) fn reached(
    files: &[PathBuf],
    changed: &[PathBuf],
    read: &mut ReadFile<'_>,
) -> Result<Reached, String> {
    let mut found = Reached::default();
    if changed.is_empty() {
        return Ok(found);
    }
    let root = Path::new(dir());
    let mut by_name: BTreeMap<&str, Vec<&Path>> = BTreeMap::new();
    for file in files {
        let Ok(rest) = file.strip_prefix(root) else {
            continue;
        };
        let mut parts = rest.components();
        if let (Some(Component::Normal(name)), Some(_)) = (parts.next(), parts.next())
            && let Some(name) = name.to_str()
        {
            by_name.entry(name).or_default().push(file);
        }
    }
    let mut manifests = BTreeMap::new();
    for (name, own) in &by_name {
        let folder = root.join(name);
        let listed = |leaf: &str| own.iter().any(|file| *file == folder.join(leaf));
        if !(listed("Cargo.toml") && listed("Cargo.lock")) {
            continue;
        }
        let inputs = inputs(&folder, own, files, read, &mut manifests)?;
        if let Some(hit) = changed.iter().find(|path| inputs.direct.contains(*path)) {
            found.direct.push(((*name).to_owned(), hit.clone()));
        }
        if let Some(hit) = changed.iter().find(|path| inputs.through_dependency(path)) {
            found.dependency.push(((*name).to_owned(), hit.clone()));
        }
    }
    Ok(found)
}

/// The files one experiment's build reads outside its own folder.
#[derive(Default)]
struct Inputs {
    /// Files its own sources name, directly or through a source they name.
    direct: BTreeSet<PathBuf>,
    /// Path dependency directories, relative to the root.
    dirs: BTreeSet<PathBuf>,
    /// Single files reached through a dependency: files its sources name, and the root
    /// `Cargo.toml`.
    files: BTreeSet<PathBuf>,
}

impl Inputs {
    fn through_dependency(&self, path: &Path) -> bool {
        self.files.contains(path) || self.dirs.iter().any(|dir| under_dependency(dir, path))
    }
}

/// Whether `path` is a build input of the path dependency at `dir`: under it, not under its
/// top-level `tests/`, `benches/` or `examples/`, and not Markdown.
fn under_dependency(dir: &Path, path: &Path) -> bool {
    let Ok(rest) = path.strip_prefix(dir) else {
        return false;
    };
    let mut parts = rest.components();
    let Some(Component::Normal(first)) = parts.next() else {
        return false;
    };
    let nested = parts.next().is_some();
    if nested && (first == "tests" || first == "benches" || first == "examples") {
        return false;
    }
    path.extension().is_none_or(|ext| ext != "md")
}

fn is_rust(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "rs")
}

/// Collects one experiment's [`Inputs`]. `manifests` caches parsed manifests outside the
/// experiments folder across experiments.
fn inputs(
    folder: &Path,
    own: &[&Path],
    files: &[PathBuf],
    read: &mut ReadFile<'_>,
    manifests: &mut BTreeMap<PathBuf, Vec<String>>,
) -> Result<Inputs, String> {
    let root = Path::new(dir());
    let mut inputs = Inputs::default();
    let own_sources: Vec<PathBuf> = own
        .iter()
        .filter(|file| is_rust(file))
        .map(|file| file.to_path_buf())
        .collect();
    let mut dependency_sources = Vec::new();
    let mut pending: Vec<(PathBuf, bool)> = own
        .iter()
        .filter(|file| file.file_name().is_some_and(|leaf| leaf == "Cargo.toml"))
        .map(|file| (file.to_path_buf(), true))
        .collect();
    let mut seen = BTreeSet::new();
    while let Some((manifest, is_own)) = pending.pop() {
        let Some(dir) = manifest.parent() else {
            continue;
        };
        let paths = if let Some(paths) = manifests.get(&manifest) {
            paths.clone()
        } else {
            let Some(paths) = manifest_paths(&manifest, is_own, read)? else {
                continue;
            };
            if !manifest.starts_with(root) {
                manifests.insert(manifest.clone(), paths.clone());
            }
            paths
        };
        for raw in paths {
            let Some(dep) = resolve(dir, &raw) else {
                continue;
            };
            if dep.starts_with(folder) || !seen.insert(dep.clone()) {
                continue;
            }
            if dep.starts_with(root) {
                dependency_sources.extend(
                    files
                        .iter()
                        .filter(|file| is_rust(file) && under_dependency(&dep, file))
                        .cloned(),
                );
            } else {
                // A crate outside the experiments folder inherits from the root manifest.
                inputs.files.insert(PathBuf::from("Cargo.toml"));
            }
            pending.push((dep.join("Cargo.toml"), false));
            inputs.dirs.insert(dep);
        }
    }
    // The own sources go first, so a file both name counts as direct.
    let mut scanned = BTreeSet::new();
    scan_references(own_sources, &mut scanned, &mut inputs.direct, read)?;
    scan_references(dependency_sources, &mut scanned, &mut inputs.files, read)?;
    Ok(inputs)
}

/// Adds to `into` every file `sources` name in `include!`, `include_str!`, `include_bytes!` or
/// `#[path = ...]`, following named `.rs` files, and skipping sources already in `scanned`.
fn scan_references(
    mut sources: Vec<PathBuf>,
    scanned: &mut BTreeSet<PathBuf>,
    into: &mut BTreeSet<PathBuf>,
    read: &mut ReadFile<'_>,
) -> Result<(), String> {
    while let Some(source) = sources.pop() {
        if !scanned.insert(source.clone()) {
            continue;
        }
        let (Some(dir), Some(path)) = (source.parent(), source.to_str()) else {
            continue;
        };
        let Some(text) = read(path)? else {
            continue;
        };
        for raw in references(&text) {
            let Some(target) = resolve(dir, raw) else {
                continue;
            };
            if is_rust(&target) && !scanned.contains(&target) {
                sources.push(target.clone());
            }
            into.insert(target);
        }
    }
    Ok(())
}

/// The raw `path` values a manifest names, `None` when it does not exist. An experiment's own
/// manifest (`is_own`) contributes every dependency table, `[patch.*]`, `[workspace.dependencies]`
/// and literal `[workspace] members`; a dependency's manifest only what its library build reads.
fn manifest_paths(
    manifest: &Path,
    is_own: bool,
    read: &mut ReadFile<'_>,
) -> Result<Option<Vec<String>>, String> {
    let Some(name) = manifest.to_str() else {
        return Ok(None);
    };
    let Some(text) = read(name)? else {
        return Ok(None);
    };
    let table: toml::Table = toml::from_str(&text).map_err(|e| format!("{name}: {e}"))?;
    let sections: &[&str] = if is_own {
        &["dependencies", "dev-dependencies", "build-dependencies"]
    } else {
        &["dependencies", "build-dependencies"]
    };
    let mut scopes = vec![&table];
    if let Some(targets) = table.get("target").and_then(toml::Value::as_table) {
        scopes.extend(targets.values().filter_map(toml::Value::as_table));
    }
    let mut tables: Vec<&toml::Table> = scopes
        .into_iter()
        .flat_map(move |scope| sections.iter().filter_map(move |s| scope.get(*s)))
        .filter_map(toml::Value::as_table)
        .collect();
    let mut paths = Vec::new();
    if is_own {
        if let Some(patch) = table.get("patch").and_then(toml::Value::as_table) {
            tables.extend(patch.values().filter_map(toml::Value::as_table));
        }
        if let Some(workspace) = table.get("workspace") {
            if let Some(deps) = workspace
                .get("dependencies")
                .and_then(toml::Value::as_table)
            {
                tables.push(deps);
            }
            if let Some(members) = workspace.get("members").and_then(toml::Value::as_array) {
                paths.extend(
                    members
                        .iter()
                        .filter_map(toml::Value::as_str)
                        .filter(|member| !member.contains(['*', '?', '[']))
                        .map(str::to_owned),
                );
            }
        }
    }
    for deps in tables {
        paths.extend(
            deps.values()
                .filter_map(|dep| dep.get("path"))
                .filter_map(toml::Value::as_str)
                .map(str::to_owned),
        );
    }
    Ok(Some(paths))
}

/// `raw` joined to the root-relative `dir` and normalized; `None` when it is absolute or leaves
/// the repository.
fn resolve(dir: &Path, raw: &str) -> Option<PathBuf> {
    let mut resolved = PathBuf::new();
    for part in dir.join(raw).components() {
        match part {
            Component::Normal(name) => resolved.push(name),
            Component::CurDir => {}
            Component::ParentDir => {
                if !resolved.pop() {
                    return None;
                }
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(resolved)
}

/// The string literals a Rust source names in `include!`, `include_str!`, `include_bytes!` and
/// `#[path = ...]`, found lexically: a match inside a comment counts too, a computed argument
/// (`concat!`, `env!`) does not.
fn references(text: &str) -> Vec<&str> {
    let ident = |c: char| c.is_alphanumeric() || c == '_';
    let mut found = Vec::new();
    for name in ["include!", "include_str!", "include_bytes!"] {
        for (at, _) in text.match_indices(name) {
            if text
                .get(..at)
                .and_then(|before| before.chars().next_back())
                .is_some_and(ident)
            {
                continue;
            }
            if let Some(literal) = text
                .get(at + name.len()..)
                .and_then(|rest| rest.trim_start().strip_prefix(['(', '[', '{']))
                .and_then(|rest| literal(rest.trim_start()))
            {
                found.push(literal);
            }
        }
    }
    for (at, attr) in text.match_indices("#[path") {
        let Some(rest) = text.get(at + attr.len()..) else {
            continue;
        };
        if rest.starts_with(ident) {
            continue;
        }
        if let Some(literal) = rest
            .trim_start()
            .strip_prefix('=')
            .and_then(|rest| literal(rest.trim_start()))
        {
            found.push(literal);
        }
    }
    found
}

/// The body of the string literal `text` starts with: plain (`"..."`) or raw (`r#"..."#`).
fn literal(text: &str) -> Option<&str> {
    if let Some(body) = text.strip_prefix('"') {
        let mut escaped = false;
        for (at, c) in body.char_indices() {
            match c {
                '"' if !escaped => return body.get(..at),
                '\\' if !escaped => escaped = true,
                _ => escaped = false,
            }
        }
        return None;
    }
    let raw = text.strip_prefix('r')?;
    let unhashed = raw.trim_start_matches('#');
    let close = format!("\"{}", "#".repeat(raw.len() - unhashed.len()));
    let body = unhashed.strip_prefix('"')?;
    let end = body.find(&close)?;
    body.get(..end)
}

#[cfg(test)]
mod tests {
    use super::*;

    const IDX: &str = "Index question: Q?\nIndex verdict: No.\nIndex fed: none\n";

    fn live() -> String {
        format!("# A\n\nStatus: live\n{IDX}\n## Question\n")
    }

    fn parse(header: &str) -> Result<Experiment, String> {
        parse_readme("a", &format!("# A\n\n{header}\n\n## Question\n"), true)
    }

    fn refused(header: &str, has_manifest: bool, want: &str) {
        let err = parse_readme("a", &format!("# A\n\n{header}\n"), has_manifest).expect_err(want);
        assert!(err.starts_with("experiments/a/README.md: "), "{err}");
        assert!(err.contains(want), "{want}: {err}");
    }

    #[test]
    fn live_and_archived_statuses_parse() {
        let live = parse("Status: live").unwrap();
        assert!(live.live && !live.python && live.sha.is_none());
        let sha = parse("Status: archived at abc1234; rerun from that commit").unwrap();
        assert!(!sha.live);
        assert_eq!(sha.sha.as_deref(), Some("abc1234"));
        let note = parse("Status: archived; no commit builds it: E0061 at src/main.rs:9").unwrap();
        assert_eq!(note.note.as_deref(), Some("E0061 at src/main.rs:9"));
        assert!(note.sha.is_none());
        let python = parse_readme("a", "# A\n\nStatus: live\nLang: python\n", false).unwrap();
        assert!(python.live && python.python);
    }

    #[test]
    fn bad_headers_are_refused_by_folder() {
        refused("", true, "needs a `Status:` line");
        refused("Status: alive", true, "unknown status");
        refused(
            "Status: archived at abc; rerun from that commit",
            true,
            "bad status",
        );
        refused("Status: archived at abc1234", true, "bad status");
        refused(
            "Status: archived; no commit builds it: ",
            true,
            "needs the build error",
        );
        refused("Status: live\nLang: ruby", true, "unknown lang");
        refused("Status: live", false, "has no Cargo.toml");
    }

    #[test]
    fn only_the_header_block_counts() {
        // A later `Status:` line in the body (a quoted status, a command) is prose.
        let readme = "# A\n\nStatus: live\n\n## Notes\n\nStatus: done.\n";
        let found = parse_readme("a", readme, true).unwrap();
        assert!(found.live);
    }

    #[test]
    fn sha_length_boundaries() {
        for (sha, ok) in [
            ("abc123", false),
            ("abc1234", true),
            (&"a".repeat(40), true),
            (&"a".repeat(41), false),
            ("ABC1234", false),
        ] {
            let header = format!("Status: archived at {sha}; rerun from that commit");
            assert_eq!(parse(&header).is_ok(), ok, "{sha}");
        }
    }

    fn put(path: &Path, body: &str) -> Result<(), String> {
        let mut file = std::fs::File::create(path).map_err(|e| e.to_string())?;
        std::io::Write::write_all(&mut file, body.as_bytes()).map_err(|e| e.to_string())
    }

    /// A scratch repository root with `experiments/<name>/` folders from `(name, files)` pairs,
    /// and the tracked paths: every file except those in a folder named in `untracked`.
    fn tree(
        folders: &[(&str, Vec<(&str, String)>)],
        untracked: &[&str],
    ) -> Result<(crate::tempdir::TempDir, Vec<String>), String> {
        let root =
            crate::tempdir::TempDir::with_prefix("xtask-exp-folders").map_err(|e| e.to_string())?;
        std::fs::create_dir_all(root.path().join("experiments")).map_err(|e| e.to_string())?;
        let mut tracked = Vec::new();
        for (name, files) in folders {
            let dir = root.path().join("experiments").join(name);
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            for (file, body) in files {
                put(&dir.join(file), body)?;
                if !untracked.contains(name) {
                    tracked.push(format!("experiments/{name}/{file}"));
                }
            }
        }
        Ok((root, tracked))
    }

    fn good() -> Vec<(&'static str, Vec<(&'static str, String)>)> {
        vec![
            (
                "a",
                vec![("README.md", live()), ("Cargo.toml", String::new())],
            ),
            (
                "b",
                vec![(
                    "README.md",
                    live().replace("Status: live", "Status: live\nLang: python"),
                )],
            ),
        ]
    }

    /// One problem per unreadable README among `tracked`.
    fn check_folders_in(root: &Path, tracked: &[String]) -> Vec<String> {
        scan(root, tracked)
            .into_iter()
            .filter_map(|(_, scanned)| scanned.err())
            .collect()
    }

    /// [`check_folders_in`] over the folders git lists.
    fn check_folders(root: &Path) -> Result<Vec<String>, String> {
        Ok(check_folders_in(root, &tracked(root)?))
    }

    fn one_problem(found: &[String], want: &str) -> Result<(), String> {
        match found {
            [only] if only.contains(want) => Ok(()),
            _ => Err(format!("want one problem with {want:?}: {found:?}")),
        }
    }

    #[test]
    fn a_consistent_tree_has_no_problems() {
        let (root, tracked) = tree(&good(), &[]).unwrap();
        let found = check_folders_in(root.path(), &tracked);
        assert!(found.is_empty(), "{found:?}");
        let all: Vec<String> = scan(root.path(), &tracked)
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(all, ["a", "b"]);
    }

    #[test]
    fn a_missing_readme_or_status_line_is_reported() {
        let mut folders = good();
        folders.push(("c", vec![("main.py", String::new())]));
        let (root, tracked) = tree(&folders, &[]).unwrap();
        one_problem(
            &check_folders_in(root.path(), &tracked),
            "experiments/c/README.md",
        )
        .unwrap();
        let mut folders = good();
        folders[0].1[0].1 = "# A\n".to_owned();
        let (root, tracked) = tree(&folders, &[]).unwrap();
        one_problem(
            &check_folders_in(root.path(), &tracked),
            "needs a `Status:` line",
        )
        .unwrap();
    }

    #[test]
    fn a_live_rust_study_without_a_manifest_is_reported() {
        let mut folders = good();
        folders[0].1.pop();
        let (root, tracked) = tree(&folders, &[]).unwrap();
        one_problem(
            &check_folders_in(root.path(), &tracked),
            "has no Cargo.toml",
        )
        .unwrap();
    }

    #[test]
    fn a_folder_git_does_not_track_is_not_an_experiment() {
        let mut folders = good();
        folders.push(("ghost", vec![("junk", String::new())]));
        let (root, tracked) = tree(&folders, &["ghost"]).unwrap();
        let found = check_folders_in(root.path(), &tracked);
        assert!(found.is_empty(), "{found:?}");
    }

    /// Runs `git <args>` in `root`.
    fn git(root: &Path, args: &[&str]) -> Result<(), String> {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(root)
            .status()
            .map_err(|e| e.to_string())?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("git {args:?} failed"))
        }
    }

    #[test]
    fn git_lists_new_folders_but_not_ignored_leftovers() {
        let (root, _) = tree(&good(), &[]).unwrap();
        put(&root.path().join(".gitignore"), "/experiments/*/target/\n").unwrap();
        git(root.path(), &["init", "-q"]).unwrap();
        git(root.path(), &["add", "-A"]).unwrap();
        // An ignored leftover `experiments/ghost/target/x` is not a folder.
        let ghost = root.path().join("experiments/ghost/target");
        std::fs::create_dir_all(&ghost)
            .map_err(|e| e.to_string())
            .unwrap();
        put(&ghost.join("x"), "").unwrap();
        let found = check_folders(root.path()).unwrap();
        assert!(found.is_empty(), "ignored leftover reported: {found:?}");
        // A new folder that is neither staged nor ignored is one, so a forgotten `git add`
        // cannot hide it from the gate.
        let new = root.path().join("experiments/foo");
        std::fs::create_dir_all(&new)
            .map_err(|e| e.to_string())
            .unwrap();
        put(&new.join("README.md"), "# Foo\n").unwrap();
        one_problem(
            &check_folders(root.path()).unwrap(),
            "experiments/foo/README.md",
        )
        .unwrap();
    }
}
