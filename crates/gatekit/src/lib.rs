//! Shared gate readers and types for a workspace xtask gates.

#![forbid(unsafe_code)]

pub mod civil;
pub mod container_common;
pub mod fuzz_inventory;
pub mod host_calibration;
pub mod libtest;
pub mod step;
pub mod tempdir;

use std::path::{Path, PathBuf};

/// Finds the workspace root: the nearest ancestor of `start` that holds `rust-toolchain.toml`.
///
/// # Errors
///
/// Returns a message when no ancestor holds the file.
pub fn find_root(start: &Path) -> Result<PathBuf, String> {
    start
        .ancestors()
        .find(|dir| dir.join("rust-toolchain.toml").is_file())
        .map(Path::to_path_buf)
        .ok_or_else(|| format!("no rust-toolchain.toml above {}", start.display()))
}

/// Reads a UTF-8 file under `root`, naming the path in the error.
///
/// # Errors
///
/// Returns a message when the file is missing or not valid UTF-8.
pub fn read(root: &Path, relative: &str) -> Result<String, String> {
    let path = root.join(relative);
    std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))
}

/// Strips a trailing `#` TOML comment outside single- or double-quoted strings.
fn strip_toml_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (index, ch) in line.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '#' => return line.get(..index).unwrap_or(line),
                _ => {}
            }
        }
    }
    line
}

/// The `(section, key)` written at byte `offset` of `text`, when that line holds a key.
///
/// The section is the header text before this line as written (with any trailing comment outside
/// quotes removed), so a quoted key keeps its quotes; the key is unquoted. The parser's message
/// for a duplicate key names no key, and its span points at the key, so this reads the key back
/// from the document.
#[must_use]
pub fn toml_key_at(text: &str, offset: usize) -> Option<(String, String)> {
    let mut offset = offset.min(text.len());
    while offset > 0 && !text.is_char_boundary(offset) {
        offset -= 1;
    }
    let before = text.get(..offset)?;
    let line_start = before.rfind('\n').map_or(0, |at| at + 1);
    let line = text.get(line_start..)?.lines().next()?.trim();
    if line.is_empty() || line.starts_with(['[', '#']) {
        return None;
    }
    let (key, _) = line.split_once('=')?;
    let key = key.trim().trim_matches(['"', '\'']).to_owned();
    let section = text
        .get(..line_start)?
        .lines()
        .rev()
        .find_map(|raw| {
            let header = strip_toml_comment(raw).trim();
            let inner = header
                .strip_prefix("[[")
                .and_then(|s| s.strip_suffix("]]"))
                .or_else(|| header.strip_prefix('[')?.strip_suffix(']'))?;
            Some(inner.trim().to_owned())
        })
        .unwrap_or_default();
    (!key.is_empty()).then_some((section, key))
}

/// Formats a TOML parse error as `<file>: <message>`, naming the key at the error span when the
/// document shows one, so a refusal names the file and the key.
#[must_use]
pub fn toml_error(file: &str, text: &str, error: &toml::de::Error) -> String {
    match error.span().and_then(|span| toml_key_at(text, span.start)) {
        Some((section, key)) if section.is_empty() => {
            format!("{file}: {} at {key}", error.message())
        }
        Some((section, key)) => format!("{file}: {} at {section}.{key}", error.message()),
        None => format!("{file}: {}", error.message()),
    }
}

/// Parses `text` as a TOML table, naming `file` and the key when it does not parse.
///
/// # Errors
///
/// Returns a message naming `file` and, when available, the section and key at the parse error.
pub fn parse_table(file: &str, text: &str) -> Result<toml::Table, String> {
    toml::from_str(text).map_err(|error| toml_error(file, text, &error))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toml_key_at_strips_trailing_comments_outside_quotes() {
        let commented = "[pr] # a trailing comment on a header is legal TOML\ncargo-vet = 5\n";
        let offset = commented.find("cargo-vet").unwrap();
        assert_eq!(
            toml_key_at(commented, offset),
            Some(("pr".to_owned(), "cargo-vet".to_owned()))
        );

        let quoted = "[\"a#b\"] # note\n\"t\" = 1\n";
        let offset = quoted.find("\"t\"").unwrap();
        assert_eq!(
            toml_key_at(quoted, offset),
            Some(("\"a#b\"".to_owned(), "t".to_owned()))
        );

        let single = "['a#b'] # note\n\"t\" = 1\n";
        let offset = single.find("\"t\"").unwrap();
        assert_eq!(
            toml_key_at(single, offset),
            Some(("'a#b'".to_owned(), "t".to_owned()))
        );

        let multibyte = "[s] # café\nk = 1\n";
        let offset = multibyte.find("k = 1").unwrap();
        assert_eq!(
            toml_key_at(multibyte, offset),
            Some(("s".to_owned(), "k".to_owned()))
        );
    }
}
