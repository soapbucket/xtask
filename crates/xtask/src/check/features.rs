//! What lets a gate leave out a per-crate pass that adds nothing (`[gate] per_crate_compile` and
//! `[gate] doctests`).
//!
//! A package's own `build-compile` and `test-compile` passes catch what the unified workspace
//! lint cannot: code that compiles only because another package turned a feature on. When the
//! features Cargo resolves for the package alone equal the ones the lint's build resolves, for
//! every package the build reaches, the lint already checked every target of it with the same
//! configuration, so the passes add nothing. `cargo tree` reports the resolution the build uses.
//!
//! A doctest lives in the documentation of a library's sources: a code fence, or a `doc`
//! attribute, which may include one from a file. A package whose sources hold neither has no
//! doctest to run.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// The features `cargo tree --prefix none --format '{p}|{f}'` reports, by package: each line is
/// `<package id>|<features>`, a repeat ends in ` (*)`, and a package built for the host and the
/// target with different features appears with both sets.
#[must_use]
pub(super) fn parse_tree(text: &str) -> BTreeMap<String, BTreeSet<String>> {
    let mut packages: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for line in text.lines() {
        let line = line.strip_suffix(" (*)").unwrap_or(line);
        if let Some((package, features)) = line.split_once('|') {
            packages
                .entry(package.trim().to_owned())
                .or_default()
                .insert(features.trim().to_owned());
        }
    }
    packages
}

/// Whether a build that resolves `own` differs from the unified build `unified`: some package
/// it reaches has other feature sets there, or none.
#[must_use]
pub(super) fn differs(
    own: &BTreeMap<String, BTreeSet<String>>,
    unified: &BTreeMap<String, BTreeSet<String>>,
) -> bool {
    own.iter()
        .any(|(package, sets)| unified.get(package) != Some(sets))
}

/// Whether Rust source text may hold a doctest: a code fence (```` ``` ```` or `~~~`) or a `doc`
/// attribute, which may include a file or come from `cfg_attr`.
#[must_use]
pub(super) fn may_hold_doctest(source: &str) -> bool {
    [
        "```",
        "~~~",
        "#[doc",
        "#![doc",
        "doc = include",
        "doc=include",
    ]
    .iter()
    .any(|needle| source.contains(needle))
}

/// Whether the library of the crate in `dir` (relative to `root`) may hold a doctest: a `[lib]`
/// whose `path` lies outside `src/`, or a `.rs` file under `src/` that [`may_hold_doctest`].
/// A crate with no `src/` has none.
///
/// # Errors
///
/// Returns a message when the manifest or a source cannot be read.
pub(super) fn crate_may_hold_doctests(root: &Path, dir: &str) -> Result<bool, String> {
    let manifest = root.join(dir).join("Cargo.toml");
    let text =
        std::fs::read_to_string(&manifest).map_err(|e| format!("{}: {e}", manifest.display()))?;
    let table: toml::Table =
        toml::from_str(&text).map_err(|e| format!("{}: {e}", manifest.display()))?;
    let outside = table
        .get("lib")
        .and_then(|lib| lib.get("path"))
        .and_then(toml::Value::as_str)
        .is_some_and(|path| !path.starts_with("src/"));
    if outside {
        return Ok(true);
    }
    sources_may_hold_doctest(&root.join(dir).join("src"))
}

fn sources_may_hold_doctest(dir: &Path) -> Result<bool, String> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    };
    let mut paths: Vec<_> = entries
        .map(|entry| entry.map(|e| e.path()))
        .collect::<Result<_, _>>()
        .map_err(|e| format!("{}: {e}", dir.display()))?;
    paths.sort();
    for path in paths {
        if path.is_dir() {
            if sources_may_hold_doctest(&path)? {
                return Ok(true);
            }
        } else if path.extension().is_some_and(|e| e == "rs") {
            let source =
                std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            if may_hold_doctest(&source) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tree_parse_keeps_every_feature_set_of_a_package() {
        let tree = parse_tree(
            "alpha v0.1.0 (/w/crates/alpha)|extra\nbeta v1.0.0|default,std\n\
             beta v1.0.0|default (*)\nquote v1.0.0 (proc-macro)|\n",
        );
        assert_eq!(
            tree.get("beta v1.0.0"),
            Some(&BTreeSet::from([
                "default".to_owned(),
                "default,std".to_owned()
            ]))
        );
        assert_eq!(
            tree.get("quote v1.0.0 (proc-macro)"),
            Some(&BTreeSet::from([String::new()]))
        );
        let unified = tree;
        let mut own = BTreeMap::new();
        own.insert(
            "alpha v0.1.0 (/w/crates/alpha)".to_owned(),
            BTreeSet::from(["extra".to_owned()]),
        );
        assert!(!differs(&own, &unified));
        own.insert(
            "alpha v0.1.0 (/w/crates/alpha)".to_owned(),
            BTreeSet::from([String::new()]),
        );
        assert!(differs(&own, &unified));
        own.clear();
        own.insert("gamma v0.0.0".to_owned(), BTreeSet::new());
        assert!(differs(&own, &unified));
    }

    #[test]
    fn a_doctest_is_a_fence_or_a_doc_attribute() {
        assert!(may_hold_doctest("/// ```\n/// let x = 1;\n/// ```\n"));
        assert!(may_hold_doctest("//! ~~~\n"));
        assert!(may_hold_doctest(
            "#![doc = include_str!(\"../README.md\")]\n"
        ));
        assert!(may_hold_doctest(
            "#![cfg_attr(docsrs, doc = include_str!(\"x.md\"))]\n"
        ));
        assert!(!may_hold_doctest("/// Adds one.\npub fn f() {}\n"));
    }
}
