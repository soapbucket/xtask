//! Inventory rule mutations on a synthetic tree, and bounded decoder replay.
use std::os::unix::fs::PermissionsExt as _;
use xtask::fuzz_inventory::plan;
/// Every inventory file under `root`, with its text, in name order.
fn inventory_files(root: &std::path::Path) -> Vec<(std::path::PathBuf, String)> {
    let mut files: Vec<_> = std::fs::read_dir(root.join("fuzz/inventory"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "toml"))
        .map(|p| {
            let text = std::fs::read_to_string(&p).unwrap();
            (p, text)
        })
        .collect();
    files.sort();
    files
}

/// Writes `originals` back with `map` applied to each file's text.
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous temporary source mutations"
)]
fn write_mapped(originals: &[(std::path::PathBuf, String)], map: impl Fn(&str) -> String) {
    for (path, text) in originals {
        std::fs::write(path, map(text)).unwrap();
    }
}

/// A small tree the inventory rules accept: two decoder files, three targets' worth of rows, and a
/// `demo` exclusion. Its names are the test's own, so mutating it touches no real decoder.
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous temporary source fixtures"
)]
fn synthetic_repo() -> xtask::tempdir::TempDir {
    let tree = xtask::tempdir::TempDir::with_prefix("xtask-inventory").unwrap();
    let put = |relative: &str, text: &str| {
        let path = tree.path().join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    put(".config/nightly-toolchain", "nightly-test\n");
    put(
        ".config/xtask.toml",
        "schema = 1\n[fuzz]\ndelegated = [\"crates/fable/src\", \"crates/aspen/src\"]\n",
    );
    put("crates/fable/Cargo.toml", "[package]\nname = \"fable\"\n");
    put("crates/aspen/Cargo.toml", "[package]\nname = \"aspen\"\n");
    put(
        "crates/fable/src/fable.rs",
        "pub struct Thing;\nimpl Thing {\n    pub const fn section(&self) -> usize {\n        0\n    }\n    /// A fixed diagnostic\n    pub fn nazudu_with_peruta(bytes: &[u8]) {}\n}\npub fn decode_thing(bytes: &[u8]) {}\npub fn check_refs(bytes: &[u8]) {}\nfn decode_inner(bytes: &[u8]) {}\n",
    );
    put(
        "crates/aspen/src/token.rs",
        "pub struct KeyId;\nimpl TryFrom<String> for KeyId {\n    type Error = ();\n    fn try_from(value: String) -> Result<Self, ()> {\n        Ok(KeyId)\n    }\n}\n",
    );
    put(
        "fuzz/fuzz_targets/alpha.rs",
        "fn run(bytes: &[u8]) {\n    decode_thing(bytes);\n    check_refs(bytes);\n}\n",
    );
    put(
        "fuzz/fuzz_targets/beta.rs",
        "fn run(bytes: &[u8]) {\n    Thing::nazudu_with_peruta(bytes);\n}\n",
    );
    for target in ["alpha", "beta"] {
        put(&format!("fuzz/corpus/{target}/seed"), "x");
    }
    put("fuzz/Cargo.toml", "[package]\nname = \"fable-fuzz\"\n");
    xtask::fuzz_inventory::sync(tree.path()).unwrap();
    put(
        "fuzz/inventory/alpha.toml",
        "[seeds]\nalpha = \"seed\"\n[coverage]\n\"crates/fable/src/fable.rs::check_refs#1\" = \"alpha|check_refs(\"\n\"crates/fable/src/fable.rs::decode_thing#1\" = \"alpha|decode_thing(\"\n",
    );
    put(
        "fuzz/inventory/beta.toml",
        "[seeds]\nbeta = \"seed\"\n[coverage]\n\"crates/fable/src/fable.rs::nazudu_with_peruta#1\" = \"beta|Thing::nazudu_with_peruta(\"\n",
    );
    put(
        "fuzz/inventory/na.toml",
        "[coverage]\n\"crates/fable/src/fable.rs::decode_inner#1\" = \"na|covered through decode_thing; exercised by alpha\"\n[manual_coverage]\n\"crates/aspen/src/token.rs::try_from#1\" = \"na|KeyId TryFrom<String> converts a string identifier; not a stored byte fable\"\n[not_applicable]\ndemo = \"reason\"\n",
    );
    plan(tree.path()).expect("the synthetic tree is a valid inventory");
    tree
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous temporary source mutations"
)]
fn inventory_rules_refuse_each_broken_tree() {
    let tree = synthetic_repo();
    let scratch = tree.path();
    drop(plan(scratch).unwrap());
    let source = scratch.join("crates/fable/src/fable.rs");
    let original = std::fs::read_to_string(&source).unwrap();
    let (before, getter) = original
        .split_once("    pub const fn section(&self)")
        .unwrap();
    let (_, after) = getter.split_once("    /// A fixed diagnostic").unwrap();
    std::fs::write(
        &source,
        format!("{before}    /// A fixed diagnostic{after}"),
    )
    .unwrap();
    assert!(plan(scratch).is_ok(), "non-decoder getter changed keys");
    std::fs::write(&source, &original).unwrap();
    let originals = inventory_files(scratch);
    write_mapped(&originals, |text| {
        text.replace("alpha|check_refs(", "alpha|check_ref(")
    });
    let error = plan(scratch).unwrap_err();
    assert!(error.contains("missing decoder call") && error.contains("check_refs#1"));
    write_mapped(&originals, str::to_owned);
    let extra = scratch.join("crates/fable/src/extra.rs");
    for literals in [
        "",
        r#"const C: char = '"'; const S: &str = "/*";"#,
        r#"const R: &str = r"\"; const S: &str = "/*";"#,
        r##"const R: &str = r#""/*"#;"##,
    ] {
        std::fs::write(
            &extra,
            format!("{literals}\npub fn check_trailer(bytes: &[u8]) {{}}\n"),
        )
        .unwrap();
        let error = plan(scratch).unwrap_err();
        assert!(error.contains("extra.rs::check_trailer#1"), "{literals}");
        assert!(
            error.contains("fuzz/inventory/na.toml")
                && error.contains(r#""crates/fable/src/extra.rs::check_trailer#1" = "na|"#)
        );
    }
    std::fs::remove_file(extra).unwrap();
    for name in ["decode_unmapped", "check_trailer"] {
        std::fs::write(
            &source,
            format!("{original}\npub fn {name}(\n bytes: &[u8]\n) {{}}\n"),
        )
        .unwrap();
        assert!(plan(scratch).unwrap_err().contains(name));
    }
    std::fs::write(&source, &original).unwrap();
    let target = scratch.join("fuzz/fuzz_targets/alpha.rs");
    let code = std::fs::read_to_string(&target).unwrap();
    std::fs::write(&target, "/* decode_thing( */\n// decode_thing(\n").unwrap();
    assert!(
        plan(scratch)
            .unwrap_err()
            .starts_with("missing decoder call")
    );
    std::fs::write(target, code).unwrap();
    for (call, expected) in [
        ("alpha|", "empty call path"),
        ("alpha|   ", "empty call path"),
        ("na|   ", "empty exclusion"),
    ] {
        write_mapped(&originals, |text| text.replace("alpha|decode_thing(", call));
        assert_eq!(plan(scratch).unwrap_err(), expected);
    }
    write_mapped(&originals, |text| {
        text.lines()
            .filter(|line| !line.contains("fable/src/fable.rs"))
            .collect::<Vec<_>>()
            .join("\n")
    });
    assert!(
        plan(scratch)
            .unwrap_err()
            .starts_with("decoder inventory mismatch")
    );
    write_mapped(&originals, str::to_owned);
    // T2: a `covered through X; exercised by T` row needs a `[coverage]` row anchored on `X(`
    // whose target is T.
    for (from, to) in [
        (
            "covered through decode_thing; exercised by alpha",
            "covered through decode_thin; exercised by alpha",
        ),
        (
            "covered through decode_thing; exercised by alpha",
            "covered through decode_thing; exercised by beta",
        ),
        (
            "covered through decode_thing; exercised by alpha",
            "covered through decode_thing; exercised by alpha_x",
        ),
    ] {
        write_mapped(&originals, |text| text.replace(from, to));
        let error = plan(scratch).unwrap_err();
        assert!(
            error.contains("covered through") && error.contains("crates/fable/src/"),
            "{to}: {error}"
        );
    }
    write_mapped(&originals, str::to_owned);
    // T4: every `[manual_coverage]` key names an existing file that declares `fn <name>`.
    let token = scratch.join("crates/aspen/src/token.rs");
    let source = std::fs::read_to_string(&token).unwrap();
    let key = "crates/aspen/src/token.rs::try_from#1";
    for (from, to) in [
        (key, "crates/aspen/src/token.rs::try_from_missing#1"),
        (key, "crates/aspen/src/gone.rs::try_from#1"),
    ] {
        write_mapped(&originals, |text| text.replace(from, to));
        let error = plan(scratch).unwrap_err();
        assert!(error.contains(to), "{to}: {error}");
    }
    // A longer name must not satisfy `fn try_from`.
    std::fs::write(&token, source.replace("fn try_from(", "fn try_from_other(")).unwrap();
    write_mapped(&originals, str::to_owned);
    assert!(plan(scratch).unwrap_err().contains(key));
    // A commented-out declaration does not count.
    std::fs::write(&token, source.replace("fn try_from(", "// fn try_from(")).unwrap();
    assert!(plan(scratch).unwrap_err().contains(key));
    std::fs::write(token, source).unwrap();
    drop(plan(scratch).unwrap());
    let manifest = scratch.join("fuzz/Cargo.toml");
    let original = std::fs::read_to_string(&manifest).unwrap();
    std::fs::write(
        &manifest,
        original.replace("name = \"alpha\"", "name = \"missing_alpha\""),
    )
    .unwrap();
    assert_eq!(plan(scratch).unwrap_err(), "target/seed inventory mismatch");
    std::fs::write(manifest, original).unwrap();
    drop(plan(scratch).unwrap());
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous temporary source mutations"
)]
fn smoke_cli_stops_at_the_first_failing_target() {
    let tree = synthetic_repo();
    let scratch = tree.path();
    std::fs::copy(
        super::root().join("rust-toolchain.toml"),
        scratch.join("rust-toolchain.toml"),
    )
    .unwrap();
    let nightly = std::fs::read_to_string(scratch.join(".config/nightly-toolchain")).unwrap();
    let bin = scratch.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let cargo = bin.join("cargo");
    // Exercise the real smoke CLI in a child with a recording launcher, without
    // timing assertions or changing the test process's environment.
    std::fs::write(
        &cargo,
        "#!/bin/sh\necho \"$*\" >> calls\ncase \"$3\" in build) exit 0;; *) exit 9;; esac\n",
    )
    .unwrap();
    std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755)).unwrap();
    let result = std::process::Command::new(env!("CARGO_BIN_EXE_xtask"))
        .current_dir(scratch)
        .env("PATH", &bin)
        .arg("fuzz-smoke")
        .output()
        .unwrap();
    assert!(!result.status.success());
    let calls = std::fs::read_to_string(scratch.join("calls")).unwrap();
    let mut calls = calls.lines();
    assert_eq!(
        calls.next(),
        Some(format!("+{} fuzz build --features libfuzzer", nightly.trim()).as_str())
    );
    assert!(calls.next().unwrap().contains("fuzz run alpha "));
    assert!(calls.next().is_none());
    assert!(String::from_utf8_lossy(&result.stderr).contains("exit status: 9"));
    // The failed target's scratch directory is removed, whether or not the root was ever created.
    let full = scratch.join("target/xtask/fuzz-full");
    assert!(
        !full.is_dir() || !full.read_dir().unwrap().any(|e| e.unwrap().path().is_dir()),
        "a scratch directory outlived the failed target"
    );
    std::fs::remove_file(scratch.join("fuzz/corpus/alpha/seed")).unwrap();
    assert_eq!(
        plan(scratch).unwrap_err(),
        "missing seed fuzz/corpus/alpha/seed"
    );
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous temporary source mutations"
)]
fn misplaced_repeated_or_stale_rows_are_refused_by_name() {
    let tree = synthetic_repo();
    let scratch = tree.path();
    let na = scratch.join("fuzz/inventory/na.toml");
    let original = std::fs::read_to_string(&na).unwrap();
    // A row for another target in the wrong file.
    std::fs::write(&na, format!("{original}[seeds]\nalpha = \"seed\"\n")).unwrap();
    assert_eq!(
        plan(scratch).unwrap_err(),
        "fuzz/inventory/na.toml [seeds]: alpha names target alpha; move the row to fuzz/inventory/alpha.toml"
    );
    // A key repeated across files: a second table in the same file is not TOML, so the row goes
    // in beta.toml, which loads before na.toml.
    std::fs::write(&na, &original).unwrap();
    let beta = scratch.join("fuzz/inventory/beta.toml");
    let beta_original = std::fs::read_to_string(&beta).unwrap();
    std::fs::write(
        &beta,
        format!("{beta_original}[not_applicable]\ndemo = \"again\"\n"),
    )
    .unwrap();
    assert_eq!(
        plan(scratch).unwrap_err(),
        "fuzz/inventory/na.toml [not_applicable]: demo is repeated in another inventory file"
    );
    std::fs::write(&beta, &beta_original).unwrap();
    std::fs::write(&na, &original).unwrap();
    // A file with no seed.
    let stray = scratch.join("fuzz/inventory/stray.toml");
    std::fs::write(&stray, "[coverage]\n").unwrap();
    assert_eq!(
        plan(scratch).unwrap_err(),
        "fuzz/inventory/stray.toml: no [seeds] row for stray"
    );
    std::fs::remove_file(stray).unwrap();
    // A target file with no regenerated bin block, then the sync that fixes it.
    let extra = scratch.join("fuzz/fuzz_targets/extra.rs");
    std::fs::write(&extra, "").unwrap();
    let stale = "fuzz/Cargo.toml [[bin]] blocks do not match fuzz/fuzz_targets/*.rs; run `cargo xtask fuzz sync`";
    assert_eq!(plan(scratch).unwrap_err(), stale);
    assert_eq!(
        xtask::fuzz_inventory::bins_problem(scratch)
            .unwrap()
            .as_deref(),
        Some(stale)
    );
    assert!(xtask::fuzz_inventory::sync(scratch).unwrap());
    assert!(
        !xtask::fuzz_inventory::sync(scratch).unwrap(),
        "sync is idempotent"
    );
    assert!(
        xtask::fuzz_inventory::bins_problem(scratch)
            .unwrap()
            .is_none()
    );
}

/// `check pr`'s stamp-check step reads `check_repo_report`; a manifest that no longer matches
/// the target files fails it (#3141).
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous temporary source mutations"
)]
fn a_stale_fuzz_manifest_is_refused_until_synced() {
    let root = xtask::tempdir::TempDir::with_prefix("xtask-stale-bins").unwrap();
    let write = |relative: &str, text: &str| {
        let path = root.path().join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write("fuzz/Cargo.toml", "[package]\nname = \"fable-fuzz\"\n");
    write("fuzz/fuzz_targets/alpha.rs", "");
    let problem = xtask::fuzz_inventory::bins_problem(root.path()).unwrap();
    assert!(
        problem
            .as_deref()
            .is_some_and(|p| p.contains("cargo xtask fuzz sync")),
        "{problem:?}"
    );
    xtask::fuzz_inventory::sync(root.path()).unwrap();
    assert_eq!(
        xtask::fuzz_inventory::bins_problem(root.path()).unwrap(),
        None
    );
}
