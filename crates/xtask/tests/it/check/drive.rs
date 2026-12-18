//! Serial chain and detached parallel execution, failure propagation and panic handling.

use super::*;

/// The `check batch` step names in output order, shared by the tests that assert the whole
/// line set. A new batch step changes this one list.
const BATCH_STEPS: &[&str] = &[
    "fmt",
    "hygiene taplo",
    "hygiene typos",
    "command-table",
    "doc-links",
    "clippy",
    "clippy-fuzz-libfuzzer",
    "clippy-sprout-no-features",
    "clippy-sprout-s3-only",
    "clippy-sprout-gcs-only",
    "clippy-sprout-testing-only",
    "clippy-sprout-s3-gcs",
    "clippy-sprout-s3-testing",
    "clippy-sprout-gcs-testing",
    "clippy-sprout-s3-gcs-testing",
    "clippy-sprout-conformance",
    "release-check",
    "build-instr-stage",
    "build-test-dev-node",
    "build-compile",
    "test-compile fable",
    "test-compile harbor",
    "test-compile hearth",
    "test-compile quarry",
    "test-compile sprout",
    "test-compile wisp",
    "test-compile xtask",
    "doc",
    "doc-default fable",
    "test-doc fable",
    "doc-default hearth",
    "test-doc hearth",
    "doc-default quarry",
    "test-doc quarry",
    "doc-default sprout",
    "test-doc sprout",
    "doc-default wisp",
    "test-doc wisp",
    "test-lane-mock",
    "test",
    "hosted-probe-build",
    "clippy train-77ce84673bf97ee8",
    "release-check train-4cf79e9e643ba661",
    "build-compile hearth",
    "build-compile sprout",
    "build-compile wisp",
    "doc train-944c011ee4bdf6fa",
    "test train-2525e3c089f4c61e",
    "test-budget",
    "test-doctests train-fcbb10bb79db8728",
    "test-doctests",
    "test-lemma-aggregate",
    "test-fable-max-row",
    "test-quarry-default-tail",
    "test-nimbus-max-write",
    "test-two-process",
    "test-steady-intake",
    "test-steady-intake-full",
    "test-text-latency",
    "test-filter-latency",
    "test-get-latency",
    "build-mid-size-pins",
    "test-mid-size-pins",
    "deny",
    "vet",
    "fuzz",
    "fuzz-all",
    "miri",
    "simd-x86",
    "experiments-archive old-one",
    "instr",
    "demo-m2",
    "demo-m5",
    "fault-scan",
];

/// The `check pr` step names for the store scope, in output order. Shared by the tests that
/// assert the whole line set. A new `check pr` step changes this one list.
const CHECK_PR_STORE_STEPS: &[&str] = &[
    "fmt",
    "hygiene taplo",
    "hygiene typos",
    "command-table",
    "doc-links",
    "clippy",
    "clippy-sprout-no-features",
    "clippy-sprout-s3-only",
    "clippy-sprout-gcs-only",
    "clippy-sprout-testing-only",
    "clippy-sprout-s3-gcs",
    "clippy-sprout-s3-testing",
    "clippy-sprout-gcs-testing",
    "clippy-sprout-s3-gcs-testing",
    "clippy-sprout-conformance",
    "release-check",
    "build-compile hearth",
    "test-compile hearth",
    "build-compile sprout",
    "test-compile sprout",
    "build-compile wisp",
    "test-compile wisp",
    "doc",
    "doc-default hearth",
    "test-doc hearth",
    "doc-default sprout",
    "test-doc sprout",
    "doc-default wisp",
    "test-doc wisp",
    "build-test-dev-node",
    "test-lane-mock",
    "test",
    "test-budget",
    "test-doctests",
    "simd-x86",
];

#[test]
fn prints_one_line_per_step() -> Result<(), String> {
    let mut stub = Stub::new(None, &["crates/sprout/src/lib.rs"]);
    let (ok, lines) = check(&mut stub, &[])?;
    assert!(ok);
    // Three header lines and the result line wrap the step lines.
    assert_eq!(lines.len(), CHECK_PR_STORE_STEPS.len() + 4, "{lines:?}");
    assert_eq!(
        lines.last().map(String::as_str),
        Some(
            format!(
                "check-result: ok={} failed=0 not_run=0 held=0",
                CHECK_PR_STORE_STEPS.len()
            )
            .as_str()
        )
    );
    assert_eq!(
        lines.first().map(String::as_str),
        Some("scope: hearth,sprout,wisp")
    );
    assert_eq!(lines.get(2).map(String::as_str), Some("tests: scope"));
    assert_eq!(
        lines.iter().filter(|l| l.starts_with("step ")).count(),
        CHECK_PR_STORE_STEPS.len(),
        "{lines:?}"
    );
    for (line, name) in lines.iter().skip(3).zip(CHECK_PR_STORE_STEPS) {
        if *name == "simd-x86" {
            // The stub has no x86 SIMD change, so this step is skipped, not run.
            assert_eq!(
                line, "step simd-x86: skipped: no x86 SIMD change",
                "{lines:?}"
            );
            continue;
        }
        let prefix = format!("step {name}: ok (");
        assert!(line.starts_with(&prefix) && line.ends_with("s)"), "{line}");
    }
    Ok(())
}

#[test]
fn failing_step_stops_later_steps() -> Result<(), String> {
    let mut stub = Stub::new(Some("clippy"), &["crates/sprout/src/lib.rs"]);
    let (ok, lines) = check(&mut stub, &[])?;
    assert!(!ok);
    for expected in [
        "step clippy: FAIL (",
        "step clippy-sprout-no-features: not run",
        "step release-check: not run",
    ] {
        assert!(
            lines.iter().any(|line| {
                if expected.ends_with('(') {
                    line.starts_with(expected)
                } else {
                    line == expected
                }
            }),
            "{expected}: {lines:?}"
        );
    }
    assert!(lines.contains(&"step build-compile hearth: not run".to_owned()));
    let n = lines.len();
    assert_eq!(
        lines.get(n - 3).map(String::as_str),
        Some("step test-doctests: not run")
    );
    assert_eq!(
        lines.get(n - 2).map(String::as_str),
        Some("step simd-x86: skipped: no x86 SIMD change")
    );
    // The last line counts the steps; `xtask merge` reads it and test output cannot end a log.
    // The detached steps start beside the chain; clippy ran and failed.
    let ran = stub.ran_steps().len();
    assert_eq!(ran, 6);
    assert_eq!(
        lines.last().map(String::as_str),
        Some(
            format!(
                "check-result: ok={ran} failed=1 not_run={} held=0",
                CHECK_PR_STORE_STEPS.len() - ran - 1
            )
            .as_str()
        )
    );
    Ok(())
}

#[test]
fn failing_doc_stops_before_tests() -> Result<(), String> {
    for fail in ["doc", "test-doc"] {
        let (stub, lines) = assert_failure_stops_test(fail, "crates/wisp/src/lib.rs")?;
        assert!(
            lines.iter().any(|l| l == "step test-doctests: not run"),
            "{fail}: {lines:?}"
        );
        assert!(
            stub.ran_steps().iter().all(|s| s.name != "test"),
            "{fail} ran test"
        );
    }
    Ok(())
}

#[test]
fn independent_steps_run_in_parallel() -> Result<(), String> {
    let mut stub = BatchStub::new(&["crates/sprout/src/lib.rs"]);
    // fmt and deny each wait until both are running: a serial run never starts the second one
    // and the stub reports it after its hang guard. vet stays serial (#1110).
    stub.inner.meeting = Some((vec!["fmt", "deny"], Rendezvous::new(2)));
    let (ok, lines) = batch(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    let steps: Vec<&str> = lines
        .iter()
        .filter_map(|l| l.strip_prefix("step "))
        .filter_map(|l| l.split(':').next())
        .collect();
    assert_eq!(steps, BATCH_STEPS, "{lines:?}");
    Ok(())
}

#[test]
fn chain_steps_stay_in_order_on_one_thread() -> Result<(), String> {
    let mut stub = BatchStub::new(&["crates/sprout/src/lib.rs"]);
    let (ok, lines) = batch(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    let chain: Vec<&str> = stub
        .inner
        .ran_steps()
        .into_iter()
        .map(|s| s.name)
        .filter(|n| ["clippy", "doc", "test", "test-budget", "vet"].contains(n))
        .collect();
    assert_eq!(
        chain,
        [
            "clippy",
            "doc",
            "test",
            "clippy",
            "doc",
            "test",
            "test-budget",
            "vet"
        ]
    );
    Ok(())
}

#[test]
fn parallel_failure_marks_later_steps_not_run() -> Result<(), String> {
    // A parallel step fails: exit 1 and no last-batch. The chain steps that had not started
    // are `not run`, but which those are depends on timing, so only the parallel results are
    // asserted here.
    let mut stub = BatchStub::new(&["crates/sprout/src/lib.rs"]);
    stub.inner.failing = Some("deny");
    let (ok, lines) = batch(&mut stub, &[])?;
    assert!(!ok);
    assert!(
        lines.iter().any(|l| l.starts_with("step deny: FAIL (")),
        "{lines:?}"
    );
    assert!(!stub.recorded);

    // A chain step fails: everything after it in the chain is `not run`, the parallel steps
    // that already ran keep their own result.
    let mut stub = BatchStub::new(&["crates/sprout/src/lib.rs"]);
    stub.inner.failing = Some("clippy");
    let (ok, lines) = batch(&mut stub, &[])?;
    assert!(!ok);
    for name in ["test", "doc", "vet"] {
        let want = format!("step {name}: not run");
        assert!(lines.contains(&want), "{want}: {lines:?}");
    }
    assert_eq!(ran(&stub, "test").len(), 0);
    assert_eq!(ran(&stub, "vet").len(), 0);
    assert!(
        lines.iter().any(|l| l.starts_with("step deny: ok (")),
        "{lines:?}"
    );
    assert!(!stub.recorded);

    // A failing fmt does not stop the other parallel steps.
    let mut stub = BatchStub::new(&["crates/sprout/src/lib.rs"]);
    stub.inner.failing = Some("fmt");
    let (ok, lines) = batch(&mut stub, &[])?;
    assert!(!ok);
    assert!(
        lines.iter().any(|l| l.starts_with("step fmt: FAIL (")),
        "{lines:?}"
    );
    assert!(
        lines.iter().any(|l| l.starts_with("step deny: ok (")),
        "{lines:?}"
    );
    assert!(!stub.recorded);
    Ok(())
}

#[test]
fn parallel_failure_stops_unstarted_chain_steps() -> Result<(), String> {
    // deny is the only parallel step beside the chain since vet joined it (#1110).
    let mut stub = BatchStub::new(&["crates/sprout/src/lib.rs"]);
    stub.inner.failing = Some("deny");
    // clippy starts only once the parallel step has failed.
    stub.inner.ordering = Some(Ordering {
        waiter: "clippy",
        signal: Signal::new(),
    });
    let (ok, lines) = batch(&mut stub, &[])?;
    assert!(!ok);
    assert!(
        lines.contains(&"step test: not run".to_owned()),
        "{lines:?}"
    );
    assert!(lines.contains(&"step doc: not run".to_owned()), "{lines:?}");
    assert_eq!(ran(&stub, "test").len(), 0);
    assert!(!stub.recorded);
    Ok(())
}

#[test]
fn a_parallel_error_keeps_every_line_and_still_exits_2() -> Result<(), String> {
    let mut stub = BatchStub::new(&["crates/sprout/src/lib.rs"]);
    stub.inner.failing = Some("clippy");
    stub.inner.unspawnable = Some("deny");
    let (result, lines) = batch_raw(&stub, &[])?;
    assert_eq!(result, Err("cargo: cannot spawn for deny".to_owned()));
    let steps: Vec<&str> = lines
        .iter()
        .filter_map(|l| l.strip_prefix("step "))
        .filter_map(|l| l.split(':').next())
        .collect();
    assert_eq!(steps, BATCH_STEPS, "{lines:?}");
    assert!(
        lines.contains(&"step deny: ERROR cargo: cannot spawn for deny".to_owned()),
        "{lines:?}"
    );
    assert!(lines.contains(&"step vet: not run".to_owned()), "{lines:?}");
    Ok(())
}

#[test]
fn a_panicking_parallel_step_stops_the_chain_and_keeps_every_line() -> Result<(), String> {
    let mut stub = BatchStub::new(&["crates/sprout/src/lib.rs"]);
    stub.inner.panicking = Some("deny");
    stub.inner.ordering = Some(Ordering {
        waiter: "clippy",
        signal: Signal::new(),
    });
    let (result, lines) = batch_raw(&stub, &[])?;
    assert!(result.is_err(), "{result:?}");
    let steps: Vec<&str> = lines
        .iter()
        .filter_map(|l| l.strip_prefix("step "))
        .filter_map(|l| l.split(':').next())
        .collect();
    assert_eq!(steps, BATCH_STEPS, "{lines:?}");
    assert!(
        lines.iter().any(|l| l.starts_with("step deny: ERROR ")),
        "{lines:?}"
    );
    assert!(
        lines.contains(&"step test: not run".to_owned()),
        "{lines:?}"
    );
    assert_eq!(ran(&stub, "test").len(), 0);
    Ok(())
}

#[test]
fn pr_runs_fmt_alongside_the_chain() -> Result<(), String> {
    let mut stub = Stub::new(None, &["crates/sprout/src/lib.rs"]);
    // fmt and clippy must be running together; a serial run reports the hang guard.
    stub.meeting = Some((vec!["fmt", "clippy"], Rendezvous::new(2)));
    let (ok, lines) = check(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    let steps: Vec<&str> = lines
        .iter()
        .filter_map(|l| l.strip_prefix("step "))
        .filter_map(|l| l.split(':').next())
        .collect();
    assert_eq!(steps, CHECK_PR_STORE_STEPS, "{lines:?}");
    Ok(())
}

#[test]
fn failing_batch_step_stops_later_steps() -> Result<(), String> {
    let mut stub = BatchStub::new(&["crates/sprout/src/lib.rs"]);
    stub.inner.failing = Some("test");
    let (ok, lines) = batch(&mut stub, &["--fuzz"])?;
    assert!(!ok);
    assert!(
        lines.iter().any(|l| l.starts_with("step test: FAIL (")),
        "{lines:?}"
    );
    for want in [
        "step test-doctests: not run",
        "step vet: not run",
        "step fuzz: skipped: no fuzz targets",
    ] {
        assert!(lines.contains(&want.to_owned()), "{want}: {lines:?}");
    }
    Ok(())
}
