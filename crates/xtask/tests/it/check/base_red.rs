//! `base-red` (#4599): file classes, changed-test detection, the binary map, markers, the
//! splice, the stub plan, planning rows and one orchestration run on a temp repository.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use xtask::check::base_red::{
    Applied, BaseBuild, BaseResult, Binary, Build, Changed, FileClass, HeadResult, Hunk, Marker,
    Overlay, PathDecl, Row, Target, TargetKind, base_result, build_base, classify, error_files,
    filter, junit_results, map_file, marker_above, memory_floor, parse_hunks, path_decls, row_line,
    run_gate_step, run_with, selection, splice, step, stub_plan, summary_line,
    targets_from_metadata, test_fns, touches,
};
use xtask::tempdir::TempDir;

use super::{Stub, check, git, names, put};

#[test]
fn file_classes_follow_gate_decision_two() {
    for (path, want) in [
        ("crates/wisp/tests/it/main.rs", FileClass::Copy),
        ("crates/wisp/tests/it/zonal/mod.rs", FileClass::Copy),
        ("crates/wisp/tests/fixtures/frame.bin", FileClass::Copy),
        ("crates/sprout/src/tests.rs", FileClass::Copy),
        ("crates/sprout/src/cache/tests.rs", FileClass::Copy),
        ("crates/sprout/src/cache/garoke_tests.rs", FileClass::Copy),
        ("crates/sprout/src/cache/tests/helpers.rs", FileClass::Copy),
        ("crates/sprout/src/tests/golden.json", FileClass::Copy),
        ("crates/sprout/src/lib.rs", FileClass::Splice),
        ("crates/sprout/src/contests.rs", FileClass::Splice),
        ("crates/sprout/src/testsuite.rs", FileClass::Splice),
        ("crates/sprout/src/data.json", FileClass::Product),
        ("crates/sprout/src", FileClass::Product),
        ("crates/sprout/Cargo.toml", FileClass::Product),
        ("crates/sprout/benches/put.rs", FileClass::Product),
        ("docs/testing.md", FileClass::Product),
        ("fuzz/fuzz_targets/root.rs", FileClass::Product),
    ] {
        assert_eq!(classify(Path::new(path)), want, "{path}");
    }
}

#[test]
fn hunks_touch_a_fn_they_overlap_and_a_deletion_inside_or_just_above_it() {
    let diff = "diff --git a/x.rs b/x.rs\n--- a/x.rs\n+++ b/x.rs\n@@ -3 +3,2 @@ fn a\n-x\n+y\n+z\n@@ -9,2 +10,0 @@\n-gone\n-gone\n--- a/new.rs\n+++ /dev/null\n@@ -1 +0,0 @@\n";
    let hunks = parse_hunks(diff);
    assert_eq!(
        hunks,
        BTreeMap::from([(
            PathBuf::from("x.rs"),
            vec![Hunk { start: 3, len: 2 }, Hunk { start: 10, len: 0 }]
        )])
    );
    let edit = [Hunk { start: 3, len: 2 }];
    assert!(touches(&edit, 4, 8), "overlap at the start");
    assert!(touches(&edit, 1, 3), "overlap at the end");
    assert!(!touches(&edit, 5, 8), "one line after the hunk");
    assert!(!touches(&edit, 1, 2), "one line before the hunk");
    let deletion = [Hunk { start: 10, len: 0 }];
    assert!(touches(&deletion, 8, 12), "a deletion inside the fn");
    assert!(
        touches(&deletion, 11, 14),
        "a deletion right above the fn's first line"
    );
    assert!(!touches(&deletion, 12, 14), "a deletion two lines above");
    assert!(
        !touches(&deletion, 5, 10),
        "a deletion after the fn's last line"
    );
}

const TESTS: &str = r#"pub fn product() -> u8 {
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Doc line.
    #[test]
    fn plain() {
        assert_eq!(product(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn threaded() {}

    mod inner {
        #[tokio::test]
        async fn nested() {}
    }

    fn helper() {}

    proptest::proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]
        // base-red: holds on the base by design
        #[test]
        fn holds(x in 0_u8..4) {
            prop_assert!(x < 4);
        }

        #[test]
        fn also(y in 0_u8..2) { prop_assert!(y < 2); }
    }
}

#[test]
fn outside() {}
"#;

#[test]
fn changed_tests_are_test_tokio_and_proptest_fns_with_lines_and_markers() {
    let found = test_fns(TESTS).unwrap();
    let got: Vec<(&str, usize, usize, bool)> = found
        .iter()
        .map(|t| (t.path.as_str(), t.start, t.end, t.in_test_module))
        .collect();
    assert_eq!(
        got,
        [
            ("tests::plain", 9, 13, true),
            ("tests::threaded", 15, 16, true),
            ("tests::inner::nested", 19, 20, true),
            ("tests::holds", 28, 31, true),
            ("tests::also", 33, 34, true),
            ("outside", 38, 39, false),
        ]
    );
    let holds = found.iter().find(|t| t.path == "tests::holds").unwrap();
    assert_eq!(
        holds.marker,
        Some(Marker::Reason("holds on the base by design".to_owned()))
    );
    assert!(
        found
            .iter()
            .filter(|t| t.path != "tests::holds")
            .all(|t| t.marker.is_none())
    );
    let other_attrs = test_fns(
        "#[inline]\nfn fast() {}\n#[tokio::main]\nasync fn main() {}\n#[test]\nfn yes() {}\n",
    )
    .unwrap();
    let paths: Vec<&str> = other_attrs.iter().map(|t| t.path.as_str()).collect();
    assert_eq!(paths, ["yes"], "a fn with another attribute is no test");
}

#[test]
fn a_marker_is_the_line_right_above_the_attributes_and_needs_a_reason() {
    let text = "// base-red: old behavior kept\n#[test]\nfn a() {}\n// base-red:   \n#[test]\nfn b() {}\n// base-red: far\n\n#[test]\nfn c() {}\n";
    assert_eq!(
        marker_above(text, 2),
        Some(Marker::Reason("old behavior kept".to_owned()))
    );
    assert_eq!(marker_above(text, 5), Some(Marker::Empty));
    assert_eq!(marker_above(text, 9), None, "a blank line breaks it");
    assert_eq!(marker_above(text, 1), None, "nothing above line 1");
}

#[test]
fn base_results_never_count_a_test_that_did_not_run() {
    let reason = Marker::Reason("kept".to_owned());
    assert_eq!(base_result(None, None), BaseResult::NotRun);
    assert_eq!(base_result(None, Some(&reason)), BaseResult::NotRun);
    assert_eq!(base_result(Some(false), Some(&reason)), BaseResult::Fail);
    assert_eq!(base_result(Some(true), None), BaseResult::Pass);
    assert_eq!(
        base_result(Some(true), Some(&reason)),
        BaseResult::PassMarked
    );
    assert_eq!(
        base_result(Some(true), Some(&Marker::Empty)),
        BaseResult::Pass
    );
}

const METADATA: &str = r#"{"packages":[{"name":"wisp","targets":[
 {"name":"wisp","kind":["lib"],"src_path":"/w/crates/wisp/src/lib.rs"},
 {"name":"wisp","kind":["bin"],"src_path":"/w/crates/wisp/src/main.rs"},
 {"name":"tool","kind":["bin"],"src_path":"/w/crates/wisp/src/bin/tool.rs"},
 {"name":"it","kind":["test"],"src_path":"/w/crates/wisp/tests/it/main.rs"},
 {"name":"solo","kind":["test"],"src_path":"/w/crates/wisp/tests/solo.rs"},
 {"name":"put","kind":["bench"],"src_path":"/w/crates/wisp/benches/put.rs"}]},
 {"name":"ivy","targets":[
 {"name":"it","kind":["test"],"src_path":"/w/crates/ivy/tests/it/main.rs"}]}]}"#;

fn targets() -> Vec<Target> {
    targets_from_metadata(METADATA, Path::new("/w")).unwrap()
}

#[test]
fn metadata_targets_are_relative_with_their_kinds() {
    let got = targets();
    assert_eq!(got.len(), 7);
    assert_eq!(
        got[0],
        Target {
            package: "wisp".to_owned(),
            name: "wisp".to_owned(),
            kind: TargetKind::Lib,
            src: PathBuf::from("crates/wisp/src/lib.rs"),
        }
    );
    let kinds: Vec<TargetKind> = got.iter().map(|t| t.kind).collect();
    assert_eq!(
        kinds,
        [
            TargetKind::Lib,
            TargetKind::Other,
            TargetKind::Other,
            TargetKind::Test,
            TargetKind::Test,
            TargetKind::Other,
            TargetKind::Test
        ]
    );
    assert_eq!(
        targets_from_metadata("{}", Path::new("/w")),
        Err("cargo metadata: no packages".to_owned())
    );
}

fn mapped(file: &str) -> Result<Vec<(String, String)>, String> {
    map_file(&targets(), &BTreeMap::new(), Path::new(file)).map(|found| {
        found
            .into_iter()
            .map(|(binary, module)| (binary.id(), module.join("::")))
            .collect()
    })
}

fn one(binary: &str, module: &str) -> Vec<(String, String)> {
    vec![(binary.to_owned(), module.to_owned())]
}

#[test]
fn files_map_to_their_nextest_binary_and_module() {
    assert_eq!(
        mapped("crates/wisp/tests/it/main.rs"),
        Ok(one("wisp::it", ""))
    );
    assert_eq!(
        mapped("crates/wisp/tests/it/zonal.rs"),
        Ok(one("wisp::it", "zonal"))
    );
    assert_eq!(
        mapped("crates/wisp/tests/it/a/mod.rs"),
        Ok(one("wisp::it", "a"))
    );
    assert_eq!(
        mapped("crates/wisp/tests/it/a/b.rs"),
        Ok(one("wisp::it", "a::b"))
    );
    assert_eq!(
        mapped("crates/wisp/tests/solo.rs"),
        Ok(one("wisp::solo", ""))
    );
    assert_eq!(mapped("crates/wisp/src/lib.rs"), Ok(one("wisp", "")));
    assert_eq!(
        mapped("crates/wisp/src/a/tests.rs"),
        Ok(one("wisp", "a::tests"))
    );
    assert_eq!(mapped("crates/wisp/src/a/mod.rs"), Ok(one("wisp", "a")));
    assert_eq!(
        mapped("crates/ivy/tests/it/quarry/latency.rs"),
        Ok(one("ivy::it", "quarry::latency"))
    );
}

#[test]
fn a_file_without_a_lib_or_test_target_is_never_guessed() {
    for file in [
        "crates/wisp/src/main.rs",
        "crates/wisp/src/bin/tool.rs",
        "crates/wisp/benches/put.rs",
        "crates/wisp/tests/common/mod.rs",
        "fuzz/fuzz_targets/root.rs",
    ] {
        let got = mapped(file);
        assert!(got.is_err(), "{file}: {got:?}");
    }
}

#[test]
fn a_path_attribute_maps_the_file_through_its_declaration() {
    let text = "#[cfg(test)]\nmod tests {\n    #[path = \"bg_tests.rs\"]\n    mod bg;\n}\n#[path = \"../shared/fixture.rs\"]\nmod fixture;\n";
    let decls = path_decls(Path::new("crates/wisp/src/nvme/tests.rs"), text).unwrap();
    assert_eq!(
        decls,
        [
            (
                PathBuf::from("crates/wisp/src/nvme/tests/tests/bg_tests.rs"),
                PathDecl {
                    from: PathBuf::from("crates/wisp/src/nvme/tests.rs"),
                    inline: vec!["tests".to_owned()],
                    name: "bg".to_owned(),
                }
            ),
            (
                PathBuf::from("crates/wisp/src/shared/fixture.rs"),
                PathDecl {
                    from: PathBuf::from("crates/wisp/src/nvme/tests.rs"),
                    inline: Vec::new(),
                    name: "fixture".to_owned(),
                }
            ),
        ]
    );
    let from_mod_rs = path_decls(Path::new("crates/wisp/src/nvme/mod.rs"), text).unwrap();
    assert_eq!(
        from_mod_rs[0].0,
        PathBuf::from("crates/wisp/src/nvme/tests/bg_tests.rs")
    );
    let mut map: BTreeMap<PathBuf, Vec<PathDecl>> = BTreeMap::new();
    for (file, decl) in decls {
        map.entry(file).or_default().push(decl);
    }
    let got = map_file(
        &targets(),
        &map,
        Path::new("crates/wisp/src/shared/fixture.rs"),
    )
    .unwrap();
    assert_eq!(
        got,
        [(
            Binary::Lib("wisp".to_owned()),
            names(&["nvme", "tests", "fixture"])
        )]
    );
}

fn changed(binary: Binary, name: &str) -> Changed {
    Changed {
        binary,
        name: name.to_owned(),
        file: PathBuf::from("f.rs"),
        marker: None,
    }
}

#[test]
fn the_filter_pairs_binary_and_exact_name_so_equal_names_do_not_mix() {
    let a = changed(Binary::Test("wisp".to_owned(), "it".to_owned()), "a::same");
    let b = changed(Binary::Lib("sprout".to_owned()), "a::same");
    assert_eq!(
        filter(&[&a, &b]).as_deref(),
        Some("(binary_id(=wisp::it) & test(=a::same)) | (binary_id(=sprout) & test(=a::same))")
    );
    assert_eq!(filter(&[]), None);
}

#[test]
fn selection_names_each_binary_and_store_features_only_with_store() {
    let writer: BTreeSet<Binary> = [
        Binary::Test("wisp".to_owned(), "it".to_owned()),
        Binary::Lib("wisp".to_owned()),
    ]
    .into();
    assert_eq!(
        selection(&writer),
        names(&["-p", "wisp", "--lib", "--test", "it"])
    );
    let with_store: BTreeSet<Binary> = [
        Binary::Lib("sprout".to_owned()),
        Binary::Test("nimbus".to_owned(), "it".to_owned()),
    ]
    .into();
    assert_eq!(
        selection(&with_store),
        names(&[
            "-p",
            "nimbus",
            "-p",
            "sprout",
            "--lib",
            "--test",
            "it",
            "--features",
            "sprout/gcs,sprout/s3"
        ])
    );
}

#[test]
fn the_step_carries_the_base_and_the_test_steps_selection() {
    let test = names(&[
        "nextest",
        "run",
        "--profile",
        "pr",
        "-p",
        "sprout",
        "-p",
        "wisp",
        "--features",
        "sprout/gcs,sprout/s3",
        "--locked",
        "--retries",
        "1",
        "-E",
        "not (x)",
    ]);
    assert_eq!(
        step("origin/dev", Some(&test)).args,
        names(&[
            "origin/dev",
            "-p",
            "sprout",
            "-p",
            "wisp",
            "--features",
            "sprout/gcs,sprout/s3"
        ])
    );
    let workspace = names(&[
        "nextest",
        "run",
        "--workspace",
        "--exclude",
        "ember",
        "--locked",
    ]);
    assert_eq!(
        step("b", Some(&workspace)).args,
        names(&["b", "--workspace", "--exclude", "ember"])
    );
    assert_eq!(step("b", None).args, names(&["b"]));
    assert_eq!(step("b", None).name, "base-red");
}

const BASE_FILE: &str = "//! Product.\n\npub fn keep() -> u8 {\n    1\n}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn old() {}\n}\n\npub fn tail() {}\n";
const HEAD_FILE: &str = "//! Product, changed.\n\npub fn keep() -> u8 {\n    2\n}\n\n/// Tests.\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn new() {}\n}\n\npub fn tail() {}\n\n#[cfg(all(test, feature = \"x\"))]\nmod extra {\n    #[test]\n    fn more() {}\n}\n\n#[cfg(test)]\nmod declared;\n";

#[test]
fn the_splice_takes_only_test_modules_and_keeps_every_product_byte() {
    let got = splice(BASE_FILE, HEAD_FILE).unwrap();
    let want = "//! Product.\n\npub fn keep() -> u8 {\n    1\n}\n\n/// Tests.\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn new() {}\n}\n\npub fn tail() {}\n\n#[cfg(all(test, feature = \"x\"))]\nmod extra {\n    #[test]\n    fn more() {}\n}\n\n#[cfg(test)]\nmod declared;\n";
    assert_eq!(got, want);
    let (before, after) = BASE_FILE.split_once("#[cfg(test)]").unwrap();
    let after = after.split_once("}\n}\n").unwrap().1;
    assert!(
        got.starts_with(before),
        "product bytes before the module moved"
    );
    assert!(
        got.contains(&format!("}}\n}}\n{after}")),
        "product bytes after the module moved"
    );
}

/// Only `cfg(test)` and `cfg(all(test, ...))` modules are taken: `cfg(not(test))`,
/// `cfg(any(test, ...))` (it also builds without `test`) and other attributes are product.
#[test]
fn a_splice_leaves_modules_that_are_not_test_only() {
    let head = format!(
        "{BASE_FILE}\n#[cfg(not(test))]\nmod a {{}}\n\n#[cfg(any(test, feature = \"x\"))]\nmod b {{}}\n\n#[allow(dead_code)]\nmod c {{}}\n\n#[cfg(all(test, unix))]\nmod d {{}}\n"
    );
    assert_eq!(
        splice(BASE_FILE, &head).unwrap(),
        format!("{BASE_FILE}\n#[cfg(all(test, unix))]\nmod d {{}}\n")
    );
}

#[test]
fn a_splice_never_replaces_a_product_module() {
    let base = "pub mod tests {\n    pub fn api() {}\n}\n";
    let head = "#[cfg(test)]\nmod tests {\n    #[test]\n    fn a() {}\n}\n";
    let got = splice(base, head);
    assert_eq!(
        got,
        Err("module tests is a product module on the base".to_owned())
    );
    let unparsed = splice(base, "no rust here {").unwrap_err();
    assert_ne!(unparsed, "");
}

const RUSTC_JSON: &str = r#"{"reason":"compiler-artifact","package_id":"x"}
{"reason":"compiler-message","message":{"level":"error","spans":[{"file_name":"crates/wisp/tests/it/zonal.rs","is_primary":true,"expansion":null},{"file_name":"crates/wisp/src/lib.rs","is_primary":false}]}}
{"reason":"compiler-message","message":{"level":"warning","spans":[{"file_name":"crates/wisp/tests/it/warned.rs","is_primary":true}]}}
{"reason":"compiler-message","message":{"level":"error","spans":[{"file_name":"crates/wisp/src/macros.rs","is_primary":true,"expansion":{"span":{"file_name":"/tree/crates/wisp/src/region.rs","is_primary":false}}}]}}
{"reason":"compiler-message","message":{"level":"error","spans":[],"message":"aborting due to 2 previous errors"}}
not json
"#;

fn overlay() -> Overlay {
    Overlay::from([
        (
            PathBuf::from("crates/wisp/tests/it/zonal.rs"),
            Applied::Copied(b"head".to_vec()),
        ),
        (
            PathBuf::from("crates/wisp/src/region.rs"),
            Applied::Spliced("spliced".to_owned()),
        ),
        (
            PathBuf::from("crates/wisp/tests/it/main.rs"),
            Applied::CopiedNew(b"mod zonal;".to_vec()),
        ),
        (
            PathBuf::from("crates/wisp/tests/it/old.rs"),
            Applied::Deleted,
        ),
    ])
}

#[test]
fn rustc_errors_in_two_files_stub_exactly_those_two() {
    let errors = error_files(RUSTC_JSON, Path::new("/tree"));
    assert_eq!(
        errors,
        BTreeSet::from([
            PathBuf::from("crates/wisp/src/macros.rs"),
            PathBuf::from("crates/wisp/src/region.rs"),
            PathBuf::from("crates/wisp/tests/it/zonal.rs"),
        ])
    );
    assert_eq!(
        stub_plan(&overlay(), &errors),
        BTreeSet::from([
            PathBuf::from("crates/wisp/src/region.rs"),
            PathBuf::from("crates/wisp/tests/it/zonal.rs"),
        ])
    );
}

/// A builder that fails `fails` times, naming the fixture's files, and counts its calls.
fn fake_builds(
    fails: usize,
    errors: &BTreeSet<PathBuf>,
) -> (BaseBuild, Vec<Option<BTreeSet<PathBuf>>>) {
    let mut calls = Vec::new();
    let mut build = |stubs: Option<&BTreeSet<PathBuf>>| -> Result<Build, String> {
        calls.push(stubs.cloned());
        Ok(Build {
            ok: calls.len() > fails,
            error_files: errors.clone(),
        })
    };
    let got = build_base(&mut build, &overlay()).unwrap();
    (got, calls)
}

#[test]
fn a_second_failed_build_is_base_build_failed_with_no_third_build() {
    let errors = error_files(RUSTC_JSON, Path::new("/tree"));
    let stubs = BTreeSet::from([
        PathBuf::from("crates/wisp/src/region.rs"),
        PathBuf::from("crates/wisp/tests/it/zonal.rs"),
    ]);
    let (got, calls) = fake_builds(2, &errors);
    assert_eq!(
        got,
        BaseBuild::Failed("the base build failed again after stubbing 2 files".to_owned())
    );
    assert_eq!(calls, [None, Some(stubs.clone())]);

    let (got, calls) = fake_builds(1, &errors);
    assert_eq!(got, BaseBuild::Built(stubs));
    assert_eq!(calls.len(), 2);

    let (got, calls) = fake_builds(0, &errors);
    assert_eq!(got, BaseBuild::Built(BTreeSet::new()));
    assert_eq!(calls, [None]);
}

#[test]
fn a_first_failure_with_nothing_stubbable_is_base_build_failed_at_once() {
    let (got, calls) = fake_builds(
        9,
        &BTreeSet::from([PathBuf::from("crates/sprout/src/lib.rs")]),
    );
    assert_eq!(
        got,
        BaseBuild::Failed("the base build failed in no file the PR's tests changed".to_owned())
    );
    assert_eq!(calls, [None]);
}

#[test]
fn junit_cases_read_pass_fail_and_leave_skipped_out() {
    let xml = r#"<testsuites><testsuite name="wisp::it">
<testcase name="a::passes" classname="wisp::it" timestamp="t" time="0.1"></testcase>
<testcase name="a::empty" classname="wisp::it" time="0.0"/>
<testcase name="a::fails" classname="wisp::it" time="0.2"><failure type="test failure">boom</failure></testcase>
<testcase name="a::errors" classname="wisp::it" time="0.2"><error type="x"/></testcase>
<testcase name="a::skipped" classname="wisp::it" time="0"><skipped/></testcase>
</testsuite></testsuites>"#;
    let got = junit_results(xml).unwrap();
    let key = |n: &str| ("wisp::it".to_owned(), n.to_owned());
    assert_eq!(
        got,
        BTreeMap::from([
            (key("a::passes"), true),
            (key("a::empty"), true),
            (key("a::fails"), false),
            (key("a::errors"), false),
        ])
    );
}

#[test]
fn rows_and_summary_use_the_fixed_vocabulary() {
    let row = |name: &str, base, head| Row {
        binary: "wisp::it".to_owned(),
        name: name.to_owned(),
        base,
        head,
    };
    let rows = [
        row("a", BaseResult::Fail, HeadResult::Pass),
        row("b", BaseResult::Pass, HeadResult::Pass),
        row("c", BaseResult::PassMarked, HeadResult::Fail),
        row("d", BaseResult::NeedsNewApi, HeadResult::Pass),
        row("e", BaseResult::HeavySkip, HeadResult::NotRun),
        row("f", BaseResult::BaseBuildFailed, HeadResult::Pass),
        row("g", BaseResult::NotRun, HeadResult::NotRun),
    ];
    let lines: Vec<String> = rows.iter().map(row_line).collect();
    assert_eq!(
        lines,
        [
            "base-red: wisp::it a base=fail head=pass",
            "base-red: wisp::it b base=pass head=pass",
            "base-red: wisp::it c base=pass-marked head=fail",
            "base-red: wisp::it d base=needs-new-api head=pass",
            "base-red: wisp::it e base=heavy-skip head=not-run",
            "base-red: wisp::it f base=base-build-failed head=pass",
            "base-red: wisp::it g base=not-run head=not-run",
        ]
    );
    assert_eq!(
        summary_line(&rows),
        "base-red: summary: 1 red on base, 2 pass on base, 1 need new API, 1 heavy"
    );
}

// Planning rows.

fn base_red_ran(stub: &Stub) -> bool {
    stub.detached_steps().iter().any(|s| s.name == "base-red")
}

#[test]
fn base_red_is_planned_only_with_its_flag_and_never_on_the_merge_train_or_all() {
    for (args, want) in [
        (&[][..], false),
        (&["--base-red"][..], true),
        (&["--train", "--base-red"][..], true),
        (
            &["--train", "--base", "origin/main", "--base-red"][..],
            false,
        ),
        (&["--all", "--base-red"][..], false),
    ] {
        let mut stub = Stub::new(None, &["crates/wisp/tests/it/a.rs"]);
        let (ok, lines) = check(&mut stub, args).unwrap();
        assert!(ok, "{args:?}: {lines:?}");
        assert_eq!(base_red_ran(&stub), want, "{args:?}: {lines:?}");
        assert_eq!(
            lines.iter().any(|l| l.starts_with("step base-red: ok (")),
            want,
            "{args:?}: {lines:?}"
        );
    }
}

/// A diff with no Rust file plans no `base-red` step, so a docs-only
/// diff adds no worktree and runs no cargo.
#[test]
fn base_red_is_not_planned_without_a_changed_rust_file() {
    for changed in ["docs/a.md", "crates/wisp/Cargo.toml"] {
        let mut stub = Stub::new(None, &[changed]);
        let (ok, lines) = check(&mut stub, &["--base-red"]).unwrap();
        assert!(ok, "{changed}: {lines:?}");
        assert!(!base_red_ran(&stub), "{changed}: {lines:?}");
        assert!(
            !lines.iter().any(|l| l.contains("base-red")),
            "{changed}: {lines:?}"
        );
    }
}

#[test]
fn base_red_starts_after_test_and_test_budget_with_their_selection() {
    let mut stub = Stub::new(None, &["crates/sprout/src/lib.rs"]);
    let (ok, lines) = check(&mut stub, &["--base-red", "--base", "origin/dev"]).unwrap();
    assert!(ok, "{lines:?}");
    let ran = stub.ran_steps();
    let at = |name: &str| ran.iter().position(|s| s.name == name).unwrap();
    assert!(at("base-red") > at("test-budget"), "{ran:?}");
    assert!(at("base-red") > at("test"), "{ran:?}");
    let base_red = ran.iter().find(|s| s.name == "base-red").unwrap();
    assert_eq!(
        base_red.args,
        names(&[
            "origin/dev",
            "-p",
            "hearth",
            "-p",
            "sprout",
            "-p",
            "wisp",
            "--features",
            "sprout/gcs,sprout/s3"
        ])
    );
    let line = |name: &str| {
        lines
            .iter()
            .position(|l| l.starts_with(&format!("step {name}:")))
            .unwrap()
    };
    assert!(line("base-red") > line("test-budget"), "{lines:?}");
}

#[test]
fn base_red_stops_after_a_test_failure() {
    let mut stub = Stub::new(Some("test"), &["crates/wisp/tests/it/a.rs"]);
    let (ok, lines) = check(&mut stub, &["--base-red"]).unwrap();
    assert!(!ok, "{lines:?}");
    assert!(!base_red_ran(&stub), "{lines:?}");
    assert!(
        lines.contains(&"step base-red: not run".to_owned()),
        "{lines:?}"
    );
}

// Orchestration on a temp repository with a fake cargo.

/// [`put`] with the parent directories made first.
fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    put(path, text).unwrap();
}

/// A fake cargo: `metadata` prints one package with a lib and an `it` test; `test --no-run`
/// passes (or runs `build`); `nextest run` writes the `JUnit` file named by `BASE_XML` in the base tree and
/// `HEAD_XML` elsewhere. `SLOW=1` makes `metadata` hang.
fn fake_cargo(dir: &Path, base_xml: &str, head_xml: &str) -> PathBuf {
    fake_cargo_building(dir, base_xml, head_xml, "exit 0")
}

/// The metadata of one package `p` with a lib and an `it` test.
const ONE_PACKAGE: &str = r#"printf '{"packages":[{"name":"p","targets":[{"name":"p","kind":["lib"],"src_path":"%s/crates/p/src/lib.rs"},{"name":"it","kind":["test"],"src_path":"%s/crates/p/tests/it/main.rs"}]}]}' "$here" "$here""#;

/// [`fake_cargo`] whose `test --no-run` runs `build`.
fn fake_cargo_building(dir: &Path, base_xml: &str, head_xml: &str, build: &str) -> PathBuf {
    fake_cargo_with(dir, ONE_PACKAGE, base_xml, head_xml, build)
}

/// [`fake_cargo_building`] whose `metadata` runs `metadata`. Every call appends
/// `<cwd>|<CARGO_TARGET_DIR>|<args>` to `target/cargo.log` beside the script.
fn fake_cargo_with(
    dir: &Path,
    metadata: &str,
    base_xml: &str,
    head_xml: &str,
    build: &str,
) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    let path = dir.join("fake-cargo");
    write(
        &path,
        &format!(
            r#"#!/bin/sh
here=$(pwd -P)
out=$(dirname "$0")/target
mkdir -p "$out"
printf '%s|%s|%s\n' "$here" "$CARGO_TARGET_DIR" "$*" >> "$out/cargo.log"
case "$1" in
metadata)
  [ -n "$SLOW" ] && sleep 60
  {metadata} ;;
test) {build} ;;
nextest)
  mkdir -p target/nextest/pr
  case "$here" in
  */target/base-red/tree) cat > target/nextest/pr/junit.xml <<'EOF'
{base_xml}
EOF
  ;;
  *) cat > target/nextest/pr/junit.xml <<'EOF'
{head_xml}
EOF
  ;;
  esac ;;
esac
"#
        ),
    );
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn case(name: &str, failed: bool) -> String {
    let body = if failed { "<failure/>" } else { "" };
    format!("<testcase name=\"{name}\" classname=\"p::it\" time=\"0.1\">{body}</testcase>")
}

/// A repository whose head changes `tests/it/a.rs` (two tests) on top of the base.
fn repo() -> TempDir {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    git(root, &["init", "-q"]).unwrap();
    write(&root.join(".gitignore"), "target/\nfake-cargo\n");
    write(&root.join("crates/p/Cargo.toml"), "[package]\n");
    write(
        &root.join("crates/p/src/lib.rs"),
        "pub fn f() -> u8 {\n    1\n}\n",
    );
    write(&root.join("crates/p/tests/it/main.rs"), "mod a;\n");
    write(
        &root.join("crates/p/tests/it/a.rs"),
        "#[test]\nfn kept() {}\n",
    );
    git(root, &["add", "."]).unwrap();
    git(root, &["commit", "-q", "-m", "base"]).unwrap();
    git(root, &["tag", "base"]).unwrap();
    write(
        &root.join("crates/p/tests/it/a.rs"),
        "#[test]\nfn kept() {}\n\n#[test]\nfn red() {\n    assert_eq!(p::f(), 2);\n}\n\n// base-red: pins the old value\n#[test]\nfn green() {}\n",
    );
    git(root, &["commit", "-q", "-am", "head"]).unwrap();
    dir
}

fn run(root: &Path, program: &Path, deadline: Duration) -> (bool, Vec<String>) {
    let mut out = Vec::new();
    let ok = run_with(
        root,
        "base",
        &[],
        program.to_str().unwrap(),
        deadline,
        &mut out,
    );
    let text = String::from_utf8(out).unwrap();
    (ok, text.lines().map(str::to_owned).collect())
}

fn assert_tree_removed(root: &Path) {
    assert!(!root.join("target/base-red/tree").exists());
    assert!(!root.join(".git/worktrees").exists());
}

#[test]
fn a_run_reports_each_changed_test_and_never_a_result_nextest_did_not_give() {
    let dir = repo();
    let root = dir.path();
    let base_xml = format!(
        "<testsuites>{}{}</testsuites>",
        case("a::red", true),
        case("a::kept", false)
    );
    let head_xml = format!(
        "<testsuites>{}{}</testsuites>",
        case("a::red", false),
        case("a::green", false)
    );
    let program = fake_cargo(root, &base_xml, &head_xml);
    write(
        &root.join("target/nextest/pr/junit.xml"),
        "the test step's report",
    );
    let (ok, lines) = run(root, &program, Duration::from_secs(60));
    assert!(ok, "{lines:?}");
    let rows: Vec<&String> = lines
        .iter()
        .filter(|l| l.starts_with("base-red: p::it") || l.contains("summary") || l.contains("warn"))
        .collect();
    assert_eq!(
        rows,
        [
            "base-red: warn: p::it a::green: nextest did not run it on the base",
            "base-red: p::it a::green base=not-run head=pass",
            "base-red: p::it a::red base=fail head=pass",
            "base-red: summary: 1 red on base, 0 pass on base, 0 need new API, 0 heavy",
        ],
        "{lines:?}"
    );
    let report = std::fs::read_to_string(root.join("target/nextest/pr/junit.xml")).unwrap();
    assert_eq!(report, "the test step's report");
    let table = std::fs::read_to_string(root.join("target/base-red/report.md")).unwrap();
    assert!(
        table.contains("| `p::it` | `a::red` | fail | pass |"),
        "{table}"
    );
    assert_tree_removed(root);
}

#[test]
fn a_marked_test_that_passes_on_the_base_reads_pass_marked() {
    let dir = repo();
    let root = dir.path();
    let base_xml = format!(
        "<testsuites>{}{}</testsuites>",
        case("a::red", false),
        case("a::green", false)
    );
    let program = fake_cargo(root, &base_xml, &base_xml);
    let (ok, lines) = run(root, &program, Duration::from_secs(60));
    assert!(ok, "{lines:?}");
    assert!(
        lines.contains(&"base-red: p::it a::green base=pass-marked head=pass".to_owned()),
        "{lines:?}"
    );
    assert!(
        lines.contains(&"base-red: p::it a::red base=pass head=pass".to_owned()),
        "{lines:?}"
    );
    assert_tree_removed(root);
}

#[test]
fn a_deadline_kills_cargo_removes_the_tree_and_still_ends_ok() {
    let dir = repo();
    let root = dir.path();
    let program = fake_cargo(root, "", "");
    let slow = root.join("slow-cargo");
    write(
        &slow,
        &format!("#!/bin/sh\nSLOW=1 exec {} \"$@\"\n", program.display()),
    );
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&slow, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let (ok, lines) = run(root, &slow, Duration::from_secs(1));
    assert!(ok, "{lines:?}");
    assert!(
        lines.contains(&"base-red: warn: deadline of 1 s reached during the metadata".to_owned()),
        "{lines:?}"
    );
    assert_eq!(
        lines.last().map(String::as_str),
        Some("base-red: summary: 0 red on base, 0 pass on base, 0 need new API, 0 heavy")
    );
    assert_tree_removed(root);
}

#[test]
fn a_setup_failure_is_a_warning_and_the_step_ends_ok() {
    let dir = TempDir::new().unwrap();
    let (ok, lines) = run(
        dir.path(),
        Path::new("/nonexistent/cargo"),
        Duration::from_secs(5),
    );
    assert!(ok, "{lines:?}");
    assert!(
        lines
            .first()
            .is_some_and(|l| l.starts_with("base-red: warn: git merge-base base HEAD")),
        "{lines:?}"
    );
}

#[test]
fn a_test_listed_heavy_runs_on_neither_side() {
    let dir = repo();
    let root = dir.path();
    write(
        &root.join(".config/heavy-tests.toml"),
        "[\"p::it\"]\n\"a::red\" = \"budget_s=60 | slow\"\n",
    );
    let xml = format!(
        "<testsuites>{}{}</testsuites>",
        case("a::red", false),
        case("a::green", false)
    );
    let program = fake_cargo(root, &xml, &xml);
    let (ok, lines) = run(root, &program, Duration::from_secs(60));
    assert!(ok, "{lines:?}");
    assert!(
        lines.contains(&"base-red: p::it a::red base=heavy-skip head=not-run".to_owned()),
        "{lines:?}"
    );
    assert!(
        lines.contains(&"base-red: p::it a::green base=pass-marked head=pass".to_owned()),
        "{lines:?}"
    );
    assert_eq!(
        lines.last().map(String::as_str),
        Some("base-red: summary: 0 red on base, 1 pass on base, 0 need new API, 1 heavy")
    );
}

/// The head test file calls nothing new here, but the fake build fails while it holds the head
/// text, as a file needing a new API would: the stub puts the base text back, the second build
/// passes, and its tests read `needs-new-api` while the head still runs them.
#[test]
fn a_test_file_the_base_cannot_build_reads_needs_new_api() {
    let dir = repo();
    let root = dir.path();
    let xml = format!(
        "<testsuites>{}{}</testsuites>",
        case("a::red", false),
        case("a::green", false)
    );
    let build = r#"if grep -q 'fn red' crates/p/tests/it/a.rs; then printf '{"reason":"compiler-message","message":{"level":"error","spans":[{"file_name":"crates/p/tests/it/a.rs","is_primary":true}]}}\n'; exit 101; fi; exit 0"#;
    let program = fake_cargo_building(root, "<testsuites></testsuites>", &xml, build);
    let (ok, lines) = run(root, &program, Duration::from_secs(60));
    assert!(ok, "{lines:?}");
    let rows: Vec<&String> = lines
        .iter()
        .filter(|l| l.starts_with("base-red: p::it"))
        .collect();
    assert_eq!(
        rows,
        [
            "base-red: p::it a::green base=needs-new-api head=pass",
            "base-red: p::it a::red base=needs-new-api head=pass",
        ],
        "{lines:?}"
    );
    assert_tree_removed(root);
}

/// A deadline in the base build kills it, starts no head run, and reports both columns not run.
/// The deadline leaves the setup before the build (metadata, worktree, splice) room on a loaded
/// host, so it lands in the 60 s build and never before it.
#[test]
fn a_deadline_in_the_base_build_leaves_both_columns_not_run() {
    let dir = repo();
    let root = dir.path();
    let program = fake_cargo_building(root, "", "", "sleep 60");
    let (ok, lines) = run(root, &program, Duration::from_secs(10));
    assert!(ok, "{lines:?}");
    let said: Vec<&String> = lines
        .iter()
        .filter(|l| l.contains("warn") || l.starts_with("base-red: p::it"))
        .collect();
    assert_eq!(
        said,
        [
            "base-red: warn: deadline of 10 s reached during the base build 1",
            "base-red: warn: deadline of 10 s reached before the head run",
            "base-red: p::it a::green base=not-run head=not-run",
            "base-red: p::it a::red base=not-run head=not-run",
        ],
        "{lines:?}"
    );
    assert_tree_removed(root);
}

/// A head test module that cannot be spliced (its name is a product module on the base) keeps
/// its tests out of the base run, where a base test of the same name would answer for them, and
/// still runs them at the head.
#[test]
fn a_test_in_a_file_that_cannot_be_spliced_is_not_run_on_the_base() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    git(root, &["init", "-q"]).unwrap();
    write(&root.join(".gitignore"), "target/\nfake-cargo\n");
    write(&root.join("crates/p/Cargo.toml"), "[package]\n");
    write(
        &root.join("crates/p/src/lib.rs"),
        "pub mod tests {\n    #[test]\n    fn same() {}\n}\n",
    );
    write(&root.join("crates/p/tests/it/main.rs"), "\n");
    git(root, &["add", "."]).unwrap();
    git(root, &["commit", "-q", "-m", "base"]).unwrap();
    git(root, &["tag", "base"]).unwrap();
    write(
        &root.join("crates/p/src/lib.rs"),
        "#[cfg(test)]\nmod tests {\n    #[test]\n    fn same() {\n        assert!(false);\n    }\n}\n",
    );
    git(root, &["commit", "-q", "-am", "head"]).unwrap();
    let xml = "<testsuites><testcase name=\"tests::same\" classname=\"p\" time=\"0.1\"></testcase></testsuites>";
    let program = fake_cargo(root, xml, xml);
    let (ok, lines) = run(root, &program, Duration::from_secs(60));
    assert!(ok, "{lines:?}");
    let said: Vec<&String> = lines
        .iter()
        .filter(|l| l.contains("warn") || l.starts_with("base-red: p "))
        .collect();
    assert_eq!(
        said,
        [
            "base-red: warn: crates/p/src/lib.rs: cannot splice: module tests is a product module on the base; its 1 changed tests are not run on the base",
            "base-red: p tests::same base=not-run head=pass",
        ],
        "{lines:?}"
    );
    assert_tree_removed(root);
}

/// `diff.noprefix` or `diff.mnemonicPrefix` in the repository's git config must not hide the
/// changed tests: the hunk diff pins its own prefixes.
#[test]
fn diff_prefix_config_does_not_hide_the_changed_tests() {
    for (key, value) in [("diff.noprefix", "true"), ("diff.mnemonicPrefix", "true")] {
        let dir = repo();
        let root = dir.path();
        git(root, &["config", key, value]).unwrap();
        let base_xml = format!(
            "<testsuites>{}{}</testsuites>",
            case("a::red", true),
            case("a::green", false)
        );
        let program = fake_cargo(root, &base_xml, &base_xml);
        let (ok, lines) = run(root, &program, Duration::from_secs(60));
        assert!(ok, "{key}: {lines:?}");
        assert_eq!(
            lines.last().map(String::as_str),
            Some("base-red: summary: 1 red on base, 1 pass on base, 0 need new API, 0 heavy"),
            "{key}: {lines:?}"
        );
    }
}

/// `cargo xtask check base-red` dispatches to its own command: a bad flag is its usage error,
/// exit 2, not another tier's.
#[test]
fn the_base_red_command_refuses_a_bad_flag_with_its_usage() {
    let out = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(["check", "base-red", "--nope"])
        .env_remove("TESTSLOT")
        .env_remove("XTASK_UNDER_TESTSLOT")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.trim_end(),
        format!("xtask: {}", xtask::check::base_red::BASE_RED_USAGE),
        "{out:?}"
    );
}

/// The `target/cargo.log` calls of `command` (`test`, `nextest`) as (cwd, target dir, args).
fn calls(root: &Path, command: &str) -> Vec<(String, String, String)> {
    std::fs::read_to_string(root.join("target/cargo.log"))
        .unwrap()
        .lines()
        .filter_map(|line| {
            let (cwd, rest) = line.split_once('|')?;
            let (target, args) = rest.split_once('|')?;
            args.starts_with(command)
                .then(|| (cwd.to_owned(), target.to_owned(), args.to_owned()))
        })
        .collect()
}

#[test]
fn the_base_builds_and_runs_in_its_own_target_with_the_exact_filter() {
    let dir = repo();
    let root = dir.path();
    let xml = format!(
        "<testsuites>{}{}</testsuites>",
        case("a::red", false),
        case("a::green", false)
    );
    let program = fake_cargo(root, &xml, &xml);
    let (ok, lines) = run(root, &program, Duration::from_secs(60));
    assert!(ok, "{lines:?}");
    let here = root.canonicalize().unwrap().display().to_string();
    let tree = format!("{here}/target/base-red/tree");
    let target = root.join("target/base-red/target").display().to_string();
    let nextest = "nextest run --profile pr --no-fail-fast --no-tests=warn --locked -p p --test it -E (binary_id(=p::it) & test(=a::red)) | (binary_id(=p::it) & test(=a::green))";
    assert_eq!(
        calls(root, "test "),
        [(
            tree.clone(),
            target.clone(),
            "test --no-run --no-fail-fast --message-format json --locked -p p --test it".to_owned()
        )]
    );
    let runs = calls(root, "nextest ");
    assert_eq!(runs.len(), 2, "{runs:?}");
    assert_eq!(
        runs.first(),
        Some(&(tree, target.clone(), nextest.to_owned()))
    );
    let (cwd, head_target, args) = runs.last().unwrap();
    assert_eq!((cwd.as_str(), args.as_str()), (here.as_str(), nextest));
    assert_ne!(
        head_target, &target,
        "the head rerun keeps the normal target"
    );
}

/// A new copied file is stubbed as an empty module and a spliced file gets its base text back.
#[test]
fn a_stub_empties_a_new_file_and_restores_a_spliced_one() {
    let dir = repo();
    let root = dir.path();
    let base_lib = "pub fn f() -> u8 {\n    1\n}\n";
    write(
        &root.join("crates/p/src/lib.rs"),
        "pub fn f() -> u8 {\n    2\n}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn spliced() {}\n}\n",
    );
    write(
        &root.join("crates/p/tests/it/new.rs"),
        "#[test]\nfn added() {}\n",
    );
    git(root, &["add", "."]).unwrap();
    git(root, &["commit", "-q", "-m", "more"]).unwrap();
    let build = r#"if [ ! -f "$out/first.new" ]; then
  cp crates/p/tests/it/new.rs "$out/first.new"; cp crates/p/src/lib.rs "$out/first.lib"
  printf '{"reason":"compiler-message","message":{"level":"error","spans":[{"file_name":"crates/p/tests/it/new.rs","is_primary":true},{"file_name":"crates/p/src/lib.rs","is_primary":true}]}}\n'
  exit 101
fi
cp crates/p/tests/it/new.rs "$out/second.new"; cp crates/p/src/lib.rs "$out/second.lib""#;
    let xml = "<testsuites></testsuites>";
    let program = fake_cargo_building(root, xml, xml, build);
    let (ok, lines) = run(root, &program, Duration::from_secs(60));
    assert!(ok, "{lines:?}");
    let saw = |name: &str| std::fs::read_to_string(root.join("target").join(name)).unwrap();
    assert_eq!(saw("first.new"), "#[test]\nfn added() {}\n");
    assert_eq!(
        saw("first.lib"),
        format!("{base_lib}\n#[cfg(test)]\nmod tests {{\n    #[test]\n    fn spliced() {{}}\n}}\n")
    );
    assert_eq!(saw("second.new"), "");
    assert_eq!(saw("second.lib"), base_lib);
}

/// A package or a test target only the head has reads `needs-new-api`; the build never selects
/// it, so the other tests keep their own result.
#[test]
fn a_package_or_test_target_the_base_lacks_leaves_the_other_results() {
    let dir = repo();
    let root = dir.path();
    git(root, &["tag", "-f", "base"]).unwrap();
    write(
        &root.join("crates/p/Cargo.toml"),
        "[package]\n# extra target\n",
    );
    write(
        &root.join("crates/p/tests/it/a.rs"),
        "#[test]\nfn kept() {}\n\n#[test]\nfn red() {}\n",
    );
    write(
        &root.join("crates/p/tests/extra.rs"),
        "#[test]\nfn alone() {}\n",
    );
    write(&root.join("crates/q/Cargo.toml"), "[package]\n");
    write(
        &root.join("crates/q/tests/it/main.rs"),
        "#[test]\nfn other() {}\n",
    );
    git(root, &["add", "."]).unwrap();
    git(root, &["commit", "-q", "-m", "head targets"]).unwrap();
    let metadata = r#"t() { printf '{"name":"%s","kind":["test"],"src_path":"%s/%s"}' "$1" "$here" "$2"; }
  extra=; grep -q extra crates/p/Cargo.toml && extra=",$(t extra crates/p/tests/extra.rs)"
  q=; [ -f crates/q/Cargo.toml ] && q=",{\"name\":\"q\",\"targets\":[$(t it crates/q/tests/it/main.rs)]}"
  printf '{"packages":[{"name":"p","targets":[%s%s]}%s]}' "$(t it crates/p/tests/it/main.rs)" "$extra" "$q""#;
    let build = r#"if [ -e crates/q ]; then echo present > "$out/q"; fi"#;
    let xml = format!("<testsuites>{}</testsuites>", case("a::red", true));
    let program = fake_cargo_with(root, metadata, &xml, &xml, build);
    let (ok, lines) = run(root, &program, Duration::from_secs(60));
    assert!(ok, "{lines:?}");
    let base: Vec<&str> = lines
        .iter()
        .filter(|l| l.starts_with("base-red: p::") || l.starts_with("base-red: q::"))
        .filter_map(|l| l.split_once(" head=").map(|(base, _)| base))
        .collect();
    assert_eq!(
        base,
        [
            "base-red: p::extra alone base=needs-new-api",
            "base-red: p::it a::red base=fail",
            "base-red: q::it other base=needs-new-api",
        ],
        "{lines:?}"
    );
    assert!(
        lines.contains(
            &"base-red: warn: q::it other: the base has no such package or test target".to_owned()
        ),
        "{lines:?}"
    );
    let build_args: Vec<String> = calls(root, "test ").into_iter().map(|c| c.2).collect();
    assert_eq!(
        build_args,
        ["test --no-run --no-fail-fast --message-format json --locked -p p --test it"]
    );
    assert!(!root.join("target/q").exists(), "q was applied to the base");
}

/// Every path under `dir`, relative to it.
fn paths_under(dir: &Path) -> BTreeSet<PathBuf> {
    let mut found = BTreeSet::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(at) = stack.pop() {
        for entry in std::fs::read_dir(at).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path.clone());
            }
            found.insert(path.strip_prefix(dir).unwrap().to_path_buf());
        }
    }
    found
}

/// The base tree is a repository of its own: `git` works in it, also from a shallow root, and
/// nothing is added to or removed from the root's `.git`, which `cargo mutants` copies meanwhile.
#[test]
fn the_base_tree_has_its_own_git_and_leaves_the_roots_alone() {
    let source = repo();
    let from = source.path();
    write(&from.join("later.txt"), "x\n");
    git(from, &["add", "."]).unwrap();
    git(from, &["commit", "-q", "-m", "third"]).unwrap();
    let scratch = TempDir::new().unwrap();
    let url = format!("file://{}", from.display());
    git(
        scratch.path(),
        &["clone", "-q", "--depth", "2", &url, "shallow"],
    )
    .unwrap();
    let root = scratch.path().join("shallow");
    assert!(root.join(".git/shallow").is_file());
    // The merge base is `head`, whose parent the clone does not have.
    let build = r#"{ git ls-files crates/p/tests; git log --format=%s; } > "$out/tree-git" 2>&1
[ -e "$out/../.git/worktrees" ] && echo worktrees >> "$out/tree-git"
exit 0"#;
    let xml = "<testsuites></testsuites>";
    let program = fake_cargo_building(&root, xml, xml, build);
    write(
        &root.join("crates/p/tests/it/a.rs"),
        "#[test]\nfn red() {}\n",
    );
    git(&root, &["commit", "-q", "-am", "fourth"]).unwrap();
    let before = paths_under(&root.join(".git"));
    let mut out = Vec::new();
    assert!(run_with(
        &root,
        "HEAD~2",
        &[],
        program.to_str().unwrap(),
        Duration::from_secs(60),
        &mut out,
    ));
    let said = std::fs::read_to_string(root.join("target/tree-git"))
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out)));
    assert_eq!(
        said,
        "crates/p/tests/it/a.rs\ncrates/p/tests/it/main.rs\nhead\n"
    );
    assert_eq!(paths_under(&root.join(".git")), before);
    assert_tree_removed(&root);
}

#[test]
fn the_step_deadline_is_900_s_and_its_override_names_the_variable() {
    let step = step("origin/main", None);
    assert_eq!(
        xtask::check::deadline_for(&step, None),
        Some(Duration::from_mins(15))
    );
    assert_eq!(
        xtask::check::deadline_for(&step, Some("5")),
        Some(Duration::from_secs(5))
    );
    assert_eq!(
        xtask::check::BASE_RED_DEADLINE_ENV,
        "XTASK_BASE_RED_DEADLINE_SECS"
    );
}

#[test]
fn the_standalone_command_compares_with_origin_main_by_default() {
    let dir = repo();
    let mut out = Vec::new();
    assert_eq!(
        xtask::check::base_red::command(&[], dir.path(), &mut out),
        Ok(true)
    );
    let text = String::from_utf8(out).unwrap();
    assert!(
        text.starts_with("base-red: warn: git merge-base origin/main HEAD"),
        "{text}"
    );
}

#[test]
fn the_memory_floor_reads_mem_total_and_refuses_under_48_gib() {
    let why = memory_floor(Some("MemTotal:       32505856 kB\nMemFree: 1 kB\n")).unwrap_err();
    assert!(why.contains("31 GiB") && why.contains("48 GiB"), "{why}");
    assert_eq!(memory_floor(Some("MemTotal:       50331648 kB\n")), Ok(()));
    assert!(
        memory_floor(Some(
            "MemTotal:       50331647 kB
"
        ))
        .is_err()
    );
    assert_eq!(memory_floor(Some("MemTotal:       65011712 kB\n")), Ok(()));
    assert_eq!(memory_floor(None), Ok(()));
    assert_eq!(
        memory_floor(Some("MemFree: 5 kB\nMemTotal: lots\n")),
        Ok(())
    );
}

#[test]
fn a_host_under_the_floor_skips_the_gate_step_with_a_warning() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let mut out = Vec::new();
    let ok = run_gate_step(
        root,
        &step("base", None),
        Some("MemTotal:       32505856 kB\n"),
        &mut out,
    );
    let text = String::from_utf8(out).unwrap();
    assert!(ok, "{text}");
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines[0].starts_with("base-red: warn: skipped: "), "{text}");
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("base-red: summary: 0 red on base")),
        "{text}"
    );
    assert!(root.join("target/base-red/report.md").is_file());
    assert!(!root.join("target/base-red/tree").exists());
    assert!(!root.join("target/cargo.log").exists());
}

#[test]
fn the_standalone_command_runs_on_a_small_host() {
    // `command` has no floor: with no git repository it reaches setup and warns about git,
    // never about memory, whatever the host size.
    let dir = TempDir::new().unwrap();
    let mut out = Vec::new();
    xtask::check::base_red::command(&[], dir.path(), &mut out).unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("warn: git merge-base"), "{text}");
    assert!(!text.contains("skipped:"), "{text}");
}
