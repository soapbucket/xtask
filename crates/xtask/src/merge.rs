//! `cargo xtask merge <pr> [--merge --subject <text>]`: the merge gate (D221). The train gate runs in
//! a fixed local gate worktree (local gate) or, with `<PREFIX>_TRAIN_BURST`, on an AWS host through
//! `burst.sh` (remote gate, #3120); either way the required status binds to the head, the merged tree,
//! the base tree and the log digest. Flow, env variables and exit codes are in `docs/testing.md`.
#![expect(clippy::missing_errors_doc, reason = "one-line setup errors")]

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

type R<T> = Result<T, String>;
type Out<'a> = &'a mut dyn Write;

const USAGE: &str = "usage: cargo xtask merge <pr> [--merge --subject <text>]";

/// Parses `<pr> [--merge --subject <text>]`: the PR number and, with `--merge`, the subject.
pub fn parse_args(args: &[String]) -> R<(u64, Option<String>)> {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    let (pr, sub) = match words.as_slice() {
        [p] => (*p, None),
        [p, "--merge", "--subject", s] if !s.is_empty() => (*p, Some((*s).to_owned())),
        _ => return Err(USAGE.to_owned()),
    };
    let digits = pr.bytes().all(|b| b.is_ascii_digit());
    Ok((pr.parse().ok().filter(|_| digits).ok_or(USAGE)?, sub))
}

/// Result of merging the head into the base tip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Build {
    /// Clean; the merged tree's object id.
    Clean(String),
    /// These files conflict.
    Conflict(Vec<String>),
}

/// Validated gate verdict, log path and SHA-256 digest of that log.
pub type Gate = (bool, String, String);

/// The verified green batch a merging train reuses for its first group (#6063): the batch log,
/// its SHA-256 digest and the labels of the batch plan's `run` steps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchLog {
    /// Path of the `check batch` log.
    pub path: String,
    /// Lowercase hex SHA-256 of the log's bytes.
    pub digest: String,
    /// Labels of the batch plan's `run` steps.
    pub covered: std::collections::BTreeSet<String>,
}

/// The private flag of the worker that runs the train's batch remainder in the locked group
/// checkout (#6063): `merge --batch-remainder <base> <covered labels file>`.
const REMAINDER_FLAG: &str = "--batch-remainder";

/// A completed speculative slot, including its own gate evidence.
#[derive(Debug)]
pub struct SlotEnd {
    /// Process exit code; 75 means no remote run and 76 means a lost result.
    pub code: i32,
    /// Verdict, log path and digest, including refusal of held steps hiding code changes.
    pub gate: Gate,
    /// This slot's `JUnit` report, when present.
    pub junit: Option<String>,
}

fn field(line: &str, k: &str) -> Option<u32> {
    line.split(' ')
        .find_map(|w| w.strip_prefix(k)?.parse().ok())
}

fn check_result_line(log: &str) -> Option<&str> {
    let tag = "check-result: ";
    let progress = [
        "Finished ",
        "Running ",
        "Doc-tests ",
        "Compiling ",
        "Checking ",
    ];
    let mut lines = log.lines().rev();
    let line = lines.find(|line| {
        let text = line.trim_start();
        !text.is_empty() && !progress.iter().any(|prefix| text.starts_with(prefix))
    })?;
    (line.starts_with(tag)
        && line.matches(tag).count() == 1
        && !lines.any(|earlier| earlier.starts_with(tag)))
    .then_some(line)
}

/// True when the gate exited 0 and its only column-zero `check-result:` line has `failed=0`,
/// `not_run=0` and `ok` at least 1. Only blank lines and Cargo progress may follow the result.
#[must_use]
pub fn is_green(code: i32, log: &str) -> bool {
    code == 0
        && check_result_line(log).is_some_and(|line| {
            field(line, "failed=") == Some(0)
                && field(line, "not_run=") == Some(0)
                && field(line, "ok=") > Some(0)
        })
}

/// True when the log's column-zero `check-result:` line reports held steps and `changed` (one path
/// per line) touches `crates/`, `Cargo.toml` or `Cargo.lock`: the scope held back a step that the
/// change needed, so the gate's green cannot be trusted (#2013).
#[must_use]
pub fn held_hides_code(log: &str, changed: &str) -> bool {
    check_result_line(log).and_then(|line| field(line, "held=")) > Some(0)
        && changed.lines().any(code_path)
}

pub(crate) fn code_path(path: &str) -> bool {
    path.starts_with("crates/") || path == "Cargo.toml" || path == "Cargo.lock"
}

/// Appends the refusal reason to the gate log, so the log a reader opens names it. The line
/// follows `check-result:`, so `is_green` reads the log as red too.
pub fn note_held_refusal(log: &Path) -> R<()> {
    let note = "refused: held steps hide a code change (crates/, Cargo.toml or Cargo.lock)";
    let at = |e: std::io::Error| format!("{}: {e}", log.display());
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(log)
        .map_err(at)?;
    file.write_all(format!("{note}\n").as_bytes()).map_err(at)
}

/// Where git, gh and the gate run; tests use a stub. `gh` lines hold `{repo}`.
pub trait Host {
    /// Head SHA and base branch of the pull request.
    fn pr(&mut self, pr: u64) -> R<(String, String)>;
    /// Fetches and returns the current tip of the base branch on the remote.
    fn base_tip(&mut self, base_ref: &str) -> R<String>;
    /// Merges `head` into `base_tip` in a scratch worktree.
    fn build(&mut self, pr: u64, head: &str, base_tip: &str) -> R<Build>;
    /// Checks the merge tree without changing a worktree or running a gate on the system host.
    /// Test hosts can use their scripted build result.
    fn check_build(&mut self, pr: u64, head: &str, base_tip: &str) -> R<Build> {
        self.build(pr, head, base_tip)
    }
    /// Runs `cargo xtask check pr --train --base <base_tip>` on the merged tree.
    fn gate(&mut self, pr: u64, head: &str, base_tip: &str) -> R<Gate>;
    /// The commit `members` first parents below the queue's checked batch commit, the main
    /// commit its one-parent build started from (#6063). The default cannot tell, so the train
    /// gates.
    fn checked_base(&mut self, _commit: &str, _members: usize) -> R<String> {
        Err("checked batch base unsupported".into())
    }
    /// Runs, in the merged tree's checkout, the `check pr --train --base <base_tip>` steps outside
    /// the batch's coverage (#6063). `None` when no step remained and nothing ran; otherwise the
    /// verdict, log and digest of a log that names the batch log and its digest.
    fn batch_remainder(
        &mut self,
        _pr: u64,
        _head: &str,
        _base_tip: &str,
        _batch: &BatchLog,
    ) -> R<Option<Gate>> {
        Err("batch remainder unsupported".into())
    }
    /// Starts a remote gate for a prepared prefix in an independently owned slot.
    /// `base` is the prefix's base commit; `records` identifies its entry trees.
    fn slot_start(
        &mut self,
        _slot: usize,
        _pr: u64,
        _head: &str,
        _commit: &str,
        _base: &str,
        _records: &str,
    ) -> R<()> {
        Err("train slots unsupported".into())
    }
    /// Polls a slot without blocking; its verdict covers that slot's exact prefix.
    fn slot_poll(&mut self, _slot: usize) -> R<Option<SlotEnd>> {
        Err("train slots unsupported".into())
    }
    /// Reaps and waits for a slot before reuse, including an already completed slot.
    fn slot_cancel(&mut self, _slot: usize) -> R<()> {
        Err("train slots unsupported".into())
    }
    /// The text of the gate worktree's `pr` `JUnit` report, `None` when it does not exist.
    /// Called after each gate, before the next one starts; an existing unreadable report is an
    /// error so a lost flake is visible without changing the gate's result.
    fn gate_junit(&mut self) -> R<Option<String>>;
    /// A warning left by the last [`Host::gate_junit`] (taken once), printed with the flake lines.
    fn gate_junit_warning(&mut self) -> Option<String> {
        None
    }
    /// Paths in the merged scratch HEAD diff against the gate's base tip, one per line.
    fn changed_paths(&mut self, base_tip: &str) -> R<String>;
    /// Creates a synthetic commit without touching a worktree.
    fn commit_tree(&mut self, _tree: &str, _parents: &[&str]) -> R<String> {
        Err("train commits unsupported".into())
    }
    /// Prepares the serial or fallback scratch worktree to gate this commit.
    fn checkout_gate(&mut self, _commit: &str) -> R<()> {
        Ok(())
    }
    /// Whether the PR changes the merge command itself.
    fn changes_merge(&mut self, _pr: u64) -> R<bool> {
        Err("train file inspection unsupported".into())
    }
    /// Head branch in this repository, when known; fork branches have no upstream identity.
    fn head_branch(&mut self, _pr: u64) -> R<Option<String>> {
        Ok(None)
    }
    /// Retargets every open child of this PR to the destination branch.
    fn retarget_children(&mut self, _pr: u64, _base: &str) -> R<()> {
        Err("train retargeting unsupported".into())
    }
    /// Fetches a destination branch and reads its tree, or reads an already pinned local commit.
    fn main_tree(&mut self, _base: &str) -> R<String> {
        Err("train tree inspection unsupported".into())
    }
    /// Records the next gate's entry trees in its log header and the subjects companion file.
    fn train_trees(&mut self, _records: &str) -> R<()> {
        Ok(())
    }
    /// The head's latest `required` status as `(state, description)`, `None` when it has none.
    /// The default reads none, so a host that cannot read statuses always gates.
    fn required_status(&mut self, _head: &str) -> R<Option<(String, String)>> {
        Ok(None)
    }
    /// Runs `gh <line>` with `last` as one more argument when it is not empty.
    fn gh(&mut self, line: &str, last: &str) -> R<()>;
    /// Waits `wait` between two tries of a `gh` call; tests record it instead of sleeping.
    #[expect(
        clippy::disallowed_methods,
        reason = "the driver is a synchronous process and waits between two tries of one gh call"
    )]
    fn sleep(&mut self, wait: std::time::Duration) {
        std::thread::sleep(wait);
    }
    /// True when pull request `pr` is merged and its head was `head`. The default reads as not
    /// merged, so a host that cannot tell retries the call.
    fn merged_at(&mut self, _pr: u64, _head: &str) -> R<bool> {
        Ok(false)
    }
    /// Only with `--heavy`, which the factory train omits (#3343). Runs `cargo xtask check heavy` in the gate worktree with the gate's target, on the tip of
    /// `base` after the train's merges, resetting the worktree to the tip first when its tree
    /// differs.
    fn heavy(&mut self, _base: &str) -> R<Gate> {
        Err("train heavy tier unsupported".into())
    }
    /// Collects stale worktrees once, after a train that landed at least one merge. The default
    /// does nothing; the real host runs `worktree gc --apply` from the clean main checkout, so
    /// the collector's current-worktree and live-lease guards protect the caller. It returns the
    /// collector's transcript.
    ///
    /// # Errors
    ///
    /// Returns a message when the collector fails; the train prints a warning and still exits
    /// with its own code.
    fn worktree_gc(&mut self) -> R<String> {
        Ok(String::new())
    }
}

/// One flake line per test that failed then passed in the gate's `JUnit` report, once each, in
/// report order (#3119). Free text in the gate log cannot forge one. An unreadable report gives
/// one warning line; none of these lines changes the gate's result.
pub(crate) fn flake_report(report: R<Option<String>>) -> Vec<String> {
    match report {
        Ok(Some(xml)) => {
            let mut seen = std::collections::BTreeSet::new();
            crate::test_budget::junit_flakes(&xml)
                .into_iter()
                .filter(|case| seen.insert(case.clone()))
                .map(|(binary, name)| crate::test_budget::flake_line(&binary, &name))
                .collect()
        }
        Ok(None) => Vec::new(),
        Err(e) => vec![format!(
            "warn: gate junit unreadable, flake lines not read: {e}"
        )],
    }
}

/// The `advisory:` lines of a failed gate's log, in order (#12): each advisory finding or refresh
/// failure of the dependency advisory step, repeated in the refusal. A missing log gives none;
/// another read error gives one warning line.
pub(crate) fn advisory_report(log: &str) -> Vec<String> {
    #[expect(
        clippy::disallowed_methods,
        reason = "synchronous merge driver reads one local gate log after the gate ended"
    )]
    let read = std::fs::read(log);
    match read {
        Ok(bytes) => String::from_utf8_lossy(&bytes)
            .lines()
            .filter(|line| line.starts_with(crate::check::ADVISORY_PREFIX))
            .map(str::to_owned)
            .collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => vec![format!(
            "warn: gate log {log} unreadable, advisory lines not read: {e}"
        )],
    }
}

/// Runs the host's gate and refuses held steps hiding code in its merged diff.
/// Whether `<PREFIX>_TRAIN_GATE` forces the local gate: `local` (any case, trimmed) does,
/// `remote`, empty or unset does not, and anything else is refused.
pub(crate) fn gate_forced_local(value: Option<&std::ffi::OsStr>) -> R<bool> {
    let Some(value) = value else {
        return Ok(false);
    };
    match value.to_str().map(str::trim) {
        Some(v) if v.eq_ignore_ascii_case("local") => Ok(true),
        Some(v) if v.eq_ignore_ascii_case("remote") || v.is_empty() => Ok(false),
        _ => Err(format!(
            "{} must be local or remote, got {:?}",
            crate::config::env("TRAIN_GATE"),
            value.to_string_lossy()
        )),
    }
}

pub(crate) fn checked_gate(host: &mut dyn Host, pr: u64, head: &str, base_tip: &str) -> R<Gate> {
    let gate = host.gate(pr, head, base_tip)?;
    check_gate_paths(gate, || host.changed_paths(base_tip))
}

/// Runs the host's batch remainder and, when steps ran, refuses held steps hiding code in its
/// merged diff, as [`checked_gate`] does (#6063).
pub(crate) fn checked_remainder(
    host: &mut dyn Host,
    pr: u64,
    head: &str,
    base_tip: &str,
    batch: &BatchLog,
) -> R<Option<Gate>> {
    match host.batch_remainder(pr, head, base_tip, batch)? {
        Some(gate) => check_gate_paths(gate, || host.changed_paths(base_tip)).map(Some),
        None => Ok(None),
    }
}

/// True when a remainder worker exited 0 and its last line is [`crate::check::BATCH_REMAINDER_NONE`]
/// with no `check-result:` line: no step remained and nothing ran.
#[must_use]
pub fn remainder_ran_nothing(code: i32, log: &str) -> bool {
    code == 0
        && !log.lines().any(|line| line.starts_with("check-result: "))
        && log.lines().rev().find(|line| !line.trim().is_empty())
            == Some(crate::check::BATCH_REMAINDER_NONE)
}

fn check_gate_paths(gate: Gate, changed_paths: impl FnOnce() -> R<String>) -> R<Gate> {
    if !gate.0 {
        return Ok(gate);
    }
    let names = changed_paths()?;
    if !names.lines().any(code_path) {
        return Ok(gate);
    }
    let (green, path, sum) = gate;
    let log = Path::new(&path);
    let text = std::fs::read_to_string(log).map_err(|e| e.to_string())?;
    let hidden = held_hides_code(&text, &names);
    if hidden {
        // The digest in the posted status must name the file as it now reads.
        note_held_refusal(log)?;
        let sum = ok(Path::new("."), "shasum -a 256", &path)?;
        let sum = sum.split(' ').next().unwrap_or_default().to_owned();
        return Ok((false, path, sum));
    }
    Ok((green, path, sum))
}

/// The files API lists at most this many files; a full list may be truncated.
pub const FILES_API_LIMIT: usize = 3000;

/// Whether the file list of PR `pr` (one name per line) touches the merge command itself.
/// A list at the API limit is refused rather than trusted.
pub fn touches_merge(pr: u64, files: &str) -> R<bool> {
    if files.lines().count() >= FILES_API_LIMIT {
        return Err(format!(
            "PR {pr} lists {FILES_API_LIMIT} files, the files API limit; the list may be truncated, so the train refuses it"
        ));
    }
    Ok(files.lines().any(|f| {
        matches!(
            f,
            "crates/xtask/src/merge.rs"
                | "crates/xtask/src/merge_train.rs"
                | "crates/xtask/src/merge_queue.rs"
                | "crates/xtask/src/merge_spec.rs"
        )
    }))
}

/// Waits before retries 1 to 4 of a `gh` call, so a call gets 5 tries (#3286).
const RETRY_WAITS: [u64; 4] = [2, 4, 8, 16];

/// True when a `gh` error text is a transient network or server fault worth another try: a
/// TLS, connect or i/o timeout, a reset or refused connection, an HTTP 5xx, or a secondary rate
/// limit. Any other error, including every other 4xx, is final.
#[must_use]
pub(crate) fn transient(error: &str) -> bool {
    let text = error.to_ascii_lowercase();
    let words = [
        "tls handshake timeout",
        "i/o timeout",
        "connection reset",
        "connection refused",
        "secondary rate limit",
    ];
    let server = text.match_indices("http 5").any(|(at, _)| {
        let code = text.get(at + 5..at + 8).unwrap_or_default();
        code.len() == 3 && code.bytes().all(|b| b.is_ascii_digit())
    });
    server || words.iter().any(|w| text.contains(w))
}

/// Runs a `gh` call, retrying transient errors up to 5 tries in all with waits of 2, 4, 8 and
/// 16 seconds, then returns the last error. With `merge` (a PR number and its head), the PR is
/// read after each transient error, and a PR already merged at that head counts as success
/// because the call may have landed before the connection failed. A failed read is no proof,
/// so the call is retried.
pub(crate) fn gh_retry(
    host: &mut dyn Host,
    line: &str,
    last: &str,
    merge: Option<(u64, &str)>,
    say: &mut dyn FnMut(String),
) -> R<()> {
    let mut tries = 0;
    loop {
        let error = match host.gh(line, last) {
            Err(error) if transient(&error) => error,
            other => return other,
        };
        if let Some((pr, head)) = merge
            && host.merged_at(pr, head).unwrap_or(false)
        {
            say(format!("#{pr} is merged at {head:.12} after: {error}"));
            return Ok(());
        }
        let Some(secs) = RETRY_WAITS.get(tries) else {
            return Err(error);
        };
        tries += 1;
        say(format!("retry {tries} of 4 in {secs} s after: {error}"));
        host.sleep(std::time::Duration::from_secs(*secs));
    }
}

enum GateRoute {
    Light,
    Remote {
        needs_x86: bool,
        class_warning: String,
    },
}

/// Uses the same merged diff and SIMD predicate as the PR planner. A SIMD step can
/// require a remote gate even when the diff selects no crate.
fn merge_gate_route(dir: &Path, base_tip: &str) -> R<GateRoute> {
    use crate::check::Runner as _;

    let mut runner = crate::check::SystemRunner {
        root: dir.to_path_buf(),
    };
    let changed = runner.changed(base_tip)?;
    if crate::check::simd_changed(&mut runner, &changed)? {
        return Ok(GateRoute::Remote {
            needs_x86: true,
            class_warning: String::new(),
        });
    }
    // A graph or reader scan error keeps the remote gate. Unread root manifests also keep
    // the full tier.
    let class = (|| {
        let graph = runner.graph()?;
        let readers = crate::check::scan_doc_readers(dir, &graph)?.without_dynamic();
        let cargo = crate::check::CargoInputs::Unread;
        Ok::<_, String>(crate::check::tier_for(&changed, &graph, &readers, &cargo).tier)
    })();
    if class == Ok(crate::check::Tier::Light) {
        return Ok(GateRoute::Light);
    }
    Ok(GateRoute::Remote {
        needs_x86: false,
        class_warning: class
            .err()
            .map_or_default(|e| format!("gate: class unread ({e})\n")),
    })
}

/// Gates PR `pr`, posts the status and, with a `subject`, merges: 0 green, 1 conflict or red. A
/// `success` `required` status on the head bound to this merged tree and base tree is reused
/// instead of gating again (D374).
pub fn run_merge(pr: u64, subject: Option<&str>, host: &mut dyn Host, out: Out<'_>) -> R<u8> {
    let mut say = |text: String| drop(writeln!(out, "{text}"));
    let sha = |s: &str| s.len() == 40 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    let (head, base_ref) = host.pr(pr)?;
    let mut attempts = 0;
    while attempts < 2 {
        attempts += 1;
        let base_tip = host.base_tip(&base_ref)?;
        if !sha(&head) || !sha(&base_tip) {
            return Err(format!("not a 40-hex SHA: head {head} or base {base_tip}"));
        }
        let tree = match host.build(pr, &head, &base_tip)? {
            Build::Clean(tree) => tree,
            Build::Conflict(files) => {
                say(format!("conflict with {base_ref}: {}", files.join(" ")));
                return Ok(1);
            }
        };
        let base_tree = host.main_tree(&base_tip)?;
        let bound = format!("train:{tree:.12},basetree:{base_tree:.12},");
        let reused = match host.required_status(&head) {
            Ok(Some((state, note))) if state == "success" && note.starts_with(&bound) => Some(note),
            Ok(_) => None,
            Err(e) => {
                say(format!("required: status unread ({e}); gating"));
                None
            }
        };
        let green = if let Some(note) = reused {
            say(format!("required: reused {note}"));
            true
        } else {
            let (green, log, sum) = checked_gate(host, pr, &head, &base_tip)?;
            let state = if green { "success" } else { "failure" };
            let note = format!("{bound}log:sha256:{sum}");
            let api =
                format!("api repos/{{repo}}/statuses/{head} -f context=required -f state={state}");
            let post = format!("{api} -f description={note}");
            gh_retry(host, &post, "", None, &mut say)?;
            say(format!("log: {log}\nrequired: {state} on {head:.12}"));
            if !green {
                for line in advisory_report(&log) {
                    say(line);
                }
            }
            for line in flake_report(host.gate_junit()) {
                say(line);
            }
            if let Some(warning) = host.gate_junit_warning() {
                say(warning);
            }
            green
        };
        let Some(subject) = subject.filter(|_| green) else {
            return Ok(u8::from(!green));
        };
        let tip = host.base_tip(&base_ref)?;
        if host.main_tree(&tip)? == base_tree {
            if tip != base_tip && host.check_build(pr, &head, &tip)? != Build::Clean(tree.clone()) {
                continue;
            }
            let flags = "--squash --delete-branch --match-head-commit";
            let merge = format!("pr merge {pr} -R {{repo}} {flags} {head} --subject");
            gh_retry(host, &merge, subject, Some((pr, &head)), &mut say)?;
            say(format!("merged #{pr}"));
            let actual = host.main_tree(&base_ref)?;
            if actual != tree {
                say(format!(
                    "main tree: {actual}; train tree: {tree}\ntree mismatch; stopping"
                ));
                return Ok(1);
            }
            return Ok(0);
        }
    }
    say("base moved again; not merged".to_owned());
    Ok(1)
}

/// Removes worktree `.1` of repository `.0` on drop, also on failure; a kill is swept later.
#[derive(Debug)]
pub struct Scratch(pub PathBuf, pub PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        if ok(
            &self.0,
            "git worktree remove --force --",
            &self.1.display().to_string(),
        )
        .is_err()
        {
            drop(std::fs::remove_dir_all(&self.1));
        }
        drop(ok(&self.0, "git worktree prune", ""));
    }
}

/// The fixed gate worktree of one merge driver, held through an OS lock on `<dir>.lock`.
/// Dropping it kills any process still running in the worktree, then releases the lock,
/// and keeps the worktree and its `target/` for the next gate, so Cargo rebuilds only what the
/// new tree changed (#2711). The OS releases the lock when the driver dies, however it dies.
#[derive(Debug)]
pub struct Reused {
    dir: PathBuf,
    /// Held for the guard's life; closing it (drop or process death) releases the lock.
    _lock: std::fs::File,
    /// Processes of a dead gate that the takeover killed in `dir`.
    killed: usize,
}

impl Reused {
    /// The worktree directory, `xtask-gate-<id>`.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// How many leftover processes of a dead gate the takeover killed.
    #[must_use]
    pub fn killed(&self) -> usize {
        self.killed
    }
}

impl Drop for Reused {
    fn drop(&mut self) {
        // A gate this guard started and never reaped (a panic mid-gate) must not outlive it.
        drop(reap_registered(&self.dir, END_GRACE));
    }
}

/// Deadline for the `git rev-parse` that names the gate directory.
const GIT_COMMON_DIR_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);

/// Runs `command` to completion, or kills it and returns a timeout error after `deadline`.
#[expect(
    clippy::disallowed_methods,
    reason = "a synchronous driver polling a child process, not a Tokio worker"
)]
fn git_output_within(
    command: &mut Command,
    deadline: std::time::Duration,
) -> std::io::Result<std::process::Output> {
    use std::process::Stdio;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let start = std::time::Instant::now();
    while child.try_wait()?.is_none() {
        if start.elapsed() >= deadline {
            drop(child.kill());
            drop(child.wait());
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("git did not exit within {} s", deadline.as_secs()),
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    child.wait_with_output()
}

/// Resolves the absolute git common directory of `root` with
/// `git rev-parse --path-format=absolute --git-common-dir`, so `GIT_DIR` and `GIT_COMMON_DIR`
/// overrides apply (`--path-format` needs git 2.31 or later; an older git takes the warning
/// path). The call is killed after [`GIT_COMMON_DIR_DEADLINE`]. Git discovers parents, so a
/// non-repository directory nested inside a checkout resolves to that checkout's common dir and
/// shares its gate. `None` outside a git checkout;
/// a checkout whose git call fails prints a warning, because the caller then falls back to the
/// per-worktree path and a cold gate.
#[expect(
    clippy::print_stderr,
    reason = "the cold-gate fallback must be visible to the operator"
)]
fn git_common_dir(root: &Path) -> Option<PathBuf> {
    let out = git_output_within(
        Command::new("git").current_dir(root).args([
            "rev-parse",
            "--path-format=absolute",
            "--git-common-dir",
        ]),
        GIT_COMMON_DIR_DEADLINE,
    );
    let failure = match out {
        Ok(out) if out.status.success() => {
            let text = String::from_utf8_lossy(&out.stdout);
            let dir = PathBuf::from(text.trim());
            return dir.canonicalize().ok().or(Some(dir));
        }
        Ok(out) => String::from_utf8_lossy(&out.stderr).trim().to_owned(),
        Err(e) => e.to_string(),
    };
    if root.join(".git").exists() {
        eprintln!(
            "xtask: gate worktree: git common dir of {} unreadable ({failure}); \
             using a per-checkout gate directory, so the build starts cold",
            root.display()
        );
    }
    None
}

/// The fixed gate worktree for the repository of `root` under `work`: `xtask-gate-<id>`, where
/// `id` is a 64-bit FNV-1a hash of the canonical git common directory (or canonical `root`
/// outside a repository), so linked worktrees of the same repository share one warm gate worktree.
#[must_use]
pub fn gate_dir(root: &Path, work: &Path) -> PathBuf {
    let path = git_common_dir(root)
        .unwrap_or_else(|| root.canonicalize().unwrap_or_else(|_| root.to_path_buf()));
    let id = path
        .as_os_str()
        .as_encoded_bytes()
        .iter()
        .fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
            (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)
        });
    work.join(format!("xtask-gate-{id:016x}"))
}

/// Takes the OS lock on `<dir>.lock` (`File::try_lock`): `None` while another open of it holds
/// the lock, in this process or another. The holder writes its PID there for the cold line of a
/// gate that finds it held. A taker first kills every process a dead driver's gate left running
/// in `dir` (#2711), so no orphan runs under the next checkout.
pub fn lock_gate(dir: &Path) -> R<Option<Reused>> {
    use std::os::unix::fs::MetadataExt as _;
    let lock = dir.with_extension("lock");
    let at = |e: std::io::Error| format!("{}: {e}", lock.display());
    if let Some(parent) = lock.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    // A cleanup pass may unlink the lock file between our open and our lock; the lock then sits on an
    // inode no later opener sees, so a lock counts only when its file is still the one at the
    // path (the standard lock-file pattern). One retry covers a cleanup pass; more is a loop.
    for _ in 0..3 {
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock)
            .map_err(at)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
            Err(std::fs::TryLockError::Error(e)) => return Err(at(e)),
        }
        let same = match (file.metadata(), std::fs::metadata(&lock)) {
            (Ok(held), Ok(path)) => held.dev() == path.dev() && held.ino() == path.ino(),
            _ => false,
        };
        if !same {
            continue;
        }
        file.set_len(0).map_err(at)?;
        file.write_all(std::process::id().to_string().as_bytes())
            .map_err(at)?;
        let killed = reap_registered(dir, TAKEOVER_GRACE)?;
        return Ok(Some(Reused {
            dir: dir.to_path_buf(),
            _lock: file,
            killed,
        }));
    }
    Err(format!(
        "{}: unlinked while locking, three times",
        lock.display()
    ))
}

/// The PID the holder of `<dir>.lock` wrote, for the cold line; empty when unreadable.
#[must_use]
pub fn lock_holder(dir: &Path) -> String {
    std::fs::read_to_string(dir.with_extension("lock")).map_or_default(|pid| pid.trim().to_owned())
}

/// How long a takeover waits after SIGTERM before SIGKILL: nextest forwards SIGTERM to every
/// test and reaps it, which needs a few seconds under load.
pub const TAKEOVER_GRACE: std::time::Duration = std::time::Duration::from_secs(15);

/// The same wait after a gate has exited normally; what is still there is a leftover.
pub const END_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// The environment variable the gate's processes carry: `<PREFIX>_GATE=<worktree>`.
#[must_use]
pub fn gate_var() -> String {
    crate::config::env("GATE")
}

/// The processes a gate started in `dir`, and only those: a process whose environment holds the
/// exact token `<PREFIX>_GATE=<dir>` (cargo, nextest, rustc and the tests inherit it), or whose
/// executable lies under `<dir>/target/` (a test binary or demo server that cleared its
/// environment). A shell whose `PWD` is in `dir`, an editor with a file argument, the sccache
/// server (shared by every gate) and every ancestor of this process never match.
fn processes_in(dir: &Path) -> Vec<u32> {
    let listing = ok(Path::new("/"), "ps -A -ww -E -o pid=,ppid=,command=", "")
        .or_else(|_| ok(Path::new("/"), "ps -A -ww e -o pid=,ppid=,command=", ""))
        .unwrap_or_default();
    let marker = format!("{}={}", gate_var(), dir.display());
    let under = format!("{}/target/", dir.display());
    let rows: Vec<(u32, u32, &str)> = listing
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let pid = words.next()?.parse().ok()?;
            let ppid = words.next()?.parse().ok()?;
            Some((pid, ppid, line))
        })
        .collect();
    let mut spared = std::collections::BTreeSet::from([std::process::id()]);
    let mut at = std::process::id();
    while let Some(&(_, ppid, _)) = rows.iter().find(|(pid, ..)| *pid == at) {
        if ppid <= 1 || !spared.insert(ppid) {
            break;
        }
        at = ppid;
    }
    let me = std::process::id();
    rows.into_iter()
        // Our own `ps` and `kill` carry the gate's environment when we run inside one.
        .filter(|(pid, ppid, line)| {
            let exe = line.split_whitespace().nth(2).unwrap_or_default();
            let tool = matches!(exe.rsplit('/').next(), Some("ps" | "kill"));
            !spared.contains(pid) && (!tool || *ppid != me)
        })
        .filter(|(.., line)| {
            let mut words = line.split_whitespace().skip(2);
            let exe = words.next().unwrap_or_default();
            let sccache = exe.rsplit('/').next() == Some("sccache");
            !sccache && (exe.starts_with(&under) || words.any(|word| word == marker))
        })
        .map(|(pid, ..)| pid)
        .collect()
}

/// The file a running gate leaves at `<dir>.gate`, so a takeover, a guard or a cleanup pass scans for
/// leftovers only when a gate may have left some.
fn marker(dir: &Path) -> PathBuf {
    dir.with_extension("gate")
}

/// [`reap_dir`] only when a gate registered itself in `dir` and did not finish (no `ps` scan
/// otherwise); removes the registration.
pub fn reap_registered(dir: &Path, grace: std::time::Duration) -> R<usize> {
    let file = marker(dir);
    if !file.exists() {
        return Ok(0);
    }
    let killed = reap_dir(dir, grace)?;
    drop(std::fs::remove_file(&file));
    Ok(killed)
}

/// Kills every process a gate started in `dir` (see `processes_in`), whatever
/// its process group (nextest puts each test in its own): SIGTERM first, so nextest stops and
/// reaps its tests, then SIGKILL after `grace`, repeated until none is left, at most 10 s more.
/// Returns how many distinct processes it found.
#[expect(
    clippy::disallowed_methods,
    reason = "the synchronous merge driver polls dying processes"
)]
pub fn reap_dir(dir: &Path, grace: std::time::Duration) -> R<usize> {
    let mut seen = std::collections::BTreeSet::new();
    let mut found = processes_in(dir);
    if found.is_empty() {
        return Ok(0);
    }
    let signal = |name: &str, pids: &[u32]| {
        for pid in pids {
            drop(sh(Path::new("/"), &format!("kill -{name} {pid}"), ""));
        }
    };
    seen.extend(found.iter().copied());
    signal("TERM", &found);
    let step = std::time::Duration::from_millis(100);
    let mut waited = std::time::Duration::ZERO;
    while waited < grace && !found.is_empty() {
        std::thread::sleep(step);
        waited += step;
        found = processes_in(dir);
    }
    let mut killing = std::time::Duration::ZERO;
    while !found.is_empty() {
        if killing >= std::time::Duration::from_secs(10) {
            return Err(format!(
                "processes {found:?} in {} are alive 10 s after SIGKILL",
                dir.display()
            ));
        }
        seen.extend(found.iter().copied());
        signal("KILL", &found);
        std::thread::sleep(step);
        killing += step;
        found = processes_in(dir);
    }
    Ok(seen.len())
}

/// How a gate got its worktree; the gate log and stderr say which (#2711).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Warmth {
    /// The driver's worktree, checked out at the new commit with its `target/` kept.
    Reused,
    /// The driver's worktree, added for the first time.
    Added,
    /// The driver's worktree, removed and added again for the reason given; `target/` kept.
    Rebuilt(String),
}

/// Entries of a reused `target/` that are build caches and stay between gates. Everything else
/// there (nextest reports and store, `tmp`, `xtask` state, files tests leave) is one gate's
/// output and is removed before the next gate, so no test reads the last PR's leftovers.
pub const TARGET_CACHES: &[&str] = &[
    "CACHEDIR.TAG",
    ".rustc_info.json",
    "debug",
    "release",
    "doc",
    "demo",
    "experiments",
];

/// The default cap on a reused `target/`, in GiB; `<PREFIX>_GATE_TARGET_CAP_GIB` overrides it.
pub const TARGET_CAP_GIB: u64 = 40;

/// Removes from `dir/target` every entry that is not in [`TARGET_CACHES`], and the whole
/// directory when it is over `cap_gib` (a reason is returned then).
pub fn tidy_target(dir: &Path, cap_gib: u64) -> R<Option<String>> {
    let target = dir.join("target");
    let Ok(entries) = std::fs::read_dir(&target) else {
        return Ok(None);
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if TARGET_CACHES.iter().any(|keep| name == *keep) {
            continue;
        }
        let path = entry.path();
        let gone = if path.is_dir() && !path.is_symlink() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        gone.map_err(|e| format!("{}: {e}", path.display()))?;
    }
    let du = ok(dir, "du -sk target", "")?;
    let kib: u64 = du
        .split_whitespace()
        .next()
        .and_then(|k| k.parse().ok())
        .unwrap_or(0);
    let gib = kib / (1024 * 1024);
    if gib < cap_gib {
        return Ok(None);
    }
    std::fs::remove_dir_all(&target).map_err(|e| format!("{}: {e}", target.display()))?;
    Ok(Some(format!(
        "target was {gib} GiB, over the {cap_gib} GiB cap; removed"
    )))
}

/// The reused-target cap: `<PREFIX>_GATE_TARGET_CAP_GIB` when a positive whole number, else
/// [`TARGET_CAP_GIB`].
#[must_use]
pub fn target_cap_gib() -> u64 {
    std::env::var(crate::config::env("GATE_TARGET_CAP_GIB"))
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&gib| gib > 0)
        .unwrap_or(TARGET_CAP_GIB)
}

/// Checks out `commit` in the reused worktree `dir` of `root`, or adds the worktree when `dir`
/// is missing or not one of `root`'s worktrees. Every file git rewrites gets a new mtime, later
/// than any build in `dir/target`, so Cargo rebuilds exactly the crates whose sources changed;
/// `git clean` removes untracked and ignored files except the target directory. When the
/// checkout or the clean fails, the worktree is removed and added again with `target/` moved
/// aside and back, so a broken tree never blocks later gates and never costs the warm build.
pub fn reuse_worktree(root: &Path, dir: &Path, commit: &str, checkout: bool) -> R<Warmth> {
    let common = "git rev-parse --path-format=absolute --git-common-dir";
    let ours = dir.join(".git").is_file()
        && matches!((ok(dir, common, ""), ok(root, common, "")), (Ok(a), Ok(b)) if a == b);
    let reason = if ours {
        let line = format!("git checkout -q -f --detach {commit}");
        // The train skips the checkout, but a stale `index.lock` must still send it down the
        // rebuild path (its later `git reset --hard` would fail on it): `update-index` takes the
        // index lock and changes nothing.
        let checked = if checkout {
            ok(dir, &line, "")
        } else {
            ok(dir, "git update-index -q --refresh", "")
        };
        match checked.and_then(|_| ok(dir, "git clean -ffdx -e /target", "")) {
            Ok(_) => return Ok(Warmth::Reused),
            Err(e) => Some(e),
        }
    } else if dir.exists() {
        Some("not a worktree of this checkout".to_owned())
    } else {
        None
    };
    let kept = dir.with_extension("target-keep");
    if kept.exists() {
        std::fs::remove_dir_all(&kept).map_err(|e| format!("{}: {e}", kept.display()))?;
    }
    if dir.join("target").is_dir() {
        std::fs::rename(dir.join("target"), &kept)
            .map_err(|e| format!("{}: {e}", kept.display()))?;
    }
    if dir.exists() {
        let remove = format!("git worktree remove --force {}", dir.display());
        if ok(root, &remove, "").is_err() {
            // A read-only directory blocks the removal; make the tree writable first.
            drop(ok(root, "chmod -R u+w", &dir.display().to_string()));
            std::fs::remove_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
    }
    ok(root, "git worktree prune", "")?;
    let no_checkout = if checkout { "" } else { "--no-checkout " };
    let add = format!(
        "git worktree add -q {no_checkout}--detach {} {commit}",
        dir.display()
    );
    ok(root, &add, "")?;
    if kept.exists() {
        std::fs::rename(&kept, dir.join("target"))
            .map_err(|e| format!("{}: {e}", kept.display()))?;
    }
    Ok(reason.map_or(Warmth::Added, Warmth::Rebuilt))
}

/// Removes the gate worktrees `xtask-gate-*` under `work` that no driver has locked for
/// `max_age` (by the mtime of their lock), with their lock and target-keep files, so drivers that
/// stopped running do not keep a full `target/` each forever (#2711).
pub fn reap_gates(root: &Path, work: &Path, max_age: std::time::Duration) {
    for entry in std::fs::read_dir(work).into_iter().flatten().flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("xtask-gate-") || path.extension().is_some() {
            continue;
        }
        let lock = path.with_extension("lock");
        let old = std::fs::metadata(&lock)
            .or_else(|_| std::fs::metadata(&path))
            .and_then(|m| m.modified())
            .ok()
            .and_then(|at| at.elapsed().ok())
            .is_some_and(|age| age > max_age);
        if !old {
            continue;
        }
        // Holding the lock while removing keeps a driver that starts now from using it.
        if let Ok(Some(held)) = lock_gate(&path) {
            drop(Scratch(root.to_path_buf(), path.clone()));
            let extra = path.with_extension("target-keep");
            drop(std::fs::remove_file(marker(&path)));
            drop(std::fs::remove_dir_all(&extra));
            // Unlink while still holding the lock: a taker that opened the old file finds the
            // path gone or replaced when it checks (see `lock_gate`).
            drop(std::fs::remove_file(&lock));
            drop(held);
        }
    }
}

/// The gate's worktree: the driver's reused one, or a per-run one when another gate holds it.
#[derive(Debug)]
enum Workspace {
    Reused(Reused),
    Fresh(Scratch),
}

impl Workspace {
    fn dir(&self) -> &Path {
        match self {
            Self::Reused(reused) => reused.dir(),
            Self::Fresh(scratch) => &scratch.1,
        }
    }
}

/// True when `ps -p <pid>` says the process is gone (exit 1); a `ps` that cannot run is not dead.
pub fn ps_dead(root: &Path, pid: &str) -> bool {
    matches!(sh(root, &format!("ps -p {pid}"), ""), Ok((1, ..)))
}

/// Removes the `xtask-merge-<pr>-<pid>` worktrees under `work` whose process `dead` says is gone.
pub fn reap_dead(root: &Path, work: &Path, dead: fn(&Path, &str) -> bool) {
    for entry in std::fs::read_dir(work).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let pid = name.rsplit('-').next().unwrap_or_default();
        if name.starts_with("xtask-merge-") && pid.parse::<u32>().is_ok() && dead(root, pid) {
            // A SIGKILLed driver leaves its cold gate running; it must not lose its tree.
            drop(reap_registered(&entry.path(), TAKEOVER_GRACE));
            drop(Scratch(root.to_path_buf(), entry.path()));
        }
    }
}

fn sh(dir: &Path, line: &str, last: &str) -> R<(i32, String, String)> {
    let mut words = line.split(' ');
    let mut command = Command::new(words.next().unwrap_or_default());
    let words = words.chain(Some(last).filter(|l| !l.is_empty()));
    let out = command.current_dir(dir).args(words).output();
    let out = out.map_err(|e| format!("{line}: {e}"))?;
    let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
    let code = out.status.code().unwrap_or(2);
    Ok((code, text(&out.stdout), text(&out.stderr)))
}

fn ok(dir: &Path, line: &str, last: &str) -> R<String> {
    match sh(dir, line, last)? {
        (0, stdout, _) => Ok(stdout),
        (code, _, err) => Err(format!("{line}: exit {code}: {}", err.trim())),
    }
}

/// True when the gate worktree's HEAD tree differs from the base tip's tree, so the heavy tier
/// must reset the worktree to the tip before it runs.
#[must_use]
pub fn heavy_resets(head_tree: &str, tip_tree: &str) -> bool {
    head_tree != tip_tree
}

/// Merges `head` into `base` without touching a worktree: the tree, or the conflicting files.
pub fn merge_tree(root: &Path, base: &str, head: &str) -> R<Build> {
    let line = format!("git merge-tree --write-tree --name-only {base} {head}");
    let (code, text, err) = sh(root, &line, "")?;
    let mut lines = text.lines();
    let tree = lines.next().unwrap_or_default().trim().to_owned();
    let files = lines.take_while(|l| !l.is_empty());
    let oid = tree.len() == 40 && tree.bytes().all(|b| b.is_ascii_hexdigit());
    match (code, oid) {
        (0, true) => Ok(Build::Clean(tree)),
        (1, true) => Ok(Build::Conflict(files.map(str::to_owned).collect())),
        _ => Err(format!("{line}: exit {code}: {text}{err}")),
    }
}

/// Runs `command` in `dir` with `CARGO_TARGET_DIR=target`, output in the new file `log`.
pub fn run_gate(dir: &Path, log: &Path, command: &[String], target: &Path) -> R<Gate> {
    run_gate_in(dir, log, command, target, "")
}

/// Starts `command` in `dir` with output appended to `log`, in the driver's own process group,
/// so Ctrl-C, a closed terminal or a harness that signals the group stops the gate too.
fn spawn_gate(dir: &Path, log: &Path, command: &[String], target: &Path) -> R<std::process::Child> {
    let at = |e: std::io::Error| format!("{}: {e}", log.display());
    let file = std::fs::OpenOptions::new()
        .append(true)
        .open(log)
        .map_err(at)?;
    let (program, rest) = command.split_first().ok_or("empty gate command")?;
    let err = file.try_clone().map_err(|e| e.to_string())?;
    let mut gate = Command::new(program);
    gate.current_dir(dir).args(rest);
    // Only train burst commands opt in. An inherited setting must not change single-PR exits.
    gate.env_remove("BURST_MACHINE_EXIT")
        .env("CARGO_TARGET_DIR", target)
        .env(gate_var(), dir);
    // Rustup's proxy first (as testslot.sh does), so the scratch tree's rust-toolchain.toml wins.
    let cargo_home = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cargo")));
    if let Some(home) = cargo_home {
        let mut dirs = vec![home.join("bin")];
        dirs.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        if let Ok(path) = std::env::join_paths(dirs) {
            gate.env("PATH", path);
        }
    }
    gate.stdout(file).stderr(err);
    gate.spawn().map_err(|e| format!("{program}: {e}"))
}

/// Clears the reused gate worktree's previous `pr` report, then runs the gate, so a gate whose test
/// step never runs cannot report an earlier gate's flakes (#3119).
fn run_fresh_gate_in(
    dir: &Path,
    log: &Path,
    command: &[String],
    target: &Path,
    header: &str,
) -> R<Gate> {
    SystemHost::remove_gate_junit(dir)?;
    run_gate_in(dir, log, command, target, header)
}

/// [`run_gate`] with a first log line `header` (when not empty). When the gate exits, or waiting
/// on it fails, every process still running in `dir` (test binaries, servers, rustc, whatever
/// their process group) is killed.
pub fn run_gate_in(
    dir: &Path,
    log: &Path,
    command: &[String],
    target: &Path,
    header: &str,
) -> R<Gate> {
    let code = wait_gate(dir, log, command, target, header, false)?;
    gate_result(dir, log, code)
}

/// Burst exit code for a lost result or an unreachable host (set by `BURST_LOST_EXIT`).
/// Unlike 75 (nothing ran), a gate may have started and failed.
pub const REMOTE_LOST_EXIT: i32 = 76;

const REMOTE_MACHINE_EXIT: i32 = 77;

#[derive(Debug, PartialEq, Eq)]
enum MachineAction {
    Finish,
    Retry,
    Stop,
}

fn machine_action(code: i32, spent: bool) -> MachineAction {
    match (code, spent) {
        (REMOTE_MACHINE_EXIT, false) => MachineAction::Retry,
        (REMOTE_MACHINE_EXIT, true) => MachineAction::Stop,
        _ => MachineAction::Finish,
    }
}

fn train_command(burst: &Path, command: &[String], needs_x86: bool, fresh: bool) -> Vec<String> {
    let mut env = vec!["BURST_MACHINE_EXIT=1".into()];
    if fresh {
        env.push("BURST_WARM_MAX=0".into());
    }
    remote_gate_command(burst, command, &env, needs_x86)
}

/// The first log is also the spent retry token. A refused slot transfers it to its fallback.
#[derive(Clone)]
struct MachineRetry {
    pr: u64,
    first_log: Option<PathBuf>,
}

impl MachineRetry {
    fn next(
        &mut self,
        code: i32,
        dir: &Path,
        log: &Path,
        header: &str,
    ) -> R<Option<(PathBuf, String)>> {
        let action = machine_action(code, self.first_log.is_some());
        if action == MachineAction::Finish {
            return Ok(None);
        }
        let cleared = SystemHost::remove_gate_junit(dir);
        if action == MachineAction::Stop {
            let first = self
                .first_log
                .as_deref()
                .ok_or("missing first machine log")?;
            let reason = format!(
                "machine failure after one retry (burst exit {code}), logs: {} and {}",
                first.display(),
                log.display()
            );
            drop(writeln!(
                std::io::stdout().lock(),
                "held #{}: {reason}",
                self.pr
            ));
            cleared?;
            return Err(reason);
        }
        cleared?;
        drop(writeln!(
            std::io::stdout().lock(),
            "PR #{} remote gate machine failure (burst exit {code}), starting one retry on a fresh host (log {})",
            self.pr,
            log.display()
        ));
        self.first_log = Some(log.to_owned());
        let mut retry = log.as_os_str().to_os_string();
        retry.push(".retry");
        let header = format!(
            "{header}\ngate: fresh remote machine retry (first log: {})",
            log.display()
        );
        Ok(Some((retry.into(), header)))
    }
}

/// Runs `burst run -- command...`, keeping any remote result except exit 75 (nothing ran).
/// On refusal, appends the reason and runs `local` with its own `<log>.local` log and digest.
/// Burst diagnostics move below the header so the unchanged final-result check can read them.
pub fn run_remote_gate_in(
    dir: &Path,
    log: &Path,
    burst: &Path,
    command: &[String],
    local: &[String],
    target: &Path,
    header: &str,
) -> R<Gate> {
    RemoteGate {
        dir,
        burst,
        command,
        target,
        header,
        needs_x86: false,
    }
    .run(log, local, &mut None)
}

struct RemoteGate<'a> {
    dir: &'a Path,
    burst: &'a Path,
    command: &'a [String],
    target: &'a Path,
    header: &'a str,
    needs_x86: bool,
}

impl RemoteGate<'_> {
    fn run_train(&self, log: &Path, mut retry: MachineRetry) -> R<Gate> {
        let mut log = log.to_owned();
        let mut header = self.header.to_owned();
        loop {
            let remote = train_command(
                self.burst,
                self.command,
                self.needs_x86,
                retry.first_log.is_some(),
            );
            let code = wait_gate(self.dir, &log, &remote, self.target, &header, true)?;
            normalize_remote_log(&log, &header)?;
            let Some(next) = retry.next(code, self.dir, &log, &header)? else {
                if code == 75 {
                    SystemHost::remove_gate_junit(self.dir)?;
                }
                return self.finish(&log, self.command, code);
            };
            (log, header) = next;
        }
    }

    fn run(&self, log: &Path, local: &[String], retry_pr: &mut Option<u64>) -> R<Gate> {
        let evidence = retry_pr.is_some().then(private_loss_dir).transpose()?;
        let env = evidence
            .as_ref()
            .map(|dir| format!("BURST_LOST_FILE={}", dir.path().join("first").display()));
        let (code, text) = self.attempt(log, self.header, env.as_slice())?;
        if code == REMOTE_LOST_EXIT
            && let (Some(dir), Some(pr)) = (&evidence, *retry_pr)
            && !loss_retry_vetoed(&text)
            && let Some(record) = read_remote_loss_record(&dir.path().join("first"))
            && let Some((line, cause)) = remote_loss_record(&record)
        {
            *retry_pr = None;
            return self.retry(log, line, cause, pr, &dir.path().join("retry"));
        }
        self.finish(log, local, code)
    }

    fn finish(&self, log: &Path, local: &[String], code: i32) -> R<Gate> {
        if code == REMOTE_LOST_EXIT {
            append_gate_note(
                log,
                &format!(
                    "remote gate lost contact after it started (burst exit {REMOTE_LOST_EXIT}): red, not rerun locally"
                ),
            )?;
        }
        if code == 75 {
            append_gate_note(
                log,
                "remote gate refused (burst exit 75); running the local gate",
            )?;
            let mut local_log = log.as_os_str().to_os_string();
            local_log.push(".local");
            let header = format!("{}\ngate: local (burst exit 75)", self.header);
            return run_gate_in(self.dir, Path::new(&local_log), local, self.target, &header);
        }
        gate_result(self.dir, log, code)
    }

    fn retry(&self, first_log: &Path, record: &str, cause: &str, pr: u64, loss: &Path) -> R<Gate> {
        append_gate_note(
            first_log,
            &format!("remote gate lost its verdict; retrying once on a fresh host: {record}"),
        )?;
        SystemHost::remove_gate_junit(self.dir)?;
        let mut log = first_log.as_os_str().to_os_string();
        log.push(".retry");
        let log = Path::new(&log);
        let header = format!(
            "{}\ngate: fresh remote loss retry (first log: {})",
            self.header,
            first_log.display()
        );
        let env = [
            format!("BURST_LOST_FILE={}", loss.display()),
            "BURST_WARM_MAX=0".into(),
            "BURST_OOM_RETRY=1".into(),
        ];
        drop(writeln!(
            std::io::stdout().lock(),
            "PR #{pr} remote gate result lost ({cause}), starting one retry"
        ));
        let (code, _) = self.attempt(log, &header, &env)?;
        match code {
            75 => append_gate_note(log, "remote retry refused (burst exit 75)")?,
            REMOTE_LOST_EXIT => {
                append_gate_note(log, "remote retry lost its verdict (burst exit 76)")?;
            }
            _ => {}
        }
        gate_result(self.dir, log, code)
    }

    fn attempt(&self, log: &Path, header: &str, env: &[String]) -> R<(i32, String)> {
        let remote = remote_gate_command(self.burst, self.command, env, self.needs_x86);
        let code = wait_gate(self.dir, log, &remote, self.target, header, false)?;
        Ok((code, normalize_remote_log(log, header)?))
    }
}

fn remote_gate_command(
    burst: &Path,
    command: &[String],
    env: &[String],
    needs_x86: bool,
) -> Vec<String> {
    // Burst supplies the transport exit code and copies back the remote pr JUnit report.
    let mut remote = vec!["env".to_owned()];
    remote.extend_from_slice(env);
    if needs_x86 {
        remote.push("BURST_ARCH=x86_64".to_owned());
    }
    remote.extend([
        "BURST_GATE_MERGE_STREAMS=1".to_owned(),
        format!("BURST_LOST_EXIT={REMOTE_LOST_EXIT}"),
        format!("BURST_COPYBACK_JUNIT={}", crate::test_budget::PROFILE),
        burst.display().to_string(),
        "run".into(),
        "--".into(),
    ]);
    remote.extend_from_slice(command);
    remote
}

fn normalize_remote_log(log: &Path, header: &str) -> R<String> {
    let at = |e: std::io::Error| format!("{}: {e}", log.display());
    let text = std::fs::read_to_string(log).map_err(at)?;
    let mut rewritten = if header.is_empty() {
        String::new()
    } else {
        format!("{header}\n")
    };
    let body = text
        .strip_prefix(&rewritten)
        .ok_or("gate log header changed")?;
    // Move only burst diagnostics. Any other output after the result keeps the log red.
    for diagnostics in [true, false] {
        for line in body
            .lines()
            .filter(|l| l.starts_with("burst: ") == diagnostics)
        {
            rewritten.push_str(line);
            rewritten.push('\n');
        }
    }
    std::fs::File::create(log)
        .and_then(|mut file| file.write_all(rewritten.as_bytes()))
        .map_err(at)?;
    Ok(rewritten)
}

fn append_gate_note(log: &Path, note: &str) -> R<()> {
    let at = |e: std::io::Error| format!("{}: {e}", log.display());
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(log)
        .map_err(at)?;
    writeln!(file, "{note}").map_err(at)
}

fn private_loss_dir() -> R<crate::tempdir::TempDir> {
    use std::os::unix::fs::PermissionsExt as _;
    let dir =
        crate::tempdir::TempDir::with_prefix("xtask-merge-loss").map_err(|e| e.to_string())?;
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("{}: {e}", dir.path().display()))?;
    Ok(dir)
}

fn loss_retry_vetoed(text: &str) -> bool {
    text.lines().any(|line| {
        line.starts_with("check-result:")
            || line == "BURST_RETRY_OOM"
            || line.starts_with("BURST_RETRY_OOM ")
            || line
                .strip_prefix("step ")
                .and_then(|step| step.split_once(": "))
                .is_some_and(|(_, outcome)| {
                    matches!(outcome, "not run" | "FAIL" | "ERROR")
                        || outcome.starts_with("FAIL ")
                        || outcome.starts_with("ERROR ")
                })
    })
}

fn read_remote_loss_record(path: &Path) -> Option<String> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > 128 {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

fn remote_loss_record(text: &str) -> Option<(&str, &str)> {
    let mut lines = text.lines();
    let line = lines.next()?;
    if lines.next().is_some() {
        return None;
    }
    let fields: Vec<_> = line.split(' ').collect();
    let [kind, instance, cause, "warm" | "fresh"] = fields.as_slice() else {
        return None;
    };
    let id = instance.strip_prefix("i-")?;
    if !matches!(id.len(), 8 | 17) || !id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    // These are the causes emitted by burst.sh's lost_mark and lost_cause.
    matches!(
        (*kind, *cause),
        ("lost", "result-lost")
            | (
                "no-answer",
                "terminated-by-api"
                    | "spot-reclaim"
                    | "host-shutdown"
                    | "out-of-memory"
                    | "disk-full"
                    | "host-unresponsive"
                    | "session-dropped"
                    | "unknown"
            )
    )
    .then_some((line, cause))
}

fn wait_gate(
    dir: &Path,
    log: &Path,
    command: &[String],
    target: &Path,
    header: &str,
    require_cleanup: bool,
) -> R<i32> {
    let mut child = start_gate(dir, log, command, target, header)?;
    let waited = child.wait();
    // Test binaries or servers the gate left behind go with it, in any process group.
    let cleanup = reap_dir(dir, END_GRACE);
    // Only a relaunch needs the old processes gone; other exit codes keep their verdict.
    if require_cleanup && matches!(&waited, Ok(s) if s.code() == Some(REMOTE_MACHINE_EXIT)) {
        cleanup?;
    }
    drop(std::fs::remove_file(marker(dir)));
    let status = waited.map_err(|e| format!("{}: {e}", command.join(" ")))?;
    Ok(status.code().unwrap_or(2)) // a signal has no code: red
}

fn write_gate_header(log: &Path, header: &str) -> R<()> {
    let at = |e: std::io::Error| format!("{}: {e}", log.display());
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(log)
        .map_err(at)?;
    if !header.is_empty() {
        writeln!(file, "{header}").map_err(at)?;
    }
    Ok(())
}

fn start_gate(
    dir: &Path,
    log: &Path,
    command: &[String],
    target: &Path,
    header: &str,
) -> R<std::process::Child> {
    write_gate_header(log, header)?;
    // Registered before the gate starts, so a driver killed mid-gate leaves the mark.
    let mark = marker(dir);
    std::fs::File::create(&mark)
        .and_then(|mut file| file.write_all(std::process::id().to_string().as_bytes()))
        .map_err(|e| format!("{}: {e}", mark.display()))?;
    spawn_gate(dir, log, command, target)
}

fn gate_result(dir: &Path, log: &Path, code: i32) -> R<Gate> {
    let text = std::fs::read_to_string(log).map_err(|e| format!("{}: {e}", log.display()))?;
    let sum = ok(dir, "shasum -a 256", &log.display().to_string())?;
    let green = is_green(code, &text);
    let sha = sum.split(' ').next().unwrap_or_default().to_owned();
    Ok((green, log.display().to_string(), sha))
}

fn gate_command(base: &str) -> [String; 7] {
    ["cargo", "xtask", "check", "pr", "--train", "--base", base].map(str::to_owned)
}

fn gate_changed_paths(dir: &Path, base: &str) -> R<String> {
    ok(
        dir,
        &format!("git diff --no-renames --name-only {base} HEAD"),
        "",
    )
}

struct Slot {
    scratch: Scratch,
    log: PathBuf,
    header: String,
    base: String,
    commit: String,
    retry: MachineRetry,
    command: Vec<String>,
    // A light-tier diff is parked for the local fallback without launching a child.
    child: Option<std::process::Child>,
}

impl Slot {
    fn launch(&mut self) -> R<()> {
        let dir = &self.scratch.1;
        self.child = Some(start_gate(
            dir,
            &self.log,
            &self.command,
            &dir.join("target"),
            &self.header,
        )?);
        Ok(())
    }

    fn poll(&mut self) -> R<Option<i32>> {
        let Some(child) = &mut self.child else {
            return Ok(Some(75));
        };
        child
            .try_wait()
            .map(|status| status.map(|s| s.code().unwrap_or(2)))
            .map_err(|e| format!("{}: {e}", self.log.display()))
    }

    fn cancel(&mut self) -> R<()> {
        // Burst traps TERM and terminates its instance. Allow its cleanup to finish before
        // worktree reuse or SIGKILL, including bounded retries of the termination request.
        reap_registered(&self.scratch.1, std::time::Duration::from_secs(120))?;
        if let Some(mut child) = self.child.take() {
            child
                .wait()
                .map_err(|e| format!("{}: {e}", self.log.display()))?;
        }
        Ok(())
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        drop(self.cancel());
    }
}

/// The real host: `git`, `gh` and the gate as child processes.
#[derive(Default)]
struct SystemHost {
    root: PathBuf,
    work: PathBuf,
    repo: String,
    url: String,
    scratch: Option<Workspace>,
    slots: BTreeMap<usize, Slot>,
    /// Indexed by slot for cancellation, matched by PR and pinned checkout for fallback.
    parked_retries: BTreeMap<usize, (String, MachineRetry)>,
    burst: Option<PathBuf>,
    train: bool,
    /// The single-PR entry point can spend this once, even across a base rebuild.
    remote_loss_retry: Option<u64>,
    /// Entry records for the next gate, also appended to the companion file.
    entry_trees: String,
    trees_file: Option<std::fs::File>,
    /// Which worktree the next gate runs in, for its log header and stderr (#2711).
    note: String,
    /// The warning the last `gate_junit` left, for the driver to print.
    junit_warning: Option<String>,
}

/// A gate worktree no driver has locked for this long is removed by [`reap_gates`].
pub const GATE_MAX_AGE: std::time::Duration = std::time::Duration::from_hours(7 * 24);

impl SystemHost {
    fn train_retry(&mut self, pr: u64) -> R<MachineRetry> {
        if let Some((&slot, (commit, _))) = self
            .parked_retries
            .iter()
            .find(|(_, (_, retry))| retry.pr == pr)
        {
            let dir = self.scratch.as_ref().ok_or("no scratch worktree")?.dir();
            let pinned = ok(dir, "git rev-parse HEAD", "")?.trim() == commit.as_str();
            if let Some((_, retry)) = self.parked_retries.remove(&slot)
                && pinned
            {
                return Ok(retry);
            }
        }
        Ok(MachineRetry {
            pr,
            first_log: None,
        })
    }

    fn new(root: &Path) -> Self {
        let dir = std::env::var_os(crate::config::env("MERGE_DIR"));
        let work = dir.map_or_else(std::env::temp_dir, PathBuf::from);
        Self {
            root: root.to_path_buf(),
            work,
            burst: std::env::var_os(crate::config::env("TRAIN_BURST")).map(PathBuf::from),
            ..Self::default()
        }
    }

    fn fresh_worktree(&self, label: &str, commit: &str) -> R<Scratch> {
        std::fs::create_dir_all(&self.work).map_err(|e| format!("{}: {e}", self.work.display()))?;
        let pid = std::process::id();
        let dir = self.work.join(format!("xtask-merge-{label}-{pid}"));
        let output = Command::new("git")
            .current_dir(&self.root)
            .args(["worktree", "add", "-q", "--detach"])
            .arg(&dir)
            .arg(commit)
            .output()
            .map_err(|e| format!("git worktree add {}: {e}", dir.display()))?;
        if !output.status.success() {
            return Err(format!(
                "git worktree add {}: {}",
                dir.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        Ok(Scratch(self.root.clone(), dir))
    }

    /// Removes the reused gate worktree's previous `pr` report before a gate starts, so a gate
    /// whose test step never ran cannot report the earlier gate's flakes (#3119).
    fn remove_gate_junit(dir: &Path) -> R<()> {
        let report = crate::test_budget::junit_path(dir, crate::test_budget::PROFILE);
        match std::fs::remove_file(&report) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("{}: {e}", report.display())),
        }
    }

    /// The report text (`None` when absent) and a warning when it could not be cleared. Read once,
    /// then clear: a gate whose test step never ran must not inherit the flakes of this one
    /// (#3119); the next gate also clears before it starts. A failed clear keeps the flakes
    /// already read and only warns.
    fn read_and_clear_junit(dir: &Path) -> R<(Option<String>, Option<String>)> {
        let report = crate::test_budget::junit_path(dir, crate::test_budget::PROFILE);
        match std::fs::read_to_string(&report) {
            Ok(xml) => {
                let warning = Self::remove_gate_junit(dir)
                    .err()
                    .map(|e| format!("warn: gate junit not cleared: {e}"));
                Ok((Some(xml), warning))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok((None, None)),
            Err(e) => Err(format!("{}: {e}", report.display())),
        }
    }

    /// A new log path `target/xtask/merge/<name>-<pid>-<nanos>.log` under the root.
    fn log_path(&self, name: &str) -> R<PathBuf> {
        let logs = self.root.join("target/xtask/merge");
        std::fs::create_dir_all(&logs).map_err(|e| e.to_string())?;
        let at = std::time::UNIX_EPOCH
            .elapsed()
            .unwrap_or_default()
            .as_nanos();
        let pid = std::process::id();
        Ok(logs.join(format!("{name}-{pid}-{at}.log")))
    }
}

impl Host for SystemHost {
    fn pr(&mut self, pr: u64) -> R<(String, String)> {
        let view = "gh repo view --json nameWithOwner --jq .nameWithOwner";
        self.repo = ok(&self.root, view, "")?.trim().into();
        self.url = format!("https://github.com/{}.git", self.repo);
        let json = "--json headRefOid,baseRefName --jq [.headRefOid,.baseRefName]|@tsv";
        let view = format!("gh pr view {pr} -R {} {json}", self.repo);
        let line = ok(&self.root, &view, "")?;
        let both = line.trim().split_once('\t');
        let (head, base_ref) = both.ok_or_else(|| format!("unexpected gh output: {line}"))?;
        Ok((head.to_owned(), base_ref.to_owned()))
    }

    fn base_tip(&mut self, base_ref: &str) -> R<String> {
        let reference = format!("refs/xtask/train-{}", std::process::id());
        let tip = (|| {
            ok(
                &self.root,
                &format!(
                    "git fetch -q {} +refs/heads/{base_ref}:{reference}",
                    self.url
                ),
                "",
            )?;
            ok(&self.root, &format!("git rev-parse {reference}"), "")
        })();
        ok(&self.root, &format!("git update-ref -d {reference}"), "")?;
        tip.map(|s| s.trim().to_owned())
    }

    fn build(&mut self, pr: u64, head: &str, base_tip: &str) -> R<Build> {
        if !self.train {
            self.scratch = None;
        }
        reap_dead(&self.root, &self.work, ps_dead);
        reap_gates(&self.root, &self.work, GATE_MAX_AGE);
        let tree = match self.check_build(pr, head, base_tip)? {
            Build::Clean(tree) => tree,
            conflict @ Build::Conflict(_) => return Ok(conflict),
        };
        let git = |cmd: String| ok(&self.root, &format!("git {cmd}"), "");
        if self.train && self.scratch.is_some() {
            return Ok(Build::Clean(tree));
        }
        let (commit, checkout) = if self.train {
            // The train's single-parent commit is the only tree we need to check out.
            (base_tip.to_owned(), "--no-checkout ")
        } else {
            let who = "-c user.name=xtask -c user.email=xtask@localhost";
            let args = format!("{who} commit-tree {tree} -p {base_tip} -p {head} -m x");
            (git(args)?, "")
        };
        let fixed = gate_dir(&self.root, &self.work);
        let mut killed = String::new();
        let cold = match lock_gate(&fixed) {
            // The train resets to its own commit in `checkout_gate`, so it skips the checkout.
            Ok(Some(reused)) => {
                if reused.killed() > 0 {
                    let n = reused.killed();
                    killed =
                        format!("gate worktree: killed {n} leftover processes of a dead gate\n");
                }
                match reuse_worktree(&self.root, reused.dir(), commit.trim(), !self.train)
                    .and_then(|warmth| Ok((warmth, tidy_target(reused.dir(), target_cap_gib())?)))
                {
                    Ok((warmth, capped)) => {
                        let dir = reused.dir().display();
                        let mut line = match warmth {
                            Warmth::Reused => format!("gate worktree: reused {dir}"),
                            Warmth::Added => format!("gate worktree: added {dir}"),
                            Warmth::Rebuilt(why) => format!("gate worktree: rebuilt {dir} ({why})"),
                        };
                        if let Some(capped) = capped {
                            line = format!("{line}; {capped}");
                        }
                        self.note = format!("{killed}{line}");
                        self.scratch = Some(Workspace::Reused(reused));
                        return Ok(Build::Clean(tree));
                    }
                    Err(e) => format!("the reused worktree {} failed: {e}", fixed.display()),
                }
            }
            Ok(None) => format!("{} is held by pid {}", fixed.display(), lock_holder(&fixed)),
            Err(e) => format!("the gate lock failed: {e}"),
        };
        // The fixed worktree is held by another gate of this driver, or broken: run cold beside it.
        let name = format!("xtask-merge-{pr}-{}", std::process::id());
        let dir = self.work.join(name);
        self.note = format!("{killed}gate worktree: cold {} ({cold})", dir.display());
        let at = format!("{} {}", dir.display(), commit.trim());
        git(format!("worktree add -q {checkout}--detach {at}"))?;
        self.scratch = Some(Workspace::Fresh(Scratch(self.root.clone(), dir)));
        Ok(Build::Clean(tree))
    }

    fn check_build(&mut self, pr: u64, head: &str, base_tip: &str) -> R<Build> {
        let git = |cmd: String| ok(&self.root, &format!("git {cmd}"), "");
        let url = &self.url;
        if self.train && git(format!("cat-file -e {base_tip}^{{commit}}")).is_ok() {
            git(format!("fetch -q {url} refs/pull/{pr}/head"))?;
        } else {
            git(format!("fetch -q {url} refs/pull/{pr}/head {base_tip}"))?;
        }
        git(format!("cat-file -e {head}^{{commit}}"))?;
        merge_tree(&self.root, base_tip, head)
    }

    fn gate(&mut self, pr: u64, head: &str, base_tip: &str) -> R<Gate> {
        let retry = self.train.then(|| self.train_retry(pr)).transpose()?;
        let dir = self.scratch.as_ref().ok_or("no scratch worktree")?.dir();
        let log = self.log_path(&format!("{pr}-{head:.12}-{base_tip:.12}"))?;
        let gate = gate_command(base_tip);
        if !self.note.is_empty() {
            drop(writeln!(std::io::stderr().lock(), "{}", self.note));
        }
        let forced_local =
            gate_forced_local(std::env::var_os(crate::config::env("TRAIN_GATE")).as_deref())?;
        let reason = if forced_local {
            format!("{}=local", crate::config::env("TRAIN_GATE"))
        } else if let Some(burst) = self.burst.as_deref() {
            use std::os::unix::fs::PermissionsExt as _;
            let executable = std::fs::metadata(burst)
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
            let route = executable
                .then(|| merge_gate_route(dir, base_tip))
                .transpose()?;
            match route {
                None => format!(
                    "{} is not an executable file",
                    crate::config::env("TRAIN_BURST")
                ),
                Some(GateRoute::Light) => {
                    drop(writeln!(
                        std::io::stderr().lock(),
                        "gate: local (no crate selected)"
                    ));
                    "no crate selected".to_owned()
                }
                Some(GateRoute::Remote {
                    needs_x86,
                    class_warning,
                }) => {
                    Self::remove_gate_junit(dir)?;
                    let header = format!(
                        "{}\n{}{class_warning}gate: remote via {}",
                        self.note,
                        self.entry_trees,
                        burst.display()
                    );
                    let remote = RemoteGate {
                        dir,
                        burst,
                        command: &gate,
                        target: &dir.join("target"),
                        header: &header,
                        needs_x86,
                    };
                    return match retry {
                        Some(retry) => remote.run_train(&log, retry),
                        None => remote.run(&log, &gate, &mut self.remote_loss_retry),
                    };
                }
            }
        } else {
            format!("{} is unset", crate::config::env("TRAIN_BURST"))
        };
        let header = format!("{}\n{}gate: local ({reason})", self.note, self.entry_trees);
        run_fresh_gate_in(dir, &log, &gate, &dir.join("target"), &header)
    }

    fn slot_start(
        &mut self,
        slot: usize,
        pr: u64,
        head: &str,
        commit: &str,
        base: &str,
        records: &str,
    ) -> R<()> {
        if self.slots.contains_key(&slot) {
            return Err(format!("gate slot {slot} already in use"));
        }
        self.parked_retries.remove(&slot);
        if self.slots.is_empty() {
            reap_dead(&self.root, &self.work, ps_dead);
        }
        self.train_trees(records)?;
        let burst = self
            .burst
            .as_deref()
            .ok_or_else(|| format!("{} is unset", crate::config::env("TRAIN_BURST")))?;
        let scratch = self.fresh_worktree(&format!("slot-{slot}-{pr}"), commit)?;
        let log = self.log_path(&format!("slot-{slot}-{pr}-{head:.12}-{base:.12}"))?;
        let dir = &scratch.1;
        let header = format!("gate worktree: slot {slot} {}\n{records}", dir.display());
        let route = merge_gate_route(dir, base)?;
        let mut attempt = Slot {
            scratch,
            log,
            header,
            base: base.to_owned(),
            commit: commit.to_owned(),
            retry: MachineRetry {
                pr,
                first_log: None,
            },
            command: Vec::new(),
            child: None,
        };
        match route {
            GateRoute::Light => {
                attempt.header.push_str("gate: parked (no crate selected)");
                write_gate_header(&attempt.log, &attempt.header)?;
            }
            GateRoute::Remote {
                needs_x86,
                class_warning,
            } => {
                attempt.header = format!(
                    "{}{class_warning}gate: remote via {}",
                    attempt.header,
                    burst.display()
                );
                attempt.command = train_command(burst, &gate_command(base), needs_x86, true);
                attempt.launch()?;
            }
        }
        self.slots.insert(slot, attempt);
        Ok(())
    }

    fn slot_poll(&mut self, slot: usize) -> R<Option<SlotEnd>> {
        let Some(code) = self
            .slots
            .get_mut(&slot)
            .ok_or("unknown gate slot")?
            .poll()?
        else {
            return Ok(None);
        };
        let mut attempt = self.slots.remove(&slot).ok_or("unknown gate slot")?;
        let remote = attempt.child.take().is_some();
        let dir = &attempt.scratch.1;
        if remote {
            reap_registered(dir, END_GRACE)?;
            normalize_remote_log(&attempt.log, &attempt.header)?;
            if let Some((log, header)) =
                attempt
                    .retry
                    .next(code, dir, &attempt.log, &attempt.header)?
            {
                attempt.log = log;
                attempt.header = header;
                attempt.launch()?;
                self.slots.insert(slot, attempt);
                return Ok(None);
            }
        }
        let gate = gate_result(dir, &attempt.log, code)?;
        let gate = check_gate_paths(gate, || gate_changed_paths(dir, &attempt.base))?;
        let (junit, warning) = Self::read_and_clear_junit(dir)
            .unwrap_or_else(|e| (None, Some(format!("warn: gate junit unavailable: {e}"))));
        self.junit_warning = warning;
        if code == 75 && attempt.retry.first_log.is_some() {
            self.parked_retries
                .insert(slot, (attempt.commit.clone(), attempt.retry.clone()));
        }
        Ok(Some(SlotEnd { code, gate, junit }))
    }

    fn slot_cancel(&mut self, slot: usize) -> R<()> {
        self.parked_retries.remove(&slot);
        if let Some(mut attempt) = self.slots.remove(&slot) {
            attempt.cancel()?;
        }
        Ok(())
    }

    fn gate_junit(&mut self) -> R<Option<String>> {
        let dir = self.scratch.as_ref().ok_or("no scratch worktree")?.dir();
        let (xml, warning) = Self::read_and_clear_junit(dir)?;
        self.junit_warning = warning;
        Ok(xml)
    }

    fn gate_junit_warning(&mut self) -> Option<String> {
        self.junit_warning.take()
    }

    fn changed_paths(&mut self, base_tip: &str) -> R<String> {
        let dir = self.scratch.as_ref().ok_or("no scratch worktree")?.dir();
        gate_changed_paths(dir, base_tip)
    }

    fn commit_tree(&mut self, tree: &str, parents: &[&str]) -> R<String> {
        let parents = parents.join(" -p ");
        let who = "-c user.name=xtask -c user.email=xtask@localhost";
        let commit = ok(
            &self.root,
            &format!("git {who} commit-tree {tree} -p {parents} -m train"),
            "",
        )?;
        Ok(commit.trim().to_owned())
    }

    fn checkout_gate(&mut self, commit: &str) -> R<()> {
        let scratch = self.scratch.as_ref().ok_or("no scratch worktree")?;
        let dir = scratch.dir();
        ok(dir, &format!("git reset --hard {commit}"), "")?;
        ok(dir, "git clean -ffdx -e /target", "")?;
        if matches!(scratch, Workspace::Reused(_)) {
            // Each train gate starts without the last one's reports and test leftovers.
            if let Some(capped) = tidy_target(dir, target_cap_gib())? {
                drop(writeln!(
                    std::io::stderr().lock(),
                    "gate worktree: {capped}"
                ));
            }
        }
        Ok(())
    }

    fn changes_merge(&mut self, pr: u64) -> R<bool> {
        // `gh pr diff` refuses diffs over 20,000 lines; the files API has no such limit.
        let files = ok(
            &self.root,
            &format!(
                "gh api repos/{}/pulls/{pr}/files --paginate --jq .[]|.filename,(.previous_filename//empty)",
                self.repo
            ),
            "",
        )?;
        touches_merge(pr, &files)
    }

    fn head_branch(&mut self, pr: u64) -> R<Option<String>> {
        let view = format!(
            "gh pr view {pr} -R {} --json headRefName,isCrossRepository --jq select(.isCrossRepository|not)|.headRefName",
            self.repo
        );
        let branch = ok(&self.root, &view, "")?;
        let branch = branch.trim();
        Ok((!branch.is_empty()).then(|| branch.to_owned()))
    }

    fn retarget_children(&mut self, pr: u64, base: &str) -> R<()> {
        let Some(branch) = self.head_branch(pr)? else {
            return Ok(());
        };
        let list = format!(
            "gh api --paginate -X GET repos/{}/pulls --jq .[].number -f state=open -f per_page=100 -f",
            self.repo
        );
        let children = ok(&self.root, &list, &format!("base={}", branch.trim()))?;
        for child in children.lines() {
            let child = child.parse::<u64>().map_err(|e| format!("child PR: {e}"))?;
            self.gh(&format!("pr edit {child} -R {{repo}} --base"), base)?;
        }
        Ok(())
    }

    fn checked_base(&mut self, commit: &str, members: usize) -> R<String> {
        ok(
            &self.root,
            &format!("git rev-parse --verify {commit}~{members}^{{commit}}"),
            "",
        )
        .map(|s| s.trim().to_owned())
    }

    fn batch_remainder(
        &mut self,
        pr: u64,
        head: &str,
        base_tip: &str,
        batch: &BatchLog,
    ) -> R<Option<Gate>> {
        let dir = self
            .scratch
            .as_ref()
            .ok_or("no scratch worktree")?
            .dir()
            .to_path_buf();
        let log = self.log_path(&format!("{pr}-{head:.12}-{base_tip:.12}-remainder"))?;
        let covered = log.with_extension("covered");
        let labels: String = batch
            .covered
            .iter()
            .flat_map(|label| [label.as_str(), "\n"])
            .collect();
        std::fs::File::create(&covered)
            .and_then(|mut file| file.write_all(labels.as_bytes()))
            .map_err(|e| format!("{}: {e}", covered.display()))?;
        let covered = covered.to_str().ok_or("non-UTF-8 merge log directory")?;
        let command =
            ["cargo", "xtask", "merge", REMAINDER_FLAG, base_tip, covered].map(str::to_owned);
        if !self.note.is_empty() {
            drop(writeln!(std::io::stderr().lock(), "{}", self.note));
        }
        let header = format!(
            "{}\n{}batch log: {} sha256:{}\ngate: local (batch remainder)",
            self.note, self.entry_trees, batch.path, batch.digest
        );
        Self::remove_gate_junit(&dir)?;
        let code = wait_gate(&dir, &log, &command, &dir.join("target"), &header, false)?;
        let text = std::fs::read_to_string(&log).map_err(|e| format!("{}: {e}", log.display()))?;
        if remainder_ran_nothing(code, &text) {
            return Ok(None);
        }
        gate_result(&dir, &log, code).map(Some)
    }

    fn main_tree(&mut self, base: &str) -> R<String> {
        // Pinned commits are already fetched or were synthesized locally for a split group.
        if base.len() == 40 && base.bytes().all(|b| b.is_ascii_hexdigit()) {
            return ok(&self.root, &format!("git rev-parse {base}^{{tree}}"), "")
                .map(|s| s.trim().to_owned());
        }
        let tip = self.base_tip(base)?;
        self.main_tree(&tip)
    }

    fn train_trees(&mut self, records: &str) -> R<()> {
        if let Some(file) = &mut self.trees_file {
            file.write_all(records.as_bytes())
                .map_err(|e| format!("subjects trees: {e}"))?;
        }
        records.clone_into(&mut self.entry_trees);
        Ok(())
    }

    fn required_status(&mut self, head: &str) -> R<Option<(String, String)>> {
        let jq = r#".statuses[]|select(.context=="required")|[.state,.description]|@tsv"#;
        let line = format!("gh api repos/{}/commits/{head}/status --jq {jq}", self.repo);
        let text = ok(&self.root, &line, "")?;
        Ok(text
            .lines()
            .next()
            .and_then(|l| l.split_once('\t'))
            .map(|(state, note)| (state.to_owned(), note.to_owned())))
    }

    fn gh(&mut self, line: &str, last: &str) -> R<()> {
        let line = format!("gh {}", line.replace("{repo}", &self.repo));
        ok(&self.root, &line, last).map(drop)
    }

    fn merged_at(&mut self, pr: u64, head: &str) -> R<bool> {
        let json = "--json state,headRefOid --jq [.state,.headRefOid]|@tsv";
        let view = format!("gh pr view {pr} -R {} {json}", self.repo);
        let line = ok(&self.root, &view, "")?;
        Ok(parse_merged(&line, head))
    }

    fn heavy(&mut self, base: &str) -> R<Gate> {
        let tip = self.base_tip(base)?;
        let fresh;
        let dir = if let Some(scratch) = &self.scratch {
            scratch.dir()
        } else {
            fresh = self.fresh_worktree("heavy", &tip)?;
            &fresh.1
        };
        ok(&self.root, &format!("git fetch -q {} {tip}", self.url), "")?;
        let tree = |at: &Path, rev: &str| {
            ok(at, &format!("git rev-parse {rev}^{{tree}}"), "").map(|t| t.trim().to_owned())
        };
        let reset = if heavy_resets(&tree(dir, "HEAD")?, &tree(&self.root, &tip)?) {
            ok(dir, &format!("git reset --hard {tip}"), "")?;
            ok(dir, "git clean -ffdx -e /target", "")?;
            format!("heavy: reset gate worktree to {tip:.12} (tree differs)\n")
        } else {
            String::new()
        };
        let target = dir.join("target");
        let note = format!(
            "{reset}heavy: reused gate target {} at {tip:.12}",
            target.display()
        );
        drop(writeln!(std::io::stderr().lock(), "{note}"));
        let log = self.log_path(&format!("heavy-{tip:.12}"))?;
        let heavy = ["cargo", "xtask", "check", "heavy"].map(str::to_owned);
        run_gate_in(dir, &log, &heavy, &target, &note)
    }

    fn worktree_gc(&mut self) -> R<String> {
        // The train runs from the clean main checkout (rule 5), so `root` is both the repository
        // and the current worktree the collector must keep.
        let mut text = Vec::new();
        let code = crate::worktree_gc::run(
            &self.root,
            &self.root,
            true,
            crate::worktree_gc::DEFAULT_MAX_AGE_MINS,
            &crate::worktree_gc::GhProbe::new(&self.root),
            &mut text,
        )?;
        let text = String::from_utf8_lossy(&text).into_owned();
        if code != 0 {
            return Err(format!(
                "{text}worktree gc could not remove every candidate"
            ));
        }
        Ok(text)
    }
}

/// Parses tab-separated `gh pr view` output (`state\theadRefOid`) and returns true only when the
/// PR is `MERGED` at `head`.
fn parse_merged(line: &str, head: &str) -> bool {
    line.trim().split_once('\t') == Some(("MERGED", head))
}

/// The `merge` command: exit code or setup error.
pub fn exit_code(root: &Path, args: &[String]) -> R<u8> {
    if args.first().map(String::as_str) == Some(REMAINDER_FLAG) {
        return remainder_worker(root, args);
    }
    let out = &mut std::io::stdout();
    match crate::merge_train::parse_args(args)? {
        crate::merge_train::Args::Single(pr, subject) => {
            let mut host = SystemHost::new(root);
            host.remote_loss_retry = Some(pr);
            run_merge(pr, subject.as_deref(), &mut host, out)
        }
        crate::merge_train::Args::Train(prs, merge, approved, heavy, subjects) => {
            let mut host = train_host(root, &subjects)?;
            crate::merge_train::run_train(&prs, merge, heavy, &approved, &mut host, out)
        }
        crate::merge_train::Args::BatchTrain(prs, approved, heavy, subjects, batch) => {
            let mut host = train_host(root, &subjects)?;
            crate::merge_train::run_batch_train_with_env(
                &prs,
                heavy,
                &approved,
                &batch,
                &mut host,
                out,
                &|name| std::env::var_os(name),
            )
        }
        crate::merge_train::Args::Manifest(args, manifest) => {
            let (prs, options_of, subjects) = match *args {
                crate::merge_train::Args::Train(prs, merge, approved, heavy, subjects) => {
                    (prs, (merge, approved, heavy, None), subjects)
                }
                crate::merge_train::Args::BatchTrain(prs, approved, heavy, subjects, batch) => {
                    (prs, (true, approved, heavy, Some(batch)), subjects)
                }
                crate::merge_train::Args::Single(..) | crate::merge_train::Args::Manifest(..) => {
                    return Err("--manifest needs --train".into());
                }
            };
            let (merge, approved, heavy, batch) = options_of;
            let mut host = train_host(root, &subjects)?;
            let options = crate::merge_train::Options {
                merge,
                heavy,
                owner_approved: &approved,
                batch: batch.as_ref(),
                manifest: Some(&manifest),
            };
            crate::merge_train::run_with_options(&prs, &options, &mut host, out, &|name| {
                std::env::var_os(name)
            })
        }
    }
}

/// The train host, recreating `<subjects>.trees` for the run's entry records.
fn train_host(root: &Path, subjects: &str) -> R<SystemHost> {
    let mut host = SystemHost::new(root);
    host.train = true;
    let path = format!("{subjects}.trees");
    host.trees_file = Some(std::fs::File::create(&path).map_err(|e| format!("{path}: {e}"))?);
    Ok(host)
}

/// The private batch remainder worker (#6063), run by the train in its locked group checkout
/// with the `cargo xtask` built from that checkout: plans the train gate with this checkout's
/// planner and runs only the steps outside the covered labels in the named file. It re-runs under
/// `$TESTSLOT` as `check` does. Exit 0 green (or nothing left to run), 1 red.
fn remainder_worker(root: &Path, args: &[String]) -> R<u8> {
    let [_, base, covered] = args else {
        return Err(format!(
            "usage: cargo xtask merge {REMAINDER_FLAG} <base> <covered labels file>"
        ));
    };
    let slot = std::env::var("TESTSLOT").ok();
    let wrapped = std::env::var_os("XTASK_UNDER_TESTSLOT").is_some();
    let this = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut full = vec!["merge".to_owned()];
    full.extend(args.iter().cloned());
    if let Some(command) = crate::check::wrap_command(slot.as_deref(), wrapped, &this, &full) {
        let (program, rest) = command.split_first().ok_or("empty testslot command")?;
        let status = Command::new(program)
            .args(rest)
            .env("XTASK_UNDER_TESTSLOT", "1")
            .status()
            .map_err(|e| format!("{program}: {e}"))?;
        return Ok(status
            .code()
            .and_then(|c| u8::try_from(c).ok())
            .unwrap_or(2));
    }
    let labels = std::fs::read_to_string(covered).map_err(|e| format!("{covered}: {e}"))?;
    let covered = labels.lines().map(str::to_owned).collect();
    let mut runner = crate::check::SystemRunner {
        root: root.to_path_buf(),
    };
    let green =
        crate::check::run_batch_remainder(base, &covered, &mut runner, &mut std::io::stdout())?;
    Ok(u8::from(!green))
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "tests write scratch files synchronously, outside any Tokio worker"
)]
mod tests {
    use super::*;

    /// #12: only whole `advisory:` lines, in order, even far apart in a long log; a missing log
    /// gives none and an unreadable one a warning.
    #[test]
    fn advisory_report_keeps_only_advisory_lines() {
        let dir = crate::tempdir::TempDir::new().unwrap();
        let path = dir.path().join("gate.log");
        let filler = "x".repeat(4096);
        let text = format!(
            "advisory: A a 1.0.0: patched ranges >=1.0.1\n{filler}\n  advisory: indented\nstep deny-advisories: FAIL\nadvisory: refresh failed: timed out\n"
        );
        std::fs::write(&path, text).unwrap();
        let log = path.display().to_string();
        assert_eq!(
            advisory_report(&log),
            [
                "advisory: A a 1.0.0: patched ranges >=1.0.1",
                "advisory: refresh failed: timed out"
            ]
        );
        let missing = dir.path().join("none.log").display().to_string();
        assert_eq!(advisory_report(&missing), Vec::<String>::new());
        let unreadable = advisory_report(&dir.path().display().to_string());
        assert_eq!(unreadable.len(), 1, "{unreadable:?}");
        assert!(
            unreadable[0].starts_with("warn: gate log "),
            "{unreadable:?}"
        );
    }
    use std::time::Duration;

    #[test]
    fn green_ignores_result_inside_panic_output() {
        let panic = r#"thread 'gate' panicked: Output { stdout: "...check-result: ok=1 failed=1 not_run=0 held=0..." }"#;
        let result = "check-result: ok=32 failed=0 not_run=0 held=0";
        let log = format!("{panic}\n{result}\n");
        assert_eq!(check_result_line(&log), Some(result));
        assert!(is_green(0, &log));
    }

    #[test]
    fn duplicate_result_lines_stay_red() {
        let green = "check-result: ok=32 failed=0 not_run=0 held=0";
        for log in [
            format!("{green}\n{green}"),
            format!("check-result: ok=1 failed=1 not_run=0 held=0\n{green}"),
        ] {
            assert_eq!(check_result_line(&log), None);
            assert!(!is_green(0, &log), "{log}");
        }
    }

    #[test]
    fn duplicate_tags_within_one_result_line_stay_red() {
        let log = "check-result: ok=32 failed=0 not_run=0 held=0 check-result: ok=1 failed=1 not_run=0 held=0";
        assert_eq!(check_result_line(log), None);
        assert!(!is_green(0, log));
    }

    #[test]
    fn embedded_results_do_not_change_terminal_line_rules() {
        let panic = r#"thread 'gate' panicked: Output { stdout: "...check-result: ok=1 failed=1 not_run=0 held=0..." }"#;
        let result = "check-result: ok=32 failed=0 not_run=0 held=0";
        let accepted = format!(
            "{panic}\n{result}\n\n   \n    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.42s\n   Doc-tests xtask\n"
        );
        assert_eq!(check_result_line(&accepted), Some(result));
        assert!(is_green(0, &accepted));

        for log in [
            format!("{panic}\n"),
            "  check-result: ok=32 failed=0 not_run=0 held=0\n".to_owned(),
            format!("{result}\nthread 'gate' panicked: late output\n"),
        ] {
            assert_eq!(check_result_line(&log), None);
            assert!(!is_green(0, &log), "{log}");
        }
    }

    #[test]
    fn embedded_green_result_cannot_override_gate_failure() {
        let panic = r#"thread 'gate' panicked: Output { stdout: "...check-result: ok=32 failed=0 not_run=0 held=0..." }"#;
        for result in [
            "check-result: ok=32 failed=1 not_run=0 held=0",
            "check-result: ok=32 failed=0 not_run=1 held=0",
            "check-result: ok=0 failed=0 not_run=0 held=0",
            "check-result: ok=32 failed=0 held=0",
        ] {
            let log = format!("{panic}\n{result}\n");
            assert_eq!(check_result_line(&log), Some(result));
            assert!(!is_green(0, &log), "{result}");
        }

        let clean = format!("{panic}\ncheck-result: ok=32 failed=0 not_run=0 held=0\n");
        assert!(is_green(0, &clean));
        assert!(!is_green(1, &clean), "exit code");
    }

    #[test]
    fn held_steps_survive_embedded_result_output() {
        let panic = r#"thread 'gate' panicked: Output { stdout: "...check-result: ok=1 failed=0 not_run=0 held=0..." }"#;
        let result = "check-result: ok=32 failed=0 not_run=0 held=1";
        let log = format!("{panic}\n{result}\n");
        assert_eq!(check_result_line(&log), Some(result));
        assert!(held_hides_code(&log, "crates/xtask/src/merge.rs"));
        assert!(!held_hides_code(&log, "docs/README.md"));
    }

    #[test]
    fn system_host_commits_without_scratch() {
        let repo = crate::tempdir::TempDir::with_prefix("xtask-spec-commit").unwrap();
        let root = repo.path();
        ok(root, "git init -q", "").unwrap();
        ok(
            root,
            "git -c user.name=test -c user.email=test@localhost -c commit.gpgsign=false commit -q --allow-empty -m",
            "base",
        )
        .unwrap();
        let base = ok(root, "git rev-parse HEAD", "").unwrap();
        let base = base.trim();
        let tree = ok(root, "git show -s --format=%T HEAD", "").unwrap();
        let mut host = SystemHost::new(root);
        let commit = host.commit_tree(tree.trim(), &[base]).unwrap();

        let parent = ok(root, &format!("git rev-parse {commit}^"), "").unwrap();
        assert_eq!(parent.trim(), base);
        assert_eq!(host.main_tree(&commit).unwrap(), tree.trim());
        assert_eq!(ok(root, "git rev-parse HEAD", "").unwrap().trim(), base);
        assert!(host.scratch.is_none());
    }

    fn controlled_slot_burst(dir: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;

        let burst = dir.join("burst.sh");
        std::fs::write(
            &burst,
            r#"#!/bin/sh
set -eu
base=$(git rev-parse HEAD^)
test "$*" = "run -- cargo xtask check pr --train --base $base"
test "$BURST_WARM_MAX" = 0
test "$BURST_LOST_EXIT" = 76
test "$BURST_MACHINE_EXIT" = 1
test "$CARGO_TARGET_DIR" = "$FIXTURE_GATE/target"
commit=$(git rev-parse HEAD)
slot=$(cat crates/sample/slot)
if [ ! -e docs/retired.rs ]; then slot=3; fi
case "$slot" in 1|3) test "$BURST_ARCH" = x86_64 ;; esac
printf 'gate-started: slot=%s commit=%s base=%s worktree=%s\n' "$slot" "$commit" "$base" "$PWD"
report="target/nextest/$BURST_COPYBACK_JUNIT/junit.xml"
mkdir -p "$(dirname "$report")"
case "$slot" in
    machine-*)
        if [ ! -e target/retrying ]; then
            touch target/retrying
            echo stale > "$report"
            echo 'check-result: ok=999 failed=0 not_run=0'
            exit 77
        fi
        test ! -e "$report"
        case "$slot" in
            machine-park) exit 75 ;;
            machine-stop) exit 77 ;;
            machine-block) exec sleep 15 ;;
            machine-lost) exit 0 ;;
        esac ;;
esac
printf '%s\n' "$commit" > "$report"
case "$slot" in
    2) exit 75 ;;
    1) held=1 ;;
    *) held=0 ;;
esac
printf 'check-result: ok=1 failed=0 not_run=0 held=%s\n' "$held"
printf 'burst: controlled slot complete\n'
"#,
        )
        .unwrap();
        std::fs::set_permissions(&burst, std::fs::Permissions::from_mode(0o700)).unwrap();
        burst
    }

    fn start_machine_slot(
        host: &mut SystemHost,
        slot: usize,
        pr: u64,
        plan: &str,
    ) -> (String, String) {
        let base = ok(&host.root, "git rev-parse HEAD", "")
            .unwrap()
            .trim()
            .to_owned();
        std::fs::write(
            host.root.join("crates/sample/slot"),
            format!("machine-{plan}"),
        )
        .unwrap();
        let commit = slot_commit(&host.root, plan);
        host.slot_start(slot, pr, &commit, &commit, &base, "")
            .unwrap();
        (commit, base)
    }

    fn wait_slot(host: &mut SystemHost, slot: usize) {
        let child = host.slots.get_mut(&slot).unwrap().child.as_mut().unwrap();
        child.wait().unwrap();
    }

    fn poll_slot(host: &mut SystemHost, slot: usize) -> R<Option<SlotEnd>> {
        wait_slot(host, slot);
        host.slot_poll(slot)
    }

    #[test]
    fn speculative_machine_retry_preserves_slot_ownership() {
        let fixture = crate::tempdir::TempDir::with_prefix("xtask-spec-retry").unwrap();
        let (mut host, _) = slot_fixture(&fixture);
        start_machine_slot(&mut host, 0, 10, "block");
        let (peer, _) = start_machine_slot(&mut host, 1, 11, "green");
        for slot in 0..2 {
            let dir = host.slots[&slot].scratch.1.clone();
            let log = host.slots[&slot].log.clone();
            assert!(poll_slot(&mut host, slot).unwrap().is_none());
            assert_eq!(host.slots[&slot].scratch.1, dir);
            assert_eq!(host.slots[&slot].retry.first_log.as_ref(), Some(&log));
        }
        // The second slot completes while the first replacement is still outstanding.
        let end = poll_slot(&mut host, 1).unwrap().unwrap();
        assert!(end.gate.0);
        assert_eq!(Path::new(&end.gate.1).extension().unwrap(), "retry");
        assert_eq!(end.junit.unwrap().trim(), peer);
        let log = std::fs::read_to_string(end.gate.1).unwrap();
        assert!(log.contains(&peer) && !log.contains("ok=999"));
        let pid = host.slots[&0].child.as_ref().unwrap().id();
        host.slot_cancel(0).unwrap();
        if cfg!(target_os = "macos") {
            // The sandbox can deny ps. Signal zero probes just the child we owned.
            let probe = Command::new("kill")
                .env("LC_ALL", "C")
                .args(["-0", &pid.to_string()])
                .output()
                .unwrap();
            assert!(
                probe.status.code() == Some(1)
                    && probe.stdout.is_empty()
                    && probe.stderr.ends_with(b": No such process\n"),
                "cancelled child {pid}: {probe:?}"
            );
        } else {
            assert!(ps_dead(&host.root, &pid.to_string()));
        }
        host.slot_poll(0).unwrap_err();

        let (commit, base) = start_machine_slot(&mut host, 0, 10, "park");
        for cancel in [true, false] {
            assert!(poll_slot(&mut host, 0).unwrap().is_none());
            assert_eq!(poll_slot(&mut host, 0).unwrap().unwrap().code, 75);
            assert_eq!(host.parked_retries[&0].0, commit);
            if cancel {
                host.slot_cancel(0).unwrap();
                assert!(host.parked_retries.is_empty());
            }
            // Reusing even the same PR and commit is a new generation.
            host.slot_start(0, 10, &commit, &commit, &base, "").unwrap();
            assert!(host.parked_retries.is_empty());
        }
        assert!(poll_slot(&mut host, 0).unwrap().is_none());
        assert_eq!(poll_slot(&mut host, 0).unwrap().unwrap().code, 75);
        // An unrelated PR cannot consume the budget. A different checkout cannot inherit it.
        assert!(host.train_retry(11).unwrap().first_log.is_none());
        assert!(host.parked_retries.contains_key(&0));
        host.scratch = Some(Workspace::Fresh(
            host.fresh_worktree("fallback", &base).unwrap(),
        ));
        assert!(host.train_retry(10).unwrap().first_log.is_none());
        assert!(host.parked_retries.is_empty());
        start_machine_slot(&mut host, 0, 12, "stop");
        assert!(poll_slot(&mut host, 0).unwrap().is_none());
        assert!(
            poll_slot(&mut host, 0)
                .unwrap_err()
                .contains("burst exit 77")
        );
        assert!(host.slots.is_empty() && host.parked_retries.is_empty());
    }

    #[test]
    fn machine_retry_transition_cases() {
        use MachineAction::{Finish, Retry, Stop};

        for code in 0..=i32::from(u8::MAX) {
            assert_eq!(
                machine_action(code, false),
                if code == 77 { Retry } else { Finish }
            );
            assert_eq!(
                machine_action(code, true),
                if code == 77 { Stop } else { Finish }
            );
        }
        let fixture = crate::tempdir::TempDir::with_prefix("xtask-spec-cases").unwrap();
        let (mut host, _) = slot_fixture(&fixture);
        for fault in ["cleanup", "launch", "cancel", "lost"] {
            start_machine_slot(&mut host, 0, 1, fault);
            wait_slot(&mut host, 0);
            let dir = host.slots[&0].scratch.1.clone();
            let first = host.slots[&0].log.clone();
            match fault {
                "cleanup" => {
                    let report = crate::test_budget::junit_path(&dir, crate::test_budget::PROFILE);
                    std::fs::remove_file(&report).unwrap();
                    std::fs::create_dir(&report).unwrap();
                    assert!(host.slot_poll(0).unwrap_err().contains("junit.xml"));
                }
                "launch" => {
                    host.slots.get_mut(&0).unwrap().command =
                        vec![dir.join("missing").display().to_string()];
                    assert!(host.slot_poll(0).unwrap_err().contains("missing"));
                }
                "cancel" => {
                    host.slot_cancel(0).unwrap();
                    host.slot_poll(0).unwrap_err();
                }
                _ => {
                    assert!(host.slot_poll(0).unwrap().is_none());
                    let end = poll_slot(&mut host, 0).unwrap().unwrap();
                    assert_eq!(end.code, 0);
                    assert!(!end.gate.0 && end.junit.is_none());
                }
            }
            assert!(host.slots.is_empty() && host.parked_retries.is_empty());
            assert!(first.exists() && !dir.exists() && !marker(&dir).exists());
        }
    }

    fn slot_commit(root: &Path, message: &str) -> String {
        ok(root, "git add -A -- crates", "").unwrap();
        ok(
            root,
            "git -c user.name=test -c user.email=test@localhost -c commit.gpgsign=false commit -q -m",
            message,
        )
        .unwrap();
        ok(root, "git rev-parse HEAD", "")
            .unwrap()
            .trim()
            .to_owned()
    }

    fn slot_fixture(fixture: &crate::tempdir::TempDir) -> (SystemHost, String) {
        let fixture_path = fixture.path().canonicalize().unwrap();
        let root = fixture_path.join("repo");
        std::fs::create_dir(&root).unwrap();
        ok(&root, "git init -q", "").unwrap();
        std::fs::create_dir_all(root.join("crates/sample")).unwrap();
        std::fs::write(
            root.join("crates/sample/Cargo.toml"),
            "[package]\nname = \"sample\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::create_dir(root.join("docs")).unwrap();
        std::fs::write(root.join("docs/retired.rs"), "// retired example\n").unwrap();
        ok(&root, "git add -- docs/retired.rs", "").unwrap();
        let base = slot_commit(&root, "base");
        let host = SystemHost {
            work: fixture_path.join("slots"),
            url: root.display().to_string(),
            root,
            burst: Some(controlled_slot_burst(&fixture_path)),
            train: true,
            ..SystemHost::default()
        };

        (host, base)
    }

    #[test]
    fn system_host_starts_three_isolated_speculative_gates() {
        let fixture = crate::tempdir::TempDir::with_prefix("xtask-spec-slots").unwrap();
        let (mut host, mut base) = slot_fixture(&fixture);
        let root = host.root.clone();
        let commit = |message: &str| slot_commit(&root, message);
        let mut expected = Vec::new();
        for slot in 0..3 {
            let pr = u64::try_from(slot + 1).unwrap();
            std::fs::write(root.join("crates/sample/slot"), slot.to_string()).unwrap();
            if slot == 1 {
                std::fs::create_dir_all(root.join("crates/kiln")).unwrap();
                std::fs::write(
                    root.join("crates/kiln/Cargo.toml"),
                    "[package]\nname = \"kiln\"\nversion = \"0.1.0\"\n",
                )
                .unwrap();
            }
            // Branch the next PR from its synthetic prefix, so check_build reads a real pull ref.
            ok(&root, &format!("git reset --soft {base}"), "").unwrap();
            let head = commit("pull head");
            ok(
                &root,
                &format!("git update-ref refs/pull/{pr}/head {head}"),
                "",
            )
            .unwrap();
            let Build::Clean(tree) = host.check_build(pr, &head, &base).unwrap() else {
                panic!("conflicting test prefix");
            };
            let prepared = host.commit_tree(&tree, &[&base]).unwrap();
            let records = format!(
                "entry #{pr}: base_tree={} tree={tree}\n",
                host.main_tree(&base).unwrap()
            );
            host.slot_start(slot, pr, &head, &prepared, &base, &records)
                .unwrap();
            let dir = &host.slots[&slot].scratch.1;
            assert_eq!(ok(dir, "git rev-parse HEAD", "").unwrap().trim(), prepared);
            assert_eq!(ok(&root, "git rev-parse HEAD", "").unwrap().trim(), head);
            expected.push((dir.clone(), prepared.clone(), base, records));
            base = prepared;
        }
        assert!(host.scratch.is_none());
        assert_eq!(host.slots.len(), 3);

        for (slot, (dir, commit, base, records)) in expected.into_iter().enumerate() {
            // Reap the fixture command without relying on timing to make the poll ready.
            host.slots
                .get_mut(&slot)
                .unwrap()
                .child
                .as_mut()
                .unwrap()
                .wait()
                .unwrap();
            let end = host.slot_poll(slot).unwrap().unwrap();
            assert_eq!(end.code, if slot == 2 { 75 } else { 0 });
            assert_eq!(end.gate.0, slot == 0);
            assert_eq!(end.junit.unwrap().trim(), commit);
            let log = std::fs::read_to_string(&end.gate.1).unwrap();
            let started = log
                .lines()
                .find(|line| line.starts_with("gate-started: "))
                .unwrap();
            assert_eq!(
                started,
                format!(
                    "gate-started: slot={slot} commit={commit} base={base} worktree={}",
                    dir.display()
                )
            );
            assert!(log.contains(&records));
            assert_eq!(
                log.contains("refused: held steps hide a code change"),
                slot == 1
            );
            let digest = ok(&root, "shasum -a 256", &end.gate.1).unwrap();
            assert_eq!(end.gate.2, digest.split_whitespace().next().unwrap());
            assert!(!dir.exists());
            eprintln!("{started}");
        }
        assert!(host.slots.is_empty());

        std::fs::write(root.join("docs/notes.md"), "Notes\n").unwrap();
        ok(&root, "git add -- docs/notes.md", "").unwrap();
        let head = commit("doc-only pull");
        let start_slot = |host: &mut SystemHost, pr, head: &str, base: &str| {
            let tree = host.main_tree(head).unwrap();
            let prepared = host.commit_tree(&tree, &[base]).unwrap();
            let records = format!(
                "entry #{pr}: base_tree={} tree={tree}\n",
                host.main_tree(base).unwrap()
            );
            host.slot_start(0, pr, head, &prepared, base, &records)
                .unwrap();
        };
        start_slot(&mut host, 4, &head, &base);
        assert!(host.slots[&0].child.is_none());
        let end = host.slot_poll(0).unwrap().unwrap();
        assert_eq!(end.code, 75);
        assert!(!end.gate.0);
        assert!(
            std::fs::read_to_string(end.gate.1)
                .unwrap()
                .contains("gate: parked (no crate selected)")
        );
        assert!(host.scratch.is_none());

        ok(&root, "git rm -- docs/retired.rs", "").unwrap();
        let removed = commit("remove Rust example");
        start_slot(&mut host, 5, &removed, &head);
        host.slots
            .get_mut(&0)
            .unwrap()
            .child
            .as_mut()
            .expect("a deleted Rust source requires the x86 host")
            .wait()
            .unwrap();
        let end = host.slot_poll(0).unwrap().unwrap();
        assert_eq!(end.code, 0);
        assert!(end.gate.0);
    }

    #[test]
    fn remote_loss_reader_refuses_symlink() {
        let dir = private_loss_dir().unwrap();
        let record = dir.path().join("record");
        let link = dir.path().join("link");
        std::fs::write(&record, "lost i-01234567 result-lost fresh\n").unwrap();
        std::os::unix::fs::symlink(&record, &link).unwrap();
        assert!(read_remote_loss_record(&link).is_none());
    }

    #[test]
    fn remote_loss_reader_refuses_oversize_record() {
        let dir = private_loss_dir().unwrap();
        let record = dir.path().join("record");
        std::fs::write(&record, "x".repeat(128)).unwrap();
        assert!(read_remote_loss_record(&record).is_some());
        std::fs::write(&record, "x".repeat(129)).unwrap();
        assert!(read_remote_loss_record(&record).is_none());
    }

    #[test]
    fn remote_loss_directory_mode_is_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = private_loss_dir().unwrap();
        let mode = std::fs::metadata(dir.path()).unwrap().permissions().mode();
        assert_eq!(mode & 0o7777, 0o700);
    }

    #[test]
    fn touches_merge_covers_the_queue_files() {
        for file in [
            "merge.rs",
            "merge_train.rs",
            "merge_queue.rs",
            "merge_spec.rs",
        ] {
            assert!(touches_merge(1, &format!("crates/xtask/src/{file}")).unwrap());
            assert!(!touches_merge(1, &format!("experiments/{file}")).unwrap());
        }
    }

    fn plant_report(dir: &Path) -> PathBuf {
        let report = crate::test_budget::junit_path(dir, crate::test_budget::PROFILE);
        drop(std::fs::create_dir_all(report.parent().unwrap_or(dir)));
        drop(std::fs::write(
            &report,
            "<testsuite><testcase name=\"stale\" classname=\"nimbus::it\"><flakyFailure/></testcase></testsuite>",
        ));
        report
    }

    const HEAD: &str = "1111111111111111111111111111111111111111";
    const TIP: &str = "2222222222222222222222222222222222222222";
    const TIMEOUT: &str = "gh api: net/http: TLS handshake timeout";

    /// A green one-PR host whose `gh` calls fail with the next scripted error, then succeed.
    struct Net {
        errors: Vec<String>,
        merge_errors: Vec<String>,
        merged: bool,
        calls: Vec<String>,
        waits: Vec<u64>,
        log: PathBuf,
    }
    impl Host for Net {
        fn main_tree(&mut self, _: &str) -> R<String> {
            Ok("tree".into())
        }
        fn pr(&mut self, _: u64) -> R<(String, String)> {
            Ok((HEAD.into(), "main".into()))
        }
        fn base_tip(&mut self, _: &str) -> R<String> {
            Ok(TIP.into())
        }
        fn build(&mut self, _: u64, _: &str, _: &str) -> R<Build> {
            Ok(Build::Clean("tree".into()))
        }
        fn gate(&mut self, _: u64, _: &str, _: &str) -> R<Gate> {
            Ok((true, self.log.display().to_string(), "digest".into()))
        }
        fn gate_junit(&mut self) -> R<Option<String>> {
            Ok(None)
        }
        fn changed_paths(&mut self, _: &str) -> R<String> {
            Ok(String::new())
        }
        fn gh(&mut self, line: &str, _: &str) -> R<()> {
            self.calls.push(line.to_owned());
            let errors = if line.starts_with("pr merge") {
                &mut self.merge_errors
            } else {
                &mut self.errors
            };
            if errors.is_empty() {
                Ok(())
            } else {
                Err(errors.remove(0))
            }
        }
        fn sleep(&mut self, wait: Duration) {
            self.waits.push(wait.as_secs());
        }
        fn merged_at(&mut self, _: u64, head: &str) -> R<bool> {
            Ok(self.merged && head == HEAD)
        }
    }

    static NEXT_NET_LOG: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    fn net(errors: &[&str], merge_errors: &[&str], merged: bool) -> (R<u8>, Net) {
        let id = NEXT_NET_LOG.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let log = std::env::temp_dir().join(format!(
            "net-{}-{id}-{}.log",
            std::process::id(),
            errors.len()
        ));
        let mut host = Net {
            errors: errors.iter().map(|e| (*e).to_owned()).collect(),
            merge_errors: merge_errors.iter().map(|e| (*e).to_owned()).collect(),
            merged,
            calls: Vec::new(),
            waits: Vec::new(),
            log,
        };
        let code = run_merge(7, Some("subject (#7)"), &mut host, &mut Vec::new());
        (code, host)
    }

    fn count(host: &Net, what: &str) -> usize {
        host.calls.iter().filter(|c| c.starts_with(what)).count()
    }

    #[test]
    fn two_timeouts_on_the_status_post_then_success_merges() {
        let (code, host) = net(&[TIMEOUT, TIMEOUT], &[], false);
        assert_eq!(code, Ok(0));
        assert_eq!(count(&host, "api"), 3);
        assert_eq!(count(&host, "pr merge"), 1);
        assert_eq!(host.waits, [2, 4]);
    }

    #[test]
    fn five_timeouts_exit_with_the_last_error_after_four_waits() {
        let last = "gh api: dial tcp: i/o timeout";
        let (code, host) = net(&[TIMEOUT, TIMEOUT, TIMEOUT, TIMEOUT, last], &[], false);
        assert_eq!(code, Err(last.to_owned()));
        assert_eq!(count(&host, "api"), 5);
        assert_eq!(count(&host, "pr merge"), 0);
        assert_eq!(host.waits, [2, 4, 8, 16]);
    }

    #[test]
    fn a_422_fails_at_once() {
        let refused = "gh: Unprocessable Entity (HTTP 422)";
        let (code, host) = net(&[refused], &[], false);
        assert_eq!(code, Err(refused.to_owned()));
        assert_eq!(count(&host, "api"), 1);
        assert_eq!(host.waits, [0_u64; 0]);
    }

    #[test]
    fn a_merge_that_times_out_is_retried_when_the_pr_is_open() {
        let (code, host) = net(&[], &[TIMEOUT, TIMEOUT], false);
        assert_eq!(code, Ok(0));
        assert_eq!(count(&host, "pr merge"), 3);
        assert_eq!(host.waits, [2, 4]);
    }

    #[test]
    fn a_merge_that_times_out_but_the_pr_is_merged_counts_as_merged() {
        let (code, host) = net(&[], &[TIMEOUT], true);
        assert_eq!(code, Ok(0));
        assert_eq!(count(&host, "pr merge"), 1);
        assert_eq!(host.waits, [0_u64; 0]);
    }

    #[test]
    fn a_merge_that_times_out_five_times_with_the_pr_open_fails() {
        let (code, host) = net(&[], &[TIMEOUT; 5], false);
        assert_eq!(code, Err(TIMEOUT.to_owned()));
        assert_eq!(count(&host, "pr merge"), 5);
        assert_eq!(host.waits, [2, 4, 8, 16]);
    }

    #[test]
    fn a_merge_that_times_out_but_landed_counts_as_merged() {
        let mut host = Net {
            errors: Vec::new(),
            merge_errors: vec![TIMEOUT.into()],
            merged: true,
            calls: Vec::new(),
            waits: Vec::new(),
            log: PathBuf::new(),
        };
        let mut said = Vec::new();
        let merge = Some((7, HEAD));
        let done = gh_retry(&mut host, "pr merge 7", "s", merge, &mut |l| said.push(l));
        assert_eq!(done, Ok(()));
        assert_eq!(host.calls.len(), 1);
        assert_eq!(host.waits, [0_u64; 0]);
        assert!(said.iter().any(|l| l.contains("is merged")), "{said:?}");
    }

    #[test]
    fn transient_errors_are_the_network_and_server_ones_only() {
        for e in [
            "TLS handshake timeout",
            "read tcp: i/o timeout",
            "connection reset by peer",
            "connect: connection refused",
            "gh: Bad Gateway (HTTP 502)",
            "HTTP 503: Service Unavailable",
            "You have exceeded a secondary rate limit",
        ] {
            assert!(transient(e), "{e}");
        }
        for e in [
            "HTTP 422",
            "HTTP 404: Not Found",
            "HTTP 403: Forbidden",
            "http 5",
            "Head branch was modified",
        ] {
            assert!(!transient(e), "{e}");
        }
    }

    #[test]
    fn parse_merged_requires_merged_state_and_matching_head() {
        assert!(parse_merged(&format!("MERGED\t{HEAD}\n"), HEAD));
        assert!(parse_merged(&format!("MERGED\t{HEAD}"), HEAD));
        assert!(!parse_merged(&format!("MERGED\t{TIP}\n"), HEAD));
        assert!(!parse_merged(&format!("OPEN\t{HEAD}\n"), HEAD));
        assert!(!parse_merged("", HEAD));
        assert!(!parse_merged(&format!("MERGED\t{HEAD}\textra\n"), HEAD));
        assert!(!parse_merged(&format!("MERGED {HEAD}\n"), HEAD));
        assert!(!parse_merged("MERGED\n", HEAD));
        // A head that is only a prefix or an extension of the wanted one, and a state that only
        // starts with MERGED, are not a match.
        assert!(!parse_merged(
            &format!("MERGED\t{}\n", HEAD.get(..12).unwrap()),
            HEAD
        ));
        assert!(!parse_merged(&format!("MERGED\t{HEAD}0\n"), HEAD));
        assert!(!parse_merged(&format!("MERGEDX\t{HEAD}\n"), HEAD));
        assert!(!parse_merged(&format!("merged\t{HEAD}\n"), HEAD));
    }

    #[test]
    fn net_gives_distinct_log_paths_for_same_error_count() {
        let (_, first) = net(&[], &[], false);
        let (_, second) = net(&[], &[], false);
        assert_ne!(first.log, second.log);
        // Each path sits in the temp dir and carries a counter that only grows, so no later
        // call can land on an earlier path.
        let counter = |log: &Path| -> usize {
            assert_eq!(log.parent(), Some(std::env::temp_dir().as_path()));
            let name = log.file_name().unwrap().to_str().unwrap().to_owned();
            let stem = name.strip_suffix(".log").unwrap();
            stem.split('-').nth(2).unwrap().parse().unwrap()
        };
        let (_, third) = net(&[], &[], false);
        assert!(counter(&first.log) < counter(&second.log));
        assert!(counter(&second.log) < counter(&third.log));
    }

    #[test]
    fn the_gate_clears_a_stale_report_before_its_command_runs() {
        let dir = std::env::temp_dir().join(format!("xtask-stale-junit-{}", std::process::id()));
        drop(std::fs::create_dir_all(&dir));
        let report = plant_report(&dir);
        let log = dir.join("gate.log");
        // The command does not write a report, as when clippy fails before the test step.
        let command = ["true".to_owned()];
        let result = run_fresh_gate_in(&dir, &log, &command, &dir.join("target"), "");
        assert!(result.is_ok(), "{result:?}");
        assert!(!report.exists(), "a stale report must not reach the gate");
        drop(std::fs::remove_dir_all(&dir));
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_clear_keeps_the_flakes_and_warns() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = std::env::temp_dir().join(format!("xtask-clear-junit-{}", std::process::id()));
        drop(std::fs::create_dir_all(&dir));
        let report = plant_report(&dir);
        let parent = report.parent().unwrap_or(&dir).to_owned();
        drop(std::fs::set_permissions(
            &parent,
            std::fs::Permissions::from_mode(0o555),
        ));
        let got = SystemHost::read_and_clear_junit(&dir);
        drop(std::fs::set_permissions(
            &parent,
            std::fs::Permissions::from_mode(0o755),
        ));
        drop(std::fs::remove_dir_all(&dir));
        let (xml, warning) = got.expect("a failed clear is not an error");
        assert!(xml.is_some_and(|x| x.contains("stale")));
        assert!(warning.is_some_and(|w| w.starts_with("warn: gate junit not cleared:")));
    }

    #[test]
    fn gate_junit_returns_the_report_and_clears_it() {
        let dir = std::env::temp_dir().join(format!("xtask-read-junit-{}", std::process::id()));
        drop(std::fs::create_dir_all(&dir));
        let report = plant_report(&dir);
        let mut host = SystemHost {
            scratch: Some(Workspace::Fresh(Scratch(
                PathBuf::from("/nonexistent"),
                dir.clone(),
            ))),
            ..SystemHost::default()
        };
        let xml = host.gate_junit().expect("report is readable");
        assert!(xml.is_some_and(|x| x.contains("stale")));
        assert!(!report.exists(), "the report is cleared once read");
        assert_eq!(host.gate_junit(), Ok(None));
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn git_output_within_kills_a_child_that_outlives_the_deadline() {
        let started = std::time::Instant::now();
        let err = git_output_within(Command::new("sleep").arg("30"), Duration::from_millis(100))
            .expect_err("a 30 s child must hit a 100 ms deadline");
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the child was killed, not waited for"
        );
    }

    #[test]
    fn git_output_within_returns_the_output_of_a_child_that_exits_in_time() {
        let out = git_output_within(Command::new("echo").arg("done"), Duration::from_secs(10))
            .expect("echo exits at once");
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "done");
    }

    /// A `.git` file that points nowhere makes `git rev-parse` exit non-zero: the warning path
    /// returns `None`, and `gate_dir` falls back to the canonical checkout path.
    #[test]
    fn git_common_dir_is_none_when_git_exits_non_zero() {
        let root = std::env::temp_dir().join(format!("xtask-gitdir-bad-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("create scratch dir");
        std::fs::write(root.join(".git"), "gitdir: /nonexistent/xtask-bad-gitdir\n")
            .expect("write bad .git file");
        let common = git_common_dir(&root);
        let gate = gate_dir(&root, &root);
        drop(std::fs::remove_dir_all(&root));
        assert_eq!(common, None, "a failing git call yields no common dir");
        assert!(
            gate.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("xtask-gate-")),
            "gate_dir still names a gate directory"
        );
    }
}
