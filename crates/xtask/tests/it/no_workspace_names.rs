//! xtask never names the workspace it gates: every workspace fact comes from the manifest. This
//! guard fails when a source, test, fixture or guide under `crates/` names a crate of the
//! workspace xtask was first built for, one of its paths, or the variable that once pointed the
//! tests at its checkout. The names are kept as SHA-256 digests, so this file does not hold them.
//! Ordinary words that collide with a crate name (a variable named `index`) are fine: only the
//! crate-name and path forms count.

use std::path::{Path, PathBuf};

use sha2::{Digest as _, Sha256};

use super::root;

/// The digests of the workspace's crate names.
const CRATES: [&str; 16] = [
    "04176df6ba16ede2497375912bcb1ecff550b4d87f41fba664a26477e28b6460",
    "0cb7e9aaa402c8fd56bf8329c6a691292dc38d7843ff5b366dcab2e69a91ca1a",
    "16091175048ac6014be4712b1640c0e3a3272f4fc944e0bee3248f8861b234be",
    "1bc04b5291c26a46d918139138b992d2de976d6851d0893b0476b85bfbdfc6e6",
    "4ea5ee68fea05586106890ded5733820bb77d919cda27bc4b8139b7cd33b8889",
    "545ea538461003efdc8c81c244531b003f6f26cfccf6c0073b3239fdedf49446",
    "6d8749c4fe00b757c1bc1c376a99f31d1bd38b422d44f5b6aa2d6a6c5e975cba",
    "70fa78e5ae55563976b332a6da662e9877dc6ed6965f676453d8f4a35ebdf483",
    "824d80d71985f082a26997a8db88b5d1dd45b777d73585d03d236303e21bde97",
    "9b2abfc29cc47494c87171177c2af369fff9f067fd768f6f58c5d83e5c658507",
    "b93006774cbdd4b299389a03ac3d88c3a76b460d538795bc12718011a909fba5",
    "bdf49c3c3882102fc017ffb661108c63a836d065888a4093994398cc55c2ea2f",
    "c067f98b8e2155d2a6d0c2ce542c20be2a0d31b7707a7b87a038af51b4177df3",
    "c2792b4380a5e4979b72f851bc50968da762419186b176ed2ee59605d6493b9c",
    "de0d979d827d6b6926da10701c483c36bd713a04a986f0799db630051bf31e69",
    "e98f56f907c45b8a6621bdf148bdb5afdd9cba932fd4d9898890733e094d9f45",
];

/// The digests of its paths and the old checkout variable.
const PATHS: [&str; 5] = [
    "5b5e1c8d592bb1189088edead895896a2b3c70fdd9673aebdf2d6a446c50328d",
    "6c08e65eef0374988297d041bd50f87b385613a7e478c3812cb5312cc3e1f1e3",
    "9d9c91608884f2070004706e9887e95ce5e0a584d6042683fb284bbf8ec70655",
    "af4af68df6be139ad2e29208245f18b3b04c5d61bbcdd0b887c1dd5274f7fec0",
    "ef90874b2006844db6708ea026ade035a9df5d7060e96a764ff46932409d0664",
];

/// The byte lengths of the names behind [`PATHS`].
const PATH_LENGTHS: [usize; 5] = [6, 11, 12, 13, 16];

/// The lowercase hex SHA-256 digest of `text`.
fn digest(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .flat_map(|byte| [byte >> 4, byte & 0xf])
        .filter_map(|nibble| char::from_digit(u32::from(nibble), 16))
        .collect()
}

/// Every file under `dir` with one of `extensions`, skipping build output.
fn files(dir: &Path, extensions: &[&str], out: &mut Vec<PathBuf>) -> Result<(), String> {
    for entry in std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))? {
        let path = entry.map_err(|e| e.to_string())?.path();
        if path.is_dir() {
            if path.file_name().is_some_and(|n| n == "target") {
                continue;
            }
            files(&path, extensions, out)?;
        } else if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| extensions.contains(&e))
        {
            out.push(path);
        }
    }
    Ok(())
}

/// Whether `c` can continue a crate name, so `crates/x` does not match `crates/xy`.
fn name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

/// The longest crate-name run at the start of `text`.
fn name_at(text: &str) -> &str {
    let end = text.find(|c: char| !name_char(c)).unwrap_or(text.len());
    text.get(..end).unwrap_or_default()
}

/// The longest crate-name run at the end of `text`.
fn name_before(text: &str) -> &str {
    let start = text.rfind(|c: char| !name_char(c)).map_or(0, |at| at + 1);
    text.get(start..).unwrap_or_default()
}

/// Every crate-name form in `line` whose name digest is in `crates`: a quoted string, a name
/// after `crates/`, `-p ` or `binary_id(=`, and a name before `::it`.
fn crate_forms(line: &str, crates: &[&str]) -> Vec<String> {
    let mut candidates: Vec<String> = line
        .split('"')
        .skip(1)
        .step_by(2)
        .filter(|quoted| crates.contains(&digest(quoted).as_str()))
        .map(|quoted| format!("\"{quoted}\""))
        .collect();
    for prefix in ["crates/", "-p ", "binary_id(="] {
        for (at, _) in line.match_indices(prefix) {
            let name = name_at(line.get(at + prefix.len()..).unwrap_or_default());
            if !name.is_empty() && crates.contains(&digest(name).as_str()) {
                candidates.push(format!("{prefix}{name}"));
            }
        }
    }
    for (at, _) in line.match_indices("::it") {
        let name = name_before(line.get(..at).unwrap_or_default());
        if !name.is_empty() && crates.contains(&digest(name).as_str()) {
            candidates.push(format!("{name}::it"));
        }
    }
    candidates
}

/// Every text in `line` of one of `lengths` bytes, not preceded by a letter, digit or `_`,
/// whose digest is in `paths`.
fn path_forms(line: &str, paths: &[&str], lengths: &[usize]) -> Vec<String> {
    let mut found = Vec::new();
    for (start, _) in line.char_indices() {
        if line
            .get(..start)
            .and_then(|r| r.chars().next_back())
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            continue;
        }
        for length in lengths {
            if let Some(text) = line.get(start..start + length)
                && paths.contains(&digest(text).as_str())
            {
                found.push(text.to_owned());
            }
        }
    }
    found
}

/// Every listed name form in `text`, as `line: form`.
fn findings(text: &str, crates: &[&str], paths: &[&str], lengths: &[usize]) -> Vec<String> {
    let mut found = Vec::new();
    for (number, line) in text.lines().enumerate() {
        for form in crate_forms(line, crates)
            .into_iter()
            .chain(path_forms(line, paths, lengths))
        {
            found.push(format!("{}: {form}", number + 1));
        }
    }
    found
}

#[test]
fn no_source_or_test_file_names_the_gated_workspace() -> Result<(), String> {
    let root = root();
    let mut all = Vec::new();
    files(&root.join("crates"), &["rs", "toml", "md"], &mut all)?;
    for file in [
        "Cargo.toml",
        "README.md",
        "clippy.toml",
        ".cargo/config.toml",
    ] {
        all.push(root.join(file));
    }
    let mut problems = Vec::new();
    for path in all {
        let text =
            std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        for finding in findings(&text, &CRATES, &PATHS, &PATH_LENGTHS) {
            problems.push(format!("{}:{finding}", path.display()));
        }
    }
    assert!(problems.is_empty(), "{problems:#?}");
    Ok(())
}

#[test]
fn the_guard_sees_each_form_and_ignores_plain_words() {
    let crates = [digest("kiln"), digest("lathe")];
    let crates: Vec<&str> = crates.iter().map(String::as_str).collect();
    let paths = [digest("docs/plans"), digest("OLD_ROOT")];
    let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
    let lengths = ["docs/plans".len(), "OLD_ROOT".len()];
    for line in [
        "let x = \"kiln\";",
        "crates/kiln/src/lib.rs",
        "cargo test -p kiln --lib",
        "binary_id(=kiln::it)",
        "see docs/plans.md",
        "OLD_ROOT=/tmp",
    ] {
        assert!(
            !findings(line, &crates, &paths, &lengths).is_empty(),
            "{line}"
        );
    }
    for line in [
        "let lathe = 3;",
        "crates/kiln-fuzz/src/lib.rs",
        "a kiln of values",
        "mydocs/plans",
        "MY_OLD_ROOT=/tmp",
    ] {
        assert!(
            findings(line, &crates, &paths, &lengths).is_empty(),
            "{line}"
        );
    }
}
