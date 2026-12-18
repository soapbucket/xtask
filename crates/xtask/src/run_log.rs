//! The structured run log of `check pr`, `check batch` and `precheck`: one JSON object per line in
//! `<target dir>/xtask/last-run.jsonl`, or the file `<PREFIX>_RUN_LOG` names. A caller reads the
//! failing step, its exit code, its output tail and its failed tests from it instead of parsing
//! the gate's text.
//!
//! The log is process-wide: `open` installs it, the step runner feeds each step's output into
//! it by label, the drivers write one `step` line per planned step, and `finish` writes the
//! `result` line. With no log open every call is a no-op.

use std::collections::{BTreeMap, VecDeque};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Instant, SystemTime};

use serde_json::{Map, Value, json};

/// The number of output lines a failed step's `tail` keeps.
pub const TAIL_LINES: usize = 50;

/// A line longer than this is cut in the tail, so one huge line cannot fill the log.
const LINE_LIMIT: usize = 4096;

/// The nextest statuses that end a test as failed.
const FAILED_STATUSES: [&str; 9] = [
    "FAIL",
    "TIMEOUT",
    "SIGSEGV",
    "SIGABRT",
    "SIGKILL",
    "SIGTERM",
    "SIGBUS",
    "ABORT",
    "LEAK-FAIL",
];

static ACTIVE: AtomicBool = AtomicBool::new(false);
static STATE: Mutex<Option<State>> = Mutex::new(None);

fn state() -> MutexGuard<'static, Option<State>> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One open log.
struct State {
    file: File,
    counts: Counts,
    captures: BTreeMap<String, Capture>,
}

#[derive(Default)]
struct Counts {
    ok: u32,
    failed: u32,
    not_run: u32,
    held: u32,
    warn: u32,
}

/// What the runner saw of one step label: its run times, last exit code and output.
#[derive(Default)]
struct Capture {
    started: Option<(SystemTime, Instant)>,
    ended: Option<SystemTime>,
    exit_code: Option<i32>,
    nextest: bool,
    partial: Vec<u8>,
    lines: VecDeque<String>,
    failed_tests: Vec<String>,
}

impl Capture {
    fn push(&mut self, bytes: &[u8]) {
        self.partial.extend_from_slice(bytes);
        while let Some(end) = self.partial.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.partial.drain(..=end).collect();
            self.line(&line);
        }
        // A child that never ends a line cannot grow the buffer without bound.
        if self.partial.len() > LINE_LIMIT * 4 {
            let line = std::mem::take(&mut self.partial);
            self.line(&line);
        }
    }

    fn flush(&mut self) {
        if !self.partial.is_empty() {
            let line = std::mem::take(&mut self.partial);
            self.line(&line);
        }
    }

    fn line(&mut self, raw: &[u8]) {
        let text = strip_ansi(&String::from_utf8_lossy(raw));
        let text = text.trim_end_matches(['\n', '\r']);
        if self.nextest
            && let Some(test) = failed_test(text)
            && !self.failed_tests.contains(&test)
        {
            self.failed_tests.push(test);
        }
        let mut kept: String = text.chars().take(LINE_LIMIT).collect();
        if kept.len() < text.len() {
            kept.push_str(" [cut]");
        }
        self.lines.push_back(kept);
        while self.lines.len() > TAIL_LINES {
            self.lines.pop_front();
        }
    }
}

/// `text` without ANSI escape sequences (colors and cursor moves) or carriage-return redraws.
fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                chars.next();
                // Parameters and intermediates, then one final byte in `@`..=`~`.
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            } else {
                chars.next();
            }
        } else if c == '\r' {
            // A progress redraw: keep only what follows the last carriage return.
            out.clear();
        } else {
            out.push(c);
        }
    }
    out
}

/// The test a nextest status line reports as failed: `binary test` from
/// `        FAIL [   0.004s] binary test`, with an optional `(n/m)` counter before the name.
/// A `TRY n FAIL` retry line is not final and names nothing.
#[must_use]
pub fn failed_test(line: &str) -> Option<String> {
    let line = line.trim_start();
    let (status, rest) = line.split_once(' ')?;
    if !FAILED_STATUSES.contains(&status) {
        return None;
    }
    let rest = rest.trim_start().strip_prefix('[')?;
    let (_, rest) = rest.split_once(']')?;
    let mut rest = rest.trim_start();
    if let Some(counted) = rest.strip_prefix('(') {
        rest = counted.split_once(')')?.1.trim_start();
    }
    let name = rest.trim_end();
    (!name.is_empty() && name.contains(' ')).then(|| name.to_owned())
}

/// `time` in UTC as `YYYY-MM-DDTHH:MM:SSZ`.
fn rfc3339(time: SystemTime) -> String {
    let secs = time
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let date = gatekit::civil::date_of(secs);
    let part = |from: usize, to: usize| date.get(from..to).unwrap_or("00");
    let rest = secs % 86_400;
    format!(
        "{}-{}-{}T{:02}:{:02}:{:02}Z",
        part(0, 4),
        part(4, 6),
        part(6, 8),
        rest / 3_600,
        rest % 3_600 / 60,
        rest % 60
    )
}

/// Where the log of a run in `root` goes: `override_path` (relative to `root`) when set, else
/// `<target dir>/xtask/last-run.jsonl`, the target directory being `target_dir` (relative to
/// `root`) or `<root>/target`.
#[must_use]
pub fn path_for(root: &Path, override_path: Option<&str>, target_dir: Option<&str>) -> PathBuf {
    match (
        override_path.filter(|p| !p.is_empty()),
        target_dir.filter(|t| !t.is_empty()),
    ) {
        (Some(path), _) => root.join(path),
        (None, Some(target)) => root.join(target).join("xtask/last-run.jsonl"),
        (None, None) => root.join("target/xtask/last-run.jsonl"),
    }
}

fn write_line(file: &mut File, value: &Value) {
    // The log is a diagnostic: a write that fails must not fail the gate.
    drop(writeln!(file, "{value}").and_then(|()| file.flush()));
}

/// Opens the log for `command` (`check pr`, `check batch` or `precheck`) of the workspace at
/// `root`, writes its `run` header and prints `xtask: run log <path>` on stderr. The path is
/// `<PREFIX>_RUN_LOG` or `<target dir>/xtask/last-run.jsonl`, overwritten. A log that cannot be
/// created is named on stderr and the run goes on without one.
#[expect(
    clippy::print_stderr,
    reason = "the log path and its errors are part of the command's output"
)]
pub(crate) fn open(command: &str, root: &Path, args: &[String]) {
    let config = crate::config::active();
    let override_path = std::env::var(config.env("RUN_LOG")).ok();
    let target_dir = std::env::var("CARGO_TARGET_DIR").ok();
    let path = path_for(root, override_path.as_deref(), target_dir.as_deref());
    let base = args
        .iter()
        .position(|a| a == "--base")
        .and_then(|at| args.get(at + 1))
        .cloned()
        .or_else(|| (command != "check batch").then(|| config.repo.main.clone()));
    let head = crate::git::run(root, &["rev-parse", "HEAD"])
        .ok()
        .map(|h| h.trim().to_owned());
    let file = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| File::create(&path));
    let mut file = match file {
        Ok(file) => file,
        Err(error) => {
            eprintln!("xtask: run log {}: {error}", path.display());
            return;
        }
    };
    write_line(
        &mut file,
        &json!({
            "kind": "run",
            "command": command,
            "head": head,
            "base": base,
            "started_at": rfc3339(SystemTime::now()),
        }),
    );
    *state() = Some(State {
        file,
        counts: Counts::default(),
        captures: BTreeMap::new(),
    });
    ACTIVE.store(true, Ordering::SeqCst);
    eprintln!("xtask: run log {}", path.display());
}

thread_local! {
    /// Set while this thread writes output the log must not copy.
    static MUTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether a run log is open.
pub(crate) fn active() -> bool {
    ACTIVE.load(Ordering::Relaxed)
}

/// Runs `f` with this thread's step output kept out of the log: for text xtask prints that
/// repeats output the log already holds.
pub(crate) fn muted<T>(f: impl FnOnce() -> T) -> T {
    let was = MUTED.with(|m| m.replace(true));
    let result = f();
    MUTED.with(|m| m.set(was));
    result
}

fn with_capture(label: &str, f: impl FnOnce(&mut Capture)) {
    if !active() || MUTED.with(std::cell::Cell::get) {
        return;
    }
    if let Some(state) = state().as_mut() {
        f(state.captures.entry(label.to_owned()).or_default());
    }
}

/// The runner starts the process of step `label`; `nextest` says its output names tests.
pub(crate) fn started(label: &str, nextest: bool) {
    with_capture(label, |capture| {
        capture
            .started
            .get_or_insert_with(|| (SystemTime::now(), Instant::now()));
        capture.nextest |= nextest;
    });
}

/// Output of step `label`, on either stream.
pub(crate) fn output(label: &str, bytes: &[u8]) {
    with_capture(label, |capture| capture.push(bytes));
}

/// The process of step `label` ended with `exit_code` (`None` for a signal, a timeout or no
/// process).
pub(crate) fn ended(label: &str, exit_code: Option<i32>) {
    with_capture(label, |capture| {
        capture.ended = Some(SystemTime::now());
        capture.exit_code = exit_code;
    });
}

/// A writer that passes bytes to `inner` and copies them into step `label`'s capture.
pub(crate) struct Tee<'a> {
    pub(crate) label: &'a str,
    pub(crate) inner: &'a mut dyn Write,
}

impl Write for Tee<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let written = self.inner.write(buf)?;
        output(self.label, buf.get(..written).unwrap_or_default());
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// A step's verdict in the log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// The step passed.
    Ok,
    /// The step failed, or could not run at all.
    Fail,
    /// The plan skipped the step.
    Skipped,
    /// The step did not start.
    NotRun,
    /// The step is held (scope none).
    Held,
    /// The step ended without a verdict.
    Warn,
}

impl Verdict {
    const fn name(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Fail => "fail",
            Self::Skipped => "skipped",
            Self::NotRun => "not_run",
            Self::Held => "held",
            Self::Warn => "warn",
        }
    }
}

/// Writes the `step` line of `label`: its verdict, the seconds it took when it ran, and the
/// runner error when it could not run. A failed step carries the tail of its output and, for a
/// nextest step, the failed tests.
pub(crate) fn step(label: &str, verdict: Verdict, seconds: Option<f64>, error: Option<&str>) {
    if !ACTIVE.load(Ordering::Relaxed) {
        return;
    }
    let mut guard = state();
    let Some(state) = guard.as_mut() else {
        return;
    };
    let counts = &mut state.counts;
    match verdict {
        Verdict::Ok | Verdict::Skipped => counts.ok += 1,
        Verdict::Held => {
            counts.ok += 1;
            counts.held += 1;
        }
        Verdict::Fail => counts.failed += 1,
        Verdict::NotRun => counts.not_run += 1,
        Verdict::Warn => counts.warn += 1,
    }
    let mut line = Map::new();
    line.insert("kind".into(), "step".into());
    line.insert("label".into(), label.into());
    line.insert("result".into(), verdict.name().into());
    let capture = state.captures.remove(label);
    let started = capture
        .as_ref()
        .and_then(|c| c.started)
        .map(|(at, _)| rfc3339(at));
    let ended = capture.as_ref().and_then(|c| c.ended).map(rfc3339);
    line.insert("started_at".into(), started.into());
    line.insert("ended_at".into(), ended.into());
    let duration = seconds.or_else(|| {
        capture
            .as_ref()
            .and_then(|c| c.started)
            .map(|(_, at)| at.elapsed().as_secs_f64())
    });
    line.insert(
        "duration_s".into(),
        duration.map(|s| (s * 10.0).round() / 10.0).into(),
    );
    line.insert(
        "exit_code".into(),
        capture.as_ref().and_then(|c| c.exit_code).into(),
    );
    if let Some(error) = error {
        line.insert("error".into(), error.into());
    }
    if verdict == Verdict::Fail
        && let Some(mut capture) = capture
    {
        capture.flush();
        while capture.lines.back().is_some_and(|l| l.trim().is_empty()) {
            capture.lines.pop_back();
        }
        if !capture.lines.is_empty() {
            line.insert("tail".into(), Vec::from(capture.lines).into());
        }
        if capture.nextest {
            line.insert("failed_tests".into(), capture.failed_tests.into());
        }
    }
    write_line(&mut state.file, &Value::Object(line));
    drop(guard);
}

/// Writes the `result` line and closes the log: the step counts, the exit code (0 passed, 1
/// failed, 2 error) and, for an error, its message.
pub(crate) fn finish(result: &Result<u8, String>) {
    if !ACTIVE.swap(false, Ordering::SeqCst) {
        return;
    }
    let Some(mut state) = state().take() else {
        return;
    };
    let Counts {
        ok,
        failed,
        not_run,
        held,
        warn,
    } = state.counts;
    let mut line = json!({
        "kind": "result",
        "ok": ok,
        "failed": failed,
        "not_run": not_run,
        "held": held,
        "exit_code": result.as_ref().map_or(2, |code| *code),
    });
    if let Some(object) = line.as_object_mut() {
        if warn != 0 {
            object.insert("warn".into(), warn.into());
        }
        if let Err(error) = result {
            object.insert("error".into(), error.as_str().into());
        }
    }
    write_line(&mut state.file, &line);
}

#[cfg(test)]
mod tests {
    use super::strip_ansi;

    #[test]
    fn strip_ansi_drops_colors_and_redraws() {
        assert_eq!(strip_ansi("\u{1b}[31mFAIL\u{1b}[0m x"), "FAIL x");
        assert_eq!(strip_ansi("50%\r100% done"), "100% done");
    }
}
