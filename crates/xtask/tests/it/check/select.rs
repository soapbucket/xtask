//! Step selection flags (--only, --except, --from) and unknown-flag errors.

use super::*;

/// `--only` and `--from` run part of the same plan; the run counts and names only those steps.
#[test]
fn only_and_from_run_part_of_the_plan() -> Result<(), String> {
    let mut stub = Stub::new(None, &["crates/sprout/src/lib.rs"]);
    let (ok, lines) = check(&mut stub, &["--only", "fmt,build-compile wisp"])?;
    assert!(ok, "{lines:?}");
    let steps: Vec<&str> = lines
        .iter()
        .filter(|l| l.starts_with("step "))
        .map(String::as_str)
        .collect();
    assert_eq!(steps.len(), 2, "{lines:?}");
    assert!(steps.first().is_some_and(|l| l.starts_with("step fmt: ok")));
    assert!(
        steps
            .get(1)
            .is_some_and(|l| l.starts_with("step build-compile wisp: ok"))
    );
    assert_eq!(stub.ran_steps().len(), 2, "{lines:?}");
    assert!(
        lines
            .iter()
            .any(|l| l == "check-result: selected=2 ok=2 failed=0 not_run=0 held=0"),
        "{lines:?}"
    );
    assert!(
        lines
            .last()
            .is_some_and(|l| l.starts_with("partial: 2 of 34 ")),
        "{lines:?}"
    );
    let mut stub = Stub::new(Some("test"), &["crates/sprout/src/lib.rs"]);
    let (ok, lines) = check(&mut stub, &["--from", "test"])?;
    assert!(!ok, "{lines:?}");
    assert!(
        stub.ran_steps()
            .iter()
            .all(|s| !s.name.starts_with("build-compile")),
        "{lines:?}"
    );
    assert!(
        lines.iter().any(|l| l == "step test-budget: not run"),
        "{lines:?}"
    );
    let mut stub = Stub::new(None, &["crates/sprout/src/lib.rs"]);
    let error = check(&mut stub, &["--only", "nope"]).expect_err("unknown step accepted");
    assert!(
        error.starts_with("unknown step `nope`; steps in this plan: fmt, "),
        "{error}"
    );
    assert_eq!(stub.ran_steps().len(), 0, "a refused selection ran steps");
    Ok(())
}

/// `--except` runs the rest of the same plan: a name the plan lacks prints a note and is no
/// error, and the run is partial. Mixing it with `--only` or `--from` is a usage error.
#[test]
fn except_runs_the_rest_of_the_plan() -> Result<(), String> {
    let mut stub = Stub::new(None, &["crates/sprout/src/lib.rs"]);
    let (ok, lines) = check(
        &mut stub,
        &[
            "--except",
            "test,test-budget",
            "--except",
            "test-doctests,simd-x86,deny",
        ],
    )?;
    assert!(ok, "{lines:?}");
    assert!(
        lines
            .iter()
            .any(|l| l == "note: --except deny matches no planned step"),
        "{lines:?}"
    );
    let steps: Vec<&str> = lines
        .iter()
        .filter(|l| l.starts_with("step "))
        .map(String::as_str)
        .collect();
    // The durable store diff plans `test-lane-mock`, which leaves with `test` (#5840).
    assert_eq!(steps.len(), 29, "{lines:?}");
    for gone in [
        "test",
        "test-budget",
        "test-doctests",
        "simd-x86",
        "test-lane-mock",
    ] {
        let (exact, targeted) = (format!("step {gone}:"), format!("step {gone} "));
        assert!(
            steps
                .iter()
                .all(|l| !l.starts_with(&exact) && !l.starts_with(&targeted)),
            "{lines:?}"
        );
    }
    assert!(
        steps.iter().any(|l| l.starts_with("step test-compile ")),
        "{lines:?}"
    );
    assert_eq!(stub.ran_steps().len(), 29, "{lines:?}");
    assert!(
        lines
            .iter()
            .any(|l| l == "check-result: selected=29 ok=29 failed=0 not_run=0 held=0"),
        "{lines:?}"
    );
    assert_eq!(
        lines.last().map(String::as_str),
        Some("partial: 29 of 34 planned steps ran (--except); not a full gate")
    );
    for args in [
        &["--except", "test", "--only", "fmt"][..],
        &["--from", "fmt", "--except", "test"],
        &["--except", ""],
        &["--except"],
    ] {
        let mut stub = Stub::new(None, &["crates/sprout/src/lib.rs"]);
        let error = check(&mut stub, args).expect_err("bad --except accepted");
        assert!(error.ends_with(xtask::check::USAGE), "{args:?}: {error}");
        assert_eq!(stub.ran_steps().len(), 0, "a refused selection ran steps");
    }
    Ok(())
}

#[test]
fn unknown_flag_is_a_usage_error() {
    let mut stub = Stub::new(None, &[]);
    let err = check(&mut stub, &["--bogus"]).err().unwrap_or_default();
    assert!(err.contains("usage: cargo xtask check pr"), "{err}");
    assert_eq!(stub.ran_steps().len(), 0);
    assert_eq!(
        check(&mut stub, &["--base"]).err().as_deref(),
        Some(xtask::check::USAGE)
    );
}

#[test]
fn unknown_flag_exits_2() -> Result<(), String> {
    let output = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(["check", "pr", "--bogus"])
        .env_remove("TESTSLOT")
        .output()
        .map_err(|e| e.to_string())?;
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("usage: cargo xtask check pr"));
    Ok(())
}

#[test]
fn batch_refuses_unknown_arguments() {
    let mut stub = BatchStub::new(&[]);
    for args in [&["--all"][..], &["--bogus"], &["--base"]] {
        let err = batch(&mut stub, args).err().unwrap_or_default();
        assert!(
            err.contains("usage: cargo xtask check batch"),
            "{args:?}: {err}"
        );
    }
    assert_eq!(stub.inner.ran_steps().len(), 0);
}

#[test]
fn batch_unknown_flag_exits_2() -> Result<(), String> {
    let output = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(["check", "batch", "--bogus"])
        .env_remove("TESTSLOT")
        .output()
        .map_err(|e| e.to_string())?;
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("usage: cargo xtask check batch"));
    Ok(())
}
