//! The structured run log: `check pr`, `check batch` and `precheck` write one JSON object per
//! line to `<target dir>/xtask/last-run.jsonl`, or to `<PREFIX>_RUN_LOG`, so a caller reads the
//! failing step, its output tail and its failed tests without parsing the gate's text.

use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;
use xtask::run_log::{failed_test, path_for};
use xtask::tempdir::TempDir;

/// A workspace with two shell steps: `greet` passes, and `suite` prints nextest-shaped lines and
/// exits with `$SUITE_EXIT` (0 by default). Its `nextest` argument marks it as a test step.
const MANIFEST: &str = r#"schema = 1

[repo]
main = "HEAD"
env_prefix = "RUNLOG"

[[step]]
name = "greet"
tier = ["pr", "precheck"]
lane = "detached"
cmd = ["sh", "-c", "echo hello"]

[[step]]
name = "suite"
tier = ["pr", "precheck"]
cmd = ["sh", "-c", "echo '        PASS [   0.001s] demo::it good'; echo '        FAIL [   0.002s] demo::it bad::one' >&2; echo last-line; exit ${SUITE_EXIT:-0}", "nextest"]
"#;

fn git(dir: &Path, args: &[&str]) -> Result<(), String> {
    let status = Command::new("git")
        .current_dir(dir)
        .args([
            "-c",
            "user.email=fixture@example.com",
            "-c",
            "user.name=fixture",
        ])
        .args(args)
        .output()
        .map_err(|e| e.to_string())?;
    if status.status.success() {
        Ok(())
    } else {
        Err(format!("git {args:?}: {status:?}"))
    }
}

#[expect(clippy::disallowed_methods, reason = "synchronous fixture setup")]
fn workspace() -> Result<TempDir, String> {
    let dir = TempDir::with_prefix("runlog").map_err(|e| e.to_string())?;
    let root = dir.path();
    for sub in [".config", "crates"] {
        std::fs::create_dir_all(root.join(sub)).map_err(|e| e.to_string())?;
    }
    for (file, text) in [
        ("rust-toolchain.toml", "[toolchain]\nchannel = \"stable\"\n"),
        ("Cargo.toml", "[workspace]\nmembers = []\n"),
        (".config/xtask.toml", MANIFEST),
    ] {
        std::fs::write(root.join(file), text).map_err(|e| e.to_string())?;
    }
    git(root, &["init", "-q", "."])?;
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-qm", "fixture"])?;
    Ok(dir)
}

fn xtask(root: &Path, args: &[&str], envs: &[(&str, &str)]) -> Result<Output, String> {
    Command::new(env!("CARGO_BIN_EXE_xtask"))
        .current_dir(root)
        .args(args)
        .env_remove("TESTSLOT")
        .env_remove("XTASK_UNDER_TESTSLOT")
        .env_remove("XTASK_MANIFEST")
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("RUNLOG_RUN_LOG")
        .env_remove("XTASK_GATE_SCHEDULE")
        .env_remove("XTASK_GATE_MEASURE")
        .envs(envs.iter().copied())
        .output()
        .map_err(|e| e.to_string())
}

/// The log's lines, parsed.
fn lines(path: &Path) -> Result<Vec<Value>, String> {
    std::fs::read_to_string(path)
        .map_err(|e| format!("{}: {e}", path.display()))?
        .lines()
        .map(|line| serde_json::from_str(line).map_err(|e| format!("{line}: {e}")))
        .collect()
}

fn field<'a>(line: &'a Value, key: &str) -> &'a Value {
    line.get(key).unwrap_or(&Value::Null)
}

#[test]
fn a_passing_check_pr_logs_each_step_and_the_result() -> Result<(), String> {
    let dir = workspace()?;
    let root = dir.path();
    let out = xtask(root, &["check", "pr", "--base", "HEAD"], &[])?;
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let path = root.join("target/xtask/last-run.jsonl");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.matches("xtask: run log ").count(),
        1,
        "the path is printed once: {stderr}"
    );
    assert!(stderr.contains("last-run.jsonl"), "{stderr}");
    let log = lines(&path)?;
    let [run, greet, suite, result] = log.as_slice() else {
        return Err(format!("four lines expected: {log:?}"));
    };
    assert_eq!(field(run, "kind"), "run");
    assert_eq!(field(run, "command"), "check pr");
    assert_eq!(field(run, "base"), "HEAD");
    assert_eq!(field(run, "head").as_str().map(str::len), Some(40), "{run}");
    assert!(field(run, "started_at").is_string(), "{run}");
    for (line, label) in [(greet, "greet"), (suite, "suite")] {
        assert_eq!(field(line, "kind"), "step");
        assert_eq!(field(line, "label"), label);
        assert_eq!(field(line, "result"), "ok");
        assert_eq!(field(line, "exit_code"), 0);
        assert!(field(line, "duration_s").is_number(), "{line}");
        assert!(field(line, "started_at").is_string(), "{line}");
        assert!(field(line, "ended_at").is_string(), "{line}");
        assert!(line.get("tail").is_none(), "no tail on a pass: {line}");
        assert!(line.get("failed_tests").is_none(), "{line}");
    }
    assert_eq!(field(result, "kind"), "result");
    assert_eq!(
        (
            field(result, "ok"),
            field(result, "failed"),
            field(result, "not_run"),
            field(result, "held"),
            field(result, "exit_code"),
        ),
        (&2.into(), &0.into(), &0.into(), &0.into(), &0.into())
    );
    assert!(result.get("error").is_none(), "{result}");
    Ok(())
}

#[test]
fn a_failing_precheck_logs_the_tail_and_the_failed_tests() -> Result<(), String> {
    let dir = workspace()?;
    let root = dir.path();
    let out = xtask(
        root,
        &["precheck", "--base", "HEAD"],
        &[("SUITE_EXIT", "4"), ("RUNLOG_RUN_LOG", "logs/run.jsonl")],
    )?;
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(!root.join("target/xtask/last-run.jsonl").exists());
    let log = lines(&root.join("logs/run.jsonl"))?;
    let [run, greet, suite, result] = log.as_slice() else {
        return Err(format!("four lines expected: {log:?}"));
    };
    assert_eq!(field(run, "command"), "precheck");
    assert_eq!(field(greet, "result"), "ok");
    assert_eq!(field(suite, "result"), "fail");
    assert_eq!(field(suite, "exit_code"), 4);
    assert_eq!(
        field(suite, "failed_tests"),
        &serde_json::json!(["demo::it bad::one"])
    );
    let mut tail: Vec<&str> = field(suite, "tail")
        .as_array()
        .ok_or("tail")?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    // Both streams of the child (their order across streams is the scheduler's), then the exit
    // status; the gate's repeated stderr tail is left out.
    assert_eq!(tail.pop(), Some("step suite: exit status: 4"), "{suite}");
    tail.sort_unstable();
    assert_eq!(
        tail,
        [
            "        FAIL [   0.002s] demo::it bad::one",
            "        PASS [   0.001s] demo::it good",
            "last-line",
        ],
        "{suite}"
    );
    assert_eq!(field(result, "failed"), 1);
    assert_eq!(field(result, "exit_code"), 1);
    Ok(())
}

#[test]
fn a_setup_error_still_writes_the_result_line() -> Result<(), String> {
    let dir = workspace()?;
    let root = dir.path();
    let out = xtask(root, &["check", "pr", "--base"], &[])?;
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let log = lines(&root.join("target/xtask/last-run.jsonl"))?;
    let [run, result] = log.as_slice() else {
        return Err(format!("two lines expected: {log:?}"));
    };
    assert_eq!(field(run, "kind"), "run");
    assert_eq!(field(result, "kind"), "result");
    assert_eq!(field(result, "exit_code"), 2);
    assert!(
        field(result, "error")
            .as_str()
            .is_some_and(|e| e.starts_with("usage: cargo xtask check pr")),
        "{result}"
    );
    Ok(())
}

#[test]
fn the_path_honors_the_override_then_the_target_dir() {
    let root = Path::new("/w");
    assert_eq!(
        path_for(root, None, None),
        Path::new("/w/target/xtask/last-run.jsonl")
    );
    assert_eq!(
        path_for(root, None, Some("/t")),
        Path::new("/t/xtask/last-run.jsonl")
    );
    assert_eq!(
        path_for(root, Some("log.jsonl"), Some("/t")),
        Path::new("/w/log.jsonl")
    );
    assert_eq!(
        path_for(root, Some(""), Some("")),
        Path::new("/w/target/xtask/last-run.jsonl")
    );
}

#[test]
fn failed_tests_come_from_final_nextest_statuses_only() {
    assert_eq!(
        failed_test("        FAIL [   0.004s] demo::it suite::fails").as_deref(),
        Some("demo::it suite::fails")
    );
    assert_eq!(
        failed_test("     SIGSEGV [   1.000s] (2/7) demo::it crash").as_deref(),
        Some("demo::it crash")
    );
    assert_eq!(failed_test("        PASS [   0.004s] demo::it ok"), None);
    assert_eq!(
        failed_test("   TRY 1 FAIL [   0.004s] demo::it flaky"),
        None
    );
}
