//! The `check pr` test-time budget (#2711): the heavy-tier file, the nextest filter it makes,
//! and the `JUnit` check.

use xtask::test_budget::{
    BUDGET_SECS, GATE_FLAG_SECS, HEAVY_FILE, HEAVY_PROFILE, Heavy, PROFILE, filter, junit_cases,
    junit_flakes, junit_path, over_budget, parse_heavy,
};

const HEAVY: &str = r#"# a comment
["nimbus::it"]
"lemma_model::lemma_basudo_model" = "budget_s=60 | exhaustive model check" # trailing

[sprout]
"file::tests::slow" = 'budget_s=60 | single quotes'
"#;

fn heavy(binary: &str, name: &str) -> Heavy {
    Heavy {
        binary: binary.to_owned(),
        name: name.to_owned(),
        reason: "r".to_owned(),
        budget_s: Some(60),
        train: false,
    }
}

#[test]
fn heavy_file_lists_binary_test_and_reason() -> Result<(), String> {
    let parsed = parse_heavy(HEAVY)?;
    assert_eq!(
        parsed
            .iter()
            .map(|h| (h.binary.as_str(), h.name.as_str(), h.reason.as_str()))
            .collect::<Vec<_>>(),
        [
            (
                "nimbus::it",
                "lemma_model::lemma_basudo_model",
                "exhaustive model check"
            ),
            ("sprout", "file::tests::slow", "single quotes"),
        ]
    );
    assert_eq!(parse_heavy("")?, []);
    Ok(())
}

#[test]
fn heavy_file_refuses_a_missing_reason_a_repeat_and_odd_names() {
    for (text, message) in [
        ("[sprout]\n\"a\" = \"\"\n", "sprout a has no reason"),
        ("[sprout]\n\"a\" = \"  \"\n", "sprout a has no reason"),
        (
            "[sprout]\n\"a\" = \"budget_s=60 | x\"\n\"a\" = \"budget_s=60 | y\"\n",
            "sprout a is listed twice",
        ),
        (
            "\"a\" = \"budget_s=60 | x\"\n",
            "is not a nextest binary id",
        ),
        (
            "[sprout]\n\"a) | all()\" = \"budget_s=60 | x\"\n",
            "is not a nextest binary id",
        ),
        (
            "[\"st ore\"]\n\"a\" = \"budget_s=60 | x\"\n",
            "is not a nextest binary id",
        ),
    ] {
        let error = parse_heavy(text).unwrap_err();
        assert!(error.contains(message), "{text:?}: {error}");
    }
}

#[test]
fn filter_matches_exactly_the_listed_tests() {
    assert_eq!(filter(&[]), None);
    assert_eq!(
        filter(&[heavy("nimbus::it", "a::b"), heavy("sprout", "c")]).as_deref(),
        Some("(binary_id(=nimbus::it) & test(=a::b)) | (binary_id(=sprout) & test(=c))")
    );
}

const JUNIT: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites name="nextest-run" tests="3" failures="0" errors="0" time="45.2">
    <testsuite name="sprout" tests="2" disabled="0" errors="0" failures="0">
        <testcase name="file::tests::slow" classname="sprout" timestamp="2026-11-17T06:00:00Z" time="31.500">
        </testcase>
        <testcase name="file::tests::fast" classname="sprout" timestamp="2026-11-17T06:00:00Z" time="30.000"/>
    </testsuite>
    <testsuite name="nimbus::it" tests="1" disabled="0" errors="0" failures="0">
        <testcase name="lemma_model::lemma_basudo_model" classname="nimbus::it" timestamp="2026-11-17T06:00:00Z" time="200.25">
            <system-out>time="999"</system-out>
        </testcase>
        <testcase name="later::slower" classname="nimbus::it" timestamp="2026-11-17T06:00:00Z" time="45.0"/>
    </testsuite>
</testsuites>
"#;

#[test]
fn junit_cases_read_binary_name_and_seconds() -> Result<(), String> {
    let cases = junit_cases(JUNIT)?;
    assert_eq!(cases.len(), 4);
    assert_eq!(
        cases.first(),
        Some(&("sprout".to_owned(), "file::tests::slow".to_owned(), 31.5))
    );
    assert_eq!(cases.get(2).map(|c| c.2), Some(200.25));
    let missing = junit_cases("<testcase name=\"a\" classname=\"b\">").unwrap_err();
    assert!(missing.contains("time"), "{missing}");
    let bad = junit_cases("<testcase name=\"a\" classname=\"b\" time=\"x\">").unwrap_err();
    assert!(bad.contains("testcase time x"), "{bad}");
    Ok(())
}

#[test]
fn over_budget_names_unlisted_tests_over_thirty_seconds_slowest_first() -> Result<(), String> {
    let cases = junit_cases(JUNIT)?;
    let listed = [heavy("nimbus::it", "lemma_model::lemma_basudo_model")];
    // 30.0 s is at the budget, not over it; the listed 200 s test is allowed.
    assert_eq!(
        over_budget(&cases, &listed, BUDGET_SECS),
        [
            "nimbus::it later::slower 45.0s",
            "sprout file::tests::slow 31.5s"
        ]
    );
    // The same name in another binary is not listed.
    let other = [heavy("sprout", "lemma_model::lemma_basudo_model")];
    assert_eq!(over_budget(&cases, &other, BUDGET_SECS).len(), 3);
    assert_eq!(over_budget(&cases, &listed, 1_000.0), Vec::<String>::new());
    Ok(())
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous test writes its fixture files"
)]
fn check_step_warns_past_thirty_seconds_flags_past_ninety_and_never_fails_on_time()
-> Result<(), String> {
    let dir = xtask::tempdir::TempDir::new().map_err(|e| e.to_string())?;
    let root = dir.path().to_owned();
    std::fs::create_dir_all(root.join("crates")).map_err(|e| e.to_string())?;
    let report = junit_path(&root, PROFILE);
    std::fs::create_dir_all(root.join(".config")).map_err(|e| e.to_string())?;
    // No report: the step cannot run, which names the path under the root.
    let missing = xtask::test_budget::check(&root, &mut Vec::new()).unwrap_err();
    assert!(missing.contains("target/nextest/pr/junit.xml"), "{missing}");
    std::fs::create_dir_all(report.parent().ok_or("no parent")?).map_err(|e| e.to_string())?;
    let xml = r#"<testcase name="a::over_the_gate" classname="nimbus::it" time="91.0"/>
<testcase name="b::at_the_gate" classname="nimbus::it" time="90.0"/>
<testcase name="c::over_the_budget" classname="sprout" time="45.0"/>
<testcase name="d::at_the_budget" classname="sprout" time="30.0"/>"#;
    std::fs::write(&report, xml).map_err(|e| e.to_string())?;
    // No heavy-tier file: 91 s is flagged; 90 s and 45 s warn; 30 s is silent. Load sets a
    // gate's wall times, so none of them fails the step (#2711).
    let mut out = Vec::new();
    assert!(xtask::test_budget::check(&root, &mut out)?);
    let text = String::from_utf8_lossy(&out).into_owned();
    assert_eq!(
        text.lines().collect::<Vec<_>>(),
        [
            "test-budget: warn nimbus::it b::at_the_gate 90.0s is over 30 s in this run; if it is over 30 s alone, list it in .config/heavy-tests.toml",
            "test-budget: warn sprout c::over_the_budget 45.0s is over 30 s in this run; if it is over 30 s alone, list it in .config/heavy-tests.toml",
            "test-budget: flag nimbus::it a::over_the_gate 91.0s is over 90 s in this run; if it is over 30 s alone, make it faster or list it with a reason in .config/heavy-tests.toml (the open slow-test list is #4382)",
            "test-budget: summary: 2 warn, 1 flag (#4382 lists the slow tests; a test over 30 s alone is made faster or listed in .config/heavy-tests.toml)",
        ]
    );
    // Listing the 91 s test leaves only the two warnings.
    std::fs::write(
        root.join(HEAVY_FILE),
        "[\"nimbus::it\"]\n\"a::over_the_gate\" = \"budget_s=60 | slow\"\n",
    )
    .map_err(|e| e.to_string())?;
    out.clear();
    assert!(xtask::test_budget::check(&root, &mut out)?);
    // Two warnings and their summary; the summary counts the rows, so the flag count is 0 now.
    let text = String::from_utf8_lossy(&out).into_owned();
    assert_eq!(text.lines().count(), 3);
    assert!(text.contains("summary: 2 warn, 0 flag"), "{text}");
    const { assert!(GATE_FLAG_SECS > BUDGET_SECS) };
    Ok(())
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous test writes its fixture files"
)]
fn summary_counts_a_lone_flag_and_a_lone_warning() -> Result<(), String> {
    let dir = xtask::tempdir::TempDir::new().map_err(|e| e.to_string())?;
    let root = dir.path().to_owned();
    std::fs::create_dir_all(root.join("crates")).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(root.join(".config")).map_err(|e| e.to_string())?;
    let report = junit_path(&root, PROFILE);
    std::fs::create_dir_all(report.parent().ok_or("no parent")?).map_err(|e| e.to_string())?;
    for (xml, want) in [
        (
            r#"<testcase name="a::slow" classname="nimbus::it" time="95.0"/>"#,
            "test-budget: summary: 0 warn, 1 flag (",
        ),
        (
            r#"<testcase name="a::slow" classname="nimbus::it" time="35.0"/>"#,
            "test-budget: summary: 1 warn, 0 flag (",
        ),
    ] {
        std::fs::write(&report, xml).map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        assert!(xtask::test_budget::check(&root, &mut out)?);
        let text = String::from_utf8_lossy(&out).into_owned();
        assert_eq!(text.lines().count(), 2, "{text}");
        assert!(
            text.lines().last().is_some_and(|l| l.starts_with(want)),
            "{text}"
        );
    }
    Ok(())
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous test writes its fixture files"
)]
fn check_step_fails_on_a_report_with_no_test() -> Result<(), String> {
    let dir = xtask::tempdir::TempDir::new().map_err(|e| e.to_string())?;
    let root = dir.path().to_owned();
    std::fs::create_dir_all(root.join("crates")).map_err(|e| e.to_string())?;
    let report = junit_path(&root, PROFILE);
    std::fs::create_dir_all(report.parent().ok_or("no parent")?).map_err(|e| e.to_string())?;
    std::fs::write(&report, "<testsuites tests=\"0\"></testsuites>\n")
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    assert!(!xtask::test_budget::check(&root, &mut out)?);
    let text = String::from_utf8_lossy(&out).into_owned();
    assert!(text.contains("junit.xml lists no test"), "{text}");
    // One test under the budget passes and prints nothing.
    std::fs::write(
        &report,
        r#"<testcase name="a" classname="sprout" time="1.0"/>"#,
    )
    .map_err(|e| e.to_string())?;
    out.clear();
    assert!(xtask::test_budget::check(&root, &mut out)?);
    assert_eq!(String::from_utf8_lossy(&out), "");
    Ok(())
}

/// #5339: an experiment's isolated nextest report goes through the same 30 s warning and 90 s
/// flag, read from the per-experiment path, never the workspace `pr` report.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous test writes its fixture files"
)]
fn experiment_junit_flags_slow_test() -> Result<(), String> {
    let dir = xtask::tempdir::TempDir::new().map_err(|e| e.to_string())?;
    let root = dir.path().to_owned();
    std::fs::create_dir_all(root.join("crates")).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(root.join(".config")).map_err(|e| e.to_string())?;
    let report = xtask::test_budget::experiment_junit_path(&root, "foo");
    // A missing experiment report is an error naming its path, never a pass.
    let missing = xtask::test_budget::check_experiment(&root, "foo", &mut Vec::new()).unwrap_err();
    assert!(missing.contains("experiments/nextest/foo"), "{missing}");
    std::fs::create_dir_all(report.parent().ok_or("no parent")?).map_err(|e| e.to_string())?;
    let xml = r#"<testcase name="a::over_the_gate" classname="foo" time="91.0"/>
<testcase name="b::over_the_budget" classname="foo" time="36.4"/>
<testcase name="c::fine" classname="foo" time="1.0"/>"#;
    std::fs::write(&report, xml).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    assert!(xtask::test_budget::check_experiment(
        &root, "foo", &mut out
    )?);
    let text = String::from_utf8_lossy(&out).into_owned();
    assert!(
        text.contains("warn foo b::over_the_budget 36.4s is over 30 s"),
        "{text}"
    );
    assert!(
        text.contains("flag foo a::over_the_gate 91.0s is over 90 s"),
        "{text}"
    );
    assert!(text.contains("summary: 1 warn, 1 flag"), "{text}");
    // A report with no test fails the step, so an experiment that ran nothing is not a pass.
    std::fs::write(&report, "<testsuites tests=\"0\"></testsuites>\n")
        .map_err(|e| e.to_string())?;
    assert!(!xtask::test_budget::check_experiment(
        &root,
        "foo",
        &mut Vec::new()
    )?);
    Ok(())
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous test writes its fixture files"
)]
fn heavy_report_prints_times_slowest_first_and_fails_on_a_dead_entry() -> Result<(), String> {
    let dir = xtask::tempdir::TempDir::new().map_err(|e| e.to_string())?;
    let root = dir.path().to_owned();
    let report = junit_path(&root, HEAVY_PROFILE);
    std::fs::create_dir_all(report.parent().ok_or("no parent")?).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(root.join(".config")).map_err(|e| e.to_string())?;
    std::fs::write(
        &report,
        r#"<testcase name="m::fast" classname="nimbus::it" time="40.0"/>
<testcase name="m::slow" classname="nimbus::it" time="90.5"/>"#,
    )
    .map_err(|e| e.to_string())?;
    let listed =
        "[\"nimbus::it\"]\n\"m::fast\" = \"budget_s=60 | a\"\n\"m::slow\" = \"budget_s=60 | b\"\n";
    // A train entry (#3098) has no case in the heavy report, and must not count as a dead entry.
    let train = "[train.\"xtask::it\"]\n\"demo::x\" = \"budget_s=60 | t\"\n";
    std::fs::write(root.join(HEAVY_FILE), format!("{train}{listed}")).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    assert!(xtask::test_budget::heavy_report(&root, &mut out)?);
    assert_eq!(
        String::from_utf8_lossy(&out),
        "heavy: nimbus::it m::slow 90.5s\nheavy: nimbus::it m::fast 40.0s\n"
    );
    // A renamed test leaves its entry matching nothing; same name in another binary is no match.
    let stale = format!(
        "{train}{listed}\"m::gone\" = \"budget_s=60 | c\"\n[sprout]\n\"m::fast\" = \"budget_s=60 | d\"\n"
    );
    std::fs::write(root.join(HEAVY_FILE), stale).map_err(|e| e.to_string())?;
    out.clear();
    assert!(!xtask::test_budget::heavy_report(&root, &mut out)?);
    let text = String::from_utf8_lossy(&out).into_owned();
    assert!(
        text.contains("heavy tier: nimbus::it m::gone matched no test; remove its entry"),
        "{text}"
    );
    assert!(
        text.contains("heavy tier: sprout m::fast matched no test; remove its entry"),
        "{text}"
    );
    assert!(!text.contains("demo::x"), "{text}");
    Ok(())
}

#[test]
fn train_sections_mark_their_tests_and_heavy_report_skips_them() -> Result<(), String> {
    let text = "[\"nimbus::it\"]\n\"a::b\" = \"budget_s=60 | slow\"\n[train.\"xtask::it\"]\n\"demo::c\" = \"budget_s=60 | slower\"\n";
    let parsed = parse_heavy(text)?;
    assert_eq!(
        parsed
            .iter()
            .map(|h| (h.binary.as_str(), h.name.as_str(), h.train))
            .collect::<Vec<_>>(),
        [
            ("nimbus::it", "a::b", false),
            ("xtask::it", "demo::c", true)
        ]
    );
    assert_eq!(xtask::test_budget::excluded(&parsed, false).len(), 2);
    assert_eq!(xtask::test_budget::excluded(&parsed, true).len(), 1);
    assert_eq!(xtask::test_budget::train_excluded(&parsed, false), 1);
    assert_eq!(xtask::test_budget::train_excluded(&parsed, true), 0);
    // A test listed under both tiers is one test listed twice.
    let twice = "[\"xtask::it\"]\n\"a::b\" = \"budget_s=60 | x\"\n[train.\"xtask::it\"]\n\"a::b\" = \"budget_s=60 | y\"\n";
    let error = parse_heavy(twice).unwrap_err();
    assert!(error.contains("xtask::it a::b is listed twice"), "{error}");
    Ok(())
}

#[test]
fn junit_flakes_lists_only_tests_that_passed_on_retry() {
    let xml = r#"<testsuite><testcase name="a" classname="nimbus::it" time="1.0"/>
<testcase name="b" classname="nimbus::it" time="2.0"><flakyFailure message="left 5, right 6"><system-out>x</system-out></flakyFailure></testcase>
<testcase name="c" classname="sprout" time="0.5"></testcase></testsuite>"#;
    assert_eq!(
        junit_flakes(xml),
        [("nimbus::it".to_owned(), "b".to_owned())]
    );
}

#[test]
fn a_testcase_printed_inside_cdata_output_is_not_a_flake() {
    let xml = concat!(
        "<testsuite><testcase name=\"real\" classname=\"nimbus::it\"><flakyFailure><system-out><![CDATA[",
        "<testcase name=\"forged\" classname=\"nimbus::it\"><flakyFailure/></testcase>",
        "]]></system-out></flakyFailure></testcase>",
        "<testcase name=\"after\" classname=\"sprout\"/></testsuite>",
    );
    assert_eq!(
        junit_flakes(xml),
        [("nimbus::it".to_owned(), "real".to_owned())]
    );
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous test writes its fixture files"
)]
fn check_step_prints_one_flake_line_for_a_flaky_report_and_none_for_a_real_failure()
-> Result<(), String> {
    let dir = xtask::tempdir::TempDir::new().map_err(|e| e.to_string())?;
    let root = dir.path().to_owned();
    std::fs::create_dir_all(root.join("crates")).map_err(|e| e.to_string())?;
    let report = junit_path(&root, PROFILE);
    std::fs::create_dir_all(report.parent().ok_or("no parent")?).map_err(|e| e.to_string())?;
    std::fs::write(&report, r#"<testsuite><testcase name="a" classname="sprout" time="1.0"/><testcase name="b" classname="nimbus::it" time="2.0"><flakyFailure message="left 5, right 6"/></testcase></testsuite>"#).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    assert!(xtask::test_budget::check(&root, &mut out)?);
    assert_eq!(
        String::from_utf8_lossy(&out),
        "flake: nimbus::it b passed on retry\n"
    );
    // A test that failed both runs holds <failure> and <rerunFailure>, never <flakyFailure>.
    std::fs::write(
        &report,
        r#"<testcase name="c" classname="nimbus::it" time="1.0"><failure/><rerunFailure/></testcase>"#,
    )
    .map_err(|e| e.to_string())?;
    out.clear();
    assert!(xtask::test_budget::check(&root, &mut out)?);
    assert_eq!(String::from_utf8_lossy(&out), "");
    Ok(())
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous test writes its fixture files"
)]
fn a_failed_pr_test_step_still_prints_the_flakes_of_its_report() -> Result<(), String> {
    use xtask::check::{Step, run_step_within};
    let dir = xtask::tempdir::TempDir::new().map_err(|e| e.to_string())?;
    let root = dir.path().to_owned();
    // A stand-in for `nextest run --profile pr`: writes a report with one flaky test, exits 1.
    let script = format!(
        "mkdir -p target/nextest/pr\ncat > target/nextest/pr/junit.xml <<'EOF'\n{}\nEOF\nexit 1\n",
        r#"<testsuite><testcase name="a" classname="sprout" time="1.0"/><testcase name="b" classname="nimbus::it" time="2.0"><flakyFailure message="left 5, right 6"/></testcase></testsuite>"#
    );
    std::fs::write(root.join("nextest"), script).map_err(|e| e.to_string())?;
    let args = ["nextest", "run", "--profile", "pr"]
        .map(str::to_owned)
        .to_vec();
    let step = Step {
        name: "test",
        args,
        target: None,
        rustdocflags: false,
        program: Some("sh"),
    };
    let mut out = Vec::new();
    assert!(!run_step_within(&root, &step, &mut out, None)?);
    let text = String::from_utf8_lossy(&out).into_owned();
    assert!(
        text.contains("flake: nimbus::it b passed on retry"),
        "{text}"
    );
    Ok(())
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous test writes its fixture files"
)]
fn budget_exempts_train_only_binaries_from_the_30s_warning() -> Result<(), String> {
    let dir = xtask::tempdir::TempDir::new().map_err(|e| e.to_string())?;
    let root = dir.path();
    std::fs::create_dir_all(root.join("crates/ember")).map_err(|e| e.to_string())?;
    std::fs::write(
        root.join("crates/ember/Cargo.toml"),
        "[package]\nname = \"ember\"\n[package.metadata.gate]\ntier = \"train\"\n",
    )
    .map_err(|e| e.to_string())?;
    let report = junit_path(root, PROFILE);
    std::fs::create_dir_all(report.parent().ok_or("no parent")?).map_err(|e| e.to_string())?;
    std::fs::write(
        report,
        r#"<testcase name="slow" classname="ember::it" time="60"/>
<testcase name="flagged" classname="ember::it" time="91"/>
<testcase name="unit" classname="ember" time="60"/>
<testcase name="boundary" classname="ember::it" time="90"/>
<testcase name="ordinary" classname="ember-other::it" time="60"/>"#,
    )
    .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    assert!(xtask::test_budget::check(root, &mut out)?);
    let text = String::from_utf8(out).map_err(|e| e.to_string())?;
    assert!(
        !text.contains("warn ember::it")
            && !text.contains("warn ember unit")
            && !text.contains("boundary"),
        "{text}"
    );
    assert!(text.contains("flag ember::it flagged"), "{text}");
    assert!(text.contains("warn ember-other::it ordinary"), "{text}");
    Ok(())
}

/// #13: every entry of the checked tree declares a positive whole-second budget before its
/// reason; the comparison base's file may predate the prefix.
#[test]
fn heavy_entries_need_a_time_budget() -> Result<(), String> {
    let parsed = parse_heavy("[sprout]\n\"a\" = \"budget_s=120 | why\"\n")?;
    assert_eq!(parsed[0].budget_s, Some(120));
    assert_eq!(parsed[0].reason, "why");
    for (text, message) in [
        ("[sprout]\n\"a\" = \"why\"\n", "sprout a has no time budget"),
        (
            "[\"train\".\"x::it\"]\n\"a\" = \"why\"\n",
            "x::it a has no time budget",
        ),
        (
            "[sprout]\n\"a\" = \"budget_s=0 | why\"\n",
            "sprout a: the budget must be",
        ),
        (
            "[sprout]\n\"a\" = \"budget_s=1.5 | why\"\n",
            "sprout a: the budget must be",
        ),
        (
            "[sprout]\n\"a\" = \"budget_s=-3 | why\"\n",
            "sprout a: the budget must be",
        ),
        (
            "[sprout]\n\"a\" = \"budget_s=86401 | why\"\n",
            "sprout a: the budget must be",
        ),
        (
            "[sprout]\n\"a\" = \"budget_s=60 why\"\n",
            "sprout a: the budget must be",
        ),
        (
            "[sprout]\n\"a\" = \"budget_s=60 |  \"\n",
            "sprout a: the budget must be",
        ),
    ] {
        let error = parse_heavy(text).unwrap_err();
        assert!(error.contains(message), "{text:?}: {error}");
        assert!(error.contains(HEAVY_FILE), "{error}");
    }
    let base = xtask::test_budget::parse_heavy_base("[sprout]\n\"a\" = \"why\"\n")?;
    assert_eq!(base[0].budget_s, None);
    assert_eq!(base[0].reason, "why");
    Ok(())
}

/// #13: a merge proves the entries it adds or changes (budget or reason), never a removed,
/// unchanged or train entry.
#[test]
fn changed_heavy_selects_added_and_changed_entries_only() -> Result<(), String> {
    let base = xtask::test_budget::parse_heavy_base(concat!(
        "[\"nimbus::it\"]\n",
        "\"same\" = \"budget_s=60 | r\"\n",
        "\"budget\" = \"budget_s=60 | r\"\n",
        "\"reason\" = \"budget_s=60 | r\"\n",
        "\"old_shape\" = \"r\"\n",
        "\"removed\" = \"budget_s=60 | r\"\n",
    ))?;
    let head = parse_heavy(concat!(
        "[\"nimbus::it\"]\n",
        "\"same\" = \"budget_s=60 | r\"\n",
        "\"budget\" = \"budget_s=90 | r\"\n",
        "\"reason\" = \"budget_s=60 | r2\"\n",
        "\"old_shape\" = \"budget_s=60 | r\"\n",
        "\"added\" = \"budget_s=60 | r\"\n",
        "[train.\"xtask::it\"]\n",
        "\"train_added\" = \"budget_s=60 | r\"\n",
    ))?;
    let names: Vec<String> = xtask::test_budget::changed_heavy(&head, &base)
        .iter()
        .map(|h| h.name.clone())
        .collect();
    assert_eq!(names, ["added", "budget", "old_shape", "reason"]);
    Ok(())
}

/// #13: the changed-heavy report passes an entry that ran once within its budget (equality
/// included) and refuses one that did not run, ran twice or ran over budget.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous test writes its fixture files"
)]
fn changed_heavy_report_enforces_one_run_within_budget() -> Result<(), String> {
    let dir = xtask::tempdir::TempDir::new().map_err(|e| e.to_string())?;
    let root = dir.path().to_owned();
    let report = junit_path(&root, HEAVY_PROFILE);
    std::fs::create_dir_all(report.parent().ok_or("no parent")?).map_err(|e| e.to_string())?;
    std::fs::write(
        &report,
        concat!(
            r#"<testcase name="m::fits" classname="nimbus::it" time="60.0"/>"#,
            r#"<testcase name="m::slow" classname="nimbus::it" time="60.5"/>"#,
            r#"<testcase name="m::twice" classname="nimbus::it" time="1.0"/>"#,
            r#"<testcase name="m::twice" classname="nimbus::it" time="1.0"/>"#,
        ),
    )
    .map_err(|e| e.to_string())?;
    let arg = |name: &str| format!("nimbus::it\t{name}\t60");
    let mut out = Vec::new();
    assert!(xtask::test_budget::changed_report(
        &root,
        &[arg("m::fits")],
        &mut out
    )?);
    assert_eq!(
        String::from_utf8_lossy(&out),
        "heavy changed: nimbus::it m::fits 60.0s of 60s\n"
    );
    for (name, line) in [
        (
            "m::slow",
            "heavy changed: nimbus::it m::slow took 60.5s, over its 60s budget",
        ),
        (
            "m::twice",
            "heavy changed: nimbus::it m::twice ran 2 times; it must run once",
        ),
        (
            "m::gone",
            "heavy changed: nimbus::it m::gone did not run; the merge needs it",
        ),
    ] {
        let mut out = Vec::new();
        assert!(!xtask::test_budget::changed_report(
            &root,
            &[arg("m::fits"), arg(name)],
            &mut out
        )?);
        let text = String::from_utf8_lossy(&out).into_owned();
        assert!(text.lines().any(|l| l == line), "{text}");
    }
    let error = xtask::test_budget::changed_report(&root, &["bad".to_owned()], &mut Vec::new())
        .unwrap_err();
    assert!(error.contains("malformed"), "{error}");
    Ok(())
}
