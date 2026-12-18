//! check pr plan building, train-only crates, x86 SIMD trigger and test-inventory.

use super::*;

#[test]
fn run_check_scans_readers_for_docs_and_api_diffs_and_widens_on_error() -> Result<(), String> {
    let mut stub = Stub::new(None, &["crates/sprout/src/lib.rs"]);
    check(&mut stub, &[])?;
    assert_eq!(*stub.reader_calls.lock().map_err(|e| e.to_string())?, 0);

    let mut stub = Stub::new(None, &["docs/research/x.md"]);
    let (_, out) = check(&mut stub, &[])?;
    assert_eq!(*stub.reader_calls.lock().map_err(|e| e.to_string())?, 1);
    assert!(out.contains(&"scope: none".to_owned()), "{out:?}");

    let mut stub = Stub::new(None, &["api/spec.yaml"]);
    check(&mut stub, &[])?;
    assert_eq!(*stub.reader_calls.lock().map_err(|e| e.to_string())?, 1);

    let mut stub = Stub::new(None, &["docs/research/x.md"]);
    stub.readers = Err("unreadable".to_owned());
    let (_, out) = check(&mut stub, &[])?;
    assert!(out.contains(&"scope: all".to_owned()), "{out:?}");
    assert!(out.iter().any(|l| l.contains("unreadable")), "{out:?}");
    Ok(())
}

#[test]
fn a_script_diff_runs_the_light_script_checks_and_prints_the_tier() -> Result<(), String> {
    let mut stub = Stub::new(
        None,
        &[
            "scripts/kit/ready.py",
            "scripts/setup.sh",
            "docs/a.md",
            "scripts/gone.sh",
        ],
    );
    stub.present = vec![
        "scripts/kit/ready.py",
        "scripts/kit/test_ready.py",
        "scripts/setup.sh",
        "docs/a.md",
        "scripts/kit/check-text.py",
    ];
    let (ok, lines) = check(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    assert_eq!(lines.first().map(String::as_str), Some("scope: none"));
    assert!(
        lines.get(1).is_some_and(|l| l.starts_with("tier: light (")),
        "{lines:?}"
    );
    let ran = stub.ran_steps();
    let find = |name: &str| ran.iter().find(|s| s.name == name).cloned();
    let tests = find("script-tests").ok_or("no script-tests")?;
    assert!(
        tests.program == Some("sh") && tests.args == ["scripts/kit/run-tests.sh"],
        "{tests:?}"
    );
    let shell = find("shell-syntax").ok_or("no shell-syntax")?;
    assert!(
        shell.args.iter().any(|a| a == "scripts/setup.sh"),
        "{shell:?}"
    );
    assert!(
        !shell.args.iter().any(|a| a == "scripts/gone.sh"),
        "{shell:?}"
    );
    assert!(find("script-syntax").is_some());
    let text = find("check-text").ok_or("no check-text")?;
    assert!(text.args.iter().any(|a| a == "docs/a.md"), "{text:?}");
    Ok(())
}

#[test]
fn a_kit_only_diff_runs_the_script_tests() -> Result<(), String> {
    let mut stub = Stub::new(
        None,
        &[".claude/skills/x/SKILL.md", "scripts/kit/kinds/m.md"],
    );
    stub.present = vec![
        ".claude/skills/x/SKILL.md",
        "scripts/kit/kinds/m.md",
        "scripts/kit/check-text.py",
    ];
    let (ok, lines) = check(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    let ran = stub.ran_steps();
    let tests = ran
        .iter()
        .find(|s| s.name == "script-tests")
        .ok_or("no script-tests")?;
    assert_eq!(tests.args, ["scripts/kit/run-tests.sh"], "{tests:?}");
    assert_eq!(tests.program, Some("sh"));
    Ok(())
}

#[test]
fn a_page_only_a_dynamic_docs_path_could_read_stays_light() -> Result<(), String> {
    let mut stub = Stub::new(None, &["docs/a.md"]);
    let mut table = DocReaders::default();
    table
        .by_crate
        .insert("ember".to_owned(), ["docs"].map(str::to_owned).into());
    stub.readers = Ok(table);
    let (ok, lines) = check(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    assert_eq!(lines.first().map(String::as_str), Some("scope: none"));
    assert!(
        lines.get(1).is_some_and(|l| l.starts_with("tier: light")),
        "{lines:?}"
    );
    // A page a crate names by path still selects the crate.
    let mut stub = Stub::new(None, &["docs/limits.md"]);
    stub.readers = Ok(readers());
    let (_, lines) = check(&mut stub, &[])?;
    assert_eq!(lines.first().map(String::as_str), Some("scope: hearth"));
    assert!(
        lines.get(1).is_some_and(|l| l.starts_with("tier: full")),
        "{lines:?}"
    );
    Ok(())
}

#[test]
fn a_failed_reader_scan_prints_the_full_tier() -> Result<(), String> {
    let mut stub = Stub::new(None, &["docs/a.md"]);
    stub.readers = Err("unreadable".to_owned());
    let (_, lines) = check(&mut stub, &[])?;
    assert!(lines.contains(&"scope: all".to_owned()), "{lines:?}");
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("tier: full (reader scan failed")),
        "{lines:?}"
    );
    Ok(())
}

#[test]
fn a_rust_diff_prints_the_full_tier() -> Result<(), String> {
    let mut stub = Stub::new(None, &["crates/sprout/src/lib.rs"]);
    let (_, lines) = check(&mut stub, &[])?;
    assert!(
        lines
            .get(1)
            .is_some_and(|l| l.starts_with("tier: full (crates/sprout/src/lib.rs")),
        "{lines:?}"
    );
    let mut stub = Stub::new(None, &["docs/a.md"]);
    let (_, lines) = check(&mut stub, &["--all"])?;
    assert_eq!(lines.get(1).map(String::as_str), Some("tier: full (--all)"));
    Ok(())
}

#[test]
fn store_scope_runs_feature_matrix_and_propagates_failure() -> Result<(), String> {
    let matrix = [
        ("clippy-sprout-no-features", None),
        ("clippy-sprout-s3-only", Some("s3")),
        ("clippy-sprout-gcs-only", Some("gcs")),
        ("clippy-sprout-testing-only", Some("testing")),
        ("clippy-sprout-s3-gcs", Some("s3,gcs")),
        ("clippy-sprout-s3-testing", Some("s3,testing")),
        ("clippy-sprout-gcs-testing", Some("gcs,testing")),
        ("clippy-sprout-s3-gcs-testing", Some("s3,gcs,testing")),
        ("clippy-sprout-conformance", Some("conformance")),
    ];
    for (changed, args, expected) in [
        ("crates/sprout/src/lib.rs", &[][..], true),
        ("crates/fable/src/lib.rs", &[][..], true),
        ("docs/a.md", &["--all"][..], true),
        ("crates/xtask/src/main.rs", &[][..], false),
        ("docs/a.md", &[][..], false),
    ] {
        let mut stub = Stub::new(None, &[changed]);
        check(&mut stub, args)?;
        for (name, feature) in matrix {
            let found = stub.ran_steps().into_iter().find(|s| s.name == name);
            assert_eq!(found.is_some(), expected, "{name}: {changed} {args:?}");
            if let Some(step) = found {
                let mut expected_args = names(&[
                    "clippy",
                    "--locked",
                    "-p",
                    "sprout",
                    "--lib",
                    "--no-default-features",
                ]);
                if let Some(feature) = feature {
                    expected_args.extend(names(&["--features", feature]));
                }
                expected_args.extend(names(&["--", "-D", "warnings"]));
                assert_eq!(step.args, expected_args, "{name}");
            }
        }
    }
    for (name, _) in matrix {
        assert_failure_stops_test(name, "crates/sprout/src/lib.rs")?;
    }
    Ok(())
}

#[test]
fn fuzz_scope_runs_clippy_on_the_libfuzzer_targets() -> Result<(), String> {
    // The fuzz binaries need `libfuzzer` (`required-features`), so the workspace clippy step
    // skips them; this step lints them with the feature on whenever `fable-fuzz` is in scope.
    let mut graph = graph();
    let mut fuzz = node("fable-fuzz", &["fable"]);
    fuzz.dir = "fuzz".to_owned();
    graph.crates.push(fuzz);
    let expected_args = names(&[
        "clippy",
        "--locked",
        "-p",
        "fable-fuzz",
        "--features",
        "libfuzzer",
        "--all-targets",
        "--",
        "-D",
        "warnings",
    ]);
    for (changed, args, expected) in [
        ("fuzz/fuzz_targets/row.rs", &[][..], true),
        ("crates/fable/src/lib.rs", &[][..], true),
        ("docs/a.md", &["--all"][..], true),
        ("crates/sprout/src/lib.rs", &[][..], false),
        ("crates/xtask/src/main.rs", &[][..], false),
        ("docs/a.md", &[][..], false),
    ] {
        let mut stub = Stub::new(None, &[changed]);
        stub.graph = Some(graph.clone());
        let (ok, lines) = check(&mut stub, args)?;
        assert!(ok, "{changed}: {lines:?}");
        let found: Vec<Step> = stub
            .ran_steps()
            .into_iter()
            .filter(|s| s.name == "clippy-fuzz-libfuzzer")
            .collect();
        if expected {
            assert_eq!(found.len(), 1, "{changed} {args:?}: {found:?}");
            assert_eq!(
                found.first().map(|s| &s.args),
                Some(&expected_args),
                "{changed} {args:?}"
            );
        } else {
            assert!(found.is_empty(), "{changed} {args:?}: {found:?}");
        }
    }
    let mut stub = Stub::new(Some("clippy-fuzz-libfuzzer"), &["fuzz/fuzz_targets/row.rs"]);
    stub.graph = Some(graph);
    let (ok, lines) = check(&mut stub, &[])?;
    assert!(!ok, "{lines:?}");
    assert!(
        lines.iter().any(|line| line == "step test: not run"),
        "{lines:?}"
    );
    Ok(())
}

#[test]
fn pr_has_no_fuzz_metadata_step_because_the_root_lock_covers_fuzz() -> Result<(), String> {
    // `fuzz/` is a root workspace member (#3102): any root `--locked` step fails on a stale lock.
    for changed in [
        "Cargo.lock",
        "fuzz/Cargo.toml",
        "fuzz/fuzz_targets/frame.rs",
    ] {
        let mut stub = Stub::new(None, &[changed]);
        let (ok, _) = check(&mut stub, &["--all"])?;
        assert!(ok);
        assert!(
            !stub
                .ran_steps()
                .iter()
                .any(|step| step.name == "fuzz-metadata"),
            "{changed}"
        );
    }
    Ok(())
}

#[test]
fn build_compile_direct_inputs_include_readers_xtask_and_fuzz_owner() -> Result<(), String> {
    let mut graph = graph();
    let mut fuzz = node("fable-fuzz", &["fable"]);
    fuzz.dir = "fuzz".to_owned();
    graph.crates.push(fuzz);
    let mut readers = readers();
    readers
        .by_crate
        .insert("hearth".to_owned(), names(&["fuzz"]).into_iter().collect());
    for (changed, expected) in [
        (&["docs/fable/schema.md"][..], &["fable"][..]),
        (&[xtask::test_budget::HEAVY_FILE][..], &[][..]),
        (
            &["fuzz/fuzz_targets/row.rs"][..],
            &["fable-fuzz", "hearth"][..],
        ),
        (&[][..], &[][..]),
        (&["docs/unread.md"][..], &[][..]),
    ] {
        let mut stub = Stub::new(None, changed);
        stub.graph = Some(graph.clone());
        stub.readers = Ok(readers.clone());
        assert_eq!(
            xtask::check::direct_crates(&paths(changed), &graph, &readers, &Unread),
            names(expected).into_iter().collect(),
            "{changed:?}"
        );
        let (ok, lines) = check(&mut stub, &[])?;
        assert!(ok, "{lines:?}");
        let linted: Vec<String> = stub
            .ran_steps()
            .into_iter()
            .filter(|step| {
                step.name == "build-compile" && step.args.first().is_some_and(|arg| arg == "clippy")
            })
            .filter_map(|step| step.target)
            .collect();
        assert_eq!(linted, names(expected), "{changed:?}");
    }
    for changed in ["Cargo.toml", "unknown/input"] {
        assert_eq!(
            xtask::check::direct_crates(&paths(&[changed]), &graph, &readers, &Unread),
            graph.crates.iter().map(|c| c.name.clone()).collect(),
            "{changed}"
        );
    }
    Ok(())
}

#[test]
fn build_compile_lints_store_and_checks_dependents() -> Result<(), String> {
    let mut stub = Stub::new(None, &["crates/sprout/src/lib.rs"]);
    let (ok, lines) = check(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    let tests: Vec<Step> = stub
        .ran_steps()
        .into_iter()
        .filter(|step| step.name == "test-compile")
        .collect();
    assert_eq!(
        tests.iter().map(|s| s.args.clone()).collect::<Vec<_>>(),
        [
            names(&["check", "--tests", "--locked", "-p", "hearth"]),
            names(&["check", "--tests", "--locked", "-p", "sprout"]),
            names(&["check", "--tests", "--locked", "-p", "wisp"]),
        ]
    );
    let compile: Vec<Step> = stub
        .ran_steps()
        .into_iter()
        .filter(|step| step.name == "build-compile")
        .collect();
    assert_eq!(
        compile
            .iter()
            .map(|step| step.target.as_deref())
            .collect::<Vec<_>>(),
        [Some("hearth"), Some("sprout"), Some("wisp")]
    );
    assert_eq!(
        compile
            .iter()
            .map(|step| step.args.clone())
            .collect::<Vec<_>>(),
        [
            names(&["check", "--locked", "-p", "hearth"]),
            names(&["clippy", "--locked", "-p", "sprout", "--", "-D", "warnings"]),
            names(&["check", "--locked", "-p", "wisp"]),
        ]
    );
    Ok(())
}

/// One crate in scope means `clippy --all-targets` resolves its features the same way a per-crate
/// `check --tests` does, so the second type check is dropped (#4928). Two or more crates keep it,
/// because the unified clippy can hide a test target that needs a feature only a sibling enables
/// (#1159).
#[test]
fn compile_tests_run_only_when_more_than_one_crate_is_in_scope() -> Result<(), String> {
    let mut stub = Stub::new(None, &["crates/wisp/src/lib.rs"]);
    let (ok, lines) = check(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    let ran = stub.ran_steps();
    assert_eq!(lines.first().map(String::as_str), Some("scope: wisp"));
    assert!(
        ran.iter().all(|step| step.name != "test-compile"),
        "{ran:?}"
    );
    assert!(
        ran.iter().any(|step| step.name == "clippy"
            && step.args.iter().any(|arg| arg == "--all-targets")),
        "{ran:?}"
    );
    let mut stub = Stub::new(None, &["crates/sprout/src/lib.rs"]);
    let (ok, lines) = check(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    assert_eq!(
        stub.ran_steps()
            .iter()
            .filter(|step| step.name == "test-compile")
            .count(),
        3
    );
    Ok(())
}

/// The workspace shape around a one-crate diff: nimbus is `testing` and ember is its train-only
/// reverse dependent, so ember enters the scope as clippy-only and nimbus keeps its own test build.
fn nimbus_diff_graph() -> WorkspaceGraph {
    let mut graph = graph();
    let mut nimbus = node("nimbus", &["quarry"]);
    nimbus.testing = true;
    let mut ember = node("ember", &["nimbus"]);
    ember.train_only = true;
    graph.crates.push(nimbus);
    graph.crates.push(ember);
    graph
}

/// C1: a one-crate diff merges `test-compile nimbus` into the `test` step's own nextest
/// arguments plus `--no-run`, so its test targets compile once for the test profile.
#[test]
fn nimbus_diff_compiles_each_crate_once() -> Result<(), String> {
    let mut stub = Stub::new(None, &["crates/nimbus/src/lib.rs"]);
    stub.graph = Some(nimbus_diff_graph());
    let (ok, lines) = check(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    let ran = stub.ran_steps();
    let test = ran
        .iter()
        .find(|step| step.name == "test")
        .ok_or("no test step")?;
    assert!(
        test.args.windows(2).any(|w| w == ["-p", "nimbus"])
            && !test
                .args
                .iter()
                .any(|a| a == "--workspace" || a == "--features"),
        "{test:?}"
    );
    let compile: Vec<&Step> = ran
        .iter()
        .filter(|step| step.name == "test-compile")
        .collect();
    assert_eq!(compile.len(), 1, "{compile:?}");
    let compiled = compile[0];
    assert_eq!(compiled.target.as_deref(), Some("nimbus"), "{compiled:?}");
    let mut expected = test.args.clone();
    expected.push("--no-run".to_owned());
    assert_eq!(compiled.args, expected, "{compiled:?}");
    assert!(
        ran.iter()
            .all(|step| step.args != names(&["check", "--tests", "--locked", "-p", "nimbus"])),
        "{ran:?}"
    );
    Ok(())
}

/// C2: a failure in the merged step still names the crate and former step, and the test step
/// does not run.
#[test]
fn merged_compile_failure_names_crate() -> Result<(), String> {
    let mut passing = Stub::new(None, &["crates/nimbus/src/lib.rs"]);
    passing.graph = Some(nimbus_diff_graph());
    let (ok, lines) = check(&mut passing, &[])?;
    assert!(ok, "{lines:?}");
    let test_args = passing
        .ran_steps()
        .into_iter()
        .find(|step| step.name == "test")
        .ok_or("no test step")?
        .args;

    let mut stub = Stub::new(Some("test-compile"), &["crates/nimbus/src/lib.rs"]);
    stub.graph = Some(nimbus_diff_graph());
    let (ok, lines) = check(&mut stub, &[])?;
    assert!(!ok, "{lines:?}");
    let failed = lines
        .iter()
        .position(|line| line.starts_with("step test-compile nimbus: FAIL"))
        .ok_or_else(|| format!("no test-compile failure: {lines:?}"))?;
    let not_run = lines
        .iter()
        .position(|line| line == "step test: not run")
        .ok_or_else(|| format!("test did not stop: {lines:?}"))?;
    assert!(failed < not_run, "{lines:?}");
    let compiled = stub
        .ran_steps()
        .into_iter()
        .find(|step| step.name == "test-compile")
        .ok_or("no test-compile step")?;
    let mut expected = test_args;
    expected.push("--no-run".to_owned());
    assert_eq!(compiled.args, expected, "{compiled:?}");
    assert_eq!(compiled.args.last().map(String::as_str), Some("--no-run"));
    Ok(())
}

/// C3: when `doc` runs the same command as `doc-default X`, the duplicate step is left out and
/// `test-doc X` still follows `doc`. Plain `check pr` defers the docs on this diff (#5840), so the
/// run names them.
#[test]
fn doc_default_is_dropped_when_doc_runs_the_same_command() -> Result<(), String> {
    let mut stub = Stub::new(None, &["crates/nimbus/src/lib.rs"]);
    stub.graph = Some(nimbus_diff_graph());
    let (ok, lines) = check(&mut stub, &["--only", "doc,test-doc"])?;
    assert!(ok, "{lines:?}");
    let ran = stub.ran_steps();
    let doc = ran
        .iter()
        .find(|step| step.name == "doc")
        .ok_or("no doc step")?;
    assert_eq!(
        doc.args,
        names(&[
            "doc",
            "-p",
            "nimbus",
            "--no-deps",
            "--document-private-items",
            "--locked"
        ]),
        "{doc:?}"
    );
    assert!(ran.iter().all(|step| step.name != "doc-default"), "{ran:?}");
    let doc_at = ran
        .iter()
        .position(|step| step.name == "doc")
        .ok_or("no doc step")?;
    let test_doc_at = ran
        .iter()
        .position(|step| step.name == "test-doc" && step.target.as_deref() == Some("nimbus"))
        .ok_or("no test-doc nimbus")?;
    assert!(doc_at < test_doc_at, "{ran:?}");
    Ok(())
}

/// C3 counter-case: a sprout diff adds `--features` to `doc`, so `doc-default` still runs.
#[test]
fn doc_default_kept_when_doc_args_differ() -> Result<(), String> {
    let mut stub = Stub::new(None, &["crates/sprout/src/lib.rs"]);
    let (ok, lines) = check(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    let ran = stub.ran_steps();
    let doc = ran
        .iter()
        .find(|step| step.name == "doc")
        .ok_or("no doc step")?;
    assert!(doc.args.iter().any(|a| a == "--features"), "{doc:?}");
    assert_eq!(
        ran.iter().filter(|step| step.name == "doc-default").count(),
        3,
        "{ran:?}"
    );
    let doc_default = ran
        .iter()
        .find(|step| step.name == "doc-default" && step.target.as_deref() == Some("sprout"))
        .ok_or("no doc-default sprout")?;
    assert_ne!(doc_default.args, doc.args, "{doc_default:?} {doc:?}");
    assert!(
        !doc_default.args.iter().any(|a| a == "--features"),
        "{doc_default:?}"
    );
    Ok(())
}

/// C4 (#1159): with `--train` on a nimbus diff, ember joins the test step, so the merged rule
/// does not fire; every per-crate `check --tests`, `build-compile` and `release-check` stays intact.
#[test]
fn nimbus_diff_under_train_keeps_per_crate_test_compile() -> Result<(), String> {
    let mut stub = Stub::new(None, &["crates/nimbus/src/lib.rs"]);
    stub.graph = Some(nimbus_diff_graph());
    let (ok, lines) = check(&mut stub, &["--train"])?;
    assert!(ok, "{lines:?}");
    let ran = stub.ran_steps();
    let compile: Vec<&Step> = ran
        .iter()
        .filter(|step| step.name == "test-compile")
        .collect();
    assert_eq!(
        compile
            .iter()
            .map(|step| step.target.as_deref())
            .collect::<Vec<_>>(),
        [Some("ember"), Some("nimbus")],
        "{compile:?}"
    );
    for step in compile {
        let package = step.target.as_deref().ok_or("no test-compile target")?;
        assert_eq!(
            step.args,
            names(&["check", "--tests", "--locked", "-p", package]),
            "{step:?}"
        );
    }
    let build: Vec<(String, Vec<String>)> = ran
        .iter()
        .filter(|step| step.name == "build-compile")
        .filter_map(|step| {
            let name = step.target.clone()?;
            Some((name, step.args.clone()))
        })
        .collect();
    assert_eq!(
        build,
        [
            (
                "ember".to_owned(),
                names(&["check", "--locked", "-p", "ember"])
            ),
            (
                "nimbus".to_owned(),
                names(&["clippy", "--locked", "-p", "nimbus", "--", "-D", "warnings"])
            ),
        ]
    );
    let release = ran
        .iter()
        .find(|step| step.name == "release-check")
        .ok_or("no release-check")?;
    assert_eq!(
        release.args,
        names(&[
            "check",
            "--release",
            "-p",
            "ember",
            "-p",
            "nimbus",
            "--lib",
            "--bins",
            "--tests",
            "--locked"
        ])
    );
    Ok(())
}

#[test]
fn build_compile_lints_finder_and_checks_every_dependent() -> Result<(), String> {
    let mut stub = Stub::new(None, &["crates/quarry/src/lib.rs"]);
    let mut graph = graph();
    graph.crates.push(node("nimbus", &["quarry"]));
    stub.graph = Some(graph);
    let (ok, lines) = check(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    let compile: Vec<Step> = stub
        .ran_steps()
        .into_iter()
        .filter(|step| step.name == "build-compile")
        .collect();
    let finder = compile
        .iter()
        .find(|step| step.target.as_deref() == Some("quarry"))
        .ok_or("missing quarry build-compile")?;
    assert_eq!(
        finder.args,
        names(&["clippy", "--locked", "-p", "quarry", "--", "-D", "warnings"])
    );
    let dependents: Vec<&Step> = compile
        .iter()
        .filter(|step| step.target.as_deref() != Some("quarry"))
        .collect();
    assert_ne!(dependents.len(), 0);
    for step in dependents {
        let target = step.target.as_deref().ok_or("missing dependent target")?;
        assert_eq!(step.args, names(&["check", "--locked", "-p", target]));
    }
    Ok(())
}

#[test]
fn build_compile_all_is_one_workspace_clippy_before_test_compile() -> Result<(), String> {
    let mut stub = Stub::new(None, &["docs/a.md"]);
    let mut with_e2e = graph();
    with_e2e.crates.push(node("ember", &["sprout"]));
    stub.graph = Some(with_e2e.clone());
    let (ok, lines) = check(&mut stub, &["--all"])?;
    assert!(ok, "{lines:?}");
    let plan = stub.ran_steps();
    let compile: Vec<&Step> = plan
        .iter()
        .filter(|step| step.name == "build-compile")
        .collect();
    assert_eq!(compile.len(), 2);
    assert_eq!(compile[0].target, None);
    assert_eq!(
        compile[0].args,
        names(&[
            "clippy",
            "--workspace",
            "--exclude",
            "ember",
            "--locked",
            "--",
            "-D",
            "warnings"
        ])
    );
    assert_eq!(compile[1].target.as_deref(), Some("ember"));
    assert_eq!(
        compile[1].args,
        names(&["clippy", "--locked", "-p", "ember", "--", "-D", "warnings"])
    );
    let build_at = plan.iter().position(|step| step.name == "build-compile");
    let test_at = plan.iter().position(|step| step.name == "test-compile");
    assert!(matches!((build_at, test_at), (Some(build), Some(test)) if build < test));
    assert_eq!(
        plan.iter()
            .filter(|step| step.name == "test-compile")
            .count(),
        with_e2e.crates.len()
    );
    Ok(())
}

// A separate workspace with conflicting profile settings, to exercise Cargo's precedence rules
// against the macOS test environment. The probe stays offline.
#[cfg(target_os = "macos")]
fn profile_probe() -> std::io::Result<xtask::tempdir::TempDir> {
    let dir = xtask::tempdir::TempDir::new()?;
    put(
        &dir.path().join("Cargo.toml"),
        r#"[workspace]
[package]
name = "probe"
version = "0.1.0"
edition = "2024"
[profile.dev]
debug = 2
split-debuginfo = "packed"
[profile.test]
debug = 2
split-debuginfo = "packed"
"#,
    )?;
    put(
        &dir.path().join("Cargo.lock"),
        "version = 4\n[[package]]\nname = \"probe\"\nversion = \"0.1.0\"\n",
    )?;
    std::fs::create_dir(dir.path().join("src"))?;
    put(&dir.path().join("src/lib.rs"), "")?;
    put(&dir.path().join("src/main.rs"), "fn main() {}")?;
    Ok(dir)
}

#[test]
#[cfg_attr(
    not(target_os = "macos"),
    expect(
        clippy::unnecessary_wraps,
        reason = "only the macOS build probe returns an error"
    )
)]
fn macos_test_build_has_no_dsym_settings() -> Result<(), Box<dyn std::error::Error>> {
    for step in ["test", "nextest", "mutants"] {
        assert_eq!(
            test_profile_env(&names(&[step]), true),
            [
                ("CARGO_PROFILE_TEST_DEBUG", "none"),
                ("CARGO_PROFILE_TEST_SPLIT_DEBUGINFO", "off"),
                ("CARGO_PROFILE_TEST_STRIP", "symbols"),
            ],
            "{step}"
        );
    }
    #[cfg(target_os = "macos")]
    {
        let dir = profile_probe()?;
        let target = dir.path().join("target");
        let mut command = crate::cargo(dir.path(), &["test", "--no-run"]);
        command
            .args(["--offline", "--locked", "--manifest-path"])
            .arg(dir.path().join("Cargo.toml"))
            .arg("--target-dir")
            .arg(&target)
            .env("CARGO_BUILD_BUILD_DIR", &target)
            .env_remove("CARGO_PROFILE_DEV_DEBUG")
            .env_remove("CARGO_PROFILE_DEV_SPLIT_DEBUGINFO")
            .env_remove("CARGO_PROFILE_DEV_STRIP")
            .envs(test_profile_env(&names(&["test"]), true).iter().copied());
        let output = command.output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        // Walk the whole tree: the build-dir layout puts test executables under `debug/build`.
        let mut pending = vec![target];
        let mut files = 0_usize;
        while let Some(dir) = pending.pop() {
            for entry in std::fs::read_dir(&dir)? {
                let path = entry?.path();
                assert_ne!(
                    path.extension(),
                    Some(std::ffi::OsStr::new("dSYM")),
                    "{}",
                    path.display()
                );
                if path.is_dir() {
                    pending.push(path);
                } else {
                    files += 1;
                }
            }
        }
        assert!(files > 0, "the probe build wrote nothing");
    }
    Ok(())
}

#[test]
fn panic_message_keeps_file_and_line() -> Result<(), Box<dyn std::error::Error>> {
    // Observe the default panic hook in isolation, without changing other tests' hooks.
    const CHILD: &str = "XTASK_PANIC_LOCATION_CHILD";
    if std::env::var_os(CHILD).is_some() {
        drop(std::panic::catch_unwind(|| {
            std::panic::panic_any("location probe")
        }));
        return Ok(());
    }
    let output = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "check::plan_pr::panic_message_keeps_file_and_line",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .env("RUST_BACKTRACE", "0")
        .output()?;
    let message = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && message.contains("location probe"),
        "{message}"
    );
    let line = message
        .split_once("plan_pr.rs:")
        .and_then(|(_, rest)| rest.split_once(':'))
        .and_then(|(number, _)| number.parse::<u32>().ok());
    assert!(line.is_some_and(|n| n > 0), "{message}");
    Ok(())
}

// Cargo resolves inherited, target-specific and forwarded features for the same default feature
// selection as the workspace clippy step. Exclude dev edges and include every target.
fn enables_testing(manifest: &std::path::Path) -> Result<bool, String> {
    let output = Command::new("cargo")
        .args([
            "tree",
            "--offline",
            "--edges",
            "normal",
            "--target",
            "all",
            "--prefix",
            "none",
            "--format",
            "{p} {f}",
            "--manifest-path",
        ])
        .arg(manifest)
        .output()
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).into_owned());
    }
    // The first line is the crate itself; every other line is a regular dependency with the
    // features cargo enabled on it, as the last token.
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .skip(1)
        .filter_map(|line| line.trim_end_matches(" (*)").rsplit(' ').next())
        .any(|features| features.split(',').any(|f| f == "testing")))
}

#[test]
#[expect(clippy::disallowed_methods, reason = "synchronous fixture setup")]
fn unlisted_target_dependency_with_inherited_forwarded_testing_is_detected() -> Result<(), String> {
    let dir = xtask::tempdir::TempDir::new().map_err(|e| e.to_string())?;
    let root = dir.path();
    std::fs::create_dir_all(root.join("consumer/src")).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(root.join("dep/src")).map_err(|e| e.to_string())?;
    for (path, contents) in [
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"consumer\", \"dep\"]\nresolver = \"2\"\n[workspace.dependencies]\ndep = { path = \"dep\" }\n",
        ),
        (
            "consumer/Cargo.toml",
            "[package]\nname = \"unlisted\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[features]\ndefault = [\"forward\"]\nforward = [\"dep/testing\"]\n[target.'cfg(unix)'.dependencies]\ndep = { workspace = true }\n",
        ),
        (
            "dep/Cargo.toml",
            "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[features]\ntesting = []\n",
        ),
        ("consumer/src/lib.rs", ""),
        ("dep/src/lib.rs", ""),
    ] {
        std::fs::write(root.join(path), contents).map_err(|e| e.to_string())?;
    }
    assert!(enables_testing(&root.join("consumer/Cargo.toml"))?);
    Ok(())
}

#[test]
fn build_compile_lints_both_direct_crates_even_when_one_depends_on_the_other() -> Result<(), String>
{
    let mut stub = Stub::new(
        None,
        &["crates/sprout/src/lib.rs", "crates/wisp/src/lib.rs"],
    );
    let (ok, lines) = check(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    let compile: Vec<Step> = stub
        .ran_steps()
        .into_iter()
        .filter(|step| step.name == "build-compile")
        .collect();
    assert_eq!(
        compile
            .iter()
            .map(|step| step.args.clone())
            .collect::<Vec<_>>(),
        [
            names(&["check", "--locked", "-p", "hearth"]),
            names(&["clippy", "--locked", "-p", "sprout", "--", "-D", "warnings"]),
            names(&["clippy", "--locked", "-p", "wisp", "--", "-D", "warnings"]),
        ]
    );
    Ok(())
}

#[test]
fn rustdoc_with_testing_runs_only_where_the_feature_exists() -> Result<(), String> {
    let mut stub = Stub::new(None, &["crates/harbor/src/lib.rs"]);
    // Plain `check pr` defers `test-doc` on this diff (#5840), so the run names it.
    let (ok, lines) = check(&mut stub, &["--only", "test-doc"])?;
    assert!(ok, "{lines:?}");
    let docs: Vec<Step> = stub
        .ran_steps()
        .into_iter()
        .filter(|step| step.name == "test-doc")
        .collect();
    assert!(
        !docs
            .iter()
            .any(|step| step.target.as_deref() == Some("harbor"))
    );
    let finder = docs
        .iter()
        .find(|step| step.target.as_deref() == Some("quarry"))
        .ok_or("quarry testing docs did not run")?;
    assert!(finder.rustdocflags);
    assert_eq!(
        finder.args,
        names(&[
            "doc",
            "-p",
            "quarry",
            "--no-deps",
            "--document-private-items",
            "--locked",
            "--features",
            "testing"
        ])
    );
    Ok(())
}

/// Each `testing` crate gets a default-feature rustdoc step right before its `test-doc` step, so
/// the consumer's build is checked with warnings as errors (#3444).
#[test]
fn doc_default_runs_before_test_doc_for_each_testing_crate() -> Result<(), String> {
    let mut stub = Stub::new(
        None,
        &["crates/fable/src/lib.rs", "crates/sprout/src/lib.rs"],
    );
    let (ok, lines) = check(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    let ran = stub.ran_steps();
    for package in ["fable", "sprout"] {
        let at = |name: &str| {
            ran.iter()
                .position(|s| s.name == name && s.target.as_deref() == Some(package))
        };
        let doc_default = at("doc-default").ok_or_else(|| format!("no doc-default {package}"))?;
        let test_doc = at("test-doc").ok_or_else(|| format!("no test-doc {package}"))?;
        assert!(doc_default < test_doc, "{package}: {ran:?}");
        let step = &ran[doc_default];
        assert!(step.rustdocflags, "{package}: {step:?}");
        assert!(
            !step.args.iter().any(|a| a == "--features"),
            "{package}: {step:?}"
        );
        assert_eq!(
            step.args,
            names(&[
                "doc",
                "-p",
                package,
                "--no-deps",
                "--document-private-items",
                "--locked"
            ])
        );
    }
    Ok(())
}

/// The default-feature doc step follows the `testing` feature: a crate without it gets none.
/// `--train` keeps the docs plain `check pr` defers on these diffs (#5840).
#[test]
fn doc_default_follows_the_testing_feature() -> Result<(), String> {
    let mut lattice = node("kiln", &[]);
    lattice.testing = true;
    let graph = WorkspaceGraph {
        crates: vec![node("reed", &[]), lattice],
    };
    let mut stub = Stub::new(None, &["crates/reed/src/lib.rs"]);
    stub.graph = Some(graph.clone());
    let (ok, lines) = check(&mut stub, &["--train"])?;
    assert!(ok, "{lines:?}");
    assert!(
        stub.ran_steps().iter().any(|s| s.name == "doc"),
        "{lines:?}"
    );
    assert!(
        stub.ran_steps().iter().all(|s| s.name != "doc-default"),
        "{lines:?}"
    );
    let mut stub = Stub::new(None, &["crates/reed/src/lib.rs", "crates/kiln/src/lib.rs"]);
    stub.graph = Some(graph);
    let (ok, lines) = check(&mut stub, &["--train"])?;
    assert!(ok, "{lines:?}");
    let doc_default: Vec<Step> = stub
        .ran_steps()
        .into_iter()
        .filter(|s| s.name == "doc-default")
        .collect();
    assert_eq!(doc_default.len(), 1, "{lines:?}");
    assert_eq!(doc_default[0].target.as_deref(), Some("kiln"));
    Ok(())
}

#[test]
fn none_scope_runs_fmt_hygiene_and_the_pages() -> Result<(), String> {
    let mut stub = Stub::new(None, &["docs/a.md"]);
    let (ok, lines) = check(&mut stub, &[])?;
    assert!(ok);
    assert_eq!(lines.first().map(String::as_str), Some("scope: none"));
    // The test selection line follows the tier line (#5840).
    assert_eq!(lines.get(2).map(String::as_str), Some("tests: scope"));
    // The command index page is checked in every scope too (#3140).
    assert_eq!(
        lines.get(6).map(String::as_str),
        Some("step command-table: ok (0.0s)")
    );
    // The docs link anchors run in every scope, so a docs edit that breaks one fails here.
    assert_eq!(
        lines.get(7).map(String::as_str),
        Some("step doc-links: ok (0.0s)")
    );
    assert_eq!(stub.ran_steps().len(), 5);
    assert!(
        !lines
            .iter()
            .any(|line| line.starts_with("step build-compile")
                || line.starts_with("step test-doc ")
                || line.starts_with("step doc-default ")),
        "{lines:?}"
    );
    assert_eq!(
        lines.get(8).map(String::as_str),
        Some("step clippy: held (scope none)")
    );
    // A scope-none run is green and prints no `not run`: `xtask merge` reads that word as red.
    assert!(
        !lines.iter().any(|line| line.contains("not run")),
        "{lines:?}"
    );
    let last = lines.last().map_or("", String::as_str);
    assert!(
        last.starts_with("check-result: ok=")
            && last.contains(" failed=0 not_run=0 held=")
            && !last.ends_with(" held=0"),
        "{last}"
    );
    Ok(())
}

#[test]
fn pr_tier_runs_hygiene_in_every_scope() -> Result<(), String> {
    // A store-only change selects crates; a docs-only change selects none. Both run hygiene,
    // and before the test step.
    for changed in [&["crates/sprout/src/lib.rs"][..], &["docs/a.md"][..]] {
        let mut stub = Stub::new(None, changed);
        let (ok, lines) = check(&mut stub, &[])?;
        assert!(ok, "{changed:?}: {lines:?}");
        for tool in ["taplo", "typos"] {
            let ran = stub
                .ran_steps()
                .iter()
                .any(|s| s.name == "hygiene" && s.target.as_deref() == Some(tool));
            assert!(ran, "{changed:?}: hygiene {tool} did not run");
        }
        let position = |label: &str| lines.iter().position(|l| l.starts_with(label));
        let hygiene = position("step hygiene typos:");
        let test = position("step test:");
        assert!(
            hygiene.is_some() && test.is_some() && hygiene < test,
            "{changed:?}: {lines:?}"
        );
    }
    Ok(())
}

#[test]
fn all_flag_forces_workspace_scope_and_commands_are_scoped() -> Result<(), String> {
    let mut stub = Stub::new(None, &["docs/a.md"]);
    let (_, lines) = check(&mut stub, &["--all"])?;
    assert_eq!(lines.first().map(String::as_str), Some("scope: all"));
    let clippy = stub
        .ran_steps()
        .into_iter()
        .find(|s| s.name == "clippy")
        .ok_or("no clippy")?;
    assert_eq!(
        clippy.args,
        names(&[
            "clippy",
            "--workspace",
            "--features",
            "sprout/gcs,sprout/s3",
            "--all-targets",
            "--locked",
            "--",
            "-D",
            "warnings"
        ])
    );
    let doc = stub
        .ran_steps()
        .into_iter()
        .find(|s| s.name == "doc")
        .ok_or("no doc")?;
    assert!(doc.rustdocflags);
    assert!(doc.args.contains(&"--document-private-items".to_owned()));

    let mut scoped = Stub::new(None, &["crates/wisp/src/lib.rs"]);
    check(&mut scoped, &[])?;
    let test = scoped
        .ran_steps()
        .into_iter()
        .find(|s| s.name == "test")
        .ok_or("no test")?;
    assert_eq!(
        test.args,
        names(&[
            "nextest",
            "run",
            "--profile",
            "pr",
            "-p",
            "wisp",
            "--locked"
        ])
    );
    Ok(())
}

#[test]
fn docker_only_changes_skip_crate_checks() -> Result<(), String> {
    for file in ["docker/Dockerfile", "docker/compose.yaml", ".dockerignore"] {
        let mut stub = Stub::new(None, &[file]);
        let (ok, lines) = check(&mut stub, &[])?;
        assert!(ok, "{file}: {lines:?}");
        assert_eq!(
            lines.first().map(String::as_str),
            Some("scope: none"),
            "{file}"
        );
        let ran = stub.ran_steps();
        assert!(
            ran.iter().all(|s| !matches!(
                s.name,
                "clippy"
                    | "release-check"
                    | "build-compile"
                    | "test-compile"
                    | "test"
                    | "test-doctests"
                    | "doc"
                    | "doc-default"
            )),
            "{file}: {ran:?}"
        );
    }
    Ok(())
}

#[test]
fn infra_only_changes_skip_crate_checks() -> Result<(), String> {
    for (file, expected_step) in [
        ("deploy/terraform/gcp/nodes.tf", Some("terraform-nimbus")),
        ("scripts/cloud.sh", Some("terraform-cloud")),
        ("scripts/owner-run.sh", Some("terraform-owner-run")),
    ] {
        let mut stub = Stub::new(None, &[file]);
        let (ok, lines) = check(&mut stub, &[])?;
        assert!(ok, "{file}: {lines:?}");
        assert_eq!(
            lines.first().map(String::as_str),
            Some("scope: none"),
            "{file}"
        );
        let ran = stub.ran_steps();
        if let Some(name) = expected_step {
            assert!(ran.iter().any(|s| s.name == name), "{file}: {ran:?}");
        }
        assert!(
            ran.iter().all(|s| !matches!(
                s.name,
                "clippy"
                    | "release-check"
                    | "build-compile"
                    | "test-compile"
                    | "test"
                    | "test-doctests"
                    | "doc"
                    | "doc-default"
            )),
            "{file}: {ran:?}"
        );
    }
    Ok(())
}

#[test]
fn check_pr_plans_no_instr_step() -> Result<(), String> {
    let mut stub = Stub::new(None, &["crates/sprout/src/lib.rs"]);
    let (ok, lines) = check(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    assert!(
        !lines.iter().any(|l| l.starts_with("step instr")),
        "{lines:?}"
    );
    Ok(())
}

/// The experiment targets `check pr` planned, in order.
fn experiment_targets(stub: &Stub) -> Vec<String> {
    stub.ran_steps()
        .into_iter()
        .filter(|s| s.name == "experiments")
        .filter_map(|s| s.target)
        .collect()
}

fn experiment_dir(step: &Step) -> Result<&str, String> {
    let dir = step
        .args
        .windows(2)
        .find_map(|pair| match pair {
            [flag, dir] if flag == "--target-dir" => Some(dir.as_str()),
            _ => None,
        })
        .ok_or_else(|| format!("no target: {step:?}"))?;
    let path = std::path::Path::new(dir);
    assert!(path.is_absolute() && path.ends_with("target"), "{dir}");
    assert!(!path.parent().unwrap().exists(), "{dir}");
    Ok(dir)
}

const EXPERIMENT_STEPS: &str = "experiments,experiments-test,experiments-test-budget";
const EXPERIMENT_LABELS: [&str; 6] = [
    "experiments bar",
    "experiments-test bar",
    "experiments-test-budget bar",
    "experiments foo",
    "experiments-test foo",
    "experiments-test-budget foo",
];

fn two_experiments() -> Stub {
    let mut stub = Stub::new(
        None,
        &["experiments/foo/src/main.rs", "experiments/bar/src/main.rs"],
    );
    stub.experiments = experiments_of(&[("foo", "Status: live"), ("bar", "Status: live")]);
    stub
}

fn detached_experiments(stub: &Stub) -> Vec<String> {
    stub.detached_steps()
        .into_iter()
        .filter(|step| step.name.starts_with("experiments"))
        .map(|step| format!("{} {}", step.name, step.target.unwrap_or_default()))
        .collect()
}

#[test]
fn experiments_start_beside_chain_and_run_in_order() -> Result<(), String> {
    let mut stub = two_experiments();
    stub.changed.push("crates/sprout/src/lib.rs".into());
    stub.meeting = Some((vec!["experiments", "clippy"], Rendezvous::new(2)));
    let (ok, lines) = check(&mut stub, &["--train"])?;
    assert!(ok, "{lines:?}");
    assert_eq!(detached_experiments(&stub), EXPERIMENT_LABELS);
    Ok(())
}

#[test]
fn experiment_partial_plan_keeps_selected_order() -> Result<(), String> {
    for (flags, indices) in [
        (
            ["--only", "experiments foo,experiments-test-budget bar"],
            &[1, 2, 3][..],
        ),
        (["--except", "experiments-test bar"], &[0, 3, 4, 5][..]),
        (
            ["--from", "experiments-test-budget bar"],
            &[1, 2, 3, 4, 5][..],
        ),
    ] {
        let mut stub = two_experiments();
        let (ok, lines) = check(&mut stub, &flags)?;
        assert!(ok, "{lines:?}");
        assert_eq!(lines.first().map(String::as_str), Some("scope: none"));
        let expected: Vec<_> = indices.iter().map(|&i| EXPERIMENT_LABELS[i]).collect();
        assert_eq!(detached_experiments(&stub), expected, "{flags:?}");
    }
    let mut stub = two_experiments();
    stub.missing_tools.push("cargo-nextest");
    let (ok, lines) = check(&mut stub, &[])?;
    assert!(!ok);
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with("step experiments-test bar: FAIL tool cargo-nextest ")),
        "{lines:?}"
    );
    assert_eq!(detached_experiments(&stub), ["experiments bar"]);
    Ok(())
}

#[test]
fn experiment_lane_preserves_counts_and_stops_on_failure() -> Result<(), String> {
    for (fail, error, panic, passed) in [
        (None, None, None, 6),
        (Some("experiments"), None, None, 0),
        (Some("experiments-test"), None, None, 1),
        (Some("experiments-test-budget"), None, None, 2),
        (None, Some("experiments-test"), None, 1),
        (None, None, Some("experiments-test-budget"), 2),
    ] {
        let mut stub = two_experiments();
        stub.failing = fail;
        stub.unspawnable = error;
        stub.panicking = panic;
        let mut out = Vec::new();
        let result = run_check(&names(&["--only", EXPERIMENT_STEPS]), &mut stub, &mut out);
        let text = String::from_utf8(out).map_err(|e| e.to_string())?;
        let failed = usize::from(passed != 6);
        let ran = passed + failed;
        assert_eq!(
            detached_experiments(&stub),
            &EXPERIMENT_LABELS[..ran],
            "{text}"
        );
        let lines: Vec<_> = text.lines().filter(|s| s.starts_with("step ")).collect();
        assert_eq!(lines.len(), 6, "{text}");
        for (i, (line, label)) in lines.iter().zip(EXPERIMENT_LABELS).enumerate() {
            let verdict = if i < passed {
                "ok"
            } else if i >= ran {
                "not run"
            } else if fail.is_some() {
                "FAIL"
            } else {
                "ERROR"
            };
            assert!(
                line.starts_with(&format!("step {label}: {verdict}")),
                "{text}"
            );
        }
        assert!(
            text.lines().any(|line| line
                == format!(
                    "check-result: selected=6 ok={passed} failed={failed} not_run={} held=0",
                    6 - ran
                )),
            "{text}"
        );
        if error.is_some() || panic.is_some() {
            assert!(result.is_err(), "{text}");
        } else {
            assert_eq!(result, Ok(failed == 0), "{text}");
        }
        if failed == 0 {
            assert!(text.contains("experiments total: 2 builds,"), "{text}");
        }
    }
    Ok(())
}

#[test]
fn pr_plans_no_experiment_step() -> Result<(), String> {
    // #2114, #4133: a source-only `formats` change or `--all` never builds or inventories one.
    for (changed, flags) in [("crates/fable/src/lib.rs", &[][..]), ("", &["--all"][..])] {
        let mut stub = Stub::new(None, &[changed]);
        stub.experiments = Err("experiment_inventory called".to_owned());
        let (ok, lines) = check(&mut stub, flags)?;
        assert!(ok, "{lines:?}");
        assert!(experiment_targets(&stub).is_empty(), "{changed}");
        assert!(
            lines.iter().all(|l| !l.contains("experiments")),
            "{lines:?}"
        );
    }
    Ok(())
}

#[test]
fn manifest_and_lockfile_diff_plans_no_experiment_step() -> Result<(), String> {
    for changed in [
        &["crates/ember/Cargo.toml", "Cargo.lock"][..],
        &["Cargo.toml"][..],
        &["Cargo.lock"][..],
        &["crates/fable/Cargo.toml"][..],
        &["crates/sprout/Cargo.toml"][..],
    ] {
        for flags in [&[][..], &["--train"][..], &["--all"][..]] {
            let mut stub = Stub::new(None, changed);
            stub.experiments = Err("experiment_inventory called".to_owned());
            let (ok, lines) = check(&mut stub, flags)?;
            assert!(ok, "{changed:?} {flags:?}: {lines:?}");
            assert!(
                !lines.iter().any(|l| l.contains("experiments")),
                "{changed:?} {flags:?}: {lines:?}"
            );
        }
    }
    let mut untouched = Stub::new(None, &["crates/ember/Cargo.toml", "Cargo.lock"]);
    untouched.experiments = Err("experiment_inventory called".to_owned());
    assert!(check(&mut untouched, &["--train"])?.0);
    Ok(())
}

#[test]
fn experiment_folder_diff_plans_only_that_experiment() -> Result<(), String> {
    let make_exp_stub = |failing: Option<&'static str>, changed: &[&str]| -> Stub {
        let mut stub = Stub::new(failing, changed);
        stub.experiments = experiments_of(&[
            (
                "archived-fmt",
                "Status: archived at abc1234; rerun from that commit",
            ),
            ("bar", "Status: live"),
            ("foo", "Status: live"),
            ("py-study", "Status: live\nLang: python"),
        ]);
        for (path, body) in [
            (
                "experiments/foo/Cargo.toml",
                "[package]\nname = \"foo\"\n[dependencies]\nfable = { path = \"../../crates/fable\" }\n",
            ),
            (
                "experiments/bar/Cargo.toml",
                "[package]\nname = \"bar\"\n[dependencies]\nfoo = { path = \"../foo\" }\n",
            ),
        ] {
            stub.files.insert(path.to_owned(), body.to_owned());
        }
        stub
    };

    for (changed, flags) in [
        (&["experiments/foo/src/main.rs"][..], &[][..]),
        (
            &["experiments/foo/Cargo.toml", "experiments/foo/src/main.rs"][..],
            &[][..],
        ),
        (&["experiments/foo/src/main.rs"][..], &["--train"][..]),
        (&["experiments/foo/src/main.rs"][..], &["--all"][..]),
    ] {
        let mut stub = make_exp_stub(None, changed);
        let (ok, lines) = check(&mut stub, flags)?;
        assert!(ok, "{changed:?} {flags:?}: {lines:?}");
        assert_eq!(
            experiment_targets(&stub),
            ["foo"],
            "{changed:?} {flags:?}: {lines:?}"
        );
        let step = stub
            .detached_steps()
            .into_iter()
            .find(|s| s.name == "experiments")
            .ok_or("missing experiments step")?;
        assert_eq!(step.target.as_deref(), Some("foo"));
        assert_eq!(
            step.args,
            names(&[
                "check",
                "--offline",
                "--locked",
                "--all-targets",
                "--manifest-path",
                "experiments/foo/Cargo.toml",
                "--target-dir",
                experiment_dir(&step)?,
            ])
        );
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("step experiments foo: ok (")),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("experiments total: 1 builds,")),
            "{lines:?}"
        );
    }

    for changed in [
        &["experiments/archived-fmt/README.md"][..],
        &["experiments/foo/README.md"][..],
        &["experiments/foo/results/run1.json"][..],
        &["experiments/py-study/study.py"][..],
        &["experiments/deleted-exp/src/main.rs"][..],
    ] {
        let mut stub = make_exp_stub(None, changed);
        let (ok, lines) = check(&mut stub, &[])?;
        assert!(ok, "{changed:?}: {lines:?}");
        assert!(
            experiment_targets(&stub).is_empty(),
            "{changed:?}: {lines:?}"
        );
    }

    let mut root_readme = Stub::new(None, &["experiments/README.md"]);
    root_readme.experiments = Err("experiment_inventory called".to_owned());
    let (ok, lines) = check(&mut root_readme, &[])?;
    assert!(ok, "{lines:?}");
    assert!(experiment_targets(&root_readme).is_empty(), "{lines:?}");

    let mut red = make_exp_stub(Some("experiments"), &["experiments/foo/src/main.rs"]);
    let (ok, lines) = check(&mut red, &[])?;
    assert!(!ok, "{lines:?}");
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("step experiments foo: FAIL")),
        "{lines:?}"
    );
    Ok(())
}

/// A #6176 reach stub: `changed`, the experiments `readmes` names, and `files` both readable and,
/// for the ones under `experiments/`, listed as experiment sources.
fn reach_stub(changed: &[&str], readmes: &[(&str, &str)], files: &[(&'static str, &str)]) -> Stub {
    let mut stub = Stub::new(None, changed);
    stub.experiments = experiments_of(readmes);
    for (path, body) in files {
        stub.files.insert((*path).to_owned(), (*body).to_owned());
        if path.starts_with("experiments/") {
            stub.experiment_files.push(*path);
        }
    }
    stub
}

/// The `experiment reach:` lines of a plan.
fn reach_lines(lines: &[String]) -> Vec<&str> {
    lines
        .iter()
        .map(String::as_str)
        .filter(|l| l.starts_with("experiment reach:"))
        .collect()
}

/// The experiment step targets `check pr` ran, sorted.
fn sorted_targets(stub: &Stub) -> Vec<String> {
    let mut targets = experiment_targets(stub);
    targets.sort();
    targets
}

/// #6176 C1: a file a live experiment names in `include!`, `include_str!` or `include_bytes!`
/// plans its compile step when it changes or is deleted (the stub holds none of these targets,
/// as after a deletion); an unrelated change plans none and never reads the inventory.
#[test]
fn include_reference_plans_experiment_compile() -> Result<(), String> {
    let files: &[(&'static str, &str)] = &[
        ("experiments/inc/Cargo.toml", "[package]\nname = \"inc\"\n"),
        ("experiments/inc/Cargo.lock", ""),
        (
            "experiments/inc/src/main.rs",
            "const T: &str = include_str!(\"../../../crates/fable/data/table.json\");\n\
             include!( \"../../../crates/fable/src/gen.rs\" );\n\
             static G: &[u8] = std::include_bytes!(r\"../../../crates/sprout/golden.bin\");\n\
             my_include!(\"../../../crates/hearth/src/lib.rs\");\n\
             fn main() {}\n",
        ),
    ];
    for changed in [
        "crates/fable/data/table.json",
        "crates/fable/src/gen.rs",
        "crates/sprout/golden.bin",
    ] {
        let mut stub = reach_stub(&[changed], &[("inc", "Status: live")], files);
        let (ok, lines) = check(&mut stub, &[])?;
        assert!(ok, "{changed}: {lines:?}");
        assert_eq!(experiment_targets(&stub), ["inc"], "{changed}: {lines:?}");
        assert_eq!(
            reach_lines(&lines),
            [format!("experiment reach: inc ({changed})")],
            "{changed}"
        );
    }
    for changed in ["crates/fable/src/lib.rs", "crates/hearth/src/lib.rs"] {
        let mut stub = reach_stub(&[changed], &[("inc", "Status: live")], files);
        stub.experiments = Err("experiment_inventory called".to_owned());
        let (ok, lines) = check(&mut stub, &[])?;
        assert!(ok, "{changed}: {lines:?}");
        assert!(experiment_targets(&stub).is_empty(), "{changed}: {lines:?}");
        assert!(reach_lines(&lines).is_empty(), "{changed}: {lines:?}");
    }
    Ok(())
}

/// #6176 C2: a `#[path]` target resolves against the declaring file, and references are followed
/// through the referenced source: `alpha` paths a file in `beta` that includes a `sprout` source.
#[test]
fn path_attribute_plans_experiment_compile() -> Result<(), String> {
    let readmes = [("alpha", "Status: live"), ("beta", "Status: live")];
    let files: &[(&'static str, &str)] = &[
        (
            "experiments/alpha/Cargo.toml",
            "[package]\nname = \"alpha\"\n",
        ),
        ("experiments/alpha/Cargo.lock", ""),
        ("experiments/alpha/src/main.rs", "mod sub;\nfn main() {}\n"),
        (
            "experiments/alpha/src/sub/mod.rs",
            "#[path = \"../../../beta/src/shared.rs\"]\nmod shared;\n",
        ),
        (
            "experiments/beta/Cargo.toml",
            "[package]\nname = \"beta\"\n",
        ),
        ("experiments/beta/Cargo.lock", ""),
        (
            "experiments/beta/src/shared.rs",
            "include!(\"../../../crates/sprout/src/rng.rs\");\n",
        ),
    ];
    let mut stub = reach_stub(&["crates/sprout/src/rng.rs"], &readmes, files);
    let (ok, lines) = check(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    assert_eq!(sorted_targets(&stub), ["alpha", "beta"], "{lines:?}");
    assert_eq!(
        reach_lines(&lines),
        [
            "experiment reach: alpha (crates/sprout/src/rng.rs)",
            "experiment reach: beta (crates/sprout/src/rng.rs)",
        ],
    );

    // The `beta` file itself: `beta` is touched (its full steps), `alpha` reached.
    let mut stub = reach_stub(&["experiments/beta/src/shared.rs"], &readmes, files);
    let (ok, lines) = check(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    assert_eq!(sorted_targets(&stub), ["alpha", "beta"], "{lines:?}");
    assert_eq!(
        reach_lines(&lines),
        ["experiment reach: alpha (experiments/beta/src/shared.rs)"],
    );
    let tested: Vec<_> = stub
        .ran_steps()
        .into_iter()
        .filter(|s| s.name == "experiments-test")
        .filter_map(|s| s.target)
        .collect();
    assert_eq!(tested, ["beta"], "{lines:?}");
    Ok(())
}

/// #6176 C3 (owner, Dec 18 2026): a change that reaches an experiment only through its cargo
/// path dependencies (a dependency's `src/` or manifest, directly or through another crate, or
/// the root `Cargo.toml`) plans no experiment step in `check pr` and never reads the inventory;
/// `check batch` compiles it ([`super::plan_batch`]). Unrelated changes plan nothing either.
#[test]
fn path_dependency_reach_plans_nothing_in_check_pr() -> Result<(), String> {
    for changed in PATH_DEPENDENCY_REACHES
        .iter()
        .chain(PATH_DEPENDENCY_MISSES)
        .copied()
    {
        let mut stub = reach_stub(
            &[changed],
            &[("dep", "Status: live")],
            PATH_DEPENDENCY_FILES,
        );
        stub.experiments = Err("experiment_inventory called".to_owned());
        let (ok, lines) = check(&mut stub, &[])?;
        assert!(ok, "{changed}: {lines:?}");
        assert!(experiment_targets(&stub).is_empty(), "{changed}: {lines:?}");
        assert!(reach_lines(&lines).is_empty(), "{changed}: {lines:?}");
    }
    Ok(())
}

/// #6176 C4: reach plans no archived experiment, no `Lang: python` one and none without a
/// `Cargo.lock`, while the reached live one beside them is planned.
#[test]
fn archived_experiments_are_not_compiled() -> Result<(), String> {
    const INCLUDES: &str = "const T: &str = include_str!(\"../../../crates/fable/data/t.json\");\n";
    let readmes = [
        (
            "archived",
            "Status: archived at abc1234; rerun from that commit",
        ),
        ("live", "Status: live"),
        ("nolock", "Status: live"),
        ("py", "Status: live\nLang: python"),
    ];
    let files: &[(&'static str, &str)] = &[
        ("experiments/archived/Cargo.toml", "[package]\n"),
        ("experiments/archived/Cargo.lock", ""),
        ("experiments/archived/src/main.rs", INCLUDES),
        ("experiments/live/Cargo.toml", "[package]\n"),
        ("experiments/live/Cargo.lock", ""),
        ("experiments/live/src/main.rs", INCLUDES),
        ("experiments/nolock/Cargo.toml", "[package]\n"),
        ("experiments/nolock/src/main.rs", INCLUDES),
        ("experiments/py/Cargo.toml", "[package]\n"),
        ("experiments/py/Cargo.lock", ""),
        ("experiments/py/src/main.rs", INCLUDES),
    ];
    let mut stub = reach_stub(&["crates/fable/data/t.json"], &readmes, files);
    let (ok, lines) = check(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    assert_eq!(experiment_targets(&stub), ["live"], "{lines:?}");
    assert_eq!(
        reach_lines(&lines),
        ["experiment reach: live (crates/fable/data/t.json)"],
    );
    Ok(())
}

/// #6176 C5: a reached experiment gets exactly the existing compile step and one reach line
/// before it; one both touched and reached keeps its three steps and nothing more.
#[test]
fn reached_experiment_plans_compile_only() -> Result<(), String> {
    let files: &[(&'static str, &str)] = &[
        ("experiments/foo/Cargo.toml", "[package]\nname = \"foo\"\n"),
        ("experiments/foo/Cargo.lock", ""),
        (
            "experiments/foo/src/main.rs",
            "include!(\"../../../crates/fable/src/gen.rs\");\nfn main() {}\n",
        ),
    ];
    let experiment_steps = |stub: &Stub| -> Vec<(&'static str, Option<String>)> {
        stub.ran_steps()
            .into_iter()
            .filter(|s| s.name.starts_with("experiments"))
            .map(|s| (s.name, s.target))
            .collect()
    };

    let mut stub = reach_stub(
        &["crates/fable/src/gen.rs"],
        &[("foo", "Status: live")],
        files,
    );
    let (ok, lines) = check(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    assert_eq!(
        experiment_steps(&stub),
        [("experiments", Some("foo".to_owned()))],
        "{lines:?}"
    );
    let step = stub
        .detached_steps()
        .into_iter()
        .find(|s| s.name == "experiments")
        .ok_or("missing experiments step")?;
    assert_eq!(
        step.args,
        names(&[
            "check",
            "--offline",
            "--locked",
            "--all-targets",
            "--manifest-path",
            "experiments/foo/Cargo.toml",
            "--target-dir",
            experiment_dir(&step)?,
        ])
    );
    let reach = "experiment reach: foo (crates/fable/src/gen.rs)";
    assert_eq!(reach_lines(&lines), [reach]);
    let reach_at = lines.iter().position(|l| l == reach);
    let step_at = lines
        .iter()
        .position(|l| l.starts_with("step experiments foo: ok ("));
    assert!(
        reach_at.is_some() && step_at.is_some() && reach_at < step_at,
        "{lines:?}"
    );

    let mut both = reach_stub(
        &["crates/fable/src/gen.rs", "experiments/foo/src/main.rs"],
        &[("foo", "Status: live")],
        files,
    );
    let (ok, lines) = check(&mut both, &[])?;
    assert!(ok, "{lines:?}");
    let mut ran = experiment_steps(&both);
    ran.sort();
    assert_eq!(
        ran,
        [
            ("experiments", Some("foo".to_owned())),
            ("experiments-test", Some("foo".to_owned())),
            ("experiments-test-budget", Some("foo".to_owned())),
        ],
        "{lines:?}"
    );
    assert!(reach_lines(&lines).is_empty(), "{lines:?}");
    Ok(())
}

/// #5339: a directly touched live experiment also runs its nextest tests under the `pr`
/// profile with an isolated `JUnit` report, and a per-experiment `test-budget` step reads that
/// report; Markdown and `results/` changes plan none of them, and `--only rules` plans no
/// experiment work at all.
#[test]
fn touched_experiment_plans_nextest_and_budget_check() -> Result<(), String> {
    let make_stub = |changed: &[&str]| -> Stub {
        let mut stub = Stub::new(None, changed);
        stub.experiments = experiments_of(&[("bar", "Status: live"), ("foo", "Status: live")]);
        for path in ["experiments/foo/Cargo.toml", "experiments/bar/Cargo.toml"] {
            stub.files.insert(path.to_owned(), "[package]\n".to_owned());
        }
        stub
    };

    let mut stub = make_stub(&["experiments/foo/src/main.rs"]);
    let (ok, lines) = check(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    let ran = stub.detached_steps();
    let build = ran
        .iter()
        .find(|s| s.name == "experiments")
        .ok_or("missing check")?;
    let test = ran
        .iter()
        .find(|s| s.name == "experiments-test")
        .ok_or("missing experiments-test step")?;
    assert_eq!(test.target.as_deref(), Some("foo"));
    assert_eq!(
        test.args,
        names(&[
            "nextest",
            "run",
            "--profile",
            "pr",
            "--manifest-path",
            "experiments/foo/Cargo.toml",
            "--offline",
            "--locked",
            "--config-file",
            "target/xtask/experiments/foo/nextest.toml",
            "--target-dir",
            experiment_dir(build)?,
        ])
    );
    let budget = ran
        .iter()
        .find(|s| s.name == "experiments-test-budget")
        .ok_or("missing experiments-test-budget step")?;
    assert_eq!(budget.target.as_deref(), Some("foo"));
    assert_eq!(budget.args, ["experiments/foo"]);
    // The experiment report never overwrites the workspace `pr` report.
    assert!(
        test.args.windows(2).any(|w| w == ["--profile", "pr"]),
        "{test:?}"
    );

    // Root Markdown and results/ changes plan no experiment test or budget step.
    for changed in [
        &["experiments/foo/README.md"][..],
        &["experiments/foo/results/run1.json"][..],
    ] {
        let mut stub = make_stub(changed);
        let (ok, lines) = check(&mut stub, &[])?;
        assert!(ok, "{changed:?}: {lines:?}");
        assert!(
            stub.ran_steps()
                .iter()
                .all(|s| !s.name.starts_with("experiments")),
            "{changed:?}: {:?}",
            stub.ran_steps()
        );
    }

    // Two touched experiments: each gets its own nextest and budget step, no sibling.
    let mut stub = make_stub(&["experiments/foo/src/main.rs", "experiments/bar/src/main.rs"]);
    let (ok, lines) = check(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    let ran = stub.ran_steps();
    let tests: Vec<_> = ran
        .iter()
        .filter(|s| s.name == "experiments-test")
        .map(|s| s.target.clone())
        .collect();
    assert_eq!(
        tests,
        [Some("bar".to_owned()), Some("foo".to_owned())],
        "{ran:?}"
    );
    let budgets: Vec<_> = ran
        .iter()
        .filter(|s| s.name == "experiments-test-budget")
        .map(|s| s.target.clone())
        .collect();
    assert_eq!(
        budgets,
        [Some("bar".to_owned()), Some("foo".to_owned())],
        "{ran:?}"
    );

    let mut only_budget = make_stub(&["experiments/foo/src/main.rs"]);
    let (ok, lines) = check(&mut only_budget, &["--only", "experiments-test-budget foo"])?;
    assert!(ok, "{lines:?}");
    let names: Vec<_> = only_budget
        .ran_steps()
        .into_iter()
        .map(|s| format!("{} {}", s.name, s.target.unwrap_or_default()))
        .collect();
    assert_eq!(
        names,
        ["experiments-test foo", "experiments-test-budget foo"],
        "{lines:?}"
    );

    let mut except_test = make_stub(&["experiments/foo/src/main.rs"]);
    let (ok, lines) = check(&mut except_test, &["--except", "experiments-test foo"])?;
    assert!(ok, "{lines:?}");
    assert!(
        except_test
            .ran_steps()
            .iter()
            .all(|s| !s.name.starts_with("experiments-test")),
        "{lines:?}"
    );

    // `--only rules` runs no experiment inventory or steps.
    let mut stub = make_stub(&["experiments/foo/src/main.rs"]);
    stub.experiments = Err("experiment_inventory called".to_owned());
    let (ok, lines) = check(&mut stub, &["--rules"])?;
    assert!(ok, "{lines:?}");
    assert!(
        stub.ran_steps()
            .iter()
            .all(|s| !s.name.starts_with("experiments")),
        "{lines:?}"
    );
    assert!(
        lines.iter().all(|l| !l.contains("experiments")),
        "{lines:?}"
    );
    Ok(())
}

#[test]
fn doctests_run_apart_from_the_nextest_step() -> Result<(), String> {
    let mut stub = Stub::new(None, &["crates/wisp/src/lib.rs"]);
    check(&mut stub, &[])?;
    let doctests = stub
        .ran_steps()
        .into_iter()
        .find(|s| s.name == "test-doctests")
        .map(|s| s.args);
    assert_eq!(
        doctests,
        Some(names(&["test", "--doc", "-p", "wisp", "--locked"]))
    );
    Ok(())
}

#[test]
fn a_missing_nextest_names_the_pin_in_check_pr_and_the_batch() -> Result<(), String> {
    let want = "step test-lane-mock: FAIL tool cargo-nextest not installed; run scripts/setup.sh";
    let mut stub = Stub::new(None, &["crates/wisp/src/lib.rs"]);
    stub.missing_tools = vec!["cargo-nextest"];
    let (ok, lines) = check(&mut stub, &[])?;
    assert!(!ok, "{lines:?}");
    assert!(lines.iter().any(|l| l == want), "{lines:?}");
    assert!(
        lines.iter().any(|l| l.starts_with("step doc: ok (")),
        "{lines:?}"
    );
    for later in [
        "step test: not run",
        "step test-budget: not run",
        "step test-doctests: not run",
    ] {
        assert!(lines.iter().any(|l| l == later), "{later}: {lines:?}");
    }
    assert!(stub.ran_steps().iter().all(|s| s.name != "test"));
    let mut stub = BatchStub::new(&["docs/a.md"]);
    stub.missing = vec!["cargo-nextest"];
    let (ok, lines) = batch(&mut stub, &[])?;
    assert!(!ok, "{lines:?}");
    assert!(lines.iter().any(|l| l == want), "{lines:?}");
    let mut ordinary = Stub::new(None, &["crates/nimbus/src/tally_task.rs"]);
    ordinary.graph = Some(nimbus_graph());
    ordinary.missing_tools = vec!["cargo-nextest"];
    let (ok, lines) = check(&mut ordinary, &[])?;
    assert!(!ok, "{lines:?}");
    assert!(
        lines.contains(&want.replace("test-lane-mock", "test")),
        "{lines:?}"
    );
    Ok(())
}

/// #5415 R1 M2: a touched live experiment's nextest step names the setup hint when `cargo-nextest`
/// is missing, as the `test` step does, and never runs.
#[test]
fn a_missing_nextest_stops_the_experiment_test_step() -> Result<(), String> {
    let mut stub = Stub::new(None, &["experiments/foo/src/main.rs"]);
    stub.experiments = experiments_of(&[("foo", "Status: live")]);
    stub.files.insert(
        "experiments/foo/Cargo.toml".to_owned(),
        "[package]\n".to_owned(),
    );
    stub.missing_tools = vec!["cargo-nextest"];
    let (ok, lines) = check(&mut stub, &[])?;
    assert!(!ok, "{lines:?}");
    assert!(
        lines
            .iter()
            .any(|l| l.contains("FAIL tool cargo-nextest not installed")),
        "{lines:?}"
    );
    assert!(
        stub.ran_steps()
            .iter()
            .all(|s| s.name != "experiments-test")
    );
    Ok(())
}

/// #2711: `check pr` runs the `pr` profile without the heavy tier and then `test-budget`;
/// `check batch` runs every test under the default profile with no budget step.
#[test]
fn heavy_tests_leave_check_pr_and_the_batch() -> Result<(), String> {
    let mut stub = Stub::new(None, &["crates/wisp/src/lib.rs"]);
    stub.heavy =
        Some("[\"nimbus::it\"]\n\"a::b\" = \"budget_s=60 | slow\"\n[sprout]\n\"c\" = \"budget_s=60 | slower\"\n".into());
    check(&mut stub, &[])?;
    let ran = stub.ran_steps();
    let test = ran.iter().find(|s| s.name == "test").ok_or("no test")?;
    assert_eq!(
        test.args,
        names(&[
            "nextest",
            "run",
            "--profile",
            "pr",
            "-p",
            "wisp",
            "--locked",
            "-E",
            "not ((binary_id(=nimbus::it) & test(=a::b)) | (binary_id(=sprout) & test(=c)))",
        ])
    );
    let chain: Vec<&str> = ran
        .iter()
        .map(|s| s.name)
        .filter(|n| !matches!(*n, "fmt" | "hygiene" | "command-table" | "doc-links"))
        .collect();
    // The chain is compared by position, not by neighbors: fmt and scorecard run on their own
    // threads, so a step next to `test` is not guaranteed. Only the two orderings that matter are
    // asserted, each with its own failure when a step is missing.
    heavy_chain_order(&chain)?;

    // A heavy-tier file without a reason is a setup error before any step runs.
    let mut bad = Stub::new(None, &["crates/wisp/src/lib.rs"]);
    bad.heavy = Some("[sprout]\n\"c\" = \"\"\n".into());
    let error = check(&mut bad, &[]).unwrap_err();
    assert!(error.contains("sprout c has no reason"), "{error}");
    assert_eq!(bad.ran_steps().len(), 0);
    let mut batch_stub = BatchStub::new(&["docs/a.md"]);
    let (ok, lines) = batch(&mut batch_stub, &[])?;
    assert!(ok, "{lines:?}");
    let args = first_args(&batch_stub, "test").ok_or("no batch test")?;
    // #5615 (owner, Dec 13 2026): the batch runs the `pr` profile, whose default filter leaves out
    // the heavy tier (`check heavy` runs it nightly), with no `-E` of its own.
    assert!(!args.contains(&"-E".to_owned()), "{args:?}");
    assert!(
        args.windows(2).any(|w| w == ["--profile", "pr"]),
        "{args:?}"
    );
    assert!(args.contains(&"--no-fail-fast".to_owned()), "{args:?}");
    assert!(first_args(&batch_stub, "test-budget").is_none());
    Ok(())
}

const DEFERRED_PIPELINE_FILTER: &str = concat!(
    "not ((binary_id(=ivy::it) & ",
    "test(=quarry::latency::mid_vigi_veni_ripo_1100_rows_32_parcels)) | ",
    "(binary_id(=ivy::it) & ",
    "test(=quarry::latency::mid_vigi_veni_ripo_3000_rows_32_parcels)))",
);

fn test_args(plan: &[Step]) -> Result<&[String], String> {
    plan.iter()
        .find(|step| step.name == "test")
        .map(|step| step.args.as_slice())
        .ok_or_else(|| "no test step".to_owned())
}

fn test_filter(args: &[String]) -> Option<&str> {
    args.windows(2)
        .find(|pair| pair[0] == "-E")
        .map(|pair| pair[1].as_str())
}

#[test]
fn plan_pr_finder_diff_runs_it_conveyor_finder_tests() -> Result<(), String> {
    let (plan, lines) = train_plan(train_graph(true)?, &["crates/quarry/src/x.rs"], &[])?;
    let scope = "scope: ember(clippy),ivy(clippy),quarry";
    let report = format!(
        "train pr tests: ivy runs non-heavy tests (in scope via dependency/reader graph; deferring 2 over-budget tests: {DEFERRED_PIPELINE_FILTER})"
    );
    assert!(
        lines.windows(2).any(|pair| pair == [scope, &report]),
        "{lines:?}"
    );
    let args = test_args(&plan)?;
    assert!(args.windows(2).any(|pair| pair == ["-p", "ivy"]));
    assert_train_steps(&plan, "ivy", false);
    assert_train_steps(&plan, "ember", false);
    Ok(())
}

#[test]
fn plan_pr_non_finder_diff_keeps_it_conveyor_clippy_only() -> Result<(), String> {
    for path in [
        "crates/aspen/src/lib.rs",
        "crates/aspen/tests/it/other.rs",
        "docs/a.md",
    ] {
        let mut graph = train_graph(true)?;
        graph.crates.push(node("aspen", &[]));
        graph.crates.push(node("gauge", &["aspen"]));
        let (plan, lines) = train_plan(graph, &[path], &[])?;
        assert!(!lines.iter().any(|line| line.starts_with("train pr tests:")));
        assert!(
            !plan.iter().any(|step| selected(step, "ivy")),
            "{path}: {plan:?}"
        );
        if let Ok(args) = test_args(&plan) {
            assert_eq!(test_filter(args), None, "{path}: {args:?}");
        }
    }

    // e2e's own reader scope leaves it clippy-only without activating the pipeline suite.
    let mut stub = Stub::new(None, &["docs/ember-only.md"]);
    stub.graph = Some(train_graph(true)?);
    stub.readers = Ok(DocReaders {
        by_crate: BTreeMap::from([(
            "ember".to_owned(),
            std::collections::BTreeSet::from(["docs/ember-only.md".to_owned()]),
        )]),
    });
    let (ok, lines) = check(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    assert!(
        lines
            .iter()
            .any(|line| line == "scope: ember(clippy); no test step")
    );
    assert_eq!(test_args(&stub.ran_steps()).unwrap_err(), "no test step");
    Ok(())
}

#[test]
fn plan_pr_it_pipeline_filter_defers_only_over_budget_tests() -> Result<(), String> {
    let (plan, _) = train_plan(train_graph(true)?, &["crates/quarry/src/x.rs"], &[])?;
    // An exact match pins the binary and both excluded names, leaving every other test eligible.
    assert_eq!(
        test_filter(test_args(&plan)?),
        Some(DEFERRED_PIPELINE_FILTER)
    );
    Ok(())
}

#[test]
fn plan_pr_combines_heavy_and_train_deferred_filters() -> Result<(), String> {
    let mut stub = Stub::new(None, &["crates/quarry/src/x.rs"]);
    stub.graph = Some(train_graph(true)?);
    stub.heavy = Some("[\"quarry\"]\n\"a::b\" = \"budget_s=60 | slow\"\n".to_owned());
    assert!(check(&mut stub, &[])?.0);
    let plan = stub.ran_steps();
    let filter =
        format!("(not ((binary_id(=quarry) & test(=a::b)))) & ({DEFERRED_PIPELINE_FILTER})");
    assert_eq!(test_filter(test_args(&plan)?), Some(filter.as_str()));
    Ok(())
}

#[test]
fn plan_pr_train_all_and_direct_it_pipeline_run_deferred_tests() -> Result<(), String> {
    for (path, flags) in [
        ("crates/quarry/src/x.rs", &["--train"][..]),
        ("crates/quarry/src/x.rs", &["--all"][..]),
        (".config/heavy-tests.toml", &[][..]),
        ("crates/missing/src/x.rs", &[][..]),
        ("crates/ivy/tests/it/deleted.rs", &[][..]),
    ] {
        let (plan, lines) = train_plan(train_graph(true)?, &[path], flags)?;
        let test = plan.iter().find(|step| step.name == "test").ok_or(path)?;
        assert!(selected(test, "ivy"), "{path} {flags:?}: {test:?}");
        assert_eq!(test_filter(&test.args), None, "{path} {flags:?}");
        assert!(!lines.iter().any(|line| line.starts_with("train pr tests:")));
    }
    Ok(())
}

/// A page read only by it-conveyor still selects its PR tests.
#[test]
fn page_read_by_it_pipeline_alone_runs_its_pr_tests() -> Result<(), String> {
    let mut stub = Stub::new(None, &["docs/pipeline-input.md"]);
    stub.graph = Some(train_graph(true)?);
    stub.readers = Ok(DocReaders {
        by_crate: BTreeMap::from([(
            "ivy".to_owned(),
            std::collections::BTreeSet::from(["docs/pipeline-input.md".to_owned()]),
        )]),
    });
    let (ok, lines) = check(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    let ran = stub.ran_steps();
    assert_train_steps(&ran, "ivy", false);
    let test = ran
        .iter()
        .find(|s| s.name == "test")
        .ok_or("no test step")?;
    assert!(test.args.windows(2).any(|w| w == ["-p", "ivy"]), "{test:?}");
    assert_eq!(test_filter(&test.args), Some(DEFERRED_PIPELINE_FILTER));
    assert!(ran.iter().any(|s| s.name == "test-budget"), "{ran:?}");
    assert!(lines.iter().any(|l| l == "scope: ivy(clippy)"), "{lines:?}");
    Ok(())
}

#[test]
fn root_config_diff_keeps_train_only_crates_out_of_tests() -> Result<(), String> {
    let (plan, lines) = train_plan(train_graph(true)?, &["Cargo.lock"], &[])?;
    let compile: Vec<&Step> = plan.iter().filter(|s| s.name == "build-compile").collect();
    assert_eq!(compile.len(), 1);
    for step in compile {
        assert_eq!(step.target, None);
        assert_eq!(
            step.args,
            names(&[
                "clippy",
                "--workspace",
                "--exclude",
                "ember",
                "--exclude",
                "ivy",
                "--locked",
                "--",
                "-D",
                "warnings"
            ])
        );
    }
    for package in ["ember", "ivy"] {
        assert_train_steps(&plan, package, false);
        for name in ["doc", "test", "test-doctests"] {
            // A root config diff is no durability or format path, so plain `check pr` leaves
            // `doc` and `test-doctests` to the batch (#5840).
            let Some(step) = plan.iter().find(|s| s.name == name) else {
                assert_ne!(name, "test", "{plan:?}");
                assert!(
                    lines.contains(&format!("deferred to batch: {name}")),
                    "{lines:?}"
                );
                continue;
            };
            let pr_tested = package == "ivy" && name == "test";
            assert_eq!(
                step.args.windows(2).any(|w| w == ["--exclude", package]),
                !pr_tested,
                "{step:?}"
            );
        }
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("scope: all") && l.contains(&format!("{package}(clippy)"))),
            "{lines:?}"
        );
    }
    assert_eq!(
        test_filter(test_args(&plan)?),
        Some(DEFERRED_PIPELINE_FILTER)
    );
    assert!(
        plan.iter()
            .any(|s| s.name == "clippy" && s.args.contains(&"--workspace".to_owned()))
    );
    assert!(
        lines.contains(&"deferred to batch: release-check".to_owned()),
        "{lines:?}"
    );
    Ok(())
}

/// [`assert_train_steps`] for a plan where `doc` already runs `doc-default`'s command for the
/// package, so the duplicate step is omitted. A step plain `check pr` deferred to the batch, so
/// absent from the plan, is not checked.
fn assert_train_steps_doc_covered(plan: &[Step], package: &str) {
    let alone = plan
        .iter()
        .find(|s| s.name == "clippy")
        .is_some_and(|s| s.args.iter().filter(|a| *a == "-p").count() == 1);
    for name in [
        "clippy",
        "release-check",
        "build-compile",
        "test-compile",
        "doc",
        "test-doc",
        "test",
        "test-doctests",
    ] {
        if deferred_steps().contains(&name) && !plan.iter().any(|s| s.name == name) {
            continue;
        }
        assert_eq!(
            plan.iter().any(|s| s.name == name && selected(s, package)),
            !(alone && name == "test-compile"),
            "{package} {name}: {plan:?}"
        );
    }
    assert!(
        plan.iter().all(|s| s.name != "doc-default"),
        "{package}: {plan:?}"
    );
}

#[test]
fn train_only_crate_touched_directly_runs_in_full() -> Result<(), String> {
    assert_ne!(train_graph(true)?, train_graph(false)?);
    // A deleted path still counts; no filesystem existence check can narrow it.
    let (plan, _) = train_plan(train_graph(true)?, &["crates/ivy/tests/it/deleted.rs"], &[])?;
    assert_train_steps_doc_covered(&plan, "ivy");
    Ok(())
}

#[test]
fn a_touched_train_only_crate_does_not_pull_in_the_other() -> Result<(), String> {
    let (plan, _) = train_plan(train_graph(true)?, &["crates/ember/src/deleted.rs"], &[])?;
    assert_train_steps_doc_covered(&plan, "ember");
    assert_train_steps(&plan, "ivy", false);
    Ok(())
}

#[test]
fn train_flag_and_all_include_train_only_crates() -> Result<(), String> {
    assert_ne!(train_graph(true)?, train_graph(false)?);
    for flags in [&["--train"][..], &["--all"][..]] {
        let changed = &["crates/quarry/src/x.rs"];
        let (plan, _) = train_plan(train_graph(true)?, changed, flags)?;
        assert_eq!(plan, train_plan(train_graph(false)?, changed, flags)?.0);
        assert_train_steps(&plan, "ivy", true);
    }
    Ok(())
}

#[test]
fn a_heavy_file_diff_still_runs_train_only_crates_in_full() -> Result<(), String> {
    let (plan, _) = train_plan(train_graph(true)?, &[xtask::test_budget::HEAVY_FILE], &[])?;
    assert_train_steps(&plan, "ember", true);
    assert_train_steps(&plan, "ivy", true);
    Ok(())
}

#[test]
fn uncertain_scope_runs_train_only_crates_in_full() -> Result<(), String> {
    assert_ne!(train_graph(true)?, train_graph(false)?);
    // Even with a root config first, an unknown path must not narrow the train tier.
    for changed in [
        &["Cargo.lock", "unknown/input"][..],
        &["crates/missing/src/x.rs"][..],
    ] {
        let (plan, _) = train_plan(train_graph(true)?, changed, &[])?;
        assert_train_steps(&plan, "ivy", true);
    }
    let mut stub = Stub::new(None, &["Cargo.lock"]);
    stub.graph = Some(train_graph(true)?);
    stub.readers = Err("unreadable source".to_owned());
    assert!(check(&mut stub, &[])?.0);
    assert_train_steps(&stub.ran_steps(), "ivy", true);
    Ok(())
}

/// An e2e-only reader scope has no test step. When it-conveyor also reads the page,
/// nextest selects its PR tests and e2e stays clippy-only.
#[test]
fn scope_with_only_train_only_dependents_has_no_test_step() -> Result<(), String> {
    for pipeline in [false, true] {
        let mut graph = train_graph(true)?;
        if !pipeline {
            graph.crates.retain(|c| c.name != "ivy");
        }
        let mut stub = Stub::new(None, &["docs/train-input.md"]);
        stub.graph = Some(graph);
        // A reader's reverse dependencies are not selected (D374), so it-conveyor reads the page.
        let readers: &[&str] = if pipeline {
            &["ember", "ivy"]
        } else {
            &["ember"]
        };
        stub.readers = Ok(DocReaders {
            by_crate: readers
                .iter()
                .map(|name| {
                    (
                        (*name).to_owned(),
                        std::collections::BTreeSet::from(["docs/train-input.md".to_owned()]),
                    )
                })
                .collect(),
        });
        let (ok, lines) = check(&mut stub, &[])?;
        assert!(ok);
        let ran = stub.ran_steps();
        assert!(ran.iter().all(|s| !matches!(
            s.name,
            "doc" | "doc-default" | "test-doc" | "test-doctests" | "build-compile" | "test-compile"
        )));
        assert_eq!(
            ran.iter().any(|s| matches!(s.name, "test" | "test-budget")),
            pipeline,
            "{ran:?}"
        );
        assert_train_steps(&ran, "ember", false);
        if pipeline {
            assert_train_steps(&ran, "ivy", false);
            assert_eq!(
                test_filter(test_args(&ran)?),
                Some(DEFERRED_PIPELINE_FILTER)
            );
        }
        assert!(
            lines.iter().any(|l| l.starts_with("scope:")
                && l.contains("ember(clippy)")
                && l.contains("no test step") != pipeline),
            "{lines:?}"
        );
    }
    Ok(())
}

#[test]
fn train_row_for_a_train_only_crate_is_refused() -> Result<(), String> {
    for binary in ["ember", "ember::it", "ivy::it"] {
        let mut stub = Stub::new(None, &["crates/quarry/src/x.rs"]);
        stub.graph = Some(train_graph(true)?);
        stub.heavy = Some(format!(
            "[train.\"{binary}\"]\n\"a::b\" = \"budget_s=60 | slow\"\n"
        ));
        let error = check(&mut stub, &[]).unwrap_err();
        assert!(
            error.contains("package.metadata.gate.tier") && error.contains(binary),
            "{error}"
        );
    }
    Ok(())
}

/// #3119: only the merge train's `--train` gate passes `--retries 1` to the `pr` test step; an
/// author's `check pr`, an xtask diff, `--all` and a heavy-tests.toml diff never retry.
#[test]
fn only_the_train_flag_retries_the_pr_test_step() -> Result<(), String> {
    let heavy = "[train.\"xtask::it\"]\n\"demo::c\" = \"budget_s=60 | slower\"\n";
    for (changed, args, retries, no_fail_fast) in [
        (
            &["crates/wisp/src/lib.rs"][..],
            &["--train"][..],
            true,
            false,
        ),
        (&["crates/wisp/src/lib.rs"][..], &[][..], false, false),
        (&["crates/xtask/src/lib.rs"][..], &[][..], false, false),
        (
            &["crates/wisp/src/lib.rs"][..],
            &["--all"][..],
            false,
            false,
        ),
        // #3514: the flag alone adds `--no-fail-fast` without retries; `--train` alone does not.
        (
            &["crates/wisp/src/lib.rs"][..],
            &["--no-fail-fast"][..],
            false,
            true,
        ),
        (
            &["crates/wisp/src/lib.rs"][..],
            &["--train", "--no-fail-fast"][..],
            true,
            true,
        ),
    ] {
        let mut stub = Stub::new(None, changed);
        stub.heavy = Some(heavy.into());
        let (ok, lines) = check(&mut stub, args)?;
        assert!(ok, "{lines:?}");
        let ran = stub.ran_steps();
        let test = ran.iter().find(|s| s.name == "test").ok_or("no test")?;
        let at = test.args.iter().position(|a| a == "--retries");
        let want = retries.then(|| "1".to_owned());
        let got = at.and_then(|i| test.args.get(i + 1)).cloned();
        assert_eq!(got, want, "{changed:?} {args:?}: {:?}", test.args);
        let has = test.args.iter().any(|a| a == "--no-fail-fast");
        assert_eq!(has, no_fail_fast, "{changed:?} {args:?}: {:?}", test.args);
    }
    Ok(())
}

#[test]
fn base_flag_reaches_the_runner() -> Result<(), String> {
    let mut stub = Stub::new(None, &["crates/sprout/src/lib.rs"]);
    check(&mut stub, &["--base", "topic"])?;
    assert_eq!(stub.bases, names(&["topic"]));
    let mut stub = Stub::new(None, &["crates/sprout/src/lib.rs"]);
    check(&mut stub, &[])?;
    assert_eq!(stub.bases, names(&["origin/main"]));
    Ok(())
}

#[test]
fn simd_x86_is_skipped_without_an_x86_simd_change() -> Result<(), String> {
    let mut stub = Stub::new(None, &["docs/testing.md"]);
    let (_, lines) = check(&mut stub, &[])?;
    assert!(
        lines
            .iter()
            .any(|l| l == "step simd-x86: skipped: no x86 SIMD change"),
        "{lines:?}"
    );
    let mut stub = BatchStub::new(&["docs/testing.md"]);
    let (_, lines) = batch(&mut stub, &[])?;
    assert!(
        lines
            .iter()
            .any(|l| l == "step simd-x86: skipped: no x86 SIMD change"),
        "{lines:?}"
    );
    Ok(())
}

#[test]
fn simd_x86_runs_for_a_lattice_change() -> Result<(), String> {
    let mut stub = Stub::new(None, &["crates/kiln/src/avx512.rs"]);
    let (ok, lines) = check(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    assert_simd_steps(&simd_steps(&stub));

    let mut stub = BatchStub::new(&["crates/kiln/src/avx512.rs"]);
    let (ok, lines) = batch(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    let plan: Vec<_> = lines
        .iter()
        .map(String::as_str)
        .filter(|line| {
            line.starts_with("batch-step: ") && line.split_whitespace().nth(2) == Some("simd-x86")
        })
        .collect();
    assert_eq!(
        plan,
        [
            "batch-step: run simd-x86 miri",
            "batch-step: run simd-x86 native"
        ]
    );
    assert_batch_simd_steps(&simd_steps(&stub.inner));

    // #6163: a missing nightly or Miri skips the Miri mode with the install command, and the
    // native mode still runs.
    let skipped = format!(
        "step simd-x86 miri: skipped: tool nightly-2026-10-13 (miri) not installed; install: {}",
        xtask::check::install_command("nightly-2026-10-13")
    );
    let modes = |ran: Vec<Step>| -> Vec<Option<String>> {
        ran.into_iter()
            .filter(|s| s.name == "simd-x86")
            .map(|s| s.target)
            .collect()
    };
    let mut stub = Stub::new(None, &["scripts/simd-x86.sh"]);
    stub.missing_tools.push("miri");
    let (ok, lines) = check(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    assert!(lines.contains(&skipped), "{lines:?}");
    assert_eq!(modes(stub.ran_steps()), [Some("native".to_owned())]);
    for (no_nightly, no_miri) in [(true, false), (false, true)] {
        let mut stub = BatchStub::new(&["scripts/simd-x86.sh"]);
        stub.no_nightly = no_nightly;
        stub.no_miri = no_miri;
        let (ok, lines) = batch(&mut stub, &[])?;
        assert!(ok, "{lines:?}");
        assert!(lines.contains(&skipped), "{lines:?}");
        assert_eq!(modes(stub.inner.ran_steps()), [Some("native".to_owned())]);
    }
    let mut stub = Stub::new(Some("simd-x86"), &["crates/kiln/src/avx512.rs"]);
    assert!(!check(&mut stub, &[])?.0);
    let ran: Vec<_> = stub
        .ran_steps()
        .into_iter()
        .filter(|s| s.name == "simd-x86")
        .collect();
    assert_eq!(ran.len(), 1, "Miri failure must stop native");
    assert_eq!(ran[0].target.as_deref(), Some("miri"));
    Ok(())
}

#[test]
fn simd_x86_batch_accepts_either_start_order() -> Result<(), String> {
    let mut stub = BatchStub::new(&["crates/kiln/src/avx512.rs"]);
    let (ok, lines) = batch(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    let mut steps = simd_steps(&stub.inner);
    assert_batch_simd_steps(&steps);
    steps.reverse();
    assert_batch_simd_steps(&steps);
    Ok(())
}

#[test]
fn simd_x86_batch_order_tolerance_still_rejects_a_bad_record() -> Result<(), String> {
    let mut stub = BatchStub::new(&["crates/kiln/src/avx512.rs"]);
    let (ok, lines) = batch(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    let steps = simd_steps(&stub.inner);
    assert_eq!(steps.len(), 2);
    // Order tolerance must not hide a missing or duplicated mode.
    let bad: [Vec<Step>; 3] = [
        vec![steps[0].clone()],
        vec![steps[0].clone(), steps[0].clone()],
        vec![steps[1].clone(), steps[1].clone()],
    ];
    for record in bad {
        let rejected = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            assert_batch_simd_steps(&record);
        }))
        .is_err();
        assert!(rejected, "accepted a bad SIMD record: {record:?}");
    }
    Ok(())
}

fn simd_steps(stub: &Stub) -> Vec<Step> {
    stub.ran_steps()
        .into_iter()
        .filter(|s| s.name == "simd-x86")
        .collect()
}

fn assert_batch_simd_steps(steps: &[Step]) {
    // Batch Miri runs detached, so either worker can record its start first.
    let mut steps = steps.to_vec();
    steps.sort_unstable_by(|a, b| a.target.cmp(&b.target));
    assert_simd_steps(&steps);
}

fn assert_simd_steps(steps: &[Step]) {
    assert_eq!(steps.len(), 2);
    for (step, mode) in steps.iter().zip(["miri", "native"]) {
        assert_eq!(step.program, Some("scripts/simd-x86.sh"));
        assert_eq!(step.args, [mode]);
        assert_eq!(step.target.as_deref(), Some(mode));
    }
}

/// #5840: no path list triggers the companion suite. Plain `check pr` defers it to the batch on
/// any diff without a durability or format path, the old trigger paths included, and plans it
/// on any diff with one; a docs-only diff plans no test step, so it neither plans nor defers it.
/// `--train` and `--all` plan it on any diff, `--rules` never, and a selection that names it
/// plans it.
#[test]
fn companion_suite_trigger_paths() -> Result<(), String> {
    let companion = "test-lane-mock";
    let deferred = [
        "crates/quarry/src/spline/query.rs",
        "crates/quarry/src/blend.rs",
        "crates/quarry/src/snapshot/load.rs",
        "crates/quarry/src/text.rs",
    ];
    let durable = [
        "crates/sprout/src/lib.rs",
        "crates/quarry/src/restart/mod.rs",
    ];
    let ran = |stub: &Stub, name: &str| {
        stub.ran_steps()
            .iter()
            .filter(|step| step.name == name)
            .count()
    };
    for (path, expected) in deferred
        .iter()
        .map(|path| (*path, 0))
        .chain(durable.iter().map(|path| (*path, 1)))
    {
        let mut stub = Stub::new(None, &[path]);
        let (ok, lines) = check(&mut stub, &[])?;
        assert!(ok, "{path}: {lines:?}");
        assert_eq!(ran(&stub, companion), expected, "{path}");
        assert_eq!(
            lines
                .iter()
                .any(|line| line == "deferred to batch: test-lane-mock"),
            expected == 0,
            "{path}: {lines:?}"
        );
    }
    let mut docs = Stub::new(None, &["docs/testing.md"]);
    let (ok, lines) = check(&mut docs, &[])?;
    assert!(ok, "{lines:?}");
    assert!(!lines.iter().any(|l| l.contains(companion)), "{lines:?}");
    let spline = "crates/quarry/src/spline/query.rs";
    for (args, path, expected) in [
        (&["--train", "--base", "topic"][..], spline, 1),
        (&["--train"][..], "crates/quarry/src/text.rs", 1),
        (&["--base", "topic"][..], spline, 0),
        (&["--all", "--base", "topic"][..], spline, 1),
        (&["--all"][..], "docs/testing.md", 1),
        (&["--rules"][..], spline, 0),
    ] {
        let mut stub = Stub::new(None, &[path]);
        let (ok, lines) = check(&mut stub, args)?;
        assert!(ok, "{args:?}: {lines:?}");
        assert_eq!(ran(&stub, companion), expected, "{args:?}");
    }
    for (args, with_companion, test, budget) in [
        (&["--train", "--only", "test,test-budget"][..], 1, 1, 1),
        (&["--train", "--except", "test"], 0, 0, 0),
        (&["--train", "--except", "test-lane-mock"], 0, 1, 1),
        (&["--train", "--only", "test-lane-mock"], 1, 0, 0),
        (&["--train", "--from", "test"], 1, 1, 1),
        // Plain `check pr` defers the companion unless the selection names it.
        (&["--only", "test-lane-mock"], 1, 0, 0),
        (&["--only", "test"], 0, 1, 0),
        (&["--from", "test"], 0, 1, 1),
    ] {
        let mut stub = Stub::new(None, &[spline]);
        let (ok, lines) = check(&mut stub, args)?;
        assert!(ok, "{args:?}: {lines:?}");
        assert_eq!(ran(&stub, companion), with_companion, "{args:?}");
        assert_eq!(ran(&stub, "test"), test, "{args:?}");
        assert_eq!(ran(&stub, "test-budget"), budget, "{args:?}");
    }
    Ok(())
}

/// A graph with `nimbus`, a `testing` crate, so every deferred step has a target.
fn nimbus_graph() -> WorkspaceGraph {
    WorkspaceGraph {
        crates: vec![CrateNode {
            name: "nimbus".to_owned(),
            dir: "crates/nimbus".to_owned(),
            deps: Vec::new(),
            testing: true,
            train_only: false,
        }],
    }
}

/// The labels plain `check pr` defers on a nimbus diff, in plan order. `doc` already runs
/// `doc-default nimbus`'s command, so that step is never planned (C3) and never deferred.
const NIMBUS_DEFERRED: [&str; 5] = [
    "release-check",
    "doc",
    "test-doc nimbus",
    "test-lane-mock",
    "test-doctests",
];

/// C7 (#5840): a diff with no durability or format path plans none of the manifest's `deferred`
/// steps and names each as deferred; a durability or format path in the diff plans each of them.
#[test]
fn a_plain_diff_defers_slow_steps_and_a_durability_diff_keeps_them() -> Result<(), String> {
    for args in [&[][..], &["--except", "fmt"][..]] {
        let mut stub = Stub::new(None, &["crates/nimbus/src/tally_task.rs"]);
        stub.graph = Some(nimbus_graph());
        let (ok, lines) = check(&mut stub, args)?;
        assert!(ok, "{args:?}: {lines:?}");
        for name in deferred_steps() {
            assert!(
                stub.ran_steps().iter().all(|s| s.name != name),
                "{args:?} {name}: {lines:?}"
            );
        }
        let deferred: Vec<&str> = lines
            .iter()
            .filter_map(|l| l.strip_prefix("deferred to batch: "))
            .collect();
        assert_eq!(deferred, NIMBUS_DEFERRED, "{args:?}: {lines:?}");
        assert!(
            stub.ran_steps().iter().any(|s| s.name == "test"),
            "{lines:?}"
        );
    }
    for durable in ["crates/nimbus/src/barrier.rs", "docs/fable/frame.md"] {
        let mut stub = Stub::new(None, &["crates/nimbus/src/tally_task.rs", durable]);
        stub.graph = Some(nimbus_graph());
        let (ok, lines) = check(&mut stub, &[])?;
        assert!(ok, "{durable}: {lines:?}");
        for name in deferred_steps().into_iter().filter(|n| *n != "doc-default") {
            assert!(
                stub.ran_steps().iter().any(|s| s.name == name),
                "{durable} {name}: {lines:?}"
            );
        }
        assert!(
            !lines.iter().any(|l| l.starts_with("deferred to batch:")),
            "{durable}: {lines:?}"
        );
    }
    Ok(())
}

/// `--plan-only` lists each step a plain `check pr` defers, after the plan and in plan order,
/// with the `deferred` status; `--except` keeps the ones it does not exclude, and `--train`,
/// `--only` and `--from` list none.
#[test]
fn plan_only_lists_the_deferred_steps_after_the_plan() -> Result<(), String> {
    let plan_only = |args: &[&str]| -> Result<Vec<serde_json::Value>, String> {
        let mut stub = Stub::new(None, &["crates/nimbus/src/tally_task.rs"]);
        stub.graph = Some(nimbus_graph());
        let (ok, lines) = check(&mut stub, &[&["--plan-only"][..], args].concat())?;
        assert!(ok, "{args:?}: {lines:?}");
        assert_eq!(stub.ran_steps(), [], "{args:?}");
        lines
            .iter()
            .filter(|line| line.starts_with('{'))
            .map(|line| serde_json::from_str(line).map_err(|e| e.to_string()))
            .collect()
    };
    let text = |line: &serde_json::Value, key: &str| {
        line.get(key)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let deferred = |plan: &[serde_json::Value]| -> Vec<String> {
        plan.iter()
            .filter(|line| text(line, "status") == "deferred")
            .map(|line| text(line, "label"))
            .collect()
    };
    let plan = plan_only(&[])?;
    assert_eq!(deferred(&plan), NIMBUS_DEFERRED, "{plan:?}");
    let first = plan
        .iter()
        .position(|line| text(line, "status") == "deferred")
        .unwrap_or_default();
    assert!(
        plan.get(first..)
            .is_some_and(|tail| tail.iter().all(|line| text(line, "status") == "deferred")),
        "{plan:?}"
    );
    for line in plan.get(first..).unwrap_or_default() {
        assert_eq!(text(line, "note"), "deferred to batch", "{line}");
        assert_eq!(text(line, "tier"), "pr:full", "{line}");
    }
    let except = plan_only(&["--except", "release-check"])?;
    assert_eq!(
        deferred(&except),
        NIMBUS_DEFERRED.get(1..).unwrap_or_default(),
        "{except:?}"
    );
    for args in [&["--train"][..], &["--only", "fmt"], &["--from", "fmt"]] {
        let plan = plan_only(args)?;
        assert_eq!(deferred(&plan), Vec::<String>::new(), "{args:?}: {plan:?}");
    }
    Ok(())
}

/// C8 (#5840): an `--only` or `--from` that names a deferred step plans it, so a split gate's
/// step list keeps working.
#[test]
fn only_or_from_a_deferred_step_still_runs_it() -> Result<(), String> {
    for (args, expected) in [
        (&["--only", "release-check"][..], &["release-check"][..]),
        (&["--only", "doc"], &["doc"]),
        (&["--only", "test-doc"], &["test-doc"]),
        (&["--only", "test-doctests"], &["test-doctests"]),
        (&["--only", "test-lane-mock"], &["test-lane-mock"]),
        (
            &["--only", "test,test-doctests"],
            &["test", "test-doctests"],
        ),
        (
            &["--from", "doc"],
            &["doc", "test-doc", "test-lane-mock", "test", "test-doctests"],
        ),
        (
            &["--from", "release-check"],
            &["release-check", "doc", "test-doctests"],
        ),
    ] {
        let mut stub = Stub::new(None, &["crates/nimbus/src/tally_task.rs"]);
        stub.graph = Some(nimbus_graph());
        let (ok, lines) = check(&mut stub, args)?;
        assert!(ok, "{args:?}: {lines:?}");
        for name in expected {
            assert!(
                stub.ran_steps().iter().any(|s| s.name == *name),
                "{args:?} {name}: {lines:?}"
            );
        }
    }
    Ok(())
}

/// #13: a merge gate runs exactly the heavy entries the change adds or changes, once, with the
/// heavy profile, ignored tests included and no retry, then their report; a lane's `--train`
/// and a plain check do not, nor a merge that changes no entry. An unreadable base refuses.
#[test]
fn merge_runs_changed_heavy_once() -> Result<(), String> {
    let base = "[\"nimbus::it\"]\n\"a::kept\" = \"budget_s=60 | slow\"\n";
    let head = "[\"nimbus::it\"]\n\"a::kept\" = \"budget_s=60 | slow\"\n\"a::added\" = \"budget_s=120 | slower\"\n[sprout]\n\"c\" = \"budget_s=90 | new\"\n";
    let stub = |head: &str| {
        let mut stub = Stub::new(None, &["crates/wisp/src/lib.rs"]);
        stub.heavy = Some(head.to_owned());
        stub.base_files = Some(
            [(xtask::test_budget::HEAVY_FILE.to_owned(), base.to_owned())]
                .into_iter()
                .collect(),
        );
        stub
    };
    let mut merge = stub(head);
    let (ok, lines) = check(&mut merge, &["--train", "--base", "origin/main"])?;
    assert!(ok, "{lines:?}");
    let ran = merge.ran_steps();
    let run: Vec<&Step> = ran
        .iter()
        .filter(|s| s.name == "test-heavy-changed")
        .collect();
    assert_eq!(run.len(), 1, "{lines:?}");
    let filter = "(binary_id(=nimbus::it) & test(=a::added)) | (binary_id(=sprout) & test(=c))";
    assert_eq!(
        run[0].args,
        names(&[
            "nextest",
            "run",
            "--profile",
            "heavy",
            "--workspace",
            "--features",
            "sprout/gcs,sprout/s3",
            "--locked",
            "--no-fail-fast",
            "--retries",
            "0",
            "--run-ignored",
            "all",
            "--no-tests",
            "fail",
            "-E",
            filter,
        ])
    );
    let report: Vec<&Step> = ran
        .iter()
        .filter(|s| s.name == "heavy-changed-report")
        .collect();
    assert_eq!(report.len(), 1, "{lines:?}");
    assert_eq!(
        report[0].args,
        names(&["nimbus::it\ta::added\t120", "sprout\tc\t90"])
    );
    let at = |name: &str| ran.iter().position(|s| s.name == name);
    assert!(at("test-heavy-changed") < at("heavy-changed-report"));

    for args in [&["--train"][..], &[][..]] {
        let mut other = stub(head);
        check(&mut other, args)?;
        assert!(
            other
                .ran_steps()
                .iter()
                .all(|s| !s.name.contains("heavy-changed")),
            "{args:?}"
        );
    }
    let mut unchanged = stub(base);
    check(&mut unchanged, &["--train", "--base", "origin/main"])?;
    assert!(
        unchanged
            .ran_steps()
            .iter()
            .all(|s| !s.name.contains("heavy-changed"))
    );
    // A failing changed-heavy run fails the merge gate.
    let mut red = stub(head);
    red.failing = Some("test-heavy-changed");
    assert!(!check(&mut red, &["--train", "--base", "origin/main"])?.0);
    let mut blind = stub(head);
    blind.base_files = None;
    let error = check(&mut blind, &["--train", "--base", "origin/main"]).unwrap_err();
    assert!(error.contains("at the merge base"), "{error}");
    Ok(())
}

/// Only a file the experiment's Cargo build reads (`paths.experiment_inputs`) plans its build and
/// tests: results, pinned data, result manifests and other data plan none, so a diff that
/// refreshes many experiments' results compiles none of them.
#[test]
fn only_cargo_inputs_in_an_experiment_folder_plan_its_steps() -> Result<(), String> {
    let stub_for = |changed: &str| {
        let mut stub = Stub::new(None, &[changed]);
        stub.experiments = experiments_of(&[("foo", "Status: live")]);
        stub
    };
    for changed in [
        "experiments/foo/pinned/sample.bin",
        "experiments/foo/results.manifest",
        "experiments/foo/notes/plan.txt",
        "experiments/foo/results/run1.json",
        "experiments/foo/README.md",
    ] {
        let mut stub = stub_for(changed);
        let (ok, lines) = check(&mut stub, &[])?;
        assert!(ok, "{changed}: {lines:?}");
        assert!(
            detached_experiments(&stub).is_empty(),
            "{changed}: {lines:?}"
        );
    }
    for changed in [
        "experiments/foo/src/main.rs",
        "experiments/foo/tests/it.rs",
        "experiments/foo/benches/b.rs",
        "experiments/foo/examples/e.rs",
        "experiments/foo/build.rs",
        "experiments/foo/Cargo.toml",
        "experiments/foo/Cargo.lock",
    ] {
        let mut stub = stub_for(changed);
        let (ok, lines) = check(&mut stub, &[])?;
        assert!(ok, "{changed}: {lines:?}");
        assert_eq!(
            detached_experiments(&stub),
            [
                "experiments foo",
                "experiments-test foo",
                "experiments-test-budget foo"
            ],
            "{changed}: {lines:?}"
        );
    }
    Ok(())
}

/// A data file in the experiment's own folder that its sources name is a build input: it plans
/// the build and the tests, as a source change does.
#[test]
fn an_included_file_in_the_experiment_folder_plans_its_steps() -> Result<(), String> {
    let changed = "experiments/foo/data/table.json";
    let mut stub = reach_stub(
        &[changed],
        &[("foo", "Status: live")],
        &[
            ("experiments/foo/Cargo.toml", "[package]\nname = \"foo\"\n"),
            ("experiments/foo/Cargo.lock", "version = 4\n"),
            (
                "experiments/foo/src/main.rs",
                "const T: &str = include_str!(\"../data/table.json\");\nfn main() {}\n",
            ),
        ],
    );
    let (ok, lines) = check(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    assert_eq!(
        detached_experiments(&stub),
        [
            "experiments foo",
            "experiments-test foo",
            "experiments-test-budget foo"
        ],
        "{lines:?}"
    );
    Ok(())
}

/// The build directory of each experiment step that ran, by experiment.
fn experiment_build_dirs(stub: &Stub) -> Result<Vec<(String, String)>, String> {
    stub.detached_steps()
        .iter()
        .filter(|step| step.name == "experiments")
        .map(|step| {
            Ok((
                step.target.clone().unwrap_or_default(),
                experiment_dir(step)?.to_owned(),
            ))
        })
        .collect()
}

/// The experiments one gate builds share one build directory, so the path dependencies they
/// have in common compile once; it is removed when the lane ends.
#[test]
fn experiments_in_one_gate_share_one_build_directory() -> Result<(), String> {
    let mut stub = two_experiments();
    let (ok, lines) = check(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    let dirs = experiment_build_dirs(&stub)?;
    assert_eq!(dirs.len(), 2, "{dirs:?}");
    assert_eq!(
        dirs.first().map(|d| &d.1),
        dirs.last().map(|d| &d.1),
        "{dirs:?}"
    );
    Ok(())
}

/// Two experiments with the same package name and version would share Cargo fingerprints, so
/// each builds in a directory of its own.
#[test]
fn experiments_with_one_package_identity_build_apart() -> Result<(), String> {
    let mut stub = two_experiments();
    for name in ["foo", "bar"] {
        stub.files.insert(
            format!("experiments/{name}/Cargo.toml"),
            "[package]\nname = \"study\"\nversion = \"0.1.0\"\n".to_owned(),
        );
    }
    let (ok, lines) = check(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    let dirs = experiment_build_dirs(&stub)?;
    assert_eq!(dirs.len(), 2, "{dirs:?}");
    assert_ne!(
        dirs.first().map(|d| &d.1),
        dirs.last().map(|d| &d.1),
        "{dirs:?}"
    );
    Ok(())
}
