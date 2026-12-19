//! Result manifests: large result files kept outside the repository (`[results]`).
//!
//! Each covered folder (a directory matching a `results.covered` glob) commits one manifest,
//! `results.manifest`, that lists every data file's path, size, SHA-256 and store key. The data
//! files themselves live in the store, a `file://` directory or an `s3://` prefix.
//!
//! - [`record`] writes the manifest from the folder's local files and copies each file to the
//!   store under a content key, `sha256/<hex>`.
//! - [`fetch`] downloads every listed file and refuses one whose SHA-256 or size differs.
//! - [`check`] fails a committed data file in a covered folder and a malformed manifest.
//!
//! An `s3://` store runs `aws s3 cp` and leaves credentials to the AWS CLI's own configuration:
//! xtask reads, stores and prints none. The CLI's error text is shortened and its ARNs and
//! account numbers are masked before xtask prints it.

use std::fmt::Write as _;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use serde::Deserialize;
use sha2::{Digest as _, Sha256};

use crate::config::{FILE, ResultsConfig, glob_match};

/// The variable that names the program an `s3://` store runs instead of `aws`.
pub const AWS_ENV: &str = "XTASK_RESULTS_AWS";

/// The `results` usage line.
pub const USAGE: &str = "usage: cargo xtask results record <name> | results fetch <name>|--all [--force] | results check";

/// File names in a covered folder that are neither data nor the manifest.
const KEPT: [&str; 1] = [".gitignore"];

/// The suffix of a copy in progress, renamed over the target once it is complete.
const PARTIAL: &str = ".xtask-partial";

/// The most lines of the AWS CLI's error output an error message carries.
const AWS_TAIL_LINES: usize = 5;

/// Where result files are stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Store {
    /// A directory; a relative one is read from the workspace root.
    File(PathBuf),
    /// An S3 URL prefix with no trailing `/`, reached through `aws s3 cp`.
    S3(String),
}

impl Store {
    /// Reads a store URL: `file://<dir>` or `s3://<bucket>[/<prefix>]`.
    ///
    /// # Errors
    ///
    /// Returns why the URL is not a store.
    pub fn parse(url: &str) -> Result<Self, String> {
        if let Some(path) = url.strip_prefix("file://") {
            if path.is_empty() {
                return Err("a file:// store needs a directory".to_owned());
            }
            return Ok(Self::File(PathBuf::from(path)));
        }
        if let Some(rest) = url.strip_prefix("s3://") {
            if rest.split('/').next().is_none_or(str::is_empty) {
                return Err("an s3:// store needs a bucket".to_owned());
            }
            return Ok(Self::S3(url.trim_end_matches('/').to_owned()));
        }
        Err(format!("{url:?} is neither a file:// nor an s3:// URL"))
    }

    /// Copies `local` to `key`; false when a file store already holds it at the same size.
    fn put(&self, root: &Path, local: &Path, key: &str) -> Result<bool, String> {
        match self {
            Self::File(dir) => {
                let target = root.join(dir).join(key);
                if std::fs::metadata(&target)
                    .ok()
                    .zip(std::fs::metadata(local).ok())
                    .is_some_and(|(stored, here)| stored.len() == here.len())
                {
                    return Ok(false);
                }
                copy_into_place(local, &target).map_err(|e| format!("store key {key}: {e}"))?;
            }
            Self::S3(prefix) => aws_cp(&local.to_string_lossy(), &format!("{prefix}/{key}"))?,
        }
        Ok(true)
    }

    /// Copies `key` to `dest`.
    fn get(&self, root: &Path, key: &str, dest: &Path) -> Result<(), String> {
        match self {
            Self::File(dir) => {
                let source = root.join(dir).join(key);
                if !source.is_file() {
                    return Err(format!("the store holds no key {key}"));
                }
                std::fs::copy(&source, dest)
                    .map(drop)
                    .map_err(|e| format!("store key {key}: {e}"))
            }
            Self::S3(prefix) => aws_cp(&format!("{prefix}/{key}"), &dest.to_string_lossy()),
        }
    }
}

/// Runs `aws s3 cp --only-show-errors <from> <to>`.
fn aws_cp(from: &str, to: &str) -> Result<(), String> {
    let program = std::env::var(AWS_ENV).unwrap_or_else(|_| "aws".to_owned());
    let output = Command::new(&program)
        .args(["s3", "cp", "--only-show-errors", from, to])
        .output()
        .map_err(|e| format!("cannot run {program}: {e}"))?;
    if output.status.success() {
        return Ok(());
    }
    let code = output
        .status
        .code()
        .map_or_else(|| "a signal".to_owned(), |c| c.to_string());
    let stderr = String::from_utf8_lossy(&output.stderr);
    let lines: Vec<&str> = stderr.lines().filter(|l| !l.trim().is_empty()).collect();
    let tail = lines
        .get(lines.len().saturating_sub(AWS_TAIL_LINES)..)
        .unwrap_or_default()
        .join("\n");
    Err(format!("aws s3 cp exited with {code}: {}", redact(&tail)))
}

/// `text` with every ARN replaced by `<arn>` and every run of exactly twelve digits, the length
/// of an account number, by `<account>`.
#[must_use]
pub fn redact(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("arn:") {
        out.push_str(rest.get(..at).unwrap_or_default());
        let tail = rest.get(at..).unwrap_or_default();
        let end = tail
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ')' | ']' | '>'))
            .unwrap_or(tail.len());
        out.push_str("<arn>");
        rest = tail.get(end..).unwrap_or_default();
    }
    out.push_str(rest);
    let mut masked = String::with_capacity(out.len());
    let mut digits = String::new();
    let flush = |masked: &mut String, digits: &mut String| {
        masked.push_str(if digits.len() == 12 {
            "<account>"
        } else {
            digits
        });
        digits.clear();
    };
    for c in out.chars() {
        if c.is_ascii_digit() {
            digits.push(c);
        } else {
            flush(&mut masked, &mut digits);
            masked.push(c);
        }
    }
    flush(&mut masked, &mut digits);
    masked
}

/// One covered folder's manifest.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    /// The store URL the files were recorded to.
    pub store: String,
    /// The files, sorted by path.
    #[serde(default, rename = "file")]
    pub files: Vec<Entry>,
}

/// One `[[file]]` of a manifest.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    /// The path below the covered folder, `/`-separated.
    pub path: String,
    /// The size in bytes.
    pub size: u64,
    /// The SHA-256 of the contents, 64 lowercase hex digits.
    pub sha256: String,
    /// The key below the store URL.
    pub key: String,
}

impl Manifest {
    /// Parses and checks manifest text. `manifest` is the manifest's own file name, which no
    /// entry may take.
    ///
    /// # Errors
    ///
    /// Returns why the text is not a well-formed manifest, naming the entry at fault.
    pub fn parse(text: &str, manifest: &str) -> Result<Self, String> {
        let parsed: Self = toml::from_str(text).map_err(|e| e.message().trim().to_owned())?;
        Store::parse(&parsed.store).map_err(|why| format!("store: {why}"))?;
        let mut seen = std::collections::BTreeSet::new();
        for (at, entry) in parsed.files.iter().enumerate() {
            let at = format!("file[{at}] ({:?})", entry.path);
            relative(&entry.path).map_err(|why| format!("{at}.path {why}"))?;
            if entry.path == manifest {
                return Err(format!("{at}.path is the manifest itself"));
            }
            if !seen.insert(entry.path.as_str()) {
                return Err(format!("{at}.path is listed twice"));
            }
            if entry.sha256.len() != 64
                || !entry
                    .sha256
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                return Err(format!(
                    "{at}.sha256 must be 64 lowercase hex digits, not {:?}",
                    entry.sha256
                ));
            }
            relative(&entry.key).map_err(|why| format!("{at}.key {why}"))?;
        }
        Ok(parsed)
    }

    /// The manifest as `results record` writes it.
    #[must_use]
    pub fn render(&self) -> String {
        let mut out = String::from(
            "# Result files kept outside the repository, written by `cargo xtask results record`.\n\
             # `cargo xtask results fetch` downloads each file and checks its size and SHA-256.\n\n",
        );
        let _written = writeln!(out, "store = {}", quote(&self.store));
        for entry in &self.files {
            let _written = write!(
                out,
                "\n[[file]]\npath = {}\nsize = {}\nsha256 = {}\nkey = {}\n",
                quote(&entry.path),
                entry.size,
                quote(&entry.sha256),
                quote(&entry.key)
            );
        }
        out
    }
}

/// Why `path` is not a plain relative path of named parts, if it is not.
fn relative(path: &str) -> Result<(), String> {
    if path.is_empty()
        || path.starts_with('/')
        || path.contains('\\')
        || path
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(format!(
            "must be a relative path of named parts joined by `/`, not {path:?}"
        ));
    }
    Ok(())
}

/// `text` as a TOML basic string.
fn quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => {
                let _written = write!(out, "\\u{:04X}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The size and SHA-256 of the file at `path`.
fn digest(path: &Path) -> Result<(u64, String), String> {
    let mut file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0_u8; 1 << 20];
    let mut size = 0_u64;
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        if read == 0 {
            break;
        }
        hash.update(buffer.get(..read).unwrap_or_default());
        size += u64::try_from(read).unwrap_or(u64::MAX);
    }
    let mut hex = String::with_capacity(64);
    for byte in &hash.finalize() {
        let _written = write!(hex, "{byte:02x}");
    }
    Ok((size, hex))
}

/// `path` with [`PARTIAL`] added to its file name.
fn partial(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(PARTIAL);
    path.with_file_name(name)
}

/// Copies `from` to `to` through a partial file, creating `to`'s directory.
fn copy_into_place(from: &Path, to: &Path) -> std::io::Result<()> {
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let part = partial(to);
    std::fs::copy(from, &part)?;
    std::fs::rename(&part, to)
}

/// Writes `text` to `path` through a partial file.
fn write_into_place(path: &Path, text: &str) -> Result<(), String> {
    let part = partial(path);
    std::fs::File::create(&part)
        .and_then(|mut file| file.write_all(text.as_bytes()))
        .and_then(|()| std::fs::rename(&part, path))
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// The covered folders on disk, relative to `root` with `/` separators, sorted. A covered folder
/// inside another one is part of the outer folder, not a folder of its own.
///
/// # Errors
///
/// Returns a message when a directory cannot be read.
pub fn covered_folders(root: &Path, config: &ResultsConfig) -> Result<Vec<String>, String> {
    let mut found = std::collections::BTreeSet::new();
    for glob in &config.covered {
        let parts: Vec<&str> = glob.split('/').collect();
        let literal: Vec<&str> = parts
            .iter()
            .copied()
            .take_while(|part| !part.contains('*'))
            .collect();
        let start = literal.join("/");
        if literal.len() == parts.len() {
            if root.join(&start).is_dir() {
                found.insert(start);
            }
            continue;
        }
        let depth = (!parts.contains(&"**")).then_some(parts.len());
        if start.is_empty() || root.join(&start).is_dir() {
            visit(root, &start, glob, depth, &mut found)?;
        }
    }
    let all: Vec<String> = found.into_iter().collect();
    Ok(all
        .iter()
        .filter(|folder| {
            !all.iter().any(|outer| {
                folder
                    .strip_prefix(outer.as_str())
                    .is_some_and(|r| r.starts_with('/'))
            })
        })
        .cloned()
        .collect())
}

/// Adds `rel` (a directory below `root`) or the directories below it that match `glob`, down to
/// `depth` parts when the glob has no `**`.
fn visit(
    root: &Path,
    rel: &str,
    glob: &str,
    depth: Option<usize>,
    found: &mut std::collections::BTreeSet<String>,
) -> Result<(), String> {
    if !rel.is_empty() && glob_match(glob, rel) {
        found.insert(rel.to_owned());
        return Ok(());
    }
    let parts = if rel.is_empty() {
        0
    } else {
        rel.split('/').count()
    };
    if depth.is_some_and(|depth| parts >= depth) {
        return Ok(());
    }
    let dir = root.join(rel);
    let entries = std::fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
        let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if is_dir && name != ".git" && !(rel.is_empty() && name == "target") {
            names.push(name);
        }
    }
    names.sort();
    for name in names {
        let child = if rel.is_empty() {
            name
        } else {
            format!("{rel}/{name}")
        };
        visit(root, &child, glob, depth, found)?;
    }
    Ok(())
}

/// The covered folder `name` names: its path relative to the root, or the one covered folder
/// with a path part equal to it.
fn resolve(root: &Path, config: &ResultsConfig, name: &str) -> Result<String, String> {
    if config.covered.is_empty() {
        return Err(format!("{FILE}: results.covered lists no folder"));
    }
    let name = name.trim_end_matches('/');
    let folders = covered_folders(root, config)?;
    if folders.iter().any(|folder| folder == name) {
        return Ok(name.to_owned());
    }
    let hits: Vec<&String> = folders
        .iter()
        .filter(|folder| folder.split('/').any(|part| part == name))
        .collect();
    match hits.as_slice() {
        [one] => Ok((*one).clone()),
        [] => Err(format!(
            "no covered folder is named {name:?}; the covered folders are: {}",
            if folders.is_empty() {
                "none".to_owned()
            } else {
                folders.join(", ")
            }
        )),
        many => Err(format!(
            "{name:?} names {} covered folders ({}); give the folder's path",
            many.len(),
            many.iter()
                .map(|f| f.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

/// The data files below `dir`, relative to it, sorted: every regular file but the top-level
/// manifest, the [`KEPT`] names and partial copies.
fn data_files(dir: &Path, manifest: &str) -> Result<Vec<String>, String> {
    fn walk(dir: &Path, rel: &str, out: &mut Vec<String>) -> Result<(), String> {
        let here = if rel.is_empty() {
            dir.to_path_buf()
        } else {
            dir.join(rel)
        };
        let entries = std::fs::read_dir(&here).map_err(|e| format!("{}: {e}", here.display()))?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("{}: {e}", here.display()))?;
            let name = entry.file_name();
            let name = name
                .to_str()
                .ok_or_else(|| format!("{}: a file name is not UTF-8", here.display()))?;
            let path = if rel.is_empty() {
                name.to_owned()
            } else {
                format!("{rel}/{name}")
            };
            let kind = entry
                .file_type()
                .map_err(|e| format!("{}: {e}", entry.path().display()))?;
            if kind.is_symlink() {
                return Err(format!(
                    "{path} is a symbolic link; results record lists regular files only"
                ));
            }
            if kind.is_dir() {
                walk(dir, &path, out)?;
            } else if !KEPT.contains(&name) && !name.ends_with(PARTIAL) {
                out.push(path);
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(dir, "", &mut out)?;
    out.retain(|path| path != manifest);
    out.sort();
    Ok(out)
}

/// What [`record`] wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recorded {
    /// The covered folder, relative to the root.
    pub folder: String,
    /// The files listed.
    pub files: usize,
    /// Their total size in bytes.
    pub bytes: u64,
    /// The files copied to the store; a file store skips a key it holds already.
    pub uploaded: usize,
}

/// `results record <name>`: copies the covered folder's data files to `results.store` and writes
/// its manifest from them. A file the manifest listed that is gone locally is no longer listed.
///
/// # Errors
///
/// Returns a message when `results.store` is unset, `name` names no covered folder, or a file
/// cannot be read, stored or written.
pub fn record(root: &Path, config: &ResultsConfig, name: &str) -> Result<Recorded, String> {
    let url = config
        .store
        .as_deref()
        .ok_or_else(|| format!("{FILE}: results.store is not set; record needs a store"))?;
    let store = Store::parse(url).map_err(|why| format!("{FILE}: results.store: {why}"))?;
    let folder = resolve(root, config, name)?;
    let dir = root.join(&folder);
    let mut recorded = Recorded {
        folder: folder.clone(),
        files: 0,
        bytes: 0,
        uploaded: 0,
    };
    let mut files = Vec::new();
    for path in data_files(&dir, &config.manifest)? {
        let local = dir.join(&path);
        let (size, sha256) = digest(&local)?;
        let key = format!("sha256/{sha256}");
        if store
            .put(root, &local, &key)
            .map_err(|why| format!("{folder}/{path}: {why}"))?
        {
            recorded.uploaded += 1;
        }
        recorded.files += 1;
        recorded.bytes += size;
        files.push(Entry {
            path,
            size,
            sha256,
            key,
        });
    }
    let manifest = Manifest {
        store: url.to_owned(),
        files,
    };
    write_into_place(&dir.join(&config.manifest), &manifest.render())?;
    Ok(recorded)
}

/// What [`fetch`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Fetched {
    /// The files downloaded.
    pub downloaded: usize,
    /// The files already present with the listed size and SHA-256.
    pub present: usize,
}

/// `results fetch <name>`: downloads every file the folder's manifest lists from the store the
/// manifest names. A download whose size or SHA-256 differs from the entry is removed and
/// refused. A local file that differs from its entry is kept and refused unless `force`.
///
/// # Errors
///
/// Returns a message naming the file at fault.
pub fn fetch(
    root: &Path,
    config: &ResultsConfig,
    name: &str,
    force: bool,
) -> Result<Fetched, String> {
    let folder = resolve(root, config, name)?;
    fetch_folder(root, config, &folder, force)
}

/// `results fetch --all`: [`fetch`] for every covered folder that holds a manifest.
///
/// # Errors
///
/// As [`fetch`]; it stops at the first error.
pub fn fetch_all(root: &Path, config: &ResultsConfig, force: bool) -> Result<Fetched, String> {
    let mut total = Fetched::default();
    for folder in covered_folders(root, config)? {
        if root.join(&folder).join(&config.manifest).is_file() {
            let one = fetch_folder(root, config, &folder, force)?;
            total.downloaded += one.downloaded;
            total.present += one.present;
        }
    }
    Ok(total)
}

fn fetch_folder(
    root: &Path,
    config: &ResultsConfig,
    folder: &str,
    force: bool,
) -> Result<Fetched, String> {
    let shown = format!("{folder}/{}", config.manifest);
    let text = std::fs::read_to_string(root.join(&shown)).map_err(|e| format!("{shown}: {e}"))?;
    let manifest =
        Manifest::parse(&text, &config.manifest).map_err(|why| format!("{shown}: {why}"))?;
    let store = Store::parse(&manifest.store).map_err(|why| format!("{shown}: store: {why}"))?;
    let mut fetched = Fetched::default();
    for entry in &manifest.files {
        let shown = format!("{folder}/{}", entry.path);
        let dest = root.join(folder).join(&entry.path);
        if dest.is_file() {
            if digest(&dest)? == (entry.size, entry.sha256.clone()) {
                fetched.present += 1;
                continue;
            }
            if !force {
                return Err(format!(
                    "{shown}: the local file differs from the manifest; run `cargo xtask results record` to list it or `cargo xtask results fetch --force` to replace it"
                ));
            }
        }
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("{shown}: {e}"))?;
        }
        let part = partial(&dest);
        let got = store
            .get(root, &entry.key, &part)
            .map_err(|why| format!("{shown}: {why}"))
            .and_then(|()| digest(&part));
        let (size, sha256) = match got {
            Ok(got) => got,
            Err(why) => {
                drop(std::fs::remove_file(&part));
                return Err(why);
            }
        };
        if size != entry.size || sha256 != entry.sha256 {
            drop(std::fs::remove_file(&part));
            return Err(format!(
                "{shown}: sha256 mismatch: the manifest lists {} ({} bytes) and the store returned {sha256} ({size} bytes); refused",
                entry.sha256, entry.size
            ));
        }
        std::fs::rename(&part, &dest).map_err(|e| format!("{shown}: {e}"))?;
        fetched.downloaded += 1;
    }
    Ok(fetched)
}

/// `results check`: one problem per committed data file in a covered folder and per malformed
/// manifest, read from the files git tracks. Empty when every covered folder holds only its
/// manifest and `.gitignore` files.
///
/// # Errors
///
/// Returns a message when git cannot list the tracked files.
pub fn check(root: &Path, config: &ResultsConfig) -> Result<Vec<String>, String> {
    if config.covered.is_empty() {
        return Ok(Vec::new());
    }
    let listed = crate::git::run(root, &["ls-files", "-z", "--cached"])?;
    let mut problems = Vec::new();
    for path in listed.split('\0').filter(|p| !p.is_empty()) {
        let Some((folder, inner)) = covered_split(config, path) else {
            continue;
        };
        if inner == config.manifest {
            let text = std::fs::read_to_string(root.join(path));
            match text
                .map_err(|e| e.to_string())
                .and_then(|text| Manifest::parse(&text, &config.manifest).map(drop))
            {
                Ok(()) => {}
                Err(why) => problems.push(format!("{path}: malformed manifest: {why}")),
            }
        } else if !inner
            .rsplit('/')
            .next()
            .is_some_and(|leaf| KEPT.contains(&leaf))
        {
            problems.push(format!(
                "{path}: a committed data file in the covered folder {folder}; run `cargo xtask results record {folder}` and `git rm --cached {path}`"
            ));
        }
    }
    Ok(problems)
}

/// The outermost covered folder above `path` and the rest of `path` below it.
fn covered_split<'p>(config: &ResultsConfig, path: &'p str) -> Option<(&'p str, &'p str)> {
    let mut end = 0;
    while let Some(next) = path.get(end..).and_then(|rest| rest.find('/')) {
        end += next;
        let folder = path.get(..end)?;
        if config.covered.iter().any(|glob| glob_match(glob, folder)) {
            return Some((folder, path.get(end + 1..)?));
        }
        end += 1;
    }
    None
}

/// Runs [`fetch_all`] with the installed manifest once per process, for the gate steps that
/// declare `fetch_results`; later calls return the first call's result.
///
/// # Errors
///
/// As [`fetch_all`].
pub fn fetch_for_gate(root: &Path) -> Result<Fetched, String> {
    static ONCE: OnceLock<Result<Fetched, String>> = OnceLock::new();
    ONCE.get_or_init(|| fetch_all(root, &crate::config::active().results, false))
        .clone()
}

/// Runs `cargo xtask results <args>`.
///
/// # Errors
///
/// Returns the usage line for bad arguments, or the error of the command.
#[expect(clippy::print_stdout, clippy::print_stderr, reason = "command output")]
pub fn command(root: &Path, args: &[String]) -> Result<u8, String> {
    let config = &crate::config::active().results;
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["record", name] if !name.starts_with("--") => {
            let done = record(root, config, name)?;
            println!(
                "results record {}: {} files, {} bytes, {} copied to the store",
                done.folder, done.files, done.bytes, done.uploaded
            );
            Ok(0)
        }
        ["fetch", rest @ ..] => {
            let force = rest.contains(&"--force");
            let targets: Vec<&&str> = rest.iter().filter(|w| **w != "--force").collect();
            let (shown, done) = match targets.as_slice() {
                [all] if **all == "--all" => ("--all", fetch_all(root, config, force)?),
                [name] if !name.starts_with("--") => (**name, fetch(root, config, name, force)?),
                _ => return Err(USAGE.to_owned()),
            };
            println!(
                "results fetch {shown}: {} downloaded, {} already present",
                done.downloaded, done.present
            );
            Ok(0)
        }
        ["check"] => {
            let problems = check(root, config)?;
            for problem in &problems {
                eprintln!("results check: {problem}");
            }
            println!(
                "results check: {}",
                if problems.is_empty() {
                    "ok".to_owned()
                } else {
                    format!("{} problems", problems.len())
                }
            );
            Ok(u8::from(!problems.is_empty()))
        }
        _ => Err(USAGE.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_masks_arns_and_account_numbers() {
        let text = "An error occurred (AccessDenied): User: arn:aws:iam::123456789012:user/x is not authorized; account 123456789012, size 1234";
        let shown = redact(text);
        assert!(!shown.contains("123456789012"), "{shown}");
        assert!(shown.contains("User: <arn> is"), "{shown}");
        assert!(shown.contains("account <account>,"), "{shown}");
        assert!(shown.contains("size 1234"), "{shown}");
    }

    #[test]
    fn stores_parse_by_scheme() {
        assert_eq!(
            Store::parse("file:///var/data"),
            Ok(Store::File(PathBuf::from("/var/data")))
        );
        assert_eq!(
            Store::parse("s3://bucket/prefix/"),
            Ok(Store::S3("s3://bucket/prefix".to_owned()))
        );
        drop(Store::parse("s3://").unwrap_err());
        drop(Store::parse("file://").unwrap_err());
        drop(Store::parse("https://example.invalid/x").unwrap_err());
    }

    #[test]
    fn covered_split_takes_the_outermost_folder() {
        let config = ResultsConfig {
            covered: vec!["labs/*/results".to_owned()],
            ..ResultsConfig::default()
        };
        assert_eq!(
            covered_split(&config, "labs/a/results/run/x.csv"),
            Some(("labs/a/results", "run/x.csv"))
        );
        assert_eq!(covered_split(&config, "labs/a/src/x.rs"), None);
        assert_eq!(covered_split(&config, "labs/a/results"), None);
    }

    #[test]
    fn a_rendered_manifest_parses_back() {
        let manifest = Manifest {
            store: "file:///tmp/st\"ore".to_owned(),
            files: vec![Entry {
                path: "a b/c\\d.csv".replace('\\', "_"),
                size: 3,
                sha256: "0".repeat(64),
                key: format!("sha256/{}", "0".repeat(64)),
            }],
        };
        assert_eq!(
            Manifest::parse(&manifest.render(), "results.toml"),
            Ok(manifest)
        );
    }
}
