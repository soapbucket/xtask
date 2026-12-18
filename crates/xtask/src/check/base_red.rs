//! The `base-red` step of `check pr --base-red` and `cargo xtask check base-red` (#4599): runs the
//! tests a PR adds or changes on its merge base, with only the PR's test code applied, and reports
//! which of them fail there. Report only: the step always ends ok.
//!
//! 1. The changed tests are the `#[test]`, `#[tokio::test]` and `proptest!` fns whose span
//!    overlaps a hunk of `git diff -U0 <merge-base>`, in the paths `check pr` lists as changed.
//! 2. Files that hold only tests (anything under `crates/<c>/tests/`, `src/**/tests.rs`,
//!    `src/**/*_tests.rs`, `src/**/tests/**`) are copied whole into the base tree; in any other
//!    changed Rust file only the top-level `#[cfg(test)]` modules are spliced in. No product line
//!    moves.
//! 3. A failed base build stubs the applied files its errors name and builds once more; tests in
//!    stubbed files read `needs-new-api`, and a second failure reads `base-build-failed`.
//! 4. The base run and a head rerun use one exact `binary_id` and name filter; a test that nextest
//!    did not run reads `not-run`, never pass or fail.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read as _, Write};
use std::panic::AssertUnwindSafe;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use proc_macro2::{Delimiter, LineColumn, TokenStream, TokenTree};
use syn::spanned::Spanned as _;

use super::{Runner as _, Step, SystemRunner};
use crate::{doc_links, test_budget};

/// Usage of the standalone command.
pub const BASE_RED_USAGE: &str = "usage: cargo xtask check base-red [--base <rev>]";

/// The step name in `check pr`.
pub const STEP: &str = "base-red";

/// The base tree, relative to the root.
pub const TREE_DIR: &str = "target/base-red/tree";

/// The base build's target directory, relative to the root, so the head target is never rebuilt.
pub const TARGET_DIR: &str = "target/base-red/target";

/// The markdown table the lane pastes into the PR body, relative to the root.
pub const REPORT_FILE: &str = "target/base-red/report.md";

/// The marker above a test's attributes that gives the reason it passes on the base.
pub const MARKER: &str = "// base-red:";

/// The step's work directory, relative to the root: logs, the build's JSON and the report.
const WORK_DIR: &str = "target/base-red";

/// Every printed line starts with this.
const PREFIX: &str = "base-red:";

/// How often a child wait looks at the child.
const POLL: Duration = Duration::from_millis(200);

/// How a changed file reaches the base tree (gate decision 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileClass {
    /// A file that holds only tests: copied whole from the head.
    Copy,
    /// Another Rust file: only its top-level `#[cfg(test)]` modules are spliced in.
    Splice,
    /// Any other file: product, never applied.
    Product,
}

/// The decision 2 class of a changed path, relative to the root.
#[must_use]
pub fn classify(path: &Path) -> FileClass {
    let parts: Vec<&str> = path
        .components()
        .filter_map(|c| {
            if let Component::Normal(s) = c {
                s.to_str()
            } else {
                None
            }
        })
        .collect();
    let rust = path.extension().is_some_and(|e| e == "rs");
    match parts.as_slice() {
        ["crates", _, "tests", _, ..] => FileClass::Copy,
        ["crates", _, "src", rest @ ..] if !rest.is_empty() => {
            let (dirs, file) = rest.split_at(rest.len() - 1);
            let stem = Path::new(file.first().copied().unwrap_or_default())
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default();
            if dirs.contains(&"tests") || (rust && (stem == "tests" || stem.ends_with("_tests"))) {
                FileClass::Copy
            } else if rust {
                FileClass::Splice
            } else {
                FileClass::Product
            }
        }
        _ => FileClass::Product,
    }
}

/// The reason marker above a test.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Marker {
    /// `// base-red: <reason>` with a non-empty reason.
    Reason(String),
    /// `// base-red:` with nothing after it: read as no marker, with a warning.
    Empty,
}

/// One test fn found in a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestFn {
    /// The path inside the file's module: `tests::name`, or `name` at the file's top level.
    pub path: String,
    /// First line, its first attribute or doc comment included (1-based).
    pub start: usize,
    /// Last line (1-based).
    pub end: usize,
    /// The marker directly above its attributes.
    pub marker: Option<Marker>,
    /// Whether it sits inside a top-level `#[cfg(test)]` module, the only part a splice takes.
    pub in_test_module: bool,
}

/// Whether `attrs` mark a test fn: `#[test]` or `#[tokio::test]`, with or without arguments.
fn is_test_attr(attr: &syn::Attribute) -> bool {
    let names: Vec<String> = attr
        .path()
        .segments
        .iter()
        .map(|s| s.ident.to_string())
        .collect();
    matches!(names.as_slice(), [one] if one == "test")
        || matches!(names.as_slice(), [a, b] if a == "tokio" && b == "test")
}

/// Whether `attr` is `#[cfg(test)]` or `#[cfg(all(test, ...))]`.
fn is_cfg_test(attr: &syn::Attribute) -> bool {
    if !attr.path().is_ident("cfg") {
        return false;
    }
    let Ok(list) = attr.meta.require_list() else {
        return false;
    };
    let tokens: Vec<TokenTree> = list.tokens.clone().into_iter().collect();
    match tokens.as_slice() {
        [TokenTree::Ident(one)] => one == "test",
        [TokenTree::Ident(all), TokenTree::Group(group)] if all == "all" => matches!(
            group.stream().into_iter().next(),
            Some(TokenTree::Ident(first)) if first == "test"
        ),
        _ => false,
    }
}

/// The marker on the line directly above line `start` (1-based) of `text`.
#[must_use]
pub fn marker_above(text: &str, start: usize) -> Option<Marker> {
    let line = text.lines().nth(start.checked_sub(2)?)?;
    let reason = line.trim().strip_prefix(MARKER)?.trim();
    Some(if reason.is_empty() {
        Marker::Empty
    } else {
        Marker::Reason(reason.to_owned())
    })
}

/// Every test fn in a Rust file: `#[test]` and `#[tokio::test(...)]` fns in any inline module,
/// and the `#[test]` fns inside `proptest!` blocks.
///
/// # Errors
///
/// Returns the parse error when the file is not valid Rust.
pub fn test_fns(text: &str) -> Result<Vec<TestFn>, String> {
    let file = syn::parse_file(text).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    collect_items(&file.items, &mut Vec::new(), None, text, &mut out);
    Ok(out)
}

fn join_path(prefix: &[String], name: &str) -> String {
    prefix
        .iter()
        .map(String::as_str)
        .chain([name])
        .collect::<Vec<_>>()
        .join("::")
}

fn collect_items(
    items: &[syn::Item],
    prefix: &mut Vec<String>,
    in_test_module: Option<bool>,
    text: &str,
    out: &mut Vec<TestFn>,
) {
    for item in items {
        if let syn::Item::Fn(f) = item
            && f.attrs.iter().any(is_test_attr)
        {
            let span = item.span();
            let start = span.start().line;
            out.push(TestFn {
                path: join_path(prefix, &f.sig.ident.to_string()),
                start,
                end: span.end().line,
                marker: marker_above(text, start),
                in_test_module: in_test_module.unwrap_or(false),
            });
        } else if let syn::Item::Mod(m) = item
            && let Some((_, inner)) = &m.content
        {
            let top = in_test_module.unwrap_or_else(|| m.attrs.iter().any(is_cfg_test));
            prefix.push(m.ident.to_string());
            collect_items(inner, prefix, Some(top), text, out);
            prefix.pop();
        } else if let syn::Item::Macro(m) = item
            && m.mac
                .path
                .segments
                .last()
                .is_some_and(|s| s.ident == "proptest")
        {
            proptest_fns(
                m.mac.tokens.clone(),
                prefix,
                in_test_module.unwrap_or(false),
                text,
                out,
            );
        }
    }
}

/// The `#[test]` fns of one `proptest!` body, found token by token with their line spans.
fn proptest_fns(
    tokens: TokenStream,
    prefix: &[String],
    in_test_module: bool,
    text: &str,
    out: &mut Vec<TestFn>,
) {
    let tokens: Vec<TokenTree> = tokens.into_iter().collect();
    let mut first: Option<LineColumn> = None;
    let mut test = false;
    let mut at = 0;
    while let Some(token) = tokens.get(at) {
        at += 1;
        if let TokenTree::Punct(p) = token
            && p.as_char() == '#'
        {
            let inner = matches!(tokens.get(at), Some(TokenTree::Punct(b)) if b.as_char() == '!');
            let group_at = at + usize::from(inner);
            if let Some(TokenTree::Group(group)) = tokens.get(group_at)
                && group.delimiter() == Delimiter::Bracket
            {
                if !inner {
                    first.get_or_insert_with(|| p.span().start());
                    test |= matches!(
                        group.stream().into_iter().next(),
                        Some(TokenTree::Ident(name)) if name == "test"
                    );
                }
                at = group_at + 1;
            }
        } else if let TokenTree::Ident(word) = token
            && word == "fn"
            && let Some(TokenTree::Ident(name)) = tokens.get(at)
            && let Some((body_at, body)) =
                tokens.iter().enumerate().skip(at + 1).find_map(|(i, t)| {
                    if let TokenTree::Group(g) = t
                        && g.delimiter() == Delimiter::Brace
                    {
                        Some((i, g))
                    } else {
                        None
                    }
                })
        {
            if test {
                let start = first.unwrap_or_else(|| word.span().start()).line;
                out.push(TestFn {
                    path: join_path(prefix, &name.to_string()),
                    start,
                    end: body.span().end().line,
                    marker: marker_above(text, start),
                    in_test_module,
                });
            }
            first = None;
            test = false;
            at = body_at + 1;
        }
    }
}

/// One new-side hunk of `git diff -U0`: `len` lines from `start`; `len` 0 is a pure deletion
/// after line `start`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hunk {
    /// First new-side line (1-based), or the line the deletion follows.
    pub start: usize,
    /// New-side line count.
    pub len: usize,
}

/// The new-side hunks of a `git diff -U0` per file (the `b/` path, relative to the root).
#[must_use]
pub fn parse_hunks(diff: &str) -> BTreeMap<PathBuf, Vec<Hunk>> {
    let mut hunks: BTreeMap<PathBuf, Vec<Hunk>> = BTreeMap::new();
    let mut current: Option<PathBuf> = None;
    for line in diff.lines() {
        if let Some(path) = line.strip_prefix("+++ ") {
            current = path.strip_prefix("b/").map(PathBuf::from);
        } else if let (Some(file), Some(rest)) = (&current, line.strip_prefix("@@ ")) {
            let new_side = rest
                .split(' ')
                .find_map(|part| part.strip_prefix('+'))
                .unwrap_or_default();
            let (start, len) = new_side.split_once(',').unwrap_or((new_side, "1"));
            if let (Ok(start), Ok(len)) = (start.parse(), len.parse()) {
                hunks
                    .entry(file.clone())
                    .or_default()
                    .push(Hunk { start, len });
            }
        }
    }
    hunks
}

/// Whether a hunk touches lines `start..=end`. A pure deletion touches the fn when it sits
/// inside it or right above its first line (a removed attribute).
#[must_use]
pub fn touches(hunks: &[Hunk], start: usize, end: usize) -> bool {
    hunks.iter().any(|h| match h.len {
        0 => start <= h.start + 1 && h.start < end,
        len => h.start <= end && start < h.start + len,
    })
}

/// The kind of a cargo target, as far as `base-red` cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetKind {
    /// The package library: its unit tests are binary `<pkg>`.
    Lib,
    /// An integration test target: binary `<pkg>::<target>`.
    Test,
    /// A bin, bench, example or anything else: never mapped.
    Other,
}

/// One cargo target from `cargo metadata`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// Package name.
    pub package: String,
    /// Target name.
    pub name: String,
    /// Kind.
    pub kind: TargetKind,
    /// Root source file, relative to the workspace root.
    pub src: PathBuf,
}

/// The nextest binary a test runs in.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Binary {
    /// `-p <pkg> --lib`.
    Lib(String),
    /// `-p <pkg> --test <target>`.
    Test(String, String),
}

impl Binary {
    /// The nextest binary id.
    #[must_use]
    pub fn id(&self) -> String {
        match self {
            Self::Lib(package) => package.clone(),
            Self::Test(package, target) => format!("{package}::{target}"),
        }
    }

    fn package(&self) -> &str {
        match self {
            Self::Lib(package) | Self::Test(package, _) => package,
        }
    }
}

/// Every target of `cargo metadata --no-deps --format-version 1` output, with source paths made
/// relative to `root`.
///
/// # Errors
///
/// Returns a message when the JSON does not parse or a target lacks a field.
pub fn targets_from_metadata(json: &str, root: &Path) -> Result<Vec<Target>, String> {
    let value: serde_json::Value =
        serde_json::from_str(json).map_err(|e| format!("cargo metadata: {e}"))?;
    let packages = value
        .get("packages")
        .and_then(serde_json::Value::as_array)
        .ok_or("cargo metadata: no packages")?;
    let mut targets = Vec::new();
    for package in packages {
        let name = package
            .get("name")
            .and_then(serde_json::Value::as_str)
            .ok_or("cargo metadata: package without a name")?;
        for target in package
            .get("targets")
            .and_then(serde_json::Value::as_array)
            .ok_or("cargo metadata: package without targets")?
        {
            let field = |key: &str| {
                target
                    .get(key)
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| format!("cargo metadata: {name} target without {key}"))
            };
            let src = Path::new(field("src_path")?);
            let kinds = target
                .get("kind")
                .and_then(serde_json::Value::as_array)
                .ok_or_else(|| format!("cargo metadata: {name} target without kind"))?;
            let has = |want: &str| kinds.iter().any(|k| k.as_str() == Some(want));
            let kind = if has("lib") || has("rlib") || has("proc-macro") {
                TargetKind::Lib
            } else if has("test") {
                TargetKind::Test
            } else {
                TargetKind::Other
            };
            targets.push(Target {
                package: name.to_owned(),
                name: field("name")?.to_owned(),
                kind,
                src: src.strip_prefix(root).unwrap_or(src).to_path_buf(),
            });
        }
    }
    Ok(targets)
}

/// A `#[path]` module declaration: `file` is declared as module `name` inside inline modules
/// `inline` of the declaring file `from`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathDecl {
    /// The declaring file, relative to the root.
    pub from: PathBuf,
    /// Inline modules around the declaration in `from`.
    pub inline: Vec<String>,
    /// Module name.
    pub name: String,
}

fn is_mod_rs(file: &Path) -> bool {
    file.file_name()
        .is_some_and(|n| n == "mod.rs" || n == "lib.rs" || n == "main.rs")
}

/// The `#[path]` module declarations of one file (`from`, relative to the root), keyed by the
/// file each one names.
///
/// # Errors
///
/// Returns the parse error when the file is not valid Rust.
pub fn path_decls(from: &Path, text: &str) -> Result<Vec<(PathBuf, PathDecl)>, String> {
    let file = syn::parse_file(text).map_err(|e| e.to_string())?;
    let dir = from.parent().unwrap_or_else(|| Path::new(""));
    let mut base = dir.to_path_buf();
    if !is_mod_rs(from)
        && let Some(stem) = from.file_stem()
    {
        base.push(stem);
    }
    let mut out = Vec::new();
    walk_decls(&file.items, from, dir, &base, &mut Vec::new(), &mut out);
    Ok(out)
}

fn walk_decls(
    items: &[syn::Item],
    from: &Path,
    top_dir: &Path,
    inline_base: &Path,
    inline: &mut Vec<String>,
    out: &mut Vec<(PathBuf, PathDecl)>,
) {
    for item in items {
        let syn::Item::Mod(m) = item else { continue };
        if let Some((_, inner)) = &m.content {
            inline.push(m.ident.to_string());
            walk_decls(inner, from, top_dir, inline_base, inline, out);
            inline.pop();
            continue;
        }
        let target = m.attrs.iter().find_map(|a| {
            if let syn::Meta::NameValue(nv) = &a.meta
                && nv.path.is_ident("path")
                && let syn::Expr::Lit(syn::ExprLit {
                    lit: syn::Lit::Str(path),
                    ..
                }) = &nv.value
            {
                Some(path.value())
            } else {
                None
            }
        });
        let Some(target) = target else { continue };
        let dir = if inline.is_empty() {
            top_dir.to_path_buf()
        } else {
            inline
                .iter()
                .fold(inline_base.to_path_buf(), |d, m| d.join(m))
        };
        out.push((
            doc_links::normalize(&dir.join(target)),
            PathDecl {
                from: from.to_path_buf(),
                inline: inline.clone(),
                name: m.ident.to_string(),
            },
        ));
    }
}

/// The module path of `file` below a target root directory `dir`: `a::b` for `a/b.rs` or
/// `a/b/mod.rs`.
fn module_below(dir: &Path, file: &Path) -> Option<Vec<String>> {
    let rest = file.strip_prefix(dir).ok()?;
    let mut parts: Vec<String> = rest
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    let last = parts.pop()?;
    let stem = last.strip_suffix(".rs")?;
    if stem != "mod" {
        parts.push(stem.to_owned());
    }
    Some(parts)
}

/// How many `#[path]` hops [`map_file`] follows.
const PATH_HOPS: usize = 4;

/// The binaries and module paths of a Rust file: through its `#[path]` declarations when it has
/// any, else by its place under a lib or test target root.
///
/// # Errors
///
/// Returns the warn reason for a file under no lib or test target (a bin root, bench, fuzz
/// target or a directory no target owns).
pub fn map_file(
    targets: &[Target],
    decls: &BTreeMap<PathBuf, Vec<PathDecl>>,
    file: &Path,
) -> Result<Vec<(Binary, Vec<String>)>, String> {
    map_hops(targets, decls, file, PATH_HOPS)
}

fn map_hops(
    targets: &[Target],
    decls: &BTreeMap<PathBuf, Vec<PathDecl>>,
    file: &Path,
    hops: usize,
) -> Result<Vec<(Binary, Vec<String>)>, String> {
    if let Some(found) = decls.get(file).filter(|_| hops > 0) {
        let mut mapped = Vec::new();
        for decl in found {
            for (binary, mut module) in map_hops(targets, decls, &decl.from, hops - 1)? {
                module.extend(decl.inline.iter().cloned());
                module.push(decl.name.clone());
                mapped.push((binary, module));
            }
        }
        return Ok(mapped);
    }
    let exact = targets.iter().find(|t| t.src == file);
    let owner = exact.or_else(|| {
        targets
            .iter()
            .filter(|t| is_mod_rs(&t.src))
            .filter_map(|t| Some((t, t.src.parent()?)))
            .filter(|(_, dir)| file.starts_with(dir))
            // The deepest root wins; on a tie (src/lib.rs and src/main.rs) the library does.
            .max_by_key(|(t, dir)| (dir.components().count(), t.kind == TargetKind::Lib))
            .map(|(t, _)| t)
    });
    let target = owner.ok_or_else(|| format!("{}: no lib or test target", file.display()))?;
    let binary = match target.kind {
        TargetKind::Lib => Binary::Lib(target.package.clone()),
        TargetKind::Test => Binary::Test(target.package.clone(), target.name.clone()),
        TargetKind::Other => {
            return Err(format!(
                "{}: in target {} of {}, which is no lib or test target",
                file.display(),
                target.name,
                target.package
            ));
        }
    };
    let module = if target.src == file {
        Vec::new()
    } else {
        let dir = target.src.parent().unwrap_or_else(|| Path::new(""));
        module_below(dir, file).ok_or_else(|| format!("{}: not a module file", file.display()))?
    };
    Ok(vec![(binary, module)])
}

/// Byte offset of a span position in `text`.
fn offset(text: &str, at: LineColumn) -> Option<usize> {
    let line_start: usize = text
        .split_inclusive('\n')
        .take(at.line.checked_sub(1)?)
        .map(str::len)
        .sum();
    let line = text.get(line_start..)?;
    let within = line
        .char_indices()
        .nth(at.column)
        .map_or(line.len(), |(i, _)| i);
    Some(line_start + within)
}

/// Top-level modules of `file`: name, byte range in `text`, and whether it is `#[cfg(test)]`.
fn top_modules(text: &str) -> Result<Vec<(String, std::ops::Range<usize>, bool)>, String> {
    let file = syn::parse_file(text).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for item in &file.items {
        let syn::Item::Mod(m) = item else { continue };
        let span = item.span();
        let (Some(start), Some(end)) = (offset(text, span.start()), offset(text, span.end()))
        else {
            return Err(format!("module {} has no byte range", m.ident));
        };
        out.push((
            m.ident.to_string(),
            start..end,
            m.attrs.iter().any(is_cfg_test),
        ));
    }
    Ok(out)
}

/// The base file with the head file's top-level `#[cfg(test)]` modules spliced in by byte range:
/// each replaces the base `#[cfg(test)]` module of the same name, or is appended. Every other
/// base byte stays as it was.
///
/// # Errors
///
/// Returns a message when either file does not parse, or a head test module shares its name with
/// a base module that is not `#[cfg(test)]` (replacing it would move product lines).
pub fn splice(base: &str, head: &str) -> Result<String, String> {
    let in_base = top_modules(base)?;
    let mut replace = Vec::new();
    let mut append = Vec::new();
    for (name, range, test) in top_modules(head)? {
        if !test {
            continue;
        }
        let bytes = head.get(range).ok_or("head module range")?;
        match in_base.iter().find(|(n, _, _)| *n == name) {
            Some((_, at, true)) => replace.push((at.clone(), bytes)),
            Some((_, _, false)) => {
                return Err(format!("module {name} is a product module on the base"));
            }
            None => append.push(bytes),
        }
    }
    replace.sort_by_key(|(at, _)| std::cmp::Reverse(at.start));
    let mut out = base.to_owned();
    for (at, bytes) in replace {
        out.replace_range(at, bytes);
    }
    for bytes in append {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push('\n');
        out.push_str(bytes);
        out.push('\n');
    }
    Ok(out)
}

/// The files the error messages of a cargo `--message-format json` build name: each error's
/// primary spans and the macro call sites above them, relative to the build's root.
#[must_use]
pub fn error_files(json_lines: &str, tree: &Path) -> BTreeSet<PathBuf> {
    let mut files = BTreeSet::new();
    for line in json_lines.lines() {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if value.get("reason").and_then(serde_json::Value::as_str) != Some("compiler-message") {
            continue;
        }
        let Some(message) = value.get("message") else {
            continue;
        };
        if message.get("level").and_then(serde_json::Value::as_str) != Some("error") {
            continue;
        }
        let spans = message.get("spans").and_then(serde_json::Value::as_array);
        for span in spans.into_iter().flatten() {
            if span.get("is_primary").and_then(serde_json::Value::as_bool) != Some(true) {
                continue;
            }
            let mut at = Some(span);
            while let Some(s) = at {
                if let Some(name) = s.get("file_name").and_then(serde_json::Value::as_str) {
                    let path = Path::new(name);
                    files.insert(doc_links::normalize(
                        path.strip_prefix(tree).unwrap_or(path),
                    ));
                }
                at = s.get("expansion").and_then(|e| e.get("span"));
            }
        }
    }
    files
}

/// What the base tree gets for one changed file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Applied {
    /// A test-only file new at the head, copied; a stub makes it an empty module.
    CopiedNew(Vec<u8>),
    /// A test-only file on both sides, copied; a stub puts the base text back.
    Copied(Vec<u8>),
    /// A test-only file deleted at the head, removed so no module is found twice.
    Deleted,
    /// A product file with the head's test modules spliced in; a stub drops the splice.
    Spliced(String),
}

/// The changed files the base tree gets, relative to the root.
pub type Overlay = BTreeMap<PathBuf, Applied>;

/// The result of one base build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Build {
    /// Whether it passed.
    pub ok: bool,
    /// The files its errors name.
    pub error_files: BTreeSet<PathBuf>,
}

/// How the base builds ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BaseBuild {
    /// Built, with these files stubbed.
    Built(BTreeSet<PathBuf>),
    /// Both builds failed, or the first failed with nothing to stub.
    Failed(String),
}

/// The applied files a failed build's errors name (gate decision 2), in path order.
#[must_use]
pub fn stub_plan(overlay: &Overlay, errors: &BTreeSet<PathBuf>) -> BTreeSet<PathBuf> {
    overlay
        .keys()
        .filter(|path| errors.contains(*path))
        .cloned()
        .collect()
}

/// At most two base builds: the overlay as is, then, when it fails, once more with the files its
/// errors name stubbed (`stubs` receives them before the second build).
///
/// # Errors
///
/// Returns the builder's error (a deadline or a build that could not start).
pub fn build_base<F>(mut build: F, overlay: &Overlay) -> Result<BaseBuild, String>
where
    F: FnMut(Option<&BTreeSet<PathBuf>>) -> Result<Build, String>,
{
    let first = build(None)?;
    if first.ok {
        return Ok(BaseBuild::Built(BTreeSet::new()));
    }
    let stubs = stub_plan(overlay, &first.error_files);
    if stubs.is_empty() {
        return Ok(BaseBuild::Failed(
            "the base build failed in no file the PR's tests changed".to_owned(),
        ));
    }
    let second = build(Some(&stubs))?;
    Ok(if second.ok {
        BaseBuild::Built(stubs)
    } else {
        BaseBuild::Failed(format!(
            "the base build failed again after stubbing {} files",
            stubs.len()
        ))
    })
}

/// The base column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum BaseResult {
    /// Failed on the base: red, as a new test should be.
    Fail,
    /// Passed on the base with no marker.
    Pass,
    /// Passed on the base with a `// base-red: <reason>` marker.
    PassMarked,
    /// In a file the base build stubbed: it needs the PR's new API.
    NeedsNewApi,
    /// Listed in `.config/heavy-tests.toml`: not run.
    HeavySkip,
    /// The base did not build.
    BaseBuildFailed,
    /// Selected but nextest did not run it.
    NotRun,
}

impl BaseResult {
    /// The printed word.
    #[must_use]
    pub const fn word(self) -> &'static str {
        match self {
            Self::Fail => "fail",
            Self::Pass => "pass",
            Self::PassMarked => "pass-marked",
            Self::NeedsNewApi => "needs-new-api",
            Self::HeavySkip => "heavy-skip",
            Self::BaseBuildFailed => "base-build-failed",
            Self::NotRun => "not-run",
        }
    }
}

/// The head column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeadResult {
    /// Passed at the head.
    Pass,
    /// Failed at the head.
    Fail,
    /// Not run at the head.
    NotRun,
}

impl HeadResult {
    /// The printed word.
    #[must_use]
    pub const fn word(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Fail => "fail",
            Self::NotRun => "not-run",
        }
    }
}

/// The base column for a test nextest ran (`Some(passed)`) or did not (`None`).
#[must_use]
pub fn base_result(ran: Option<bool>, marker: Option<&Marker>) -> BaseResult {
    match (ran, marker) {
        (None, _) => BaseResult::NotRun,
        (Some(false), _) => BaseResult::Fail,
        (Some(true), Some(Marker::Reason(_))) => BaseResult::PassMarked,
        (Some(true), _) => BaseResult::Pass,
    }
}

/// Every test case of a nextest `JUnit` report that ran: (binary id, name) to passed. A skipped
/// case is left out, so it reads as not run.
///
/// # Errors
///
/// Returns a message when a case lacks its name, binary id or time.
pub fn junit_results(xml: &str) -> Result<BTreeMap<(String, String), bool>, String> {
    let mut results = BTreeMap::new();
    for chunk in xml.split("<testcase").skip(1) {
        let tag = chunk.split('>').next().unwrap_or_default();
        let body = chunk.split("</testcase>").next().unwrap_or_default();
        let children = !tag.ends_with('/');
        if children && body.contains("<skipped") {
            continue;
        }
        let failed = children && (body.contains("<failure") || body.contains("<error"));
        for (binary, name, _) in test_budget::junit_cases(&format!("<testcase{tag}>"))? {
            results.insert((binary, name), !failed);
        }
    }
    Ok(results)
}

/// One changed test.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Changed {
    /// Its binary.
    pub binary: Binary,
    /// Its nextest name.
    pub name: String,
    /// Its file, relative to the root.
    pub file: PathBuf,
    /// Its marker.
    pub marker: Option<Marker>,
}

/// One printed row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// Binary id.
    pub binary: String,
    /// Test name.
    pub name: String,
    /// Base column.
    pub base: BaseResult,
    /// Head column.
    pub head: HeadResult,
}

/// The `base-red: <binary> <test> base=<..> head=<..>` line.
#[must_use]
pub fn row_line(row: &Row) -> String {
    format!(
        "{PREFIX} {} {} base={} head={}",
        row.binary,
        row.name,
        row.base.word(),
        row.head.word()
    )
}

/// The summary line.
#[must_use]
pub fn summary_line(rows: &[Row]) -> String {
    let count = |want: &[BaseResult]| rows.iter().filter(|r| want.contains(&r.base)).count();
    format!(
        "{PREFIX} summary: {} red on base, {} pass on base, {} need new API, {} heavy",
        count(&[BaseResult::Fail]),
        count(&[BaseResult::Pass, BaseResult::PassMarked]),
        count(&[BaseResult::NeedsNewApi]),
        count(&[BaseResult::HeavySkip]),
    )
}

/// The markdown table of `target/base-red/report.md`.
#[must_use]
pub fn report_markdown(rows: &[Row]) -> String {
    let mut text = String::from("| Binary | Test | Base | Head |\n| --- | --- | --- | --- |\n");
    text.extend(rows.iter().map(|row| {
        format!(
            "| `{}` | `{}` | {} | {} |\n",
            row.binary,
            row.name,
            row.base.word(),
            row.head.word()
        )
    }));
    text.push('\n');
    text.push_str(summary_line(rows).trim_start_matches(PREFIX).trim_start());
    text.push('\n');
    text
}

/// The cargo package selection for `binaries`: `-p` per package, `--lib` and `--test <t>` per
/// binary kind, and the `test` step's store features only when `store` is selected (cargo refuses
/// a feature of a package outside the selection).
#[must_use]
pub fn selection(binaries: &BTreeSet<Binary>) -> Vec<String> {
    let packages: BTreeSet<&str> = binaries.iter().map(Binary::package).collect();
    let mut args: Vec<String> = packages
        .iter()
        .flat_map(|p| ["-p".to_owned(), (*p).to_owned()])
        .collect();
    if binaries.iter().any(|b| matches!(b, Binary::Lib(_))) {
        args.push("--lib".to_owned());
    }
    let tests: BTreeSet<&str> = binaries
        .iter()
        .filter_map(|b| match b {
            Binary::Test(_, t) => Some(t.as_str()),
            Binary::Lib(_) => None,
        })
        .collect();
    for target in tests {
        args.extend(["--test".to_owned(), target.to_owned()]);
    }
    let scope = super::Scope::Crates(packages.iter().map(|p| (*p).to_owned()).collect());
    if let Some(features) = super::plan_pr::scope_features(&scope) {
        args.extend(["--features".to_owned(), features]);
    }
    args
}

/// The exact filter: `(binary_id(=b) & test(=n)) | ...`.
#[must_use]
pub fn filter(tests: &[&Changed]) -> Option<String> {
    let rows: Vec<test_budget::Heavy> = tests
        .iter()
        .map(|t| test_budget::Heavy {
            binary: t.binary.id(),
            name: t.name.clone(),
            reason: String::new(),
            budget_s: None,
            train: false,
        })
        .collect();
    test_budget::filter(&rows)
}

/// The nextest command of the base run and the head rerun.
fn nextest_args(select: &[String], filter: &str) -> Vec<String> {
    let mut args: Vec<String> = [
        "nextest",
        "run",
        "--profile",
        test_budget::PROFILE,
        "--no-fail-fast",
        "--no-tests=warn",
        "--locked",
    ]
    .map(str::to_owned)
    .to_vec();
    args.extend(select.iter().cloned());
    args.extend(["-E".to_owned(), filter.to_owned()]);
    args
}

/// Where the run is, for the deadline and the process handling.
struct Ctx<'a> {
    root: PathBuf,
    program: String,
    until: Instant,
    limit: Duration,
    out: &'a mut dyn Write,
}

impl Ctx<'_> {
    fn say(&mut self, line: &str) {
        // The step always ends ok, so a line that cannot be written is dropped.
        drop(writeln!(self.out, "{PREFIX} {line}"));
    }

    fn warn(&mut self, why: &str) {
        self.say(&format!("warn: {why}"));
    }

    fn git(&self, args: &[&str]) -> Result<String, String> {
        crate::git::run(&self.root, args)
    }

    /// Runs `program args` in `dir` until the deadline; stdout goes to `stdout` when given.
    /// Past the deadline the child's process tree is killed first.
    fn child(
        &self,
        dir: &Path,
        args: &[String],
        envs: &[(&str, &Path)],
        stdout: Option<&Path>,
        phase: &str,
    ) -> Result<Option<i32>, String> {
        let mut command = child_command(&self.program, dir, args, envs, cfg!(target_os = "macos"));
        if Instant::now() >= self.until {
            return Err(format!(
                "deadline of {} s reached before the {phase}",
                self.limit.as_secs()
            ));
        }
        let log = self
            .root
            .join(WORK_DIR)
            .join(format!("{}.log", phase.replace(' ', "-")));
        let err = std::fs::File::create(&log).map_err(|e| format!("{}: {e}", log.display()))?;
        command.stderr(err);
        match stdout {
            Some(path) => {
                let file =
                    std::fs::File::create(path).map_err(|e| format!("{}: {e}", path.display()))?;
                command.stdout(file);
            }
            None => {
                command.stdout(Stdio::null());
            }
        }
        let mut child = command
            .spawn()
            .map_err(|e| format!("cannot start {}: {e}", self.program))?;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return Ok(status.code()),
                Ok(None) if Instant::now() >= self.until => {
                    super::kill_step_tree(child.id());
                    drop(child.wait());
                    return Err(format!(
                        "deadline of {} s reached during the {phase}",
                        self.limit.as_secs()
                    ));
                }
                Ok(None) => std::thread::park_timeout(POLL),
                Err(e) => return Err(format!("cannot wait on {}: {e}", self.program)),
            }
        }
    }
}

/// The command [`Ctx::child`] spawns: `program args` in `dir` with no stdin, `envs`, and the
/// [`super::test_profile_env`] of `args` for a `macos` host, so the base build and both test runs
/// make binaries that load.
fn child_command(
    program: &str,
    dir: &Path,
    args: &[String],
    envs: &[(&str, &Path)],
    macos: bool,
) -> Command {
    let mut command = Command::new(program);
    command.args(args).current_dir(dir).stdin(Stdio::null());
    command.envs(envs.iter().copied());
    command.envs(super::test_profile_env(args, macos).iter().copied());
    command
}

/// Reads a file as bytes; `None` when it does not exist.
#[expect(
    clippy::verbose_file_reads,
    reason = "the workspace bans std::fs::read; fixtures under tests/ are copied binary safe"
)]
fn read_bytes(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match std::fs::File::open(path) {
        Ok(mut file) => {
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)
                .map_err(|e| format!("{}: {e}", path.display()))?;
            Ok(Some(bytes))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

fn write_bytes(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    std::fs::File::create(path)
        .and_then(|mut f| f.write_all(bytes))
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// The base tree; dropping it removes the tree on every exit path.
///
/// It is a repository of its own that borrows the root's objects, so nothing under the root's
/// `.git` is written: `cargo mutants` copies that directory while this step runs beside it, and
/// its copy fails on a file that vanishes. Tests that run `git` in the tree see the base.
struct Tree {
    path: PathBuf,
}

impl Tree {
    /// Removes a stale tree, then checks `rev` out detached in a new one.
    fn add(root: &Path, rev: &str) -> Result<Self, String> {
        let tree = Self {
            path: root.join(TREE_DIR),
        };
        tree.remove()?;
        let git_path = |name: &str| {
            crate::git::run(root, &["rev-parse", "--git-path", name])
                .map(|path| root.join(path.trim_end_matches('\n')))
        };
        let objects = git_path("objects")?;
        let objects = objects
            .canonicalize()
            .map_err(|e| format!("{}: {e}", objects.display()))?;
        let path = tree.path.to_string_lossy().into_owned();
        crate::git::run(root, &["init", "--quiet", &path])?;
        let own = tree.path.join(".git");
        write_bytes(
            &own.join("objects/info/alternates"),
            format!("{}\n", objects.display()).as_bytes(),
        )?;
        // A shallow root (the build hosts) needs the same history boundary in the tree.
        if let Some(shallow) = read_bytes(&git_path("shallow")?)? {
            write_bytes(&own.join("shallow"), &shallow)?;
        }
        crate::git::run(&tree.path, &["checkout", "--quiet", "--detach", rev])?;
        Ok(tree)
    }

    fn remove(&self) -> Result<(), String> {
        match std::fs::remove_dir_all(&self.path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("{}: {e}", self.path.display())),
        }
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        // The next run removes a leftover first and reports why when it cannot.
        drop(self.remove());
    }
}

/// The changed tests of the diff against `merge_base` and the overlay for the base tree. Warn
/// lines name what could not be read or mapped.
struct Found {
    /// Tests the base tree gets.
    tests: Vec<Changed>,
    /// Tests that cannot reach the base at all (a new product file, or outside a top-level
    /// `#[cfg(test)]` module): they need the PR's new API.
    new_api: Vec<Changed>,
    /// Tests of a file that could not be spliced: the base copy of the file would answer for
    /// them, so they run at the head only.
    head_only: Vec<Changed>,
    overlay: Overlay,
}

fn find_tests(
    ctx: &mut Ctx<'_>,
    tree: &Path,
    merge_base: &str,
    base: &str,
) -> Result<Found, String> {
    let changed = SystemRunner {
        root: ctx.root.clone(),
    }
    .changed(base)?;
    let diff = ctx.git(&[
        "-c",
        "core.quotePath=false",
        "diff",
        "-U0",
        // `diff.noprefix` or `diff.mnemonicPrefix` would change the `b/` [`parse_hunks`] reads.
        "--src-prefix=a/",
        "--dst-prefix=b/",
        "--no-renames",
        "--no-ext-diff",
        merge_base,
        "--",
        "*.rs",
    ])?;
    let hunks = parse_hunks(&diff);
    let root = ctx.root.clone();
    let targets = metadata(ctx, &root, "metadata")?;
    let decls = scan_path_decls(&root, &targets);
    let mut found = Found {
        tests: Vec::new(),
        new_api: Vec::new(),
        head_only: Vec::new(),
        overlay: Overlay::new(),
    };
    for path in changed {
        let class = classify(&path);
        let on_base = tree.join(&path).exists();
        let Some(head) = read_bytes(&root.join(&path))? else {
            if class == FileClass::Copy && on_base {
                found.overlay.insert(path, Applied::Deleted);
            }
            continue;
        };
        let rust = path.extension().is_some_and(|e| e == "rs");
        let tests = if rust {
            match test_fns(&String::from_utf8_lossy(&head)) {
                Ok(tests) => tests,
                Err(e) => {
                    ctx.warn(&format!("{}: cannot parse: {e}", path.display()));
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };
        let file_hunks = hunks.get(&path).map_or(&[][..], Vec::as_slice);
        let mut unspliced = false;
        let touched: Vec<&TestFn> = tests
            .iter()
            .filter(|t| !on_base || touches(file_hunks, t.start, t.end))
            .collect();
        match class {
            FileClass::Copy if on_base => {
                found.overlay.insert(path.clone(), Applied::Copied(head));
            }
            FileClass::Copy => {
                found.overlay.insert(path.clone(), Applied::CopiedNew(head));
            }
            FileClass::Splice if on_base => {
                let base_text = read_bytes(&tree.join(&path))?.unwrap_or_default();
                match splice(
                    &String::from_utf8_lossy(&base_text),
                    &String::from_utf8_lossy(&head),
                ) {
                    Ok(text) => {
                        found.overlay.insert(path.clone(), Applied::Spliced(text));
                    }
                    Err(e) => {
                        let tail = if touched.is_empty() {
                            String::new()
                        } else {
                            format!(
                                "; its {} changed tests are not run on the base",
                                touched.len()
                            )
                        };
                        ctx.warn(&format!("{}: cannot splice: {e}{tail}", path.display()));
                        unspliced = true;
                    }
                }
            }
            FileClass::Splice | FileClass::Product => {}
        }
        if touched.is_empty() {
            continue;
        }
        let mapped = if class == FileClass::Product {
            Err(format!("{}: no lib or test target", path.display()))
        } else {
            map_file(&targets, &decls, &path)
        };
        let mapped = match mapped {
            Ok(mapped) => mapped,
            Err(why) => {
                ctx.warn(&format!(
                    "{why}; its {} changed tests are not run",
                    touched.len()
                ));
                continue;
            }
        };
        for test in touched {
            if test.marker == Some(Marker::Empty) {
                ctx.warn(&format!(
                    "{}:{}: marker has no reason; read as no marker",
                    path.display(),
                    test.start.saturating_sub(1)
                ));
            }
            for (binary, module) in &mapped {
                let mut name = module.clone();
                name.push(test.path.clone());
                let changed = Changed {
                    binary: binary.clone(),
                    name: name.join("::"),
                    file: path.clone(),
                    marker: test.marker.clone(),
                };
                if class == FileClass::Splice && !test.in_test_module {
                    ctx.warn(&format!(
                        "{} {}: not in a top-level #[cfg(test)] module, so the base never gets it",
                        changed.binary.id(),
                        changed.name
                    ));
                    found.new_api.push(changed);
                } else if class == FileClass::Splice && !on_base {
                    found.new_api.push(changed);
                } else if unspliced {
                    found.head_only.push(changed);
                } else {
                    found.tests.push(changed);
                }
            }
        }
    }
    Ok(found)
}

/// The `#[path]` declarations of every Rust file under the packages' directories that has one.
fn scan_path_decls(root: &Path, targets: &[Target]) -> BTreeMap<PathBuf, Vec<PathDecl>> {
    let mut stack: Vec<PathBuf> = targets
        .iter()
        .map(|t| t.src.components().take(2).collect::<PathBuf>())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let mut decls: BTreeMap<PathBuf, Vec<PathDecl>> = BTreeMap::new();
    while let Some(rel) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(root.join(&rel)) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = rel.join(entry.file_name());
            if entry.path().is_dir() {
                if entry.file_name() != "target" {
                    stack.push(name);
                }
            } else if name.extension().is_some_and(|e| e == "rs")
                && let Ok(text) = std::fs::read_to_string(entry.path())
                && text.contains("#[path")
                && let Ok(found) = path_decls(&name, &text)
            {
                for (file, decl) in found {
                    decls.entry(file).or_default().push(decl);
                }
            }
        }
    }
    decls
}

/// What one nextest run said: (binary, name) to passed, for the tests it ran.
fn nextest(
    ctx: &Ctx<'_>,
    dir: &Path,
    select: &[String],
    tests: &[&Changed],
    envs: &[(&str, &Path)],
    phase: &str,
) -> Result<BTreeMap<(String, String), bool>, String> {
    let Some(filter) = filter(tests) else {
        return Ok(BTreeMap::new());
    };
    let report = test_budget::junit_path(dir, test_budget::PROFILE);
    drop(std::fs::remove_file(&report));
    let code = ctx.child(dir, &nextest_args(select, &filter), envs, None, phase)?;
    let Some(xml) = read_bytes(&report)? else {
        return Err(format!(
            "the {phase} wrote no JUnit report (nextest exit {code:?})"
        ));
    };
    junit_results(&String::from_utf8_lossy(&xml))
}

/// Writes the overlay into the tree, with `stubs` stubbed.
fn apply(
    tree: &Path,
    overlay: &Overlay,
    base: &BTreeMap<PathBuf, Vec<u8>>,
    stubs: Option<&BTreeSet<PathBuf>>,
) -> Result<(), String> {
    for (path, applied) in overlay {
        let at = tree.join(path);
        let stubbed = stubs.is_some_and(|s| s.contains(path));
        match (applied, stubbed) {
            (Applied::Deleted, _) => match std::fs::remove_file(&at) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("{}: {e}", at.display())),
            },
            (Applied::CopiedNew(_), true) => write_bytes(&at, b"")?,
            (Applied::Copied(_) | Applied::Spliced(_), true) => {
                write_bytes(&at, base.get(path).map_or(&[][..], Vec::as_slice))?;
            }
            (Applied::CopiedNew(bytes) | Applied::Copied(bytes), false) => {
                write_bytes(&at, bytes)?;
            }
            (Applied::Spliced(text), false) => write_bytes(&at, text.as_bytes())?,
        }
    }
    Ok(())
}

fn key(test: &Changed) -> (String, String) {
    (test.binary.id(), test.name.clone())
}

fn set_base(rows: &mut [Row], test: &Changed, result: BaseResult) {
    let (binary, name) = key(test);
    for row in rows
        .iter_mut()
        .filter(|r| r.binary == binary && r.name == name)
    {
        row.base = result;
    }
}

/// The package directory (`crates/<c>`) of a path under `crates/`.
fn crate_dir(path: &Path) -> PathBuf {
    path.components().take(2).collect()
}

/// `cargo metadata --no-deps` of the workspace in `dir`, as targets.
fn metadata(ctx: &Ctx<'_>, dir: &Path, phase: &str) -> Result<Vec<Target>, String> {
    let json_path = ctx.root.join(WORK_DIR).join("metadata.json");
    let args = ["metadata", "--no-deps", "--format-version", "1", "--locked"].map(str::to_owned);
    let code = ctx.child(dir, &args, &[], Some(&json_path), phase)?;
    if code != Some(0) {
        return Err(format!("cargo {phase} exited {code:?}"));
    }
    let json = read_bytes(&json_path)?.unwrap_or_default();
    let canonical = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    targets_from_metadata(&String::from_utf8_lossy(&json), &canonical)
}

/// Splits `runnable` into the tests the base can build and those whose package or test target
/// it lacks, and drops the overlay files of packages the base has no manifest for. Cargo would
/// refuse the whole build over any one of them, and every other test would lose its result.
fn on_base<'a>(
    ctx: &Ctx<'_>,
    tree: &Path,
    overlay: &mut Overlay,
    base_bytes: &BTreeMap<PathBuf, Vec<u8>>,
    runnable: &[&'a Changed],
) -> Result<(Vec<&'a Changed>, Vec<&'a Changed>), String> {
    overlay.retain(|path, _| tree.join(crate_dir(path)).join("Cargo.toml").is_file());
    // Applied first, so a new test target cargo discovers by itself counts as present.
    apply(tree, overlay, base_bytes, None)?;
    let present: BTreeSet<String> = metadata(ctx, tree, "base metadata")?
        .iter()
        .filter_map(|t| match t.kind {
            TargetKind::Lib => Some(Binary::Lib(t.package.clone()).id()),
            TargetKind::Test => Some(Binary::Test(t.package.clone(), t.name.clone()).id()),
            TargetKind::Other => None,
        })
        .collect();
    Ok(runnable
        .iter()
        .copied()
        .partition(|t| present.contains(&t.binary.id())))
}

/// The base builds and the base run: fills the base column of `rows`.
fn base_phase(
    ctx: &mut Ctx<'_>,
    tree: &Tree,
    found: &Found,
    runnable: &[&Changed],
    rows: &mut [Row],
) -> Result<(), String> {
    let mut base_bytes = BTreeMap::new();
    for path in found.overlay.keys() {
        if let Some(bytes) = read_bytes(&tree.path.join(path))? {
            base_bytes.insert(path.clone(), bytes);
        }
    }
    let mut overlay = found.overlay.clone();
    let (runnable, absent) = on_base(ctx, &tree.path, &mut overlay, &base_bytes, runnable)?;
    for test in absent {
        ctx.warn(&format!(
            "{} {}: the base has no such package or test target",
            test.binary.id(),
            test.name
        ));
        set_base(rows, test, BaseResult::NeedsNewApi);
    }
    if runnable.is_empty() {
        return Ok(());
    }
    let binaries: BTreeSet<Binary> = runnable.iter().map(|t| t.binary.clone()).collect();
    let select = selection(&binaries);
    let target = ctx.root.join(TARGET_DIR);
    let envs: [(&str, &Path); 1] = [("CARGO_TARGET_DIR", &target)];
    let mut build_args: Vec<String> = [
        "test",
        "--no-run",
        // `cargo test` refuses `--keep-going`; `--no-fail-fast` keeps the build going past a
        // failed crate, so one build names the errors of every package.
        "--no-fail-fast",
        "--message-format",
        "json",
        "--locked",
    ]
    .map(str::to_owned)
    .to_vec();
    build_args.extend(select.iter().cloned());
    let json = ctx.root.join(WORK_DIR).join("build.json");
    let mut builds = 0_u32;
    let build = |stubs: Option<&BTreeSet<PathBuf>>| -> Result<Build, String> {
        builds += 1;
        apply(&tree.path, &overlay, &base_bytes, stubs)?;
        let phase = format!("base build {builds}");
        let code = ctx.child(&tree.path, &build_args, &envs, Some(&json), &phase)?;
        let text = read_bytes(&json)?.unwrap_or_default();
        Ok(Build {
            ok: code == Some(0),
            error_files: error_files(&String::from_utf8_lossy(&text), &tree.path),
        })
    };
    let stubbed = match build_base(build, &overlay)? {
        BaseBuild::Built(stubbed) => stubbed,
        BaseBuild::Failed(why) => {
            for test in &runnable {
                set_base(rows, test, BaseResult::BaseBuildFailed);
            }
            return Err(why);
        }
    };
    let (stubbed_tests, at_base): (Vec<&Changed>, Vec<&Changed>) = runnable
        .iter()
        .copied()
        .partition(|t| stubbed.contains(&t.file));
    for test in stubbed_tests {
        set_base(rows, test, BaseResult::NeedsNewApi);
    }
    let ran = nextest(ctx, &tree.path, &select, &at_base, &envs, "base run")?;
    for test in at_base {
        let result = base_result(ran.get(&key(test)).copied(), test.marker.as_ref());
        if result == BaseResult::NotRun {
            ctx.warn(&format!(
                "{} {}: nextest did not run it on the base",
                test.binary.id(),
                test.name
            ));
        }
        set_base(rows, test, result);
    }
    Ok(())
}

/// The head rerun in the normal target: fills the head column of `rows`. The `test` step's
/// `JUnit` report is the gate's flake channel, so the rerun puts it back.
fn head_phase(
    ctx: &mut Ctx<'_>,
    select: &[String],
    tests: &[&Changed],
    rows: &mut [Row],
) -> Result<(), String> {
    let report = test_budget::junit_path(&ctx.root, test_budget::PROFILE);
    let saved = read_bytes(&report)?;
    let root = ctx.root.clone();
    let ran = nextest(ctx, &root, select, tests, &[], "head run");
    match &saved {
        Some(bytes) => write_bytes(&report, bytes)?,
        None => drop(std::fs::remove_file(&report)),
    }
    let ran = ran?;
    for test in tests {
        let head = match ran.get(&key(test)) {
            Some(true) => HeadResult::Pass,
            Some(false) => HeadResult::Fail,
            None => {
                ctx.warn(&format!(
                    "{} {}: nextest did not run it at the head",
                    test.binary.id(),
                    test.name
                ));
                HeadResult::NotRun
            }
        };
        let (binary, name) = key(test);
        for row in rows
            .iter_mut()
            .filter(|r| r.binary == binary && r.name == name)
        {
            row.head = head;
        }
    }
    Ok(())
}

/// Fills `rows` as far as the run gets; warn lines go out as they come.
fn run_tests(
    ctx: &mut Ctx<'_>,
    base: &str,
    head_select: &[String],
    rows: &mut Vec<Row>,
) -> Result<(), String> {
    let merge_base = ctx.git(&["merge-base", base, "HEAD"])?.trim().to_owned();
    ctx.say(&format!("merge base {merge_base} of {base} and HEAD"));
    let tree = Tree::add(&ctx.root, &merge_base)?;
    let found = find_tests(ctx, &tree.path, &merge_base, base)?;
    let heavy = match read_bytes(&ctx.root.join(&crate::config::active().paths.heavy_tests))? {
        Some(text) => test_budget::parse_heavy(&String::from_utf8_lossy(&text))?,
        None => Vec::new(),
    };
    let is_heavy = |t: &Changed| {
        heavy
            .iter()
            .any(|h| h.binary == t.binary.id() && h.name == t.name)
    };
    let mut by_key: BTreeMap<(String, String), BaseResult> = BTreeMap::new();
    for test in &found.tests {
        let result = if is_heavy(test) {
            BaseResult::HeavySkip
        } else {
            BaseResult::NotRun
        };
        by_key.insert(key(test), result);
    }
    for test in &found.new_api {
        by_key.insert(key(test), BaseResult::NeedsNewApi);
    }
    for test in &found.head_only {
        let result = if is_heavy(test) {
            BaseResult::HeavySkip
        } else {
            BaseResult::NotRun
        };
        by_key.insert(key(test), result);
    }
    *rows = by_key
        .into_iter()
        .map(|((binary, name), base)| Row {
            binary,
            name,
            base,
            head: HeadResult::NotRun,
        })
        .collect();
    let runnable: Vec<&Changed> = found.tests.iter().filter(|t| !is_heavy(t)).collect();
    let at_head: Vec<&Changed> = runnable
        .iter()
        .copied()
        .chain(
            found
                .new_api
                .iter()
                .chain(&found.head_only)
                .filter(|t| !is_heavy(t)),
        )
        .collect();
    if !runnable.is_empty()
        && let Err(why) = base_phase(ctx, &tree, &found, &runnable, rows)
    {
        ctx.warn(&why);
    }
    drop(tree);
    if at_head.is_empty() {
        return Ok(());
    }
    let select = if head_select.is_empty() {
        selection(&at_head.iter().map(|t| t.binary.clone()).collect())
    } else {
        head_select.to_vec()
    };
    head_phase(ctx, &select, &at_head, rows)
}

/// Runs the step from `root` against `base` with `program` as cargo, under `deadline`, printing
/// every line on `out`. `head_select` is the `test` step's package selection, or empty to use
/// the changed tests' own. Always true: every problem is a `base-red: warn:` line.
pub fn run_with(
    root: &Path,
    base: &str,
    head_select: &[String],
    program: &str,
    deadline: Duration,
    out: &mut dyn Write,
) -> bool {
    let mut ctx = Ctx {
        root: root.to_path_buf(),
        program: program.to_owned(),
        until: Instant::now() + deadline,
        limit: deadline,
        out,
    };
    let mut rows = Vec::new();
    let work = ctx.root.join(WORK_DIR);
    let ran = std::fs::create_dir_all(&work)
        .map_err(|e| format!("{}: {e}", work.display()))
        .and_then(|()| {
            std::panic::catch_unwind(AssertUnwindSafe(|| {
                run_tests(&mut ctx, base, head_select, &mut rows)
            }))
            .unwrap_or_else(|_| Err("the step panicked".to_owned()))
        });
    if let Err(why) = ran {
        ctx.warn(&why);
    }
    for row in &rows {
        let line = row_line(row);
        drop(writeln!(ctx.out, "{line}"));
    }
    let summary = summary_line(&rows);
    drop(writeln!(ctx.out, "{summary}"));
    if let Err(why) = write_bytes(
        &ctx.root.join(REPORT_FILE),
        report_markdown(&rows).as_bytes(),
    ) {
        ctx.warn(&why);
    }
    true
}

/// The memory the in-gate step needs, in GiB. It builds the base's tests beside `mutants-diff`,
/// and a 32 GiB host has run out of memory on a second full test build (#4599).
pub const BASE_RED_MIN_MEMORY_GIB: u64 = 48;

/// Whether a host whose `/proc/meminfo` reads `meminfo` has the memory for the in-gate step.
///
/// # Errors
///
/// Returns the reason when `MemTotal` is under [`BASE_RED_MIN_MEMORY_GIB`] GiB. No text, or text
/// with no readable `MemTotal`, is `Ok`: an unknown size must not hide the step.
pub fn memory_floor(meminfo: Option<&str>) -> Result<(), String> {
    let kib = meminfo
        .and_then(|text| text.lines().find_map(|l| l.strip_prefix("MemTotal:")))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|n| n.parse::<u64>().ok());
    match kib {
        Some(kib) if kib / (1024 * 1024) < BASE_RED_MIN_MEMORY_GIB => Err(format!(
            "skipped: this host has {} GiB of memory and the step needs {BASE_RED_MIN_MEMORY_GIB} GiB \
             for a second test build beside mutants-diff",
            kib / (1024 * 1024)
        )),
        _ => Ok(()),
    }
}

/// The in-process step: `args[0]` is the base, the rest the `test` step's package selection.
/// Always true. A host under the memory floor skips it with a warning.
pub(crate) fn run_step(root: &Path, step: &Step, diagnostics: &mut dyn Write) -> bool {
    let meminfo = std::fs::read_to_string("/proc/meminfo").ok();
    run_gate_step(root, step, meminfo.as_deref(), diagnostics)
}

/// The in-process step with the host's `/proc/meminfo` text passed in.
pub fn run_gate_step(
    root: &Path,
    step: &Step,
    meminfo: Option<&str>,
    diagnostics: &mut dyn Write,
) -> bool {
    if let Err(why) = memory_floor(meminfo) {
        drop(writeln!(diagnostics, "{PREFIX} warn: {why}"));
        let summary = summary_line(&[]);
        drop(writeln!(diagnostics, "{summary}"));
        let report = root.join(REPORT_FILE);
        let written = report
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .map_err(|e| format!("{}: {e}", report.display()))
            .and_then(|()| write_bytes(&report, report_markdown(&[]).as_bytes()));
        if let Err(why) = written {
            drop(writeln!(diagnostics, "{PREFIX} warn: {why}"));
        }
        return true;
    }
    run_unchecked(root, step, diagnostics)
}

fn run_unchecked(root: &Path, step: &Step, diagnostics: &mut dyn Write) -> bool {
    let main = crate::config::active().repo.main.as_str();
    let base = step.args.first().map_or(main, String::as_str);
    let raw = super::deadline::deadline_env(step).and_then(|env| std::env::var(env).ok());
    if let Some(env) = super::deadline::deadline_env(step)
        && let Some(warning) = super::override_warning(env, raw.as_deref())
    {
        drop(writeln!(diagnostics, "{PREFIX} {warning}"));
    }
    let deadline = super::deadline_for(step, raw.as_deref()).unwrap_or(Duration::ZERO);
    let program = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    run_with(
        root,
        base,
        step.args.get(1..).unwrap_or_default(),
        &program,
        deadline,
        diagnostics,
    )
}

/// The `base-red` step for `base` with the `test` step's package selection taken from its
/// arguments (`-p`, `--workspace`, `--exclude` and `--features` with their values).
#[must_use]
pub fn step(base: &str, test_args: Option<&[String]>) -> Step {
    let mut args = vec![base.to_owned()];
    let mut iter = test_args.unwrap_or_default().iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--workspace" => args.push(arg.clone()),
            "-p" | "--exclude" | "--features" => {
                args.push(arg.clone());
                args.extend(iter.next().cloned());
            }
            _ => {}
        }
    }
    Step {
        name: STEP,
        args,
        target: None,
        rustdocflags: false,
        program: None,
    }
}

/// `cargo xtask check base-red [--base <rev>]`.
///
/// # Errors
///
/// Returns [`BASE_RED_USAGE`] for a bad argument.
pub fn command(args: &[String], root: &Path, out: &mut dyn Write) -> Result<bool, String> {
    let base = match args {
        [] => crate::config::active().repo.main.as_str(),
        [flag, rev] if flag == "--base" => rev.as_str(),
        _ => return Err(BASE_RED_USAGE.to_owned()),
    };
    Ok(run_unchecked(root, &step(base, None), out))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #4788: the command [`Ctx::child`] spawns keeps the caller's variables and, on macOS only,
    /// strips symbols and omits debug info for the base build and both test runs.
    #[test]
    fn child_command_carries_the_strip_environment_for_test_runs_on_macos() {
        let target = Path::new("base-target");
        let set = |subcommand: &str, macos: bool| -> Vec<(String, String)> {
            child_command(
                "cargo",
                Path::new("."),
                &[subcommand.to_owned()],
                &[("CARGO_TARGET_DIR", target)],
                macos,
            )
            .get_envs()
            .filter_map(|(key, value)| {
                Some((key.to_str()?.to_owned(), value?.to_str()?.to_owned()))
            })
            .collect()
        };
        let own = ("CARGO_TARGET_DIR".to_owned(), "base-target".to_owned());
        let stripped = [
            ("CARGO_PROFILE_TEST_DEBUG".to_owned(), "none".to_owned()),
            (
                "CARGO_PROFILE_TEST_SPLIT_DEBUGINFO".to_owned(),
                "off".to_owned(),
            ),
            ("CARGO_PROFILE_TEST_STRIP".to_owned(), "symbols".to_owned()),
            own.clone(),
        ];
        for subcommand in ["test", "nextest"] {
            assert_eq!(set(subcommand, true), stripped, "{subcommand}");
            assert_eq!(
                set(subcommand, false),
                std::slice::from_ref(&own),
                "{subcommand}"
            );
        }
        assert_eq!(set("metadata", true), [own]);
    }
}
