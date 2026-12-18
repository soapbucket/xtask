//! Per-step deadlines, environment overrides and timeout kills.

use super::*;
use std::time::Instant;

#[test]
fn the_short_m5_demo_step_has_a_deadline() {
    use std::time::Duration;
    let step = Step {
        name: "demo-m5",
        args: names(&["run", "--locked", "-p", "ember", "--", "demo", "m5"]),
        target: None,
        rustdocflags: false,
        program: None,
    };
    // A `cargo run` step has no deadline by default; this one is bounded and can be overridden.
    assert_eq!(
        xtask::check::deadline_for(&step, None),
        Some(Duration::from_secs(
            xtask::config::active().deadline["demo-m5"].secs
        ))
    );
    assert_eq!(
        xtask::check::deadline_for(&step, Some("7")),
        Some(Duration::from_secs(7))
    );
    let mut other = step;
    other.name = "demo-m2";
    assert_eq!(xtask::check::deadline_for(&other, None), None);
}

#[test]
fn an_ignored_deadline_override_is_named() {
    for bad in ["0", "", "soon", "-5", "1.5"] {
        let warning = xtask::check::override_warning("XTASK_X", Some(bad));
        let warning = warning.unwrap_or_default();
        assert!(
            warning.contains("XTASK_X") && warning.contains("default"),
            "{bad:?}"
        );
    }
    assert_eq!(xtask::check::override_warning("XTASK_X", Some("7")), None);
    assert_eq!(xtask::check::override_warning("XTASK_X", None), None);
}

#[test]
fn a_step_run_names_an_ignored_override_and_still_runs() -> Result<(), String> {
    let step = Step {
        name: "shell-ok",
        args: vec!["-c".to_owned(), "exit 0".to_owned()],
        target: None,
        rustdocflags: false,
        program: Some("bash"),
    };
    let run = |raw: Option<&str>| -> Result<(bool, String), String> {
        let mut out = Vec::new();
        let passed = xtask::check::run_step_overridden(&crate::root(), &step, &mut out, raw)?;
        Ok((passed, String::from_utf8_lossy(&out).into_owned()))
    };
    let (passed, text) = run(Some("soon"))?;
    assert!(
        passed && text.contains("warning:") && text.contains("\"soon\""),
        "{text}"
    );
    for fine in [None, Some("30")] {
        let (passed, text) = run(fine)?;
        assert!(passed && !text.contains("warning:"), "{fine:?}: {text}");
    }
    // A step with no deadline has nothing to ignore the override for.
    let mut plain = step.clone();
    plain.program = None;
    plain.args = vec!["--version".to_owned()];
    plain.name = "demo-m2";
    let mut out = Vec::new();
    xtask::check::run_step_overridden(&crate::root(), &plain, &mut out, Some("soon"))?;
    assert!(!String::from_utf8_lossy(&out).contains("warning:"));
    Ok(())
}

#[test]
fn experiment_build_has_a_deadline_that_names_the_crate() -> Result<(), String> {
    use std::time::Duration;
    let step = Step {
        name: "experiments",
        args: vec!["-c".to_owned(), "exec sleep 1000".to_owned()],
        target: Some("slow".to_owned()),
        rustdocflags: false,
        program: Some("bash"),
    };
    let default = Some(Duration::from_secs(xtask::check::EXPERIMENT_DEADLINE_SECS));
    assert_eq!(xtask::check::deadline_for(&step, None), default);
    for bad in ["0", "", "soon", "-5"] {
        assert_eq!(
            xtask::check::deadline_for(&step, Some(bad)),
            default,
            "{bad:?}"
        );
    }
    // A cargo step of that name has the deadline too, unlike other cargo steps.
    let mut cargo = step.clone();
    cargo.program = None;
    assert_eq!(xtask::check::deadline_for(&cargo, None), default);
    let deadline = xtask::check::deadline_for(&step, Some("2"));
    assert_eq!(deadline, Some(Duration::from_secs(2)));
    let (passed, text) = bounded(move || {
        let mut out = Vec::new();
        let passed = xtask::check::run_step_within(&crate::root(), &step, &mut out, deadline);
        (passed, String::from_utf8_lossy(&out).into_owned())
    })?;
    assert_eq!(passed, Ok(false), "{text}");
    assert!(
        text.contains(
            "step experiments slow: no exit within 2s (XTASK_EXPERIMENT_STEP_DEADLINE_SECS)"
        ),
        "{text}"
    );
    Ok(())
}

#[test]
fn the_gates_nextest_step_has_the_test_deadline() -> Result<(), String> {
    // `deadline_for` bounds a cargo step only through `is_test_step`; without the `nextest` arm
    // the planned `test` step would have no deadline at all.
    let mut stub = Stub::new(None, &["crates/wisp/src/lib.rs"]);
    check(&mut stub, &[])?;
    let step = stub
        .ran_steps()
        .into_iter()
        .find(|s| s.name == "test")
        .ok_or("no test step")?;
    assert_eq!(step.args.first().map(String::as_str), Some("nextest"));
    assert_eq!(
        xtask::check::deadline_for(&step, None),
        Some(std::time::Duration::from_secs(3600))
    );
    assert_eq!(
        xtask::check::deadline_for(&step, Some("1")),
        Some(std::time::Duration::from_secs(1))
    );
    Ok(())
}

#[test]
fn shell_steps_run_under_a_deadline() -> Result<(), String> {
    let step = Step {
        name: "terraform-hung",
        args: vec!["-c".to_owned(), "exec sleep 1000".to_owned()],
        target: None,
        rustdocflags: false,
        program: Some("bash"),
    };
    let (passed, text) = bounded(move || {
        let mut out = Vec::new();
        let passed = xtask::check::run_step_within(
            &crate::root(),
            &step,
            &mut out,
            Some(std::time::Duration::from_secs(2)),
        );
        (passed, String::from_utf8_lossy(&out).into_owned())
    })?;
    assert_eq!(passed, Ok(false), "{text}");
    assert!(
        text.contains("step terraform-hung: no exit within 2s"),
        "{text}"
    );
    Ok(())
}

#[test]
fn deadline_kills_reparented_worker_holding_stderr() -> Result<(), String> {
    reparented_worker_deadline("shell-orphan", "sleep 4 >&2 &")
}

#[test]
fn deadline_kills_reparented_worker_holding_captured_stdout() -> Result<(), String> {
    // This step captures stdout to check the libtest summary. The worker closes stderr.
    reparented_worker_deadline("test-lemma-aggregate", "sleep 4 2>/dev/null &")
}

/// What one probe saw of the reparented worker.
#[derive(Clone, Debug, PartialEq)]
enum Worker {
    Gone,
    Zombie,
    Live(String),
}

/// Reads one `ps -o stat= -p <pid>` result. No match is exit 1 with both streams empty.
fn worker_state(code: Option<i32>, stdout: &[u8], stderr: &[u8]) -> Result<Worker, String> {
    if stderr.is_empty() {
        if code == Some(1) && stdout.is_empty() {
            return Ok(Worker::Gone);
        }
        if code == Some(0)
            && let Ok(line) = std::str::from_utf8(stdout)
        {
            let stat = line
                .strip_suffix('\n')
                .unwrap_or(line)
                .trim_matches([' ', '\t']);
            if let Some(state) = ps_run_state(stat) {
                return Ok(if state == b'Z' {
                    Worker::Zombie
                } else {
                    Worker::Live(stat.to_owned())
                });
            }
        }
    }
    Err(format!(
        "ps probe: status {code:?}, stdout {:?}, stderr {:?}",
        String::from_utf8_lossy(stdout),
        String::from_utf8_lossy(stderr)
    ))
}

fn ps_run_state(stat: &str) -> Option<u8> {
    // Each platform prints at most one modifier from each group, in this order.
    let (states, groups): (&[u8], &[&[u8]]) = if cfg!(target_os = "macos") {
        (b"HIRSTUZ", &[b"<N", b"X", b"E", b"V", b"L", b"s", b"+"])
    } else {
        (b"DIRSTtWXZ", &[b"<N", b"L", b"s", b"l", b"+"])
    };
    let (&state, modifiers) = stat.as_bytes().split_first()?;
    let mut groups = groups.iter();
    (states.contains(&state)
        && modifiers
            .iter()
            .all(|modifier| groups.any(|group| group.contains(modifier))))
    .then_some(state)
}

const PROBE_INTERVAL: std::time::Duration = std::time::Duration::from_millis(10);

fn probe_worker(pid: u32, cutoff: Instant) -> Result<Worker, String> {
    // Sandboxed macOS cannot launch the setuid ps. A signal-zero probe keeps
    // polling until the orphan is reaped, including while it is a zombie.
    let (program, args): (&str, &[&str]) = if cfg!(target_os = "macos") {
        ("kill", &["-0"])
    } else {
        ("ps", &["-o", "stat=", "-p"])
    };
    let mut command = Command::new(program);
    command.env("LC_ALL", "C").args(args).arg(pid.to_string());
    run_worker_probe(&mut command, cutoff)
}

#[expect(
    clippy::disallowed_methods,
    reason = "synchronous process fixture reads its own captured output files"
)]
fn run_worker_probe(command: &mut Command, cutoff: Instant) -> Result<Worker, String> {
    use std::fs::{self, File};
    use std::process::Stdio;

    let dir = xtask::tempdir::TempDir::new().map_err(|e| format!("ps probe capture: {e}"))?;
    let stdout = dir.path().join("stdout");
    let stderr = dir.path().join("stderr");
    // Files let us read the completed probe without waiting for pipe EOF.
    command
        .stdin(Stdio::null())
        .stdout(File::create(&stdout).map_err(|e| format!("ps probe stdout: {e}"))?)
        .stderr(File::create(&stderr).map_err(|e| format!("ps probe stderr: {e}"))?);
    if Instant::now() >= cutoff {
        return Err("ps probe timed out before spawn".to_owned());
    }
    let mut child = command.spawn().map_err(|e| format!("ps probe: {e}"))?;
    let completion = loop {
        let left = cutoff.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break Err("ps probe timed out".to_owned());
        }
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => std::thread::park_timeout(left.min(PROBE_INTERVAL)),
            Err(e) => break Err(format!("ps probe wait: {e}")),
        }
    };
    let status = match completion {
        Ok(status) => status,
        Err(error) => {
            child.kill().map_err(|e| format!("{error}; kill: {e}"))?;
            child.wait().map_err(|e| format!("{error}; reap: {e}"))?;
            return Err(error);
        }
    };
    let stdout = fs::read(stdout).map_err(|e| format!("ps probe stdout: {e}"))?;
    let stderr = fs::read(stderr).map_err(|e| format!("ps probe stderr: {e}"))?;
    if command.get_program() == "kill" {
        return signal_zero_state(status.code(), &stdout, &stderr);
    }
    worker_state(status.code(), &stdout, &stderr)
}

fn signal_zero_state(code: Option<i32>, stdout: &[u8], stderr: &[u8]) -> Result<Worker, String> {
    let missing = stderr
        .strip_suffix(b": No such process\n")
        .is_some_and(|prefix| !prefix.contains(&b'\n'));
    match (code, stdout, stderr) {
        (Some(0), [], []) => Ok(Worker::Live("kill -0".to_owned())),
        (Some(1), [], _) if missing => Ok(Worker::Gone),
        _ => Err(format!(
            "kill -0 probe: status {code:?}, stderr {:?}",
            String::from_utf8_lossy(stderr)
        )),
    }
}

/// Polls `probe` until the worker is gone or a zombie. SIGKILL is asynchronous: the runner
/// returns once the signal is queued, and a worker without a CPU stays `R` until it is
/// scheduled to exit (#5573). The observation must complete strictly before `cutoff`; a probe
/// error, or a worker still live there, fails.
fn worker_ended_before(
    cutoff: Instant,
    mut probe: impl FnMut() -> Result<Worker, String>,
) -> Result<Worker, String> {
    let mut last_seen = None;
    loop {
        if Instant::now() >= cutoff {
            return Err(format!(
                "worker cutoff reached; last observation: {last_seen:?}"
            ));
        }
        let seen = probe();
        let left = cutoff.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(format!(
                "observed {seen:?} at or after the cutoff; last observation: {last_seen:?}"
            ));
        }
        let seen = seen?;
        if matches!(seen, Worker::Gone | Worker::Zombie) {
            return Ok(seen);
        }
        last_seen = Some(seen);
        std::thread::park_timeout(left.min(PROBE_INTERVAL));
    }
}

fn reparented_worker_deadline(name: &'static str, worker: &str) -> Result<(), String> {
    use std::time::Duration;

    let step = Step {
        name,
        args: vec![
            "-c".into(),
            format!("{worker} printf 'worker=%s\\n' \"$!\" >&2; exit 0"),
        ],
        target: None,
        rustdocflags: false,
        program: Some("sh"),
    };
    bounded(move || {
        let mut out = Vec::new();
        let start = Instant::now();
        let passed = xtask::check::run_step_within(
            &crate::root(),
            &step,
            &mut out,
            Some(Duration::from_secs(1)),
        );
        let out = String::from_utf8_lossy(&out);
        let worker = out
            .lines()
            .find_map(|line| line.strip_prefix("worker="))
            .ok_or_else(|| format!("missing worker pid: {out}"))?;
        let pid = worker
            .parse::<u32>()
            .ok()
            .filter(|pid| *pid > 1)
            .ok_or_else(|| format!("bad worker pid {worker:?}: {out}"))?;
        // The worker sleeps 4 s, so only the holder kill can end it before 3 s from step start.
        let cutoff = start + Duration::from_secs(3);
        worker_ended_before(cutoff, || probe_worker(pid, cutoff)).map_err(|error| {
            format!(
                "worker {pid}, {:?} after step start: {error}: {out}",
                start.elapsed()
            )
        })?;
        if passed != Ok(false) || !out.contains("no exit within 1s") {
            return Err(format!(
                "expected the 1 s deadline failure, got {passed:?}: {out}"
            ));
        }
        Ok(())
    })?
}

#[test]
fn signal_zero_requires_an_explicit_missing_process_error() {
    let missing = b"kill: 123: No such process\n";
    assert_eq!(signal_zero_state(Some(1), b"", missing), Ok(Worker::Gone));
    signal_zero_state(Some(1), b"", b"kill: 123: Operation not permitted\n").unwrap_err();
    signal_zero_state(Some(1), b"", b"warning\nkill: 123: No such process\n").unwrap_err();
    signal_zero_state(None, b"", missing).unwrap_err();
}

#[test]
fn worker_probe_reads_absence_zombie_and_live_states() {
    assert_eq!(worker_state(Some(1), b"", b""), Ok(Worker::Gone));
    assert_eq!(worker_state(Some(0), b"Z\n", b""), Ok(Worker::Zombie));
    assert_eq!(worker_state(Some(0), b"Z+\n", b""), Ok(Worker::Zombie));
    assert_eq!(
        worker_state(Some(0), b"R\n", b""),
        Ok(Worker::Live("R".to_owned()))
    );
    assert_eq!(
        worker_state(Some(0), b"Ss+\n", b""),
        Ok(Worker::Live("Ss+".to_owned()))
    );
    let platform_state: &[u8] = if cfg!(target_os = "macos") {
        b"UXV\n"
    } else {
        b"tl\n"
    };
    assert!(matches!(
        worker_state(Some(0), platform_state, b""),
        Ok(Worker::Live(_))
    ));
    // A failed, signaled, noisy or malformed probe saw nothing usable.
    let errors: [(Option<i32>, &[u8], &[u8]); 7] = [
        (Some(0), b"", b""),
        (Some(1), b"", b"ps: illegal option\n"),
        (Some(1), b"R\n", b""),
        (Some(2), b"", b""),
        (None, b"", b""),
        (Some(0), b"Z\n", b"warning\n"),
        (Some(0), b"R\nZ\n", b""),
    ];
    for (code, stdout, stderr) in errors {
        let seen = worker_state(code, stdout, stderr);
        assert!(seen.is_err(), "{code:?} {stdout:?} {stderr:?}: {seen:?}");
    }
    let digits = worker_state(Some(0), b"1234\n", b"");
    assert!(digits.is_err(), "{digits:?}");
}

#[test]
fn malformed_worker_observation_cannot_prove_exit() {
    let mut invalid: Vec<&[u8]> = vec![
        b"Zinvalid\n",
        b"Z\xff\n",
        b"Z++\n",
        b"Z+s\n",
        b"Z<N\n",
        b"Z\n\n",
        b"Q\n",
    ];
    // A modifier from the other platform cannot substantiate a zombie report.
    invalid.push(if cfg!(target_os = "macos") {
        b"Zl\n"
    } else {
        b"ZX\n"
    });
    let mut observations = vec![worker_state(Some(1), b" \n", b"")];
    observations.extend(
        invalid
            .into_iter()
            .map(|line| worker_state(Some(0), line, b"")),
    );
    assert!(observations.iter().all(Result::is_err), "{observations:?}");
}

#[test]
fn expired_worker_poll_never_starts_probe() {
    let mut calls = 0;
    let result = worker_ended_before(Instant::now(), || {
        calls += 1;
        Ok(Worker::Gone)
    });
    assert!(result.is_err(), "{result:?}");
    assert_eq!(calls, 0);
}

#[test]
fn unresponsive_probe_can_exceed_fixture_cutoff() -> Result<(), String> {
    use std::time::Duration;

    let scratch = xtask::tempdir::TempDir::new().map_err(|e| e.to_string())?;
    let pid_file = scratch.path().join("probe.pid");
    let mut slow = Command::new("sh");
    slow.args(["-c", "printf '%s' \"$$\" > \"$1\"; exec sleep 3", "probe"])
        .arg(&pid_file);
    let start = Instant::now();
    let cutoff = start + Duration::from_millis(500);
    let observation = run_worker_probe(&mut slow, cutoff);
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_millis(1500),
        "{elapsed:?}: {observation:?}"
    );
    assert!(elapsed >= Duration::from_millis(500), "{elapsed:?}");
    assert!(
        observation
            .as_ref()
            .is_err_and(|error| error.contains("timed out")),
        "{observation:?}"
    );
    let pid = std::fs::read_to_string(pid_file)
        .map_err(|e| e.to_string())?
        .parse::<u32>()
        .map_err(|e| e.to_string())?;
    assert_eq!(
        probe_worker(pid, Instant::now() + Duration::from_secs(3)),
        Ok(Worker::Gone)
    );
    let mut missing = Command::new(scratch.path().join("missing"));
    assert_eq!(
        run_worker_probe(&mut missing, Instant::now()),
        Err("ps probe timed out before spawn".to_owned())
    );
    Ok(())
}

#[test]
fn worker_probe_reports_this_process_live_and_a_reaped_child_gone() -> Result<(), String> {
    use std::time::Duration;

    assert!(matches!(
        probe_worker(std::process::id(), Instant::now() + Duration::from_secs(3)),
        Ok(Worker::Live(_))
    ));
    let mut child = Command::new("true").spawn().map_err(|e| e.to_string())?;
    let pid = child.id();
    child.wait().map_err(|e| e.to_string())?;
    assert_eq!(
        probe_worker(pid, Instant::now() + Duration::from_secs(3)),
        Ok(Worker::Gone)
    );
    Ok(())
}

#[test]
fn worker_poll_refuses_probe_errors_late_results_and_live_workers() {
    use std::time::Duration;

    let soon = || Instant::now() + Duration::from_secs(5);
    let mut states = vec![Worker::Zombie, Worker::Live("R".to_owned())];
    let polled = worker_ended_before(soon(), || states.pop().ok_or_else(String::new));
    assert_eq!(polled, Ok(Worker::Zombie));
    assert_eq!(states, []);
    assert_eq!(
        worker_ended_before(soon(), || Ok(Worker::Gone)),
        Ok(Worker::Gone)
    );
    assert_eq!(
        worker_ended_before(soon(), || Err("ps probe: denied".to_owned())),
        Err("ps probe: denied".to_owned())
    );
    // A result that completes at the cutoff is late, even when it says the worker ended.
    for late in [Worker::Gone, Worker::Zombie] {
        let cutoff = Instant::now() + Duration::from_millis(100);
        let seen = worker_ended_before(cutoff, || {
            while let Some(left) = cutoff.checked_duration_since(Instant::now()) {
                std::thread::park_timeout(left);
            }
            Ok(late.clone())
        });
        assert!(seen.is_err_and(|error| error.contains("at or after the cutoff")));
    }
    let start = Instant::now();
    let cutoff = start + Duration::from_millis(50);
    let live = worker_ended_before(cutoff, || Ok(Worker::Live("R".to_owned())));
    assert!(
        live.as_ref().is_err_and(|e| e.contains("Live(\"R\")")),
        "{live:?}"
    );
    assert!(Instant::now() >= cutoff);
    assert!(start.elapsed() < Duration::from_secs(2));
}

#[test]
fn shell_deadline_default_is_600_seconds() {
    assert_eq!(xtask::check::SHELL_DEADLINE_SECS, 600);
}

#[test]
fn shell_deadline_applies_when_none_is_set() {
    use std::time::Duration;
    let step = program_step(Some("bash"));
    let default = Some(Duration::from_secs(xtask::check::SHELL_DEADLINE_SECS));
    assert_eq!(xtask::check::deadline_for(&step, None), default);
    // A zero or unparsable override falls back to the default, never to "no deadline".
    for bad in ["0", "", "soon", "-5"] {
        assert_eq!(
            xtask::check::deadline_for(&step, Some(bad)),
            default,
            "{bad:?}"
        );
    }
    assert_eq!(
        xtask::check::deadline_for(&step, Some("2")),
        Some(Duration::from_secs(2))
    );
    // Cargo steps have none.
    assert_eq!(xtask::check::deadline_for(&program_step(None), None), None);
    // With the variable unset the real lookup gives the default too.
    if std::env::var_os(xtask::check::SHELL_DEADLINE_ENV).is_none() {
        assert_eq!(xtask::check::step_deadline(&step), default);
    }
}

#[test]
fn shell_step_runs_under_the_default_deadline_when_none_is_set() -> Result<(), String> {
    // The same path `run_step` takes: the deadline comes from `deadline_for`, with a short override.
    let step = Step {
        name: "terraform-hung",
        args: vec!["-c".to_owned(), "exec sleep 1000".to_owned()],
        target: None,
        rustdocflags: false,
        program: Some("bash"),
    };
    let deadline = xtask::check::deadline_for(&step, Some("2"));
    let (passed, text) = bounded(move || {
        let mut out = Vec::new();
        let passed = xtask::check::run_step_within(&crate::root(), &step, &mut out, deadline);
        (passed, String::from_utf8_lossy(&out).into_owned())
    })?;
    assert_eq!(passed, Ok(false), "{text}");
    assert!(text.contains("no exit within 2s"), "{text}");
    Ok(())
}

#[test]
fn shell_step_stays_in_the_gate_process_group() -> Result<(), String> {
    // Ctrl-C goes to the foreground group, so a deadline step must not leave it (#1829 review).
    // exec preserves the shell's group and avoids launching setuid ps on sandboxed macOS.
    let probe = format!(
        "exec python3 -I -c 'import os, sys; sys.exit(os.getpgrp() != os.getpgid({}))'",
        std::process::id()
    );
    let step = Step {
        name: "terraform-group",
        args: vec!["-c".to_owned(), probe],
        target: None,
        rustdocflags: false,
        program: Some("bash"),
    };
    let (passed, text) = bounded(move || {
        let mut out = Vec::new();
        let passed = xtask::check::run_step_within(
            &crate::root(),
            &step,
            &mut out,
            Some(std::time::Duration::from_secs(30)),
        );
        (passed, String::from_utf8_lossy(&out).into_owned())
    })?;
    assert_eq!(passed, Ok(true), "{text}");
    Ok(())
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous test uses local files"
)]
fn cargo_test_step_has_a_deadline_and_reports_it() -> Result<(), String> {
    let step = Step {
        name: "test",
        args: vec!["test".into()],
        target: None,
        rustdocflags: false,
        program: Some("sh"),
    };
    let dir = crate::root()
        .join("target")
        .join(format!("test-deadline-{}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    std::fs::write(dir.join("test"), "exec sleep 10\n").map_err(|e| e.to_string())?;
    assert_eq!(
        xtask::check::deadline_for(&step, None),
        Some(std::time::Duration::from_secs(3600))
    );
    assert_eq!(
        xtask::check::deadline_for(&step, Some("1")),
        Some(std::time::Duration::from_secs(1))
    );
    let mut out = Vec::new();
    let result = xtask::check::run_step_within(
        &dir,
        &step,
        &mut out,
        xtask::check::deadline_for(&step, Some("1")),
    );
    std::fs::remove_dir_all(dir).map_err(|e| e.to_string())?;
    assert_eq!(result, Ok(false));
    assert!(String::from_utf8_lossy(&out).contains("XTASK_TEST_STEP_DEADLINE_SECS"));
    Ok(())
}

#[test]
fn sustained_is_on_demand_with_a_measured_deadline() -> Result<(), String> {
    let mut stub = BatchStub::new(&["docs/a.md"]);
    let (ok, lines) = batch(&mut stub, &["--sustained"])?;
    assert!(ok, "{lines:?}");
    assert_eq!(
        first_args(&stub, "test-steady-intake-full"),
        Some(names(&[
            "test",
            "--workspace",
            "--features",
            "sprout/gcs,sprout/s3",
            "--locked",
            "--test",
            "it",
            "--",
            "--ignored",
            "zitose_intake::file",
            "zitose_intake::large::",
            "zitose_intake_gefu::",
            "--test-threads=1",
        ]))
    );
    let step = Step {
        name: "test-steady-intake-full",
        args: names(&["test"]),
        target: None,
        rustdocflags: false,
        program: None,
    };
    assert_eq!(
        xtask::check::deadline_for(&step, None),
        Some(std::time::Duration::from_secs(15949))
    );
    assert_eq!(
        xtask::check::deadline_for(&step, Some("2")),
        Some(std::time::Duration::from_secs(2))
    );
    Ok(())
}

#[test]
fn simd_x86_has_its_own_deadline() -> Result<(), String> {
    use std::time::Duration;
    for mode in ["miri", "native"] {
        let mut step = program_step(Some("bash"));
        step.name = "simd-x86";
        step.target = Some(mode.to_owned());
        let default = Some(Duration::from_mins(30));
        for raw in [None, Some("0"), Some("-1"), Some("bad")] {
            assert_eq!(xtask::check::deadline_for(&step, raw), default);
        }
        assert_eq!(
            xtask::check::deadline_for(&step, Some("42")),
            Some(Duration::from_secs(42))
        );
        step.args = names(&["-c", "exec sleep 1000"]);
        let mut out = Vec::new();
        assert!(!xtask::check::run_step_overridden(
            &crate::root(),
            &step,
            &mut out,
            Some("1")
        )?);
        assert!(
            String::from_utf8(out)
                .map_err(|e| e.to_string())?
                .contains("XTASK_SIMD_X86_STEP_DEADLINE_SECS")
        );
    }
    Ok(())
}
