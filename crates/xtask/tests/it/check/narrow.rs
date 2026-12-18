//! `check pr --tests touched`, `--test-name`, the durability or format classifier and the nextest
//! grammar of the planned steps (#5840).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

use xtask::check::{
    CrateNode, DocReaders, Runner as _, Step, SystemRunner, WorkspaceGraph, durability_or_format,
    references,
};

use super::{Scratch, Stub, check, deferred_steps, put};

/// The fixture workspace's nextest settings, which hold the `pr` and `named` profiles.
const FIXTURE_NEXTEST: &str = "crates/xtask/testdata/fixture/.config/nextest.toml";
const TALLY_TASK: &str = "crates/nimbus/src/tally_task.rs";
const HEAVY_NAMED: &str = "nimbus::api::json_parse::tests::gemoga_dopode_and_dusuve";
const IGNORED_NAMED: &str = "nimbus::lemma_model::lemma_basudo_model_sofifi_kuzavo";
/// The heavy tier: one `nimbus` unit test, so the `test` step carries a `not (...)` filter.
const HEAVY: &str =
    "[\"nimbus\"]\n\"api::json_parse::tests::gemoga_dopode_and_dusuve\" = \"budget_s=60 | slow\"\n";
const MODULE_TERM: &str =
    "(package(nimbus) & (kind(lib) | kind(bin)) & test(/^tally_task(_tests)?::/))";

const NODE_MAIN: &str = "mod gc_moremo;\nmod other;\n";
/// Names `nimbus::tally_task` only through a grouped `use` inside a function body.
const NODE_GROUPED: &str = "#[test]\nfn custody() {\n    use nimbus::{\n        api::Thing,\n        tally_task::TallyPolicy,\n    };\n    let _ = TallyPolicy::default();\n}\n";
const NODE_OTHER: &str = "use nimbus::api::Thing;\n\n#[test]\nfn other() {}\n";
const E2E_MAIN: &str = "mod baseline;\nmod tour_m6_spline;\n";
/// A direct import of the touched module beside imports of other crates.
const E2E_DIRECT: &str = "#[test]\nfn any_tesu_putodu_small() {\n    use fable::{ColdWidth, Metric};\n    use nimbus::tally_task::{FoldLimits, TallyPolicy};\n    use nimbus::serve::{Listeners, ServeOptions, serve_app_on};\n}\n";
const E2E_OTHER: &str = "use nimbus::serve::Listeners;\n\n#[test]\nfn sweeps() {}\n";

fn krate(name: &str, deps: &[&str], train_only: bool) -> CrateNode {
    CrateNode {
        name: name.to_owned(),
        dir: format!("crates/{name}"),
        deps: deps.iter().map(|d| (*d).to_owned()).collect(),
        testing: name == "nimbus",
        train_only,
    }
}

/// `nimbus` with its train-tier dependent `ember`, plus the crates of the durability table.
fn graph() -> WorkspaceGraph {
    WorkspaceGraph {
        crates: vec![
            krate("fable", &[], false),
            krate("sprout", &["fable"], false),
            krate("wisp", &["sprout"], false),
            krate("hearth", &["sprout"], false),
            krate("aspen", &[], false),
            krate("nimbus", &[], false),
            krate("ember", &["nimbus"], true),
        ],
    }
}

/// A stub over [`graph`] whose `tests/` sources reference `nimbus::tally_task` from nimbus's
/// `gc_moremo` module when `grouped` and from ember's `tour_m6_spline` module when `direct`.
fn stub(changed: &[&str], grouped: bool, direct: bool) -> Stub {
    let mut stub = Stub::new(None, changed);
    stub.graph = Some(graph());
    stub.heavy = Some(HEAVY.to_owned());
    // The merge base lists the same heavy entries, so a merge gate proves none again (#13).
    stub.base_files = Some(
        [(xtask::test_budget::HEAVY_FILE.to_owned(), HEAVY.to_owned())]
            .into_iter()
            .collect(),
    );
    let sources = [
        ("crates/nimbus/tests/it/main.rs", NODE_MAIN),
        (
            "crates/nimbus/tests/it/gc_moremo.rs",
            if grouped { NODE_GROUPED } else { NODE_OTHER },
        ),
        ("crates/nimbus/tests/it/other.rs", NODE_OTHER),
        ("crates/ember/tests/it/main.rs", E2E_MAIN),
        ("crates/ember/tests/it/baseline.rs", E2E_OTHER),
        (
            "crates/ember/tests/it/tour_m6_spline.rs",
            if direct { E2E_DIRECT } else { E2E_OTHER },
        ),
    ];
    for (path, text) in sources {
        stub.files.insert(path.to_owned(), text.to_owned());
    }
    stub.test_sources = Some(sources.iter().map(|(p, _)| (*p).to_owned()).collect());
    stub
}

fn one(stub: &Stub, name: &str) -> Result<Step, String> {
    match stub
        .ran_steps()
        .into_iter()
        .filter(|s| s.name == name)
        .collect::<Vec<_>>()
        .as_slice()
    {
        [step] => Ok(step.clone()),
        other => Err(format!("expected one {name} step, ran {other:?}")),
    }
}

fn has_pair(step: &Step, flag: &str, value: &str) -> bool {
    step.args.windows(2).any(|w| w == [flag, value])
}

fn filter_of(step: &Step) -> Option<&str> {
    step.args
        .windows(2)
        .find(|w| w.first().is_some_and(|f| f == "-E"))
        .and_then(|w| w.get(1))
        .map(String::as_str)
}

fn names(args: &[&str]) -> Vec<String> {
    args.iter().map(|a| (*a).to_owned()).collect()
}

/// The steps a run started, in a stable order.
fn plan_of(stub: &Stub) -> Vec<(String, Vec<String>, Option<String>)> {
    let mut plan: Vec<_> = stub
        .ran_steps()
        .into_iter()
        .map(|s| (s.name.to_owned(), s.args, s.target))
        .collect();
    plan.sort();
    plan
}

#[test]
fn default_and_explicit_scope_print_the_same_selection() -> Result<(), String> {
    for flags in [&[][..], &["--tests", "scope"]] {
        let mut run = stub(&[TALLY_TASK], true, true);
        let (ok, lines) = check(&mut run, flags)?;
        assert!(ok, "{lines:?}");
        assert!(lines.iter().any(|line| line == "tests: scope"), "{lines:?}");
        let step = one(&run, "test")?;
        assert!(!has_pair(&step, "--no-tests", "warn"));
        assert!(!has_pair(&step, "-p", "ember"));
    }
    Ok(())
}

/// C1: a one-module nimbus diff runs that module's nimbus tests and the named test, not the whole
/// nimbus suite, and lists the binaries it skipped.
#[test]
fn a_node_module_diff_runs_only_that_module_and_named_tests() -> Result<(), String> {
    let mut stub = stub(&[TALLY_TASK], false, false);
    let (ok, lines) = check(
        &mut stub,
        &["--tests", "touched", "--test-name", HEAVY_NAMED],
    )?;
    assert!(ok, "{lines:?}");
    let test = one(&stub, "test")?;
    assert!(has_pair(&test, "-p", "nimbus"), "{test:?}");
    assert!(!has_pair(&test, "-p", "ember"), "{test:?}");
    assert!(has_pair(&test, "--no-tests", "warn"), "{test:?}");
    let filter = filter_of(&test).ok_or("the test step has no filter")?;
    // The heavy filter stays, combined by `&` with the module's own tests.
    assert!(filter.starts_with("(not ("), "{filter}");
    assert!(filter.ends_with(&format!(" & ({MODULE_TERM})")), "{filter}");
    assert!(!filter.contains("binary_id(=nimbus::it)"), "{filter}");
    let named = one(&stub, "test-named")?;
    assert_eq!(
        filter_of(&named),
        Some("(package(nimbus) & test(=api::json_parse::tests::gemoga_dopode_and_dusuve))")
    );
    one(&stub, "test-named-report")?;
    for expected in [
        format!("tests: touched (-p nimbus; {MODULE_TERM})"),
        "tests skipped: ember, ember::it, nimbus::it".to_owned(),
    ] {
        assert!(lines.contains(&expected), "{expected}: {lines:?}");
    }
    Ok(())
}

/// C1: a grouped `use` inside a function body selects its integration module; a literal-only
/// matcher would miss it.
#[test]
fn touched_tally_task_runs_grouped_import_integration_test() -> Result<(), String> {
    let module = ["tally_task".to_owned()];
    assert!(!NODE_GROUPED.contains("nimbus::tally_task"));
    assert!(references(NODE_GROUPED, "nimbus", &module));
    assert!(!references(NODE_OTHER, "nimbus", &module));
    // A glob or rename of the crate itself, or a file that does not parse, references every module.
    for text in ["use nimbus::*;\n", "use nimbus as n;\n", "fn broken( {\n"] {
        assert!(references(text, "nimbus", &module), "{text}");
    }
    let mut stub = stub(&[TALLY_TASK], true, false);
    let (ok, lines) = check(&mut stub, &["--tests", "touched"])?;
    assert!(ok, "{lines:?}");
    let test = one(&stub, "test")?;
    let filter = filter_of(&test).ok_or("the test step has no filter")?;
    assert!(
        filter.contains("(binary_id(=nimbus::it) & test(/^gc_moremo::/))"),
        "{filter}"
    );
    assert!(!filter.contains("other::"), "{filter}");
    assert!(!has_pair(&test, "-p", "ember"), "{test:?}");
    Ok(())
}

/// C1: an integration test of the train-tier dependent `ember` that imports `nimbus::tally_task`
/// joins the test step; one that does not adds neither its package nor its binary.
#[test]
fn touched_tally_task_runs_direct_import_in_dependent_integration_target() -> Result<(), String> {
    let mut direct = stub(&[TALLY_TASK], false, true);
    let (ok, lines) = check(&mut direct, &["--tests", "touched"])?;
    assert!(ok, "{lines:?}");
    assert!(
        lines.contains(&"scope: ember(clippy),nimbus".to_owned()),
        "{lines:?}"
    );
    let test = one(&direct, "test")?;
    assert!(
        has_pair(&test, "-p", "ember") && has_pair(&test, "-p", "nimbus"),
        "{test:?}"
    );
    let filter = filter_of(&test).ok_or("the test step has no filter")?;
    assert!(
        filter.contains("binary_id(=ember::it) & test(/^tour_m6_spline::/)"),
        "{filter}"
    );
    assert!(!filter.contains("baseline::"), "{filter}");

    let mut quiet = stub(&[TALLY_TASK], false, false);
    let (ok, lines) = check(&mut quiet, &["--tests", "touched"])?;
    assert!(ok, "{lines:?}");
    let test = one(&quiet, "test")?;
    assert!(!has_pair(&test, "-p", "ember"), "{test:?}");
    assert!(
        !filter_of(&test).is_some_and(|f| f.contains("binary_id(=ember::it)")),
        "{test:?}"
    );
    Ok(())
}

/// Q2: each `<stem>_tests.rs` file under a crate's `src/` maps to the module that declares it,
/// on a scratch crate: its stem when a `#[path]` keeps it there, the declared module when a
/// `#[path]` puts it elsewhere.
#[test]
fn every_sibling_test_file_maps_to_its_declaring_module() -> Result<(), String> {
    use xtask::check::base_red::{Target, TargetKind, map_file, path_decls};

    let scratch = Scratch::new("sibling-modules")?;
    let dir = "crates/nimbus";
    let sources = [
        ("src/lib.rs", "pub mod tally_task;\npub mod gc;\n"),
        (
            "src/tally_task.rs",
            "pub fn tally() {}\n\n#[cfg(test)]\n#[path = \"tally_slots_tests.rs\"]\nmod slots;\n",
        ),
        ("src/tally_slots_tests.rs", "#[test]\nfn slots() {}\n"),
        (
            "src/gc.rs",
            "pub fn gc() {}\n\n#[cfg(test)]\n#[path = \"gc_tests.rs\"]\nmod tests;\n",
        ),
        ("src/gc_tests.rs", "#[test]\nfn collects() {}\n"),
    ];
    let mut declarations = BTreeMap::new();
    let mut siblings = Vec::new();
    for (path, text) in sources {
        let file = Path::new(dir).join(path);
        let on_disk = scratch.0.join(&file);
        std::fs::create_dir_all(on_disk.parent().ok_or("no parent")?).map_err(|e| e.to_string())?;
        put(&on_disk, text).map_err(|e| e.to_string())?;
        if text.contains("#[path") {
            for (target, decl) in path_decls(&file, text)? {
                declarations
                    .entry(target)
                    .or_insert_with(Vec::new)
                    .push(decl);
            }
        }
        if path.ends_with("_tests.rs") {
            siblings.push(file);
        }
    }
    let mut runner = SystemRunner { root: scratch.0 };
    let prefixes = runner.sibling_modules(dir)?;
    let targets = [Target {
        package: "nimbus".to_owned(),
        name: "nimbus".to_owned(),
        kind: TargetKind::Lib,
        src: Path::new(dir).join("src/lib.rs"),
    }];
    for file in &siblings {
        let prefix = prefixes
            .get(file)
            .ok_or_else(|| format!("unmapped {file:?}"))?;
        let mut alternate = prefix.clone();
        alternate
            .last_mut()
            .ok_or("empty test prefix")?
            .push_str("_tests");
        for (_, module) in map_file(&targets, &declarations, file)? {
            assert!(
                module.starts_with(prefix) || module.starts_with(&alternate),
                "{file:?} declares {module:?} outside {prefix:?}"
            );
        }
    }
    assert_eq!(
        prefixes.get(Path::new("crates/nimbus/src/tally_slots_tests.rs")),
        Some(&names(&["tally_task", "slots"]))
    );
    assert_eq!(
        prefixes.get(Path::new("crates/nimbus/src/gc_tests.rs")),
        Some(&names(&["gc"]))
    );
    Ok(())
}

/// C2: a durability or format path keeps the current test step byte for byte and every step
/// plain `check pr` otherwise defers.
#[test]
fn a_durability_or_format_diff_keeps_the_full_test_scope() -> Result<(), String> {
    assert!(!durability_or_format(Path::new(TALLY_TASK)));
    for path in [
        "crates/wisp/src/frame.rs",
        "crates/hearth/src/root.rs",
        "crates/fable/src/lib.rs",
        "docs/fable/frame.md",
        "crates/aspen/tests/golden/policy_manifest_v1.bin",
    ] {
        assert!(durability_or_format(Path::new(path)), "{path}");
        let mut plain = stub(&[path], false, false);
        plain.readers = Ok(super::readers());
        let mut narrow = stub(&[path], false, false);
        narrow.readers = Ok(super::readers());
        let (ok, plain_lines) = check(&mut plain, &[])?;
        assert!(ok, "{path}: {plain_lines:?}");
        let (ok, lines) = check(&mut narrow, &["--tests", "touched"])?;
        assert!(ok, "{path}: {lines:?}");
        assert!(
            lines.contains(&format!("tests: scope (durability or format path {path})")),
            "{path}: {lines:?}"
        );
        assert_eq!(one(&narrow, "test")?, one(&plain, "test")?, "{path}");
        assert_eq!(plan_of(&narrow), plan_of(&plain), "{path}");
        for name in ["release-check", "test-lane-mock", "test-doctests", "doc"] {
            assert!(
                plain.ran_steps().iter().any(|s| s.name == name),
                "{path} {name}: {plain_lines:?}"
            );
        }
        assert!(
            !plain_lines
                .iter()
                .any(|l| l.starts_with("deferred to batch:")),
            "{path}: {plain_lines:?}"
        );
    }
    Ok(())
}

/// C3: a path the module map cannot narrow keeps the current test step and names itself; an
/// unread inert path is ignored.
#[test]
fn an_unmappable_path_keeps_the_full_test_scope_and_names_it() -> Result<(), String> {
    let mut readers = DocReaders::default();
    readers.by_crate.insert(
        "hearth".to_owned(),
        BTreeSet::from(["docs/limits.md".to_owned()]),
    );
    let cases = [
        (
            "crates/nimbus/src/lib.rs",
            "crate root crates/nimbus/src/lib.rs",
        ),
        (
            "crates/nimbus/tests/it/main.rs",
            "crate root crates/nimbus/tests/it/main.rs",
        ),
        (
            "crates/nimbus/Cargo.toml",
            "crates/nimbus/Cargo.toml is not a Rust source under src/ or tests/",
        ),
        (
            "crates/nimbus/benches/tally.rs",
            "crates/nimbus/benches/tally.rs is not a Rust source under src/ or tests/",
        ),
        ("docs/limits.md", "docs/limits.md selects crates by path"),
        (".github/workflows/gate.yml", "scope all"),
    ];
    for (path, reason) in cases {
        let mut plain = stub(&[TALLY_TASK, path], false, true);
        plain.readers = Ok(readers.clone());
        let mut narrow = stub(&[TALLY_TASK, path], false, true);
        narrow.readers = Ok(readers.clone());
        check(&mut plain, &[])?;
        let (ok, lines) = check(&mut narrow, &["--tests", "touched"])?;
        assert!(ok, "{path}: {lines:?}");
        assert!(
            lines.contains(&format!("tests: scope ({reason})")),
            "{path}: {lines:?}"
        );
        assert_eq!(one(&narrow, "test")?, one(&plain, "test")?, "{path}");
    }
    // A runner that cannot list a crate's `tests/` keeps the current scope.
    let mut unlisted = stub(&[TALLY_TASK], false, true);
    unlisted.test_sources = None;
    let (_, lines) = check(&mut unlisted, &["--tests", "touched"])?;
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("tests: scope (test sources of ember not listed")),
        "{lines:?}"
    );
    // An unread docs page selects no crate and does not widen the narrow scope.
    let mut inert = stub(&[TALLY_TASK, "docs/testing.md"], false, false);
    let (_, lines) = check(&mut inert, &["--tests", "touched"])?;
    assert!(
        lines.contains(&format!("tests: touched (-p nimbus; {MODULE_TERM})")),
        "{lines:?}"
    );
    Ok(())
}

/// C4: `--train`, `--train --base` and `--all` ignore `--tests touched` and the deferral: the plan
/// is the same with and without it and holds every deferred step, `test-lane-mock` before `test`.
#[test]
fn train_and_all_keep_every_step_and_the_full_test_scope() -> Result<(), String> {
    for flags in [
        &["--train"][..],
        &["--train", "--base", "topic"],
        &["--all"],
    ] {
        let mut full = stub(&[TALLY_TASK], true, true);
        let (ok, lines) = check(&mut full, flags)?;
        assert!(ok, "{flags:?}: {lines:?}");
        let mut narrow = stub(&[TALLY_TASK], true, true);
        let mut args = flags.to_vec();
        args.extend(["--tests", "touched"]);
        let (ok, narrow_lines) = check(&mut narrow, &args)?;
        assert!(ok, "{flags:?}: {narrow_lines:?}");
        assert_eq!(plan_of(&narrow), plan_of(&full), "{flags:?}");
        assert!(
            narrow_lines
                .contains(&"tests: scope (--train and --all ignore --tests touched)".to_owned()),
            "{narrow_lines:?}"
        );
        for name in deferred_steps() {
            assert!(
                full.ran_steps().iter().any(|s| s.name == name),
                "{flags:?} {name}: {lines:?}"
            );
        }
        let at = |prefix: &str| lines.iter().position(|l| l.starts_with(prefix));
        assert!(
            at("step test-lane-mock:").is_some() && at("step test-lane-mock:") < at("step test:"),
            "{flags:?}: {lines:?}"
        );
        assert!(
            !lines.iter().any(|l| l.starts_with("deferred to batch:")),
            "{lines:?}"
        );
    }
    Ok(())
}

/// A `named` report holding one case per `(binary id, test name)`.
fn named_report(root: &Path, cases: &[(&str, &str)]) -> Result<(), String> {
    let dir = root.join("target/nextest/named");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let mut xml = String::from("<testsuites>\n<testsuite name=\"named\">\n");
    for (binary, name) in cases {
        writeln!(
            xml,
            "<testcase name=\"{name}\" classname=\"{binary}\" time=\"1.5\"></testcase>"
        )
        .map_err(|e| e.to_string())?;
    }
    xml.push_str("</testsuite>\n</testsuites>\n");
    put(&dir.join("junit.xml"), &xml).map_err(|e| e.to_string())
}

/// Runs the in-process `test-named-report` step against a scratch root.
fn report_passes(report: &Step, cases: Option<&[(&str, &str)]>) -> Result<bool, String> {
    let scratch = Scratch::new("named-report")?;
    if let Some(cases) = cases {
        named_report(&scratch.0, cases)?;
    }
    SystemRunner { root: scratch.0 }.run(report)
}

/// C6: a named heavy test runs with no exclusion under the `named` profile, and the report step
/// passes only on a report that holds it.
#[test]
fn explicit_named_heavy_test_runs_and_is_reported() -> Result<(), String> {
    let mut stub = stub(&[TALLY_TASK], false, false);
    let (ok, lines) = check(&mut stub, &["--test-name", HEAVY_NAMED])?;
    assert!(ok, "{lines:?}");
    let named = one(&stub, "test-named")?;
    assert_eq!(
        named.args,
        names(&[
            "nextest",
            "run",
            "--locked",
            "-p",
            "nimbus",
            "--profile",
            "named",
            "--run-ignored",
            "all",
            "--no-tests",
            "fail",
            "-E",
            "(package(nimbus) & test(=api::json_parse::tests::gemoga_dopode_and_dusuve))",
        ])
    );
    assert!(
        !filter_of(&named).is_some_and(|f| f.contains("not (")),
        "{named:?}"
    );
    let config: toml::Table = toml::from_str(
        &std::fs::read_to_string(crate::root().join(FIXTURE_NEXTEST)).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    let profile = config
        .get("profile")
        .and_then(|p| p.get(xtask::check::NAMED_PROFILE))
        .ok_or("no [profile.named]")?;
    assert_eq!(
        profile
            .get("junit")
            .and_then(|j| j.get("path"))
            .and_then(toml::Value::as_str),
        Some("junit.xml")
    );
    assert!(profile.get("default-filter").is_none(), "{profile:?}");
    let report = one(&stub, "test-named-report")?;
    assert_eq!(report.args, names(&[HEAVY_NAMED]));
    let case = ("nimbus", "api::json_parse::tests::gemoga_dopode_and_dusuve");
    assert!(report_passes(&report, Some(&[case]))?);
    assert!(!report_passes(&report, Some(&[("nimbus", "api::other")]))?);
    assert!(!report_passes(&report, None)?);
    Ok(())
}

/// C6: a named `#[ignore]` test runs, since the step passes `--run-ignored all`, and the report
/// step fails when the case is absent.
#[test]
fn explicit_named_ignored_test_runs() -> Result<(), String> {
    let mut ran = stub(&[TALLY_TASK], false, false);
    let (ok, lines) = check(
        &mut ran,
        &["--tests", "touched", "--test-name", IGNORED_NAMED],
    )?;
    assert!(ok, "{lines:?}");
    let named = one(&ran, "test-named")?;
    assert!(has_pair(&named, "--run-ignored", "all"), "{named:?}");
    assert_eq!(
        filter_of(&named),
        Some("(package(nimbus) & test(=lemma_model::lemma_basudo_model_sofifi_kuzavo))")
    );
    let report = one(&ran, "test-named-report")?;
    let case = (
        "nimbus::it",
        "lemma_model::lemma_basudo_model_sofifi_kuzavo",
    );
    assert!(report_passes(&report, Some(&[case]))?);
    assert!(!report_passes(
        &report,
        Some(&[("nimbus::it", "lemma_model::other")])
    )?);
    // A name with fewer than two parts is a usage error.
    let mut refused = stub(&[TALLY_TASK], false, false);
    let error = check(&mut refused, &["--test-name", "nimbus"]).unwrap_err();
    assert!(error.contains("--test-name nimbus"), "{error}");
    Ok(())
}

#[test]
fn named_report_runs_both_requested_tests_even_without_a_crate_diff() -> Result<(), String> {
    for flags in [
        &["--tests", "scope"][..],
        &["--tests", "touched"],
        &["--train"],
        &["--all"],
    ] {
        let mut run = stub(&["docs/testing.md"], false, false);
        let mut args = flags.to_vec();
        args.extend([
            "--only",
            "test-named-report",
            "--test-name",
            IGNORED_NAMED,
            "--test-name",
            HEAVY_NAMED,
        ]);
        let (ok, lines) = check(&mut run, &args)?;
        assert!(ok, "{lines:?}");
        let named = one(&run, "test-named")?;
        assert_eq!(
            filter_of(&named),
            Some(
                "(package(nimbus) & test(=lemma_model::lemma_basudo_model_sofifi_kuzavo)) | (package(nimbus) & test(=api::json_parse::tests::gemoga_dopode_and_dusuve))"
            )
        );
        assert_eq!(
            one(&run, "test-named-report")?.args,
            names(&[IGNORED_NAMED, HEAVY_NAMED])
        );
    }
    Ok(())
}

#[test]
fn except_drops_only_the_selected_suite_and_its_report() -> Result<(), String> {
    for (excluded, expected) in [
        ("test", ["test-named", "test-named-report"]),
        ("test-named", ["test", "test-budget"]),
    ] {
        let mut run = stub(&[TALLY_TASK], false, false);
        let (ok, lines) = check(
            &mut run,
            &[
                "--tests",
                "touched",
                "--test-name",
                HEAVY_NAMED,
                "--except",
                excluded,
            ],
        )?;
        assert!(ok, "{lines:?}");
        let suites: Vec<_> = run
            .ran_steps()
            .into_iter()
            .map(|step| step.name)
            .filter(|name| {
                matches!(
                    *name,
                    "test" | "test-budget" | "test-named" | "test-named-report"
                )
            })
            .collect();
        assert_eq!(suites, expected, "{excluded}: {lines:?}");
    }
    Ok(())
}

/// [`stub`] whose `nimbus::it` root declares `#[path = "records_fusi.rs"] mod documents;`, over
/// a file that imports `nimbus::tally_task`.
fn aliased(changed: &[&str]) -> Stub {
    let mut aliased = stub(changed, false, false);
    aliased.files.insert(
        "crates/nimbus/tests/it/main.rs".to_owned(),
        format!("{NODE_MAIN}\n#[cfg(test)]\n#[path = \"records_fusi.rs\"]\nmod documents;\n"),
    );
    aliased.files.insert(
        "crates/nimbus/tests/it/records_fusi.rs".to_owned(),
        "use nimbus::tally_task::TallyPolicy;\n\n#[test]\nfn writes() {\n    let _ = TallyPolicy::default();\n}\n"
            .to_owned(),
    );
    aliased
        .test_sources
        .get_or_insert_with(Vec::new)
        .push("crates/nimbus/tests/it/records_fusi.rs".to_owned());
    aliased
}

/// D2: an integration file that a `#[path]` attribute declares under another name runs under that
/// name, both when it references the touched module and when it is the changed file.
#[test]
fn touched_tally_task_runs_aliased_integration_module() -> Result<(), String> {
    const ALIAS_TERM: &str = "(binary_id(=nimbus::it) & test(/^documents::/))";
    for changed in [TALLY_TASK, "crates/nimbus/tests/it/records_fusi.rs"] {
        let mut run = aliased(&[changed]);
        let (ok, lines) = check(&mut run, &["--tests", "touched"])?;
        assert!(ok, "{changed}: {lines:?}");
        let test = one(&run, "test")?;
        let filter = filter_of(&test).ok_or("the test step has no filter")?;
        assert!(filter.contains(ALIAS_TERM), "{changed}: {filter}");
        assert!(!filter.contains("records_fusi"), "{changed}: {filter}");
        assert!(!filter.contains("other::"), "{changed}: {filter}");
    }
    Ok(())
}

#[test]
fn integration_alias_can_reach_outside_the_binary_directory() -> Result<(), String> {
    let support = "crates/nimbus/tests/support/policy.rs";
    for changed in [TALLY_TASK, support] {
        let mut run = stub(&[changed], false, false);
        run.files.insert(
            "crates/nimbus/tests/it/other.rs".to_owned(),
            "#[path = \"../support/policy.rs\"] mod limits;".to_owned(),
        );
        run.files.insert(
            support.to_owned(),
            "use nimbus::tally_task::TallyPolicy;".to_owned(),
        );
        run.test_sources
            .as_mut()
            .ok_or("missing sources")?
            .push(support.to_owned());
        let (ok, lines) = check(&mut run, &["--tests", "touched"])?;
        assert!(ok, "{lines:?}");
        let step = one(&run, "test")?;
        let filter = filter_of(&step).ok_or("missing filter")?;
        assert!(
            filter.contains("binary_id(=nimbus::it) & test(/^other::limits::/)"),
            "{filter}"
        );
    }
    Ok(())
}

/// D2: a touched module with no test leaves an empty `pr` report. Under `--tests touched` the
/// `test-budget` step passes it with a note, so the chain still reaches the named tests, where
/// the current step fails it.
#[test]
fn empty_touched_selection_still_runs_named_tests() -> Result<(), String> {
    let mut run = stub(&[TALLY_TASK], false, false);
    let (ok, lines) = check(
        &mut run,
        &["--tests", "touched", "--test-name", HEAVY_NAMED],
    )?;
    assert!(ok, "{lines:?}");
    let order: Vec<&str> = run.ran_steps().iter().map(|s| s.name).collect();
    let at = |name: &str| order.iter().position(|n| *n == name);
    let (Some(test), Some(budget_at), Some(named), Some(report_at)) = (
        at("test"),
        at("test-budget"),
        at("test-named"),
        at("test-named-report"),
    ) else {
        return Err(format!("a chain step did not run: {order:?}"));
    };
    assert!(
        test < budget_at && budget_at < named && named < report_at,
        "{order:?}"
    );
    let budget = one(&run, "test-budget")?;
    assert_eq!(budget.args, names(&[xtask::test_budget::TOUCHED]));
    // The plain scope keeps the argument-free step.
    let mut plain = stub(&[TALLY_TASK], false, false);
    check(&mut plain, &["--test-name", HEAVY_NAMED])?;
    assert_eq!(one(&plain, "test-budget")?.args, names(&[]));

    let scratch = Scratch::new("empty-touched")?;
    let dir = scratch.0.join("target/nextest/pr");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let empty = dir.join("junit.xml");
    put(
        &empty,
        "<testsuites>\n<testsuite name=\"pr\">\n</testsuite>\n</testsuites>\n",
    )
    .map_err(|e| e.to_string())?;
    let mut log = Vec::new();
    assert!(!xtask::test_budget::check(&scratch.0, &mut log)?);
    let mut runner = SystemRunner {
        root: scratch.0.clone(),
    };
    assert!(runner.run(&budget)?);
    // nextest may write no report when its filter selects nothing.
    std::fs::remove_file(&empty).map_err(|e| e.to_string())?;
    assert!(runner.run(&budget)?);
    let case = ("nimbus", "api::json_parse::tests::gemoga_dopode_and_dusuve");
    assert!(report_passes(
        &one(&run, "test-named-report")?,
        Some(&[case])
    )?);
    Ok(())
}

/// The fixture crate of [`nextest_accepts_the_narrow_and_named_filters`]: `tally_task` and `other`
/// unit tests, each with an `#[ignore]` twin, and `tests/it` modules of which only `gc_moremo`
/// imports `nimbus::tally_task`, through a grouped `use` as [`NODE_GROUPED`] does.
const FIXTURE: [(&str, &str); 7] = [
    (
        "Cargo.toml",
        "[package]\nname = \"nimbus\"\nversion = \"0.1.0\"\nedition = \"2021\"\npublish = false\n\n[workspace]\n",
    ),
    (
        "src/lib.rs",
        "pub mod tally_task;\npub mod other;\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn root() {}\n}\n",
    ),
    (
        "src/tally_task.rs",
        "pub fn tally() {}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn tallies() {}\n\n    #[test]\n    #[ignore = \"fixture\"]\n    fn tallies_slowly() {}\n}\n",
    ),
    (
        "src/other.rs",
        "pub fn other() {}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn others() {}\n\n    #[test]\n    #[ignore = \"fixture\"]\n    fn others_slowly() {}\n}\n",
    ),
    ("tests/it/main.rs", NODE_MAIN),
    (
        "tests/it/gc_moremo.rs",
        "#[test]\nfn custody() {\n    use nimbus::{\n        tally_task::tally,\n        other::other,\n    };\n    tally();\n    other();\n}\n",
    ),
    (
        "tests/it/other.rs",
        "#[test]\nfn other() {\n    nimbus::other::other();\n}\n",
    ),
];

/// The `JUnit` tables of both profiles from the fixture workspace's nextest settings. The planned
/// `-E` supplies the heavy exclusions.
fn nextest_tables(config: &str) -> Result<String, String> {
    let mut out = String::new();
    for header in ["[profile.pr.junit]", "[profile.named.junit]"] {
        let (_, rest) = config
            .split_once(&format!("\n{header}\n"))
            .ok_or_else(|| format!("no {header} in {FIXTURE_NEXTEST}"))?;
        let end = rest.find("\n[").map_or(rest.len(), |at| at + 1);
        writeln!(out, "{header}\n{}", rest.get(..end).unwrap_or(rest))
            .map_err(|e| e.to_string())?;
    }
    Ok(out)
}

/// Runs the cargo of this test run in `dir` with the parent's nextest and target settings cleared.
fn cargo_in(dir: &Path, args: &[String]) -> Result<std::process::Output, String> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut command = std::process::Command::new(cargo);
    command
        .args(args)
        .current_dir(dir)
        .env("CARGO_NET_OFFLINE", "true")
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("CARGO_BUILD_TARGET_DIR")
        .env_remove("CARGO_BUILD_BUILD_DIR");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("NEXTEST_") {
            command.env_remove(key);
        }
    }
    command.output().map_err(|e| e.to_string())
}

/// C13: the pinned nextest accepts the planned `test` and `test-named` commands as they are, and
/// they run exactly the expected tests of an offline fixture crate.
#[test]
fn nextest_accepts_the_narrow_and_named_filters() -> Result<(), String> {
    const NAMED: &str = "nimbus::other::tests::others_slowly";
    let mut planned = stub(&[TALLY_TASK], true, false);
    let (ok, lines) = check(&mut planned, &["--tests", "touched", "--test-name", NAMED])?;
    assert!(ok, "{lines:?}");
    let test = one(&planned, "test")?;
    let named = one(&planned, "test-named")?;

    let scratch = Scratch::new("nextest-grammar")?;
    let dir = &scratch.0;
    for (path, text) in FIXTURE {
        let file = dir.join(path);
        std::fs::create_dir_all(file.parent().ok_or("fixture path without a parent")?)
            .map_err(|e| e.to_string())?;
        put(&file, text).map_err(|e| e.to_string())?;
    }
    let config =
        std::fs::read_to_string(crate::root().join(FIXTURE_NEXTEST)).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(dir.join(".config")).map_err(|e| e.to_string())?;
    put(&dir.join(".config/nextest.toml"), &nextest_tables(&config)?).map_err(|e| e.to_string())?;
    // A missing cargo-nextest fails here rather than skipping the test.
    let version = cargo_in(dir, &names(&["nextest", "--version"]))?;
    assert!(
        version.status.success(),
        "cargo-nextest is not installed; run scripts/setup.sh: {version:?}"
    );
    let lock = cargo_in(dir, &names(&["generate-lockfile", "--offline"]))?;
    assert!(lock.status.success(), "{lock:?}");
    for (step, profile, want) in [
        (
            &test,
            "pr",
            &[
                ("nimbus", "tally_task::tests::tallies"),
                ("nimbus::it", "gc_moremo::custody"),
            ][..],
        ),
        (
            &named,
            "named",
            &[("nimbus", "other::tests::others_slowly")][..],
        ),
    ] {
        let output = cargo_in(dir, &step.args)?;
        assert!(output.status.success(), "{}: {output:?}", step.name);
        let report = dir.join("target/nextest").join(profile).join("junit.xml");
        let xml =
            std::fs::read_to_string(&report).map_err(|e| format!("{}: {e}", report.display()))?;
        let ran: BTreeSet<(String, String)> = xtask::test_budget::junit_cases(&xml)?
            .into_iter()
            .map(|(binary, name, _)| (binary, name))
            .collect();
        let want: BTreeSet<(String, String)> = want
            .iter()
            .map(|(binary, name)| ((*binary).to_owned(), (*name).to_owned()))
            .collect();
        assert_eq!(ran, want, "{}: {:?}", step.name, step.args);
    }
    Ok(())
}
