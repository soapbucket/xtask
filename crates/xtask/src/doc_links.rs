//! Checks that every anchor in a markdown link, in any `.md` file under the root (skipping `.git`,
//! `target` and `node_modules`), names a heading that exists (#4263).
//!
//! A link to another page or to the same page (`](#anchor)`) is checked against the target's
//! heading slugs, computed the way GitHub computes them, plus every explicit `<a id>` or
//! `<a name>` anchor in the file. Missing anchors that are known and scheduled for a later slice
//! are listed in the manifest's `paths.link_allowlist`; an entry no link uses is stale and fails the check, so
//! the list can only shrink. A link to a `.md` page that does not exist fails too. Limits: setext
//! headings (`Title` over `===`) and reference-style link definitions are not read.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Component, Path, PathBuf};

/// The allowlist of known missing anchors, relative to the root: `paths.link_allowlist`.
fn allowlist_path() -> Option<&'static str> {
    crate::config::active().paths.link_allowlist.as_deref()
}

/// The schemes a link may use without naming a local page.
const SKIPPED: [&str; 3] = ["http://", "https://", "mailto:"];

/// Directories the walk never enters.
const PRUNED: [&str; 3] = [".git", "target", "node_modules"];

/// Whether every anchor in the markdown links under `root` exists, writing one line per broken
/// link or stale allowlist entry to `diagnostics` when one does not.
///
/// # Errors
///
/// Returns a message naming the file when a page or the allowlist cannot be read.
pub fn check_step(root: &Path, diagnostics: &mut dyn Write) -> Result<bool, String> {
    let allow = allowlist(root)?;
    let mut used = BTreeSet::new();
    let mut cache: BTreeMap<PathBuf, BTreeSet<String>> = BTreeMap::new();
    let mut broken = Vec::new();
    let mut files = Vec::new();
    collect_markdown(root, &mut files)?;
    files.sort();
    for file in files {
        let text = read(&file)?;
        let linking = repo_relative(root, &file);
        let dir = file.parent().unwrap_or(root).to_path_buf();
        let mut fence = None;
        for (index, line) in text.lines().enumerate() {
            if fence_step(&mut fence, line) {
                continue;
            }
            for (target, anchor) in links(line) {
                let Some((key, path)) = resolve(root, &dir, &file, target, anchor) else {
                    continue;
                };
                if !path.is_file() {
                    broken.push(format!(
                        "doc-links: {linking}:{}: {key} no such page",
                        index + 1
                    ));
                    continue;
                }
                let found = match cache.entry(path.clone()) {
                    Entry::Occupied(held) => held.into_mut(),
                    Entry::Vacant(slot) => slot.insert(anchors_of(&path)?),
                };
                if found.contains(anchor) {
                    continue;
                }
                if allow.contains(&key) {
                    used.insert(key);
                    continue;
                }
                broken.push(format!(
                    "doc-links: {linking}:{}: {key} has no such heading",
                    index + 1
                ));
            }
        }
    }
    for line in &broken {
        emit(diagnostics, line)?;
    }
    for entry in allow.difference(&used) {
        emit(
            diagnostics,
            &format!(
                "doc-links: {}: {entry} is unused (stale allowlist entry); remove it",
                allowlist_path().unwrap_or_default()
            ),
        )?;
    }
    Ok(broken.is_empty() && allow.is_subset(&used))
}

/// The allowlist entries, one `target/path.md#anchor` per line, with blank lines and lines
/// starting with `#` ignored.
fn allowlist(root: &Path) -> Result<BTreeSet<String>, String> {
    let Some(relative) = allowlist_path() else {
        return Ok(BTreeSet::new());
    };
    let path = root.join(relative);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    Ok(text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(ToOwned::to_owned)
        .collect())
}

/// The `.md` files under `dir`, recursively, in directory order; the caller sorts.
fn collect_markdown(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries = std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
        let path = entry.path();
        let kind = entry
            .file_type()
            .map_err(|e| format!("{}: {e}", path.display()))?;
        if kind.is_dir() {
            if path
                .file_name()
                .is_some_and(|name| PRUNED.iter().any(|pruned| name == *pruned))
            {
                continue;
            }
            collect_markdown(&path, out)?;
        } else if kind.is_file() && path.extension().is_some_and(|ext| ext == "md") {
            out.push(path);
        }
    }
    Ok(())
}

/// A file's contents, or an error naming it.
fn read(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))
}

/// `path` relative to `root` with `/` separators; `path` itself when it is outside the root.
fn repo_relative(root: &Path, path: &Path) -> String {
    let root = normalize(root);
    let path = normalize(path);
    let relative = path.strip_prefix(root.as_path()).unwrap_or(path.as_path());
    relative
        .components()
        .map(|part| part.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// `path` with `.` removed and `..` resolved, so links name the same file however they are spelled.
pub(crate) fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other @ (Component::Prefix(_) | Component::RootDir | Component::Normal(_)) => {
                out.push(other.as_os_str());
            }
        }
    }
    out
}

/// The allowlist key and page for a link, or `None` when the target is external or not a `.md`
/// file. The page may not exist; the caller reports that.
fn resolve(
    root: &Path,
    dir: &Path,
    file: &Path,
    target: &str,
    anchor: &str,
) -> Option<(String, PathBuf)> {
    if SKIPPED.iter().any(|scheme| target.starts_with(*scheme)) {
        return None;
    }
    if target.is_empty() {
        let same = normalize(file);
        let key = format!("{}#{anchor}", repo_relative(root, &same));
        return Some((key, same));
    }
    if Path::new(target).extension().is_none_or(|ext| ext != "md") {
        return None;
    }
    let path = match target.strip_prefix('/') {
        Some(from_root) => normalize(&root.join(from_root)),
        None => normalize(&dir.join(target)),
    };
    Some((format!("{}#{anchor}", repo_relative(root, &path)), path))
}

/// Every inline link in `line` as its `(target, anchor)` parts, in order.
fn links(line: &str) -> Vec<(&str, &str)> {
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(found) = line.get(at..).and_then(|rest| rest.find("](")) {
        let found = at + found;
        let Some(close) = line
            .get(found + 2..)
            .and_then(|rest| rest.find(')'))
            .map(|i| found + 2 + i)
        else {
            break;
        };
        if let Some(parts) = split_anchor(line.get(found + 2..close).unwrap_or_default()) {
            out.push(parts);
        }
        at = close + 1;
    }
    out
}

/// The target and anchor of the text between `](` and `)`, when it is a single token with a
/// non-empty anchor.
fn split_anchor(inside: &str) -> Option<(&str, &str)> {
    if inside.is_empty() || inside.contains(char::is_whitespace) {
        return None;
    }
    let (target, anchor) = inside.rsplit_once('#')?;
    if anchor.is_empty() {
        return None;
    }
    Some((target, anchor))
}

/// Every anchor in the page at `path`.
fn anchors_of(path: &Path) -> Result<BTreeSet<String>, String> {
    let text = read(path)?;
    Ok(anchors_in(&text))
}

/// The heading slugs and explicit anchors in `text`, with repeated slugs numbered in order.
fn anchors_in(text: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    let mut fence = None;
    for line in text.lines() {
        if fence_step(&mut fence, line) {
            continue;
        }
        out.extend(explicit_anchors(line));
        let Some(base) = heading_slug(line) else {
            continue;
        };
        let count = seen.entry(base.clone()).or_insert(0);
        let anchor = if *count == 0 {
            base
        } else {
            format!("{base}-{count}")
        };
        *count += 1;
        out.insert(anchor);
    }
    out
}

/// Advances the fenced-code state for `line` and returns whether the line is a fence line or
/// inside a fence. A fence opens with up to 3 spaces then 3 or more backticks or tildes and closes
/// on a line of the same character, at least as long, with nothing else on it.
fn fence_step(fence: &mut Option<(char, usize)>, line: &str) -> bool {
    let trimmed = line.trim_start_matches(' ');
    let indented = line.len() - trimmed.len() <= 3;
    let marker = trimmed.chars().next().filter(|ch| matches!(ch, '`' | '~'));
    let run = marker.map_or(0, |ch| trimmed.chars().take_while(|c| *c == ch).count());
    match (*fence, marker) {
        (Some((open, len)), Some(ch)) => {
            if indented
                && ch == open
                && run >= len
                && trimmed.trim_end_matches(ch).trim().is_empty()
            {
                *fence = None;
            }
            true
        }
        (Some(_), None) => true,
        (None, Some(ch)) if indented && run >= 3 => {
            *fence = Some((ch, run));
            true
        }
        (None, _) => false,
    }
}

/// The slug of a `#` to `######` heading line, or `None` when the line is not one.
fn heading_slug(line: &str) -> Option<String> {
    let hashes = line.bytes().take_while(|b| *b == b'#').count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    let rest = line.get(hashes..)?;
    if rest.chars().next().is_none_or(|ch| !ch.is_whitespace()) {
        return None;
    }
    let text = rest.trim().trim_end_matches('#').trim_end();
    Some(slug(text))
}

/// The GitHub slug of a heading's text.
fn slug(text: &str) -> String {
    let lowered = text.to_lowercase().replace('`', "");
    let unlinked = reduce_links(&lowered);
    let kept: String = unlinked
        .chars()
        .filter(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '-' | ' '))
        .collect();
    kept.replace(' ', "-")
}

/// `[text](url)` reduced to `text`, left to right.
fn reduce_links(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let Some(open) = rest.find('[') else {
            out.push_str(rest);
            break;
        };
        let Some(text_end) = rest
            .get(open..)
            .and_then(|tail| tail.find("]("))
            .map(|i| open + i)
        else {
            out.push_str(rest);
            break;
        };
        let Some(close) = rest
            .get(text_end + 1..)
            .and_then(|tail| tail.find(')'))
            .map(|i| text_end + 1 + i)
        else {
            out.push_str(rest);
            break;
        };
        out.push_str(rest.get(..open).unwrap_or_default());
        out.push_str(rest.get(open + 1..text_end).unwrap_or_default());
        rest = rest.get(close + 1..).unwrap_or_default();
    }
    out
}

/// Every explicit `<a id="X">` or `<a name="X">` anchor on `line`.
fn explicit_anchors(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = line;
    while let Some(at) = rest.find("<a ") {
        let after = rest.get(at + 3..).unwrap_or_default();
        let Some(end) = after.find('>') else {
            break;
        };
        let tag = after.get(..end).unwrap_or_default();
        for attribute in ["id=\"", "name=\""] {
            if let Some(start) = tag.find(attribute) {
                let value = tag.get(start + attribute.len()..).unwrap_or_default();
                if let Some(close) = value.find('"') {
                    out.push(value.get(..close).unwrap_or_default().to_owned());
                }
            }
        }
        rest = after.get(end + 1..).unwrap_or_default();
    }
    out
}

/// One diagnostic line, or the write error.
fn emit(diagnostics: &mut dyn Write, line: &str) -> Result<(), String> {
    writeln!(diagnostics, "{line}").map_err(|e| e.to_string())
}
