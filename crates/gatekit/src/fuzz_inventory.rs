//! Checked source inventory and full M4 smoke, independent of changed-crate filtering.
use crate::{read, step::Step};
use std::{
    collections::{BTreeMap, BTreeSet},
    os::unix::process::CommandExt as _,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};
// Remove line and nested block comments, and blank string contents, before discovery and anchor
// matching, so a literal such as "fn try_from" or "decode(" never counts as code.
/// A string literal's character as code sees it: a space, keeping line breaks.
const fn blank(c: char) -> char {
    if c == '\n' { '\n' } else { ' ' }
}

fn code(source: &str) -> String {
    let mut out = String::new();
    let mut chars = source.chars().peekable();
    let (mut block, mut line, mut string, mut escape) = (0_u32, false, false, false);
    let mut raw = None;
    while let Some(c) = chars.next() {
        if line {
            if c == '\n' {
                line = false;
                out.push(c);
            }
        } else if block > 0 {
            if c == '/' && chars.peek() == Some(&'*') {
                chars.next();
                block += 1;
            } else if c == '*' && chars.peek() == Some(&'/') {
                chars.next();
                block -= 1;
            }
        } else if let Some(hashes) = raw {
            let mut end = chars.clone();
            if c == '"' && (0..hashes).all(|_| end.next() == Some('#')) {
                out.push(c);
                out.extend(chars.by_ref().take(hashes));
                raw = None;
            } else {
                out.push(blank(c));
            }
        } else if string {
            if escape {
                escape = false;
                out.push(blank(c));
            } else if c == '\\' {
                escape = true;
                out.push(blank(c));
            } else if c == '"' {
                string = false;
                out.push(c);
            } else {
                out.push(blank(c));
            }
        } else if c == '/' && chars.peek() == Some(&'/') {
            chars.next();
            line = true;
            out.push(' ');
        } else if c == '/' && chars.peek() == Some(&'*') {
            chars.next();
            block = 1;
            out.push(' ');
        } else if c == 'r' {
            out.push(c);
            let hashes = chars.clone().take_while(|c| *c == '#').count();
            if chars.clone().nth(hashes) == Some('"') {
                out.extend(chars.by_ref().take(hashes + 1));
                raw = Some(hashes);
            }
        } else if c == '\'' {
            out.push(c);
            let mut literal = chars.clone();
            let width = if literal.next() == Some('\\') {
                literal.next(); // Escaped quote/backslash, or the start of a hex/unicode escape.
                2 + literal.take_while(|c| *c != '\'').count()
            } else {
                1
            };
            // Lifetimes have no closing quote after one scalar.
            if chars.clone().nth(width) == Some('\'') {
                out.extend(chars.by_ref().take(width + 1));
            }
        } else {
            string = c == '"';
            out.push(c);
        }
    }
    out
}
/// True when `code` calls `anchor` as written, not as the tail of a longer name: a bare `decode(`
/// anchor must not match `SegmentIds::decode(` or `try_decode(`. A path anchor such as
/// `KeyRecord::from_bytes(` may follow a module prefix (`auth::KeyRecord::from_bytes(`).
fn calls(code: &str, anchor: &str) -> bool {
    let path = anchor.contains("::");
    code.match_indices(anchor).any(|(at, _)| {
        // `match_indices` yields char boundaries, so `get` always succeeds here.
        code.get(..at)
            .and_then(|before| before.chars().next_back())
            .is_none_or(|c| !(c.is_alphanumeric() || c == '_' || (c == ':' && !path)))
    })
}

/// True when `code` declares `fn name` as a whole identifier, not the head of a longer name.
fn declares(code: &str, name: &str) -> bool {
    let declaration = format!("fn {name}");
    code.match_indices(&declaration).any(|(at, _)| {
        let before = code.get(..at).and_then(|b| b.chars().next_back());
        let after = code
            .get(at + declaration.len()..)
            .and_then(|a| a.chars().next());
        before.is_none_or(|c| !(c.is_alphanumeric() || c == '_'))
            && after.is_none_or(|c| !(c.is_alphanumeric() || c == '_'))
    })
}

/// The function name in a `path::name#occurrence` inventory key.
fn key_name(key: &str) -> Result<&str, &'static str> {
    key.rsplit_once("::")
        .and_then(|(_, f)| f.split_once('#'))
        .map(|(name, _)| name)
        .ok_or("invalid decoder key")
}

/// Every inventory file merged in file-name order.
#[derive(Debug, Default)]
pub struct Inventory {
    /// Registered seed file by target.
    pub seeds: BTreeMap<String, String>,
    /// Source paths mapped to a comma-separated target list.
    pub exercises: BTreeMap<String, String>,
    /// Decoder rows mapped to `<target>|<call>` or `na|<reason>`.
    pub coverage: BTreeMap<String, String>,
    /// Decoder rows checked by hand, in the same value form as `coverage`.
    pub manual_coverage: BTreeMap<String, String>,
    /// Rows tied to no target.
    pub not_applicable: BTreeMap<String, String>,
}

impl Inventory {
    /// Adds another file's rows: `[exercises]` target lists join with a comma, every other row
    /// replaces a row with the same key.
    pub fn absorb(&mut self, other: Self) {
        for (key, value) in other.exercises {
            self.exercises
                .entry(key)
                .and_modify(|existing| {
                    existing.push(',');
                    existing.push_str(&value);
                })
                .or_insert(value);
        }
        self.seeds.extend(other.seeds);
        self.coverage.extend(other.coverage);
        self.manual_coverage.extend(other.manual_coverage);
        self.not_applicable.extend(other.not_applicable);
    }

    fn is_empty(&self) -> bool {
        self.seeds.is_empty()
            && self.exercises.is_empty()
            && self.coverage.is_empty()
            && self.manual_coverage.is_empty()
            && self.not_applicable.is_empty()
    }
}

/// Parses one inventory file's text, refusing unknown tables and non-string values and naming
/// `file` in every error.
///
/// # Errors
/// Returns the file name and the unknown table, non-string value or TOML error.
pub fn parse_inventory(file: &str, text: &str) -> Result<Inventory, String> {
    let table = crate::parse_table(file, text)?;
    let mut inventory = Inventory::default();
    for (section, value) in table {
        let target = match section.as_str() {
            "seeds" => &mut inventory.seeds,
            "exercises" => &mut inventory.exercises,
            "coverage" => &mut inventory.coverage,
            "manual_coverage" => &mut inventory.manual_coverage,
            "not_applicable" => &mut inventory.not_applicable,
            _ => return Err(format!("{file}: unknown field `{section}`")),
        };
        let toml::Value::Table(rows) = value else {
            return Err(format!("{file}: {section} must be a table"));
        };
        for (key, value) in rows {
            let toml::Value::String(text) = value else {
                return Err(format!("{file}: {section}.{key} must be a string"));
            };
            target.insert(key, text);
        }
    }
    Ok(inventory)
}

/// The target an inventory row is tied to, or `None` when it belongs to no target.
fn tied_target<'a>(section: &str, key: &'a str, value: &'a str) -> Option<&'a str> {
    match section {
        "seeds" => Some(key),
        "exercises" => Some(value),
        "coverage" | "manual_coverage" => value.split_once('|').map(|(target, _)| target),
        _ => None,
    }
}

/// Merges one section after refusing a row in another target's file and a repeated key.
fn merge_rows(
    file: &str,
    stem: &str,
    section: &str,
    rows: &BTreeMap<String, String>,
    merged: &mut BTreeMap<String, String>,
    seen: &mut BTreeSet<(String, String)>,
) -> Result<(), String> {
    for (key, value) in rows {
        if let Some(target) = tied_target(section, key, value)
            && target != "na"
            && target != stem
        {
            return Err(format!(
                "{file} [{section}]: {key} names target {target}; move the row to {INVENTORY_DIR}/{target}.toml"
            ));
        }
        let id = if section == "exercises" {
            format!("{key}={value}")
        } else {
            key.clone()
        };
        if !seen.insert((section.to_owned(), id)) {
            return Err(format!(
                "{file} [{section}]: {key} is repeated in another inventory file"
            ));
        }
        if section == "exercises" {
            merged
                .entry(key.clone())
                .and_modify(|existing| {
                    existing.push(',');
                    existing.push_str(value);
                })
                .or_insert_with(|| value.clone());
        } else {
            merged.insert(key.clone(), value.clone());
        }
    }
    Ok(())
}

/// Requires the `[coverage]` row that a `covered through X; exercised by T` exclusion names:
/// anchored on `X(` and registered to target T.
fn check_chain(rows: &BTreeMap<String, &str>, entry: &str, reason: &str) -> Result<(), String> {
    let Some((_, chain)) = reason.split_once("covered through ") else {
        return Ok(());
    };
    let (through, target) = chain
        .split_once("; exercised by ")
        .ok_or_else(|| format!("{entry}: covered through row lacks `; exercised by <target>`"))?;
    // Every target named before the trailing note, e.g. "token_parser, no direct fuzz-target call".
    let targets: Vec<&str> = target
        .split(',')
        .map(str::trim)
        .take_while(|t| !t.is_empty() && t.chars().all(|c| c.is_alphanumeric() || c == '_'))
        .collect();
    let anchored = |target: &str| {
        rows.values().any(|value| {
            value.split_once('|').is_some_and(|(row_target, anchor)| {
                row_target == target
                    && anchor.trim().strip_suffix('(').is_some_and(|call| {
                        call == through || call.ends_with(&format!("::{through}"))
                    })
            })
        })
    };
    if !targets.is_empty() && targets.iter().all(|t| anchored(t)) {
        Ok(())
    } else {
        Err(format!(
            "{entry}: covered through {through}; exercised by {target} needs a [coverage] row anchored on `{through}(` for target {target}"
        ))
    }
}

/// `source` without its `#[cfg(test)] mod tests { ... }` blocks, matched by braces. Code before
/// and after the block stays, so a decoder placed after an inline test module is still found.
/// `source` must already be through [`code`], so comments and strings hold no braces.
fn strip_test_module(source: &str) -> String {
    const ATTRIBUTE: &str = "#[cfg(test)]";
    let mut out = String::new();
    let mut rest = source;
    while let Some(at) = rest.find(ATTRIBUTE) {
        let (before, tail) = rest.split_at(at);
        let after = tail.get(ATTRIBUTE.len()..).unwrap_or_default();
        let body = skip_attributes(after);
        let Some(block) = body
            .strip_prefix("mod tests")
            .map(str::trim_start)
            .and_then(|b| b.strip_prefix('{'))
        else {
            out.push_str(before);
            out.push_str(ATTRIBUTE);
            rest = after;
            continue;
        };
        out.push_str(before);
        rest = skip_block(block);
    }
    out.push_str(rest);
    out
}

/// `text` after any leading whitespace and further `#[...]` attributes.
fn skip_attributes(mut text: &str) -> &str {
    loop {
        text = text.trim_start();
        let Some(inner) = text.strip_prefix("#[") else {
            return text;
        };
        let mut depth = 1_usize;
        let end = inner.char_indices().find(|(_, c)| {
            match c {
                '[' => depth += 1,
                ']' => depth -= 1,
                _ => {}
            }
            depth == 0
        });
        text = end.map_or("", |(i, _)| inner.get(i + 1..).unwrap_or_default());
    }
}

/// The text after the `}` that closes a block whose `{` was just consumed. A brace character
/// literal does not count.
fn skip_block(text: &str) -> &str {
    let mut depth = 1_usize;
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        match c {
            '\'' => {
                // `'{'` and `'}'` are one scalar between quotes; lifetimes have no closing quote.
                let mut ahead = chars.clone();
                if ahead.next().is_some() && ahead.next().is_some_and(|(_, q)| q == '\'') {
                    chars.next();
                    chars.next();
                }
            }
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return text.get(i + 1..).unwrap_or_default();
                }
            }
            _ => {}
        }
    }
    ""
}

/// The source directories whose decode, parse and verify functions count as decoders even when
/// private, because their public entry points delegate to them: `[fuzz] delegated` in the
/// workspace manifest (`.config/xtask.toml`). No manifest or no table names none.
fn delegated(root: &Path) -> Result<Vec<String>, String> {
    Ok(fuzz_list(root, "delegated")?.unwrap_or_default())
}

/// The workspace manifest's `[fuzz] <key>` list of strings, or `None` when the manifest, the
/// table or the key is absent.
fn fuzz_list(root: &Path, key: &str) -> Result<Option<Vec<String>>, String> {
    let file = ".config/xtask.toml";
    let Ok(text) = std::fs::read_to_string(root.join(file)) else {
        return Ok(None);
    };
    let table = crate::parse_table(file, &text)?;
    let Some(list) = table.get("fuzz").and_then(|fuzz| fuzz.get(key)) else {
        return Ok(None);
    };
    list.as_array()
        .ok_or_else(|| format!("{file}: fuzz.{key} must be an array of strings"))?
        .iter()
        .map(|item| {
            item.as_str()
                .map(str::to_owned)
                .ok_or_else(|| format!("{file}: fuzz.{key} holds a non-string"))
        })
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
}

fn discover(root: &Path, dir: &Path, found: &mut BTreeSet<String>) -> Result<(), String> {
    let delegated_dirs = delegated(root)?;
    for entry in std::fs::read_dir(root.join(dir)).map_err(|e| e.to_string())? {
        let path = dir.join(entry.map_err(|e| e.to_string())?.file_name());
        if root.join(&path).is_dir() {
            discover(root, &path, found)?;
        } else if path.extension().is_some_and(|e| e == "rs")
            && !path
                .file_stem()
                .is_some_and(|stem| stem.to_string_lossy().ends_with("_tests"))
        {
            let source = strip_test_module(&code(&read(root, &path.to_string_lossy())?));
            let source = source.as_str();
            let mut counts = BTreeMap::<&str, usize>::new();
            let mut chunks = source.split("fn ");
            let mut prefix = chunks.next().unwrap_or_default();
            for tail in chunks {
                let name = tail.split(['(', '<']).next().unwrap_or_default().trim();
                let signature = tail.split('{').next().unwrap_or_default();
                let parameters = signature.split("->").next().unwrap_or_default();
                let parameters: String =
                    parameters.chars().filter(|c| !c.is_whitespace()).collect();
                let public = prefix
                    .lines()
                    .last()
                    .unwrap_or_default()
                    .trim()
                    .starts_with("pub");
                let delegated = delegated_dirs.iter().any(|dir| path.starts_with(dir))
                    && (name.starts_with("decode")
                        || name.starts_with("parse")
                        || name.starts_with("verify")
                        || [
                            "from_bytes",
                            "from_slice",
                            "table_range",
                            "check_binding",
                            "validate_directory_references",
                        ]
                        .contains(&name));
                if delegated
                    || public
                        && [
                            "[u8]",
                            "Bytes",
                            "RangeParts",
                            "SectionTable",
                            "RangeDirectory",
                        ]
                        .iter()
                        .any(|ty| parameters.contains(ty))
                {
                    let count = counts.entry(name).or_default();
                    *count += 1;
                    found.insert(format!("{}::{name}#{count}", path.display()));
                }
                prefix = tail;
            }
        }
    }
    Ok(())
}
/// The source files each inventory row ties to a fuzz target: the path of every `[coverage]` and
/// `[manual_coverage]` key that names a target (a file whose rows are all `na` is listed with no
/// target), plus the explicit `[exercises]` rows (`path = "target,target"`) for files such as
/// `container.rs` that decoders reach without a direct call.
#[must_use]
pub fn exercised(inventory: &Inventory) -> BTreeMap<String, BTreeSet<String>> {
    let mut map: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (key, value) in inventory.coverage.iter().chain(&inventory.manual_coverage) {
        let Some((path, _)) = key.rsplit_once("::") else {
            continue;
        };
        let targets = map.entry(path.to_owned()).or_default();
        if let Some((target, _)) = value.split_once('|')
            && target != "na"
        {
            targets.insert(target.to_owned());
        }
    }
    for (key, value) in &inventory.exercises {
        map.entry(key.to_owned()).or_default().extend(
            value
                .split(',')
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_owned),
        );
    }
    map
}

/// The registered `targets` a batch that changed `changed` must fuzz (#1644).
///
/// - A fuzz target file (`fuzz/fuzz_targets/<t>.rs`), its corpus (`fuzz/corpus/<t>/`) or its
///   dictionary (`fuzz/<t>.dict`) selects that target.
/// - Any other file under `fuzz/` (fixtures, manifest, inventory) selects every target.
/// - A file named by [`exercised`] selects the targets listed for it.
/// - A source file (`src/`, `Cargo.toml`, `build.rs`) of a crate in `crate_dirs` that the
///   inventory does not name selects every target, so a new decoder file never goes unfuzzed.
/// - Anything else (tests, benches, docs, other crates) selects nothing.
#[must_use]
pub fn select(
    inventory: &Inventory,
    targets: &[String],
    changed: &[PathBuf],
    crate_dirs: &[String],
) -> BTreeSet<String> {
    let map = exercised(inventory);
    let all = || targets.iter().cloned().collect::<BTreeSet<_>>();
    let mut chosen = BTreeSet::new();
    for path in changed {
        let Some(text) = path.to_str() else {
            return all();
        };
        if let Some(rest) = text.strip_prefix("fuzz/") {
            let name = rest
                .strip_prefix("fuzz_targets/")
                .and_then(|f| f.strip_suffix(".rs"))
                .or_else(|| rest.strip_prefix("corpus/")?.split('/').next())
                .or_else(|| rest.strip_suffix(".dict"));
            match name.filter(|n| targets.iter().any(|t| t == n)) {
                Some(target) => {
                    chosen.insert(target.to_owned());
                }
                None => return all(),
            }
        } else if let Some(listed) = map.get(text) {
            chosen.extend(listed.iter().filter(|t| targets.contains(t)).cloned());
        } else if crate_dirs.iter().any(|dir| {
            path.strip_prefix(dir).is_ok_and(|rest| {
                rest.starts_with("src")
                    || rest == Path::new("Cargo.toml")
                    || rest == Path::new("build.rs")
            })
        }) {
            return all();
        }
    }
    chosen
}

/// The directory of per-target inventory files, relative to the root.
pub const INVENTORY_DIR: &str = "fuzz/inventory";

/// The file stem for rows tied to no target (`na|reason` rows and `[not_applicable]`).
const UNTIED_STEM: &str = "na";

/// Every `fuzz/inventory/<name>.toml`, merged in file-name order (#3141). A target's rows live in
/// its own file, so a branch that adds a target adds one file and edits no shared list; `na.toml`
/// holds the rows tied to no target. A row that names a target must sit in that target's file, a
/// seed or `[exercises]` row must name the file's own target, and a key may not repeat across
/// files.
///
/// # Errors
/// Returns the file and row that break the layout, or a read failure.
pub fn load_inventory(root: &Path) -> Result<Inventory, String> {
    let dir = root.join(INVENTORY_DIR);
    let mut names = Vec::new();
    for entry in std::fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))? {
        let path = entry.map_err(|e| e.to_string())?.path();
        if path.extension().is_some_and(|x| x == "toml")
            && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
        {
            names.push(stem.to_owned());
        }
    }
    names.sort();
    let mut merged = Inventory::default();
    let mut seen = BTreeSet::new();
    for stem in &names {
        let file = format!("{INVENTORY_DIR}/{stem}.toml");
        let entries = parse_inventory(&file, &read(root, &file)?)?;
        if stem != UNTIED_STEM && entries.seeds.is_empty() {
            return Err(format!("{file}: no [seeds] row for {stem}"));
        }
        merge_rows(
            &file,
            stem,
            "seeds",
            &entries.seeds,
            &mut merged.seeds,
            &mut seen,
        )?;
        merge_rows(
            &file,
            stem,
            "exercises",
            &entries.exercises,
            &mut merged.exercises,
            &mut seen,
        )?;
        merge_rows(
            &file,
            stem,
            "coverage",
            &entries.coverage,
            &mut merged.coverage,
            &mut seen,
        )?;
        merge_rows(
            &file,
            stem,
            "manual_coverage",
            &entries.manual_coverage,
            &mut merged.manual_coverage,
            &mut seen,
        )?;
        merge_rows(
            &file,
            stem,
            "not_applicable",
            &entries.not_applicable,
            &mut merged.not_applicable,
            &mut seen,
        )?;
    }
    if merged.is_empty() {
        return Err(format!("{INVENTORY_DIR}: no inventory files"));
    }
    Ok(merged)
}

/// The note that heads the generated `[[bin]]` blocks of `fuzz/Cargo.toml`.
const BIN_NOTE: &str = "# The [[bin]] blocks below are generated from fuzz/fuzz_targets/*.rs by `cargo xtask fuzz sync`;\n# `check pr` refuses a stale copy.";

/// The `[[bin]].name` values in a parsed `fuzz/Cargo.toml` table, in manifest order.
///
/// # Errors
/// Returns a message naming `fuzz/Cargo.toml` when `bin` is not an array of tables or an entry
/// has a missing or non-string `name`.
pub fn bin_names_from_table(table: &toml::Table) -> Result<Vec<String>, String> {
    let Some(value) = table.get("bin") else {
        return Ok(Vec::new());
    };
    let bins = value.as_array().ok_or_else(|| {
        format!(
            "fuzz/Cargo.toml: bin must be an array of tables, got {}",
            value.type_str()
        )
    })?;
    let mut names = Vec::with_capacity(bins.len());
    for item in bins {
        let bin = item.as_table().ok_or_else(|| {
            format!(
                "fuzz/Cargo.toml: bin entry must be a table, got {}",
                item.type_str()
            )
        })?;
        let name = match bin.get("name") {
            None => return Err("fuzz/Cargo.toml: [[bin]] entry has no name".to_owned()),
            Some(value) => value.as_str().ok_or_else(|| {
                format!(
                    "fuzz/Cargo.toml: bin.name must be a string, got {}",
                    value.type_str()
                )
            })?,
        };
        names.push(name.to_owned());
    }
    Ok(names)
}

/// The `[[bin]].name` values of `fuzz/Cargo.toml`, refusing a missing or non-string name.
///
/// # Errors
/// Returns a message naming `fuzz/Cargo.toml` when the manifest does not parse or its `[[bin]]`
/// entries are malformed.
pub fn bin_names(text: &str) -> Result<BTreeSet<String>, String> {
    let table = crate::parse_table("fuzz/Cargo.toml", text)?;
    Ok(bin_names_from_table(&table)?.into_iter().collect())
}

/// The stems of `fuzz/fuzz_targets/*.rs`, sorted.
fn target_stems(root: &Path) -> Result<BTreeSet<String>, String> {
    let dir = root.join("fuzz/fuzz_targets");
    let mut files = BTreeSet::new();
    for entry in std::fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))? {
        let path = entry.map_err(|e| e.to_string())?.path();
        if path.extension().is_some_and(|x| x == "rs")
            && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
        {
            files.insert(stem.to_owned());
        }
    }
    Ok(files)
}

/// `fuzz/Cargo.toml` as `cargo xtask fuzz sync` writes it: everything before the first `[[bin]]`
/// (less the generated note), then one block per target file in name order.
fn synced_manifest(root: &Path) -> Result<String, String> {
    let text = read(root, "fuzz/Cargo.toml")?;
    let head = text
        .split_once("\n[[bin]]\n")
        .map_or(text.as_str(), |(h, _)| h);
    let head = head
        .trim_end()
        .strip_suffix(BIN_NOTE)
        .unwrap_or(head)
        .trim_end();
    let blocks: Vec<String> = target_stems(root)?
        .iter()
        .map(|t| {
            format!(
                "[[bin]]\nname = \"{t}\"\npath = \"fuzz_targets/{t}.rs\"\ntest = false\ndoc = false\nbench = false\nrequired-features = [\"{FUZZ_FEATURE}\"]\n"
            )
        })
        .collect();
    Ok(format!("{head}\n\n{BIN_NOTE}\n{}", blocks.join("\n")))
}

/// Rewrites the `[[bin]]` blocks of `fuzz/Cargo.toml` from `fuzz/fuzz_targets/*.rs`. Returns
/// true when the file changed.
///
/// # Errors
/// Returns a read or write failure.
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous CLI driver rewrites one manifest"
)]
pub fn sync(root: &Path) -> Result<bool, String> {
    let fresh = synced_manifest(root)?;
    let path = root.join("fuzz/Cargo.toml");
    if std::fs::read_to_string(&path).is_ok_and(|now| now == fresh) {
        return Ok(false);
    }
    std::fs::write(&path, fresh).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(true)
}

/// The freshness problem of the `[[bin]]` blocks, or none when they match the target files (or
/// the tree has no fuzz crate).
///
/// # Errors
/// Returns a read failure.
pub fn bins_problem(root: &Path) -> Result<Option<String>, String> {
    if !root.join("fuzz/Cargo.toml").is_file() {
        return Ok(None);
    }
    Ok((synced_manifest(root)? != read(root, "fuzz/Cargo.toml")?).then(|| {
        "fuzz/Cargo.toml [[bin]] blocks do not match fuzz/fuzz_targets/*.rs; run `cargo xtask fuzz sync`"
            .to_owned()
    }))
}

/// Validates source mappings, call-site anchors, registered targets and required seed files.
///
/// # Errors
/// Returns the missing or stale inventory obligation before scheduling any fuzz work.
pub fn plan(root: &Path) -> Result<Vec<Step>, String> {
    let inventory = load_inventory(root)?;
    let mut found = BTreeSet::new();
    for entry in std::fs::read_dir(root.join("crates")).map_err(|e| e.to_string())? {
        let dir = Path::new("crates").join(entry.map_err(|e| e.to_string())?.file_name());
        if root.join(&dir).join("Cargo.toml").is_file() && root.join(&dir).join("src").is_dir() {
            discover(root, &dir.join("src"), &mut found)?;
        }
    }
    let rows: BTreeMap<_, _> = inventory
        .coverage
        .iter()
        .map(|(key, value)| (key.clone(), value.as_str()))
        .collect();
    let mapped: BTreeSet<_> = rows.keys().cloned().collect();
    if found != mapped {
        return Err(format!(
            "decoder inventory mismatch: {:?}; add a row under [coverage] in fuzz/inventory/na.toml, or in the file of the target that calls it:\n{}\nor use \"<target>|<function>(\" for a direct call; stale rows name removed or renumbered functions",
            found.symmetric_difference(&mapped).collect::<Vec<_>>(),
            found
                .difference(&mapped)
                .map(|key| format!("\"{key}\" = \"na|explain why this is not a byte decoder\""))
                .collect::<Vec<_>>()
                .join("\n")
        ));
    }
    let targets = bin_names(&read(root, "fuzz/Cargo.toml")?)?;
    let seeds = &inventory.seeds;
    if targets.is_empty() || targets != seeds.keys().cloned().collect() {
        return Err("target/seed inventory mismatch".to_owned());
    }
    for entry in inventory.manual_coverage.keys() {
        let (path, _) = entry.rsplit_once("::").ok_or("invalid decoder key")?;
        let name = key_name(entry)?;
        let source = read(root, path)
            .map_err(|e| format!("manual_coverage key {entry} names no readable file: {e}"))?;
        if !declares(&code(&source), name) {
            return Err(format!("manual_coverage key {entry} names no `fn {name}`"));
        }
    }
    for (entry, value) in inventory.coverage.iter().chain(&inventory.manual_coverage) {
        let (target, call) = value.split_once('|').ok_or("invalid coverage row")?;
        if target == "na" {
            if call.trim().is_empty() {
                return Err("empty exclusion".to_owned());
            }
            continue;
        }
        if !targets.contains(target) {
            return Err(format!("unregistered target {target}: {entry}"));
        }
        let anchor = call.trim();
        if anchor.is_empty() {
            return Err("empty call path".to_owned());
        }
        let name = key_name(entry)?;
        if anchor
            .strip_suffix('(')
            .and_then(|call| call.rsplit([':', '.']).next())
            != Some(name)
            || !calls(
                &code(&read(root, &format!("fuzz/fuzz_targets/{target}.rs"))?),
                anchor,
            )
        {
            return Err(format!("missing decoder call {entry}"));
        }
    }
    for (entry, value) in inventory.coverage.iter().chain(&inventory.manual_coverage) {
        if let Some(("na", reason)) = value.split_once('|') {
            check_chain(&rows, entry, reason)?;
        }
    }
    if let Some(problem) = bins_problem(root)? {
        return Err(problem);
    }
    let nightly = read(root, ".config/nightly-toolchain")?;
    let heavy = memory_heavy(root)?;
    targets
        .into_iter()
        .map(|target| {
            let seed = seeds.get(&target).ok_or("missing seed mapping")?;
            let path = root.join(format!("fuzz/corpus/{target}/{seed}"));
            if !path.is_file() || path.metadata().map_err(|e| e.to_string())?.len() == 0 {
                return Err(format!("missing seed fuzz/corpus/{target}/{seed}"));
            }
            let mut args: Vec<String> = format!("+{} fuzz run {target} {SCRATCH_PREFIX}{}/{target} fuzz/corpus/{target} --features {FUZZ_FEATURE} -- -max_total_time=60 -max_len=1048576 {} -timeout=10", nightly.trim(), std::process::id(), memory_limits(&heavy, &target)).split_whitespace().map(str::to_owned).collect();
            if root.join(format!("fuzz/{target}.dict")).is_file() {
                args.push(format!("-dict=fuzz/{target}.dict"));
            }
            Ok(Step {
                name: "fuzz",
                args,
                target: Some(target.clone()),
                rustdocflags: false,
                program: None,
            })
        })
        .collect()
}
/// The memory-heavy targets when the manifest names none. A target whose RSS climbs steadily in
/// a long `ASan` run (allocator quarantine, while the live heap stays small) belongs in the
/// manifest's list: it gets a higher RSS limit and, to keep catching a decoder that sizes a buffer
/// from an untrusted count, a 64 MB single-allocation limit (#1635).
const MEMORY_HEAVY_TARGETS: [&str; 0] = [];

/// The memory-heavy targets: the manifest's `[fuzz] memory_heavy`, else
/// [`MEMORY_HEAVY_TARGETS`].
fn memory_heavy(root: &Path) -> Result<Vec<String>, String> {
    Ok(fuzz_list(root, "memory_heavy")?
        .unwrap_or_else(|| MEMORY_HEAVY_TARGETS.map(str::to_owned).to_vec()))
}

/// The libFuzzer memory limits for `target`: 2,048 MB of RSS, and for a target in `heavy`
/// 4,096 MB of RSS plus the 64 MB single-allocation limit.
fn memory_limits(heavy: &[String], target: &str) -> &'static str {
    if heavy.iter().any(|h| h == target) {
        "-rss_limit_mb=4096 -malloc_limit_mb=64"
    } else {
        "-rss_limit_mb=2048"
    }
}

/// What a completed full smoke covered.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SmokeReport {
    /// Targets that ran to completion, with wall seconds each.
    pub targets: Vec<(String, u64)>,
}

/// Runs every validated target; any crash, timeout, missing tool or skipped row fails.
///
/// # Errors
/// Returns a diagnostic on planning, execution or scratch cleanup failure.
pub fn smoke(root: &Path) -> Result<(), String> {
    smoke_report(root).map(drop)
}

/// Runs the full smoke like [`smoke`] and reports each completed target with its wall seconds.
///
/// # Errors
/// Returns a diagnostic on planning, execution or scratch cleanup failure.
pub fn smoke_report(root: &Path) -> Result<SmokeReport, String> {
    let steps = plan(root)?;
    let mut report = SmokeReport::default();
    let scratch = pid_scratch(root);
    let result = (|| {
        let nightly = read(root, ".config/nightly-toolchain")?;
        run_bounded(
            fuzz_cargo(root).args([
                &format!("+{}", nightly.trim()),
                "fuzz",
                "build",
                "--features",
                FUZZ_FEATURE,
            ]),
            "build",
            FUZZ_BUILD_DEADLINE,
        )?;
        for step in &steps {
            let target = step.target.as_deref().ok_or("missing target")?;
            let start = Instant::now();
            run_planned(root, step)?;
            report
                .targets
                .push((target.to_owned(), start.elapsed().as_secs()));
        }
        Ok(())
    })();
    if scratch.exists() {
        std::fs::remove_dir_all(scratch).map_err(|e| e.to_string())?;
    }
    result.map(|()| report)
}

/// Where `plan` puts this run's scratch corpora, relative to the root.
const SCRATCH_PREFIX: &str = "target/xtask/fuzz-full/";

/// The per-run scratch directory `plan` names: `target/xtask/fuzz-full/<pid>`.
fn pid_scratch(root: &Path) -> PathBuf {
    root.join(SCRATCH_PREFIX)
        .join(std::process::id().to_string())
}

/// Runs one planned target in its scratch corpus under the smoke's 90 second deadline.
fn run_planned(root: &Path, step: &Step) -> Result<(), String> {
    let dir = step.args.get(4).ok_or("missing scratch argument")?;
    std::fs::create_dir_all(root.join(dir)).map_err(|e| e.to_string())?;
    let target = step.target.as_deref().ok_or("missing target")?;
    run_bounded(
        fuzz_cargo(root).args(&step.args),
        target,
        run_deadline(step),
    )
}

/// The wall deadline for one planned run: its `-max_total_time` plus a 30 second margin, which
/// is the smoke's 90 seconds for the default 60.
fn run_deadline(step: &Step) -> Duration {
    let seconds = step
        .args
        .iter()
        .find_map(|a| a.strip_prefix("-max_total_time=")?.parse::<u64>().ok())
        .unwrap_or(60);
    Duration::from_secs(seconds.saturating_add(30))
}

/// Runs the named targets for `seconds` each through the same build, limits, scratch corpus and
/// cleanup as the smoke, one after another, for a soak longer than the 60 second smoke (#1635).
/// Returns each target with its wall seconds.
///
/// # Errors
/// Returns a diagnostic for an unregistered target, a zero duration, or a failed build or run.
pub fn soak(root: &Path, targets: &[String], seconds: u64) -> Result<Vec<(String, u64)>, String> {
    if targets.is_empty() || seconds == 0 {
        return Err("usage: cargo xtask fuzz-soak <target>... [--seconds N]".to_owned());
    }
    let steps = plan(root)?;
    let mut done = Vec::new();
    for target in targets {
        let mut step = steps
            .iter()
            .find(|s| s.target.as_deref() == Some(target.as_str()))
            .cloned()
            .ok_or_else(|| format!("unregistered fuzz target {target}"))?;
        for arg in &mut step.args {
            if arg.starts_with("-max_total_time=") {
                *arg = format!("-max_total_time={seconds}");
            }
        }
        let start = Instant::now();
        run_target(root, &step)?;
        done.push((target.clone(), start.elapsed().as_secs()));
    }
    Ok(done)
}

/// Builds and runs one target planned by [`plan`] the way the smoke does, then removes its
/// scratch corpus. The build gets the smoke's build deadline, so a cold compile never eats the
/// run's 90 seconds.
///
/// # Errors
/// Returns a diagnostic when the build, the run or the cleanup fails or times out.
pub fn run_target(root: &Path, step: &Step) -> Result<(), String> {
    let toolchain = step.args.first().ok_or("missing toolchain argument")?;
    let target = step.target.as_deref().ok_or("missing target")?;
    let scratch = step.args.get(4).ok_or("missing scratch argument")?;
    // Refuse before the build or any other filesystem change: the cleanup below deletes this
    // path, so a caller must not point it at the checkout or an unrelated directory.
    // A `..` or root component would let a path that starts with the prefix escape it.
    let plain = Path::new(scratch)
        .components()
        .all(|part| matches!(part, std::path::Component::Normal(_)));
    if !scratch.starts_with(SCRATCH_PREFIX) || !plain {
        return Err(format!(
            "refusing scratch outside {SCRATCH_PREFIX}: {scratch}"
        ));
    }
    let result = run_bounded(
        fuzz_cargo(root).args([
            toolchain.as_str(),
            "fuzz",
            "build",
            target,
            "--features",
            FUZZ_FEATURE,
        ]),
        &format!("build {target}"),
        FUZZ_BUILD_DEADLINE,
    )
    .and_then(|()| run_planned(root, step));
    // Remove exactly the planned corpus, never a directory derived from the argument, then the
    // per-run pid directory that `plan` and `smoke_report` also build for this pid.
    for dir in [root.join(scratch), pid_scratch(root)] {
        if dir.exists() {
            std::fs::remove_dir_all(&dir).map_err(|e| e.to_string())?;
        }
    }
    result
}

/// The crate feature that links libFuzzer's C++ runtime. Only the fuzz commands enable it, so a
/// gate build of the fuzz crate never compiles C++ (#3102).
const FUZZ_FEATURE: &str = "libfuzzer";

/// `cargo` for a fuzz build or run. The root release profile (thin LTO, one codegen unit, overflow
/// checks, line tables) would slow these builds toward the build deadline and change what the
/// targets check, so the profile the fuzz crate used before joining the workspace is restored
/// through the environment. Build and run share it, or `cargo fuzz run` would rebuild.
fn fuzz_cargo(root: &Path) -> Command {
    let mut cargo = Command::new("cargo");
    cargo
        .current_dir(root)
        .env("CARGO_PROFILE_RELEASE_LTO", "false")
        .env("CARGO_PROFILE_RELEASE_CODEGEN_UNITS", "16")
        .env("CARGO_PROFILE_RELEASE_OVERFLOW_CHECKS", "false")
        .env("CARGO_PROFILE_RELEASE_DEBUG", "false");
    cargo
}

// One shared build may compile every target from cold; allow 30 minutes before killing its group.
const FUZZ_BUILD_DEADLINE: Duration = Duration::from_mins(30);

#[expect(
    clippy::disallowed_methods,
    clippy::print_stderr,
    reason = "synchronous CLI driver polls bounded process groups and reports elapsed time"
)]
fn run_bounded(command: &mut Command, label: &str, deadline: Duration) -> Result<(), String> {
    let start = Instant::now();
    let mut child = command
        .process_group(0)
        .spawn()
        .map_err(|e| e.to_string())?;
    loop {
        if start.elapsed() >= deadline {
            Command::new("/bin/kill")
                .args(["-KILL", &format!("-{}", child.id())])
                .status()
                .map_err(|e| e.to_string())?;
            child.wait().map_err(|e| e.to_string())?;
            return Err(format!("fuzz {label}: timeout"));
        }
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            eprintln!(
                "fuzz {label}: {status} ({:.3} s)",
                start.elapsed().as_secs_f64()
            );
            return if status.success() {
                Ok(())
            } else {
                Err(format!("fuzz {label}: {status}"))
            };
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A root whose only inventory file is `x.toml` with `text`.
    #[test]
    fn memory_heavy_targets_come_from_the_manifest() {
        let root = crate::tempdir::TempDir::with_prefix("xtask-memory-heavy").unwrap();
        assert_eq!(memory_heavy(root.path()).unwrap(), MEMORY_HEAVY_TARGETS);
        std::fs::create_dir_all(root.path().join(".config")).unwrap();
        std::io::Write::write_all(
            &mut std::fs::File::create(root.path().join(".config/xtask.toml")).unwrap(),
            b"[fuzz]\nmemory_heavy = [\"frame\"]\n",
        )
        .unwrap();
        let heavy = memory_heavy(root.path()).unwrap();
        assert_eq!(heavy, ["frame"]);
        assert_eq!(
            memory_limits(&heavy, "frame"),
            "-rss_limit_mb=4096 -malloc_limit_mb=64"
        );
        assert_eq!(memory_limits(&heavy, "other"), "-rss_limit_mb=2048");
    }

    fn inventory_root(text: &str) -> crate::tempdir::TempDir {
        let root = crate::tempdir::TempDir::with_prefix("xtask-inventory").unwrap();
        let dir = root.path().join(INVENTORY_DIR);
        std::fs::create_dir_all(&dir).unwrap();
        std::io::Write::write_all(
            &mut std::fs::File::create(dir.join("x.toml")).unwrap(),
            text.as_bytes(),
        )
        .unwrap();
        root
    }

    #[test]
    fn an_unknown_inventory_section_names_the_file() {
        let root = inventory_root("[seeds]\nx = \"seed\"\n[bogus]\ny = \"z\"\n");
        let error = load_inventory(root.path()).unwrap_err();
        assert!(error.contains("fuzz/inventory/x.toml"), "{error}");
        assert!(error.contains("bogus"), "{error}");
    }

    #[test]
    fn a_non_string_inventory_value_names_the_key() {
        let root =
            inventory_root("[seeds]\nx = \"seed\"\n[coverage]\n\"crates/x/src/lib.rs::f#1\" = 1\n");
        let error = load_inventory(root.path()).unwrap_err();
        assert!(error.contains("fuzz/inventory/x.toml"), "{error}");
        assert!(error.contains("crates/x/src/lib.rs::f#1"), "{error}");
    }

    #[test]
    fn a_bare_inventory_value_is_not_skipped() {
        let root = inventory_root("[seeds]\nx = \n");
        let error = load_inventory(root.path()).unwrap_err();
        assert!(error.contains("fuzz/inventory/x.toml"), "{error}");
    }

    #[test]
    fn bin_names_refuses_malformed_bin_entries() {
        assert_eq!(
            bin_names("[[bin]]\nname = \"alpha\"\n").unwrap(),
            BTreeSet::from(["alpha".to_owned()])
        );
        for (manifest, want) in [
            ("bin = 3\n", "bin must be an array of tables, got integer"),
            ("bin = [3]\n", "bin entry must be a table, got integer"),
            ("[[bin]]\npath = \"x.rs\"\n", "[[bin]] entry has no name"),
            (
                "[[bin]]\nname = 3\n",
                "bin.name must be a string, got integer",
            ),
        ] {
            let error = bin_names(manifest).unwrap_err();
            assert!(
                error.contains("fuzz/Cargo.toml") && error.contains(want),
                "{manifest}: {error}"
            );
        }
    }

    #[test]
    fn string_contents_never_count_as_code() {
        let source = "let a = \"fn try_from\";\nlet b = r#\"decode(\"#;\nfn real() {}";
        let stripped = code(source);
        assert!(!declares(&stripped, "try_from"));
        assert!(!calls(&stripped, "decode("));
        assert!(declares(&stripped, "real"));
        assert_eq!(stripped.lines().count(), source.lines().count());
    }
    #[test]
    fn every_chain_target_needs_an_anchored_row() {
        let rows: BTreeMap<String, &str> = [
            ("a".to_owned(), "token_parser|token::parse("),
            ("b".to_owned(), "container|Container::parse("),
        ]
        .into_iter()
        .collect();
        let one =
            "covered through token::parse; exercised by token_parser, no direct fuzz-target call";
        assert_eq!(check_chain(&rows, "k", one), Ok(()));
        let both = "covered through parse; exercised by token_parser, container";
        assert_eq!(check_chain(&rows, "k", both), Ok(()));
        let second_unanchored = "covered through parse; exercised by token_parser, frame";
        assert!(check_chain(&rows, "k", second_unanchored).is_err());
        let none = "covered through parse; exercised by no direct fuzz-target call";
        assert!(check_chain(&rows, "k", none).is_err());
    }
    #[test]
    fn anchors_match_on_identifier_boundaries() {
        assert!(calls("let x = decode(&bytes);", "decode("));
        assert!(calls("decode(&bytes)", "decode("));
        assert!(calls(
            "let x = Frame::decode_extended(b)",
            "Frame::decode_extended("
        ));
        assert!(calls(
            "auth::KeyRecord::from_bytes(data)",
            "KeyRecord::from_bytes("
        ));
        assert!(!calls(
            "auth::OtherKeyRecord::from_bytes(data)",
            "KeyRecord::from_bytes("
        ));
        assert!(!calls("let x = SegmentIds::decode(&bytes);", "decode("));
        assert!(!calls("let x = try_decode(&bytes);", "decode("));
        assert!(!calls("let x = redecode(&bytes);", "decode("));
    }
    #[test]
    fn discovery_sees_a_decoder_placed_after_the_inline_test_module() {
        let root = crate::tempdir::TempDir::with_prefix("xtask-discover").unwrap();
        let src = root.path().join("crates/fable/src");
        std::fs::create_dir_all(&src).unwrap();
        std::io::Write::write_all(
            &mut std::fs::File::create(src.join("late.rs")).unwrap(),
            b"pub fn first(bytes: &[u8]) {}\n#[cfg(test)]\nmod tests {\n    const C: char = '}';\n    #[test]\n    fn t() { if true { } }\n}\npub fn decode_late(bytes: &[u8]) {}\n",
        )
        .unwrap();
        let mut found = BTreeSet::new();
        discover(root.path(), Path::new("crates/fable/src"), &mut found).unwrap();
        let want =
            ["first", "decode_late"].map(|name| format!("crates/fable/src/late.rs::{name}#1"));
        assert_eq!(found, BTreeSet::from(want));
    }
    #[test]
    fn only_the_cfg_test_module_is_stripped() {
        let kept = "mod tests {}\n#[cfg(test)]\nfn helper() {}\n";
        assert_eq!(strip_test_module(kept), kept);
        let attributed = "a\n#[cfg(test)]\n#[expect(clippy::x)]\nmod tests { fn f() {} }\nb";
        assert_eq!(strip_test_module(attributed), "a\n\nb");
        // An unclosed block drops the rest, as the old split did, rather than keep guessing.
        assert_eq!(strip_test_module("a #[cfg(test)] mod tests { fn f("), "a ");
    }
    /// A minimal tree `plan` accepts: no discovered functions, two targets, one seed each, and a
    /// `[[bin]]` per target. Only `alpha` gets a dictionary.
    fn plan_tree() -> Result<crate::tempdir::TempDir, String> {
        let root = crate::tempdir::TempDir::with_prefix("xtask-plan").map_err(|e| e.to_string())?;
        let write = |relative: &str, text: &str| -> Result<(), String> {
            let path = root.path().join(relative);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            std::io::Write::write_all(
                &mut std::fs::File::create(path).map_err(|e| e.to_string())?,
                text.as_bytes(),
            )
            .map_err(|e| e.to_string())
        };
        write("fuzz/inventory/na.toml", "[coverage]\n")?;
        write("fuzz/Cargo.toml", "[package]\nname = \"fable-fuzz\"\n")?;
        for target in ["alpha", "beta"] {
            write(
                &format!("fuzz/inventory/{target}.toml"),
                &format!("[seeds]\n{target} = \"seed\"\n"),
            )?;
            write(&format!("fuzz/corpus/{target}/seed"), "x")?;
            write(&format!("fuzz/fuzz_targets/{target}.rs"), "")?;
        }
        write("fuzz/alpha.dict", "\"x\"\n")?;
        write(".config/nightly-toolchain", "nightly-test\n")?;
        sync(root.path())?;
        std::fs::create_dir_all(root.path().join("crates")).map_err(|e| e.to_string())?;
        Ok(root)
    }

    #[test]
    fn plan_passes_a_dictionary_only_to_the_target_that_has_one() {
        let root = plan_tree().unwrap();
        let steps = plan(root.path()).unwrap();
        assert_eq!(steps.len(), 2, "{steps:?}");
        for step in &steps {
            let target = step.target.as_deref().unwrap();
            let dicts: Vec<&String> = step
                .args
                .iter()
                .filter(|arg| arg.starts_with("-dict="))
                .collect();
            if target == "alpha" {
                // The dictionary goes last, after every libFuzzer limit.
                assert_eq!(
                    dicts.as_slice(),
                    [&"-dict=fuzz/alpha.dict".to_owned()],
                    "{step:?}"
                );
                assert_eq!(
                    step.args.last().map(String::as_str),
                    Some("-dict=fuzz/alpha.dict")
                );
            } else {
                assert!(dicts.is_empty(), "{step:?}");
            }
        }
    }

    #[test]
    fn run_target_refuses_a_scratch_outside_the_planned_prefix() {
        let root = crate::tempdir::TempDir::with_prefix("xtask-scratch").unwrap();
        std::io::Write::write_all(
            &mut std::fs::File::create(root.path().join("keep")).unwrap(),
            b"x",
        )
        .unwrap();
        for scratch in ["x", "target/xtask/fuzz-full/../../.."] {
            let step = Step {
                name: "fuzz",
                args: ["+nightly-test", "fuzz", "run", "alpha", scratch]
                    .map(str::to_owned)
                    .to_vec(),
                target: Some("alpha".to_owned()),
                rustdocflags: false,
                program: None,
            };
            let error = run_target(root.path(), &step).expect_err(scratch);
            assert!(error.contains("refusing scratch outside"), "{error}");
            assert!(root.path().join("keep").is_file(), "root changed: {error}");
        }
        assert_eq!(
            std::fs::read_dir(root.path()).unwrap().count(),
            1,
            "run_target created a directory under the root"
        );
    }

    #[test]
    fn expired_build_deadline_refuses_even_a_successful_child() {
        let result = run_bounded(
            Command::new("/bin/sh").args(["-c", "exit 0"]),
            "build",
            Duration::ZERO,
        );
        assert_eq!(result, Err("fuzz build: timeout".to_owned()));
    }
}
