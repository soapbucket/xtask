//! `check batch --hosts <2|3>` (#5677): runs the merge batch split across two or three burst
//! hosts at once and joins their logs into one verdict.
//!
//! The driver plans the full batch locally, moves the long units ([`UNITS`]) off shard 1 by
//! measured step times, and runs `burst.sh run -- cargo xtask check batch --shard <k>/<n>` for every
//! shard at once: shard 1 with `--except <moved steps>`, so a new batch step stays on shard 1, and
//! each other shard with `--only <its steps>`. Each burst call streams into
//! `target/xtask/batch-split/<head12>-<base12>-<pid>-<nanos>/shard-<k>.log`, which ends with a
//! `batch-transport:` line holding the call's exit status. The join then needs every call to exit
//! 0, every shard to print the same plan, and exactly one passing result per `run` step and one
//! skip line per `skip` step across the shards. Only then does it print the `batch-green:` record,
//! built by [`batch_state::record`] as a single-host run builds it. `index.log` names each step's
//! shard, host, result and log. A failed, refused or lost shard leaves the batch red: there is no
//! retry and no local fallback.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{BufRead as _, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, PoisonError};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use super::batch_state::{self, Found, Key, Mark};
use super::drive::{Kind, Plan, stderr_line};
use super::plan_batch::{
    BatchFlags, BatchRunner, Planned, Shard, plan_full, plan_steps, release_builds,
    shared_build_steps,
};
use super::select::{Selection, step_label};
use super::steps as spec;

/// The variable naming the burst launcher the driver runs, as `cargo xtask merge` does.
fn burst_env() -> String {
    crate::config::env("TRAIN_BURST")
}

/// The identity burst gives each remote host; a `--shard` run prints it.
const INSTANCE_ENV: &str = "BURST_INSTANCE_ID";

/// The `--shard` host identity when [`INSTANCE_ENV`] is unset: the Linux kernel's host name.
const HOSTNAME_FILE: &str = "/proc/sys/kernel/hostname";

/// Host identities that name no host.
const PLACEHOLDER_HOSTS: [&str; 5] = [
    "unknown",
    "none",
    "null",
    "localhost",
    "localhost.localdomain",
];

/// Burst exit when nothing ran on a remote host.
const BURST_REFUSED_EXIT: i32 = 75;

/// The exit the driver records for a burst call it could not start or wait on.
const NOT_STARTED_EXIT: i32 = 127;

/// Where each driver run writes its shard logs and index, relative to the root.
const SPLIT_DIR: &str = "target/xtask/batch-split";

/// Warm batch 2f45cdd26dc7 (Dec 14 2026). Keep the rounded seconds from #5677 for the
/// seven longest steps and the log's tenths for the remaining successful steps. A workspace adds
/// or overrides rows with the manifest's `[gate] step_secs`.
const MEASURED_SECS: &[(&str, f64)] = &[
    ("build-mid-size-pins", 598.0),
    ("test", 491.0),
    ("demo-m5", 423.0),
    // Every `miri <crate>` step without its own row.
    ("miri", 260.0),
    ("test-two-process", 246.0),
    ("test-filter-latency", 227.0),
    ("test-mid-size-pins", 226.0),
    ("fmt", 16.1),
    ("hygiene taplo", 0.1),
    ("hygiene typos", 0.3),
    ("command-table", 0.0),
    ("doc-links", 0.2),
    ("clippy", 104.5),
    ("clippy-fuzz-libfuzzer", 26.0),
    ("clippy-store-no-features", 11.4),
    ("clippy-store-s3-only", 17.1),
    ("clippy-store-gcs-only", 8.0),
    ("clippy-store-testing-only", 4.5),
    ("clippy-store-s3-gcs", 10.4),
    ("clippy-store-s3-testing", 7.0),
    ("clippy-store-gcs-testing", 6.4),
    ("clippy-store-s3-gcs-testing", 7.9),
    ("clippy-store-conformance", 18.0),
    ("release-check", 93.8),
    ("build-instr-stage", 91.0),
    ("build-compile", 0.4),
    ("build-compile e2e", 59.3),
    ("test-compile auth", 14.8),
    ("test-compile e2e", 58.5),
    ("test-compile formats", 11.4),
    ("test-compile gatekit", 0.1),
    ("test-compile index", 13.0),
    ("test-compile node", 47.3),
    ("test-compile store", 27.6),
    ("test-compile wire", 0.7),
    ("test-compile writer", 31.2),
    ("test-compile xtask", 4.2),
    ("doc", 20.6),
    ("doc-default auth", 6.9),
    ("test-doc auth", 1.9),
    ("doc-default formats", 3.6),
    ("test-doc formats", 3.7),
    ("doc-default index", 9.6),
    ("test-doc index", 2.2),
    ("doc-default node", 11.2),
    ("test-doc node", 11.4),
    ("doc-default store", 10.9),
    ("test-doc store", 3.9),
    ("doc-default writer", 3.2),
    ("test-doc writer", 3.3),
    ("hosted-probe-build", 47.2),
    ("test-doctests", 15.1),
    ("test-lemma-aggregate", 1.1),
    ("test-formats-max-row", 1.5),
    ("test-node-max-write", 16.0),
    ("test-text-latency", 150.2),
    ("test-get-latency", 87.4),
    ("deny", 0.7),
    ("vet", 0.9),
    ("simd-x86 miri", 159.9),
    ("instr", 184.1),
    ("demo-m2", 29.4),
    ("fault-scan", 99.6),
    // All archive checks rounded to zero in this run.
    ("experiments-archive", 0.0),
];

/// Warm batch 2f45cdd26dc7 finished the test profile in 5m 10s before nextest started.
/// Charge this build once on a shard that runs shared tests without `test`.
const SHARED_BUILD_SECS: f64 = 310.0;

// M5 reads these files from its own checkout. Splitting the group would make M5 rerun both jobs.
const M5_WITH_EVIDENCE: &[&str] = &["demo-m5", "test-two-process", "test-text-latency"];

/// The units the driver may move off shard 1, each moved whole, and the step names each one
/// selects. Every other step stays on shard 1.
const UNITS: [(&str, &[&str]); 6] = [
    // The test waits for its release build, so the two always go together.
    ("pins", &["build-mid-size-pins", "test-mid-size-pins"]),
    ("demo-m5-evidence", M5_WITH_EVIDENCE),
    ("demo-m5", &["demo-m5"]),
    // Every planned `miri <crate>` step.
    ("miri", &["miri"]),
    ("test-two-process", &["test-two-process"]),
    ("test-filter-latency", &["test-filter-latency"]),
];

/// What `check batch --hosts` was asked to run.
pub(super) struct Request {
    /// How many burst hosts at most: 2 or 3.
    pub(super) hosts: usize,
    /// The `--base` every shard diffs from, passed on as given.
    pub(super) base: String,
    /// The optional plan flags, passed on to every shard.
    pub(super) flags: BatchFlags,
    /// The `--times` log, when given.
    pub(super) times: Option<String>,
}

/// The `batch-shard:` line a `--shard` run prints before `batch-plan:`.
pub(super) fn shard_line(shard: Shard, host: &str) -> String {
    format!("batch-shard: {}/{} host={host}", shard.k, shard.n)
}

/// The identity a `--shard` run prints: [`INSTANCE_ENV`], else [`HOSTNAME_FILE`].
///
/// # Errors
///
/// Returns why neither names a host.
pub(super) fn shard_host(runner: &mut dyn BatchRunner) -> Result<String, String> {
    if let Some(id) = runner.env_var(INSTANCE_ENV) {
        host_identity(Some(id), Ok(None))
    } else {
        let hostname = runner.read_file(HOSTNAME_FILE);
        host_identity(None, hostname)
    }
}

/// The host identity from `instance` ([`INSTANCE_ENV`]) when it is set, else from the trimmed
/// `hostname` file text.
///
/// # Errors
///
/// Returns why the chosen source names no host: missing, empty, not a plain token, or a
/// placeholder such as `unknown`.
pub(super) fn host_identity(
    instance: Option<String>,
    hostname: Result<Option<String>, String>,
) -> Result<String, String> {
    if let Some(id) = instance {
        return valid_host(&id)
            .map(|()| id)
            .map_err(|why| format!("check batch --shard: {INSTANCE_ENV} {why}"));
    }
    let text = hostname
        .map_err(|why| format!("check batch --shard: cannot read {HOSTNAME_FILE}: {why}"))?
        .ok_or_else(|| {
            format!(
                "check batch --shard: no host identity: {INSTANCE_ENV} is unset and \
                 {HOSTNAME_FILE} is missing"
            )
        })?;
    let name = text.trim().to_owned();
    valid_host(&name)
        .map(|()| name)
        .map_err(|why| format!("check batch --shard: {HOSTNAME_FILE} {why}"))
}

/// Refuses an identity that names no host.
fn valid_host(id: &str) -> Result<(), String> {
    if id.is_empty() {
        return Err("is empty".to_owned());
    }
    if id.len() > 253
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
    {
        return Err(format!(
            "`{}` is not a host name or instance id",
            id.escape_debug()
        ));
    }
    if PLACEHOLDER_HOSTS.contains(&id.to_ascii_lowercase().as_str()) {
        return Err(format!("`{id}` is a placeholder, not a host"));
    }
    Ok(())
}

/// How a planned step occupies its shard in the time model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lane {
    /// On the serial chain, in plan order.
    Chain,
    /// From the start of the run.
    Detached,
    /// From when the chain reaches it, beside the later chain steps.
    Beside,
    /// Skipped, held or missing: takes no time.
    Idle,
}

/// One step of the full plan as the time model sees it.
#[derive(Clone, Debug, PartialEq)]
struct Item {
    label: String,
    name: &'static str,
    lane: Lane,
    /// Runs from the `test` step's build.
    shared: bool,
}

/// The time-model view of `plans`, in plan order.
fn items(plans: &[Plan]) -> Vec<Item> {
    let shared = shared_build_steps();
    plans
        .iter()
        .map(|plan| Item {
            label: step_label(&plan.step),
            name: plan.step.name,
            lane: match plan.kind {
                Kind::Run => Lane::Chain,
                Kind::Detached => Lane::Detached,
                Kind::Beside => Lane::Beside,
                Kind::Held | Kind::Skip(_) | Kind::Missing(_) => Lane::Idle,
            },
            shared: shared.contains(&plan.step.name),
        })
        .collect()
}

/// Each step's estimated seconds.
struct Estimates {
    by_label: BTreeMap<String, f64>,
}

impl Estimates {
    /// [`MEASURED_SECS`], overridden by the manifest's `[gate] step_secs`, then by `times`.
    fn new(times: &BTreeMap<String, f64>) -> Self {
        let mut by_label: BTreeMap<String, f64> = MEASURED_SECS
            .iter()
            .map(|(label, secs)| ((*label).to_owned(), *secs))
            .collect();
        by_label.extend(
            crate::config::active()
                .gate
                .step_secs
                .iter()
                .map(|(label, secs)| (label.clone(), *secs)),
        );
        by_label.extend(times.iter().map(|(label, secs)| (label.clone(), *secs)));
        Self { by_label }
    }

    fn of(&self, item: &Item) -> f64 {
        if item.lane == Lane::Idle {
            return 0.0;
        }
        self.by_label
            .get(&item.label)
            .or_else(|| self.by_label.get(item.name))
            .copied()
            .unwrap_or(1.0)
    }
}

/// The predicted seconds of one shard that runs `items`, in plan order: chain steps one after
/// another, detached steps from 0, beside steps from when the chain reaches them, a step with an
/// `after` row ([`spec::StepSpec::after`]) no earlier than that step's end, and, on a shard whose
/// `test` build is not there (`build_ready` false and no `test` step), shared-build steps no
/// earlier than [`SHARED_BUILD_SECS`], charged once. The shard ends with its last step.
fn finish(items: &[&Item], est: &Estimates, build_ready: bool) -> f64 {
    let ready = build_ready
        || items
            .iter()
            .any(|item| item.name == "test" && item.lane != Lane::Idle);
    let (mut chain, mut last) = (0.0_f64, 0.0_f64);
    let mut ends: BTreeMap<&str, f64> = BTreeMap::new();
    for item in items.iter().filter(|item| item.lane != Lane::Idle) {
        let spec = spec::lookup(item.name);
        let mut start = spec
            .and_then(|row| row.after)
            .and_then(|after| ends.get(after).copied())
            .unwrap_or(0.0);
        // Partial plans without the complete evidence set run M5 independently.
        if let Some(row) = spec {
            start = row
                .reads
                .iter()
                .try_fold(start, |time, &name| {
                    ends.get(name).map(|&end| time.max(end))
                })
                .unwrap_or(start);
        }
        if item.shared && !ready {
            start = start.max(SHARED_BUILD_SECS);
        }
        if matches!(item.lane, Lane::Chain | Lane::Beside) {
            start = start.max(chain);
        }
        let end = start + est.of(item);
        if item.lane == Lane::Chain {
            chain = end;
        }
        let slot = ends.entry(item.name).or_insert(0.0);
        *slot = slot.max(end);
        last = last.max(end);
    }
    last
}

/// The items at the plan positions `at`, in plan order.
fn pick<'a>(items: &'a [Item], at: &BTreeSet<usize>) -> Vec<&'a Item> {
    at.iter().filter_map(|n| items.get(*n)).collect()
}

/// Whether the step `label` is one the name `name` selects, as `--only` and `--except` match.
fn label_is(label: &str, name: &str) -> bool {
    label
        .strip_prefix(name)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
}

/// The step names a unit of [`UNITS`] selects.
fn unit_steps(unit: &str) -> &'static [&'static str] {
    UNITS
        .iter()
        .find(|(name, _)| *name == unit)
        .map_or(&[], |(_, steps)| steps)
}

/// The units each launched shard runs and its predicted seconds. Shard 1 runs every step but
/// the units of the later shards; its units are the ones the model kept there.
#[derive(Clone, Debug, PartialEq)]
struct Split {
    shards: Vec<(Vec<&'static str>, f64)>,
    /// How many of the requested hosts got no unit and are not started.
    dropped: usize,
}

impl Split {
    /// The `--except` or `--only` flag and step names of the shard at index `at`.
    fn filter(&self, at: usize) -> (&'static str, Vec<&'static str>) {
        let steps = |units: &[&'static str]| -> Vec<&'static str> {
            units
                .iter()
                .flat_map(|unit| unit_steps(unit).iter().copied())
                .collect()
        };
        if at == 0 {
            let moved: Vec<&'static str> = self
                .shards
                .iter()
                .skip(1)
                .flat_map(|(units, _)| steps(units.as_slice()))
                .collect();
            ("--except", moved)
        } else {
            let only = self
                .shards
                .get(at)
                .map_or_default(|(units, _)| steps(units.as_slice()));
            ("--only", only)
        }
    }

    /// The selection the shard at index `at` runs.
    fn selection(&self, at: usize) -> Selection {
        let (flag, names) = self.filter(at);
        let names = names.into_iter().map(str::to_owned).collect();
        if flag == "--except" {
            Selection::Except(names)
        } else {
            Selection::Only(names)
        }
    }
}

/// Places each runnable unit, longest first (ties by name), on the shard whose predicted end is
/// lowest once the unit is added (ties to the lowest shard). Shard 1 starts with every step that
/// is in no unit. A shard that gets no unit is dropped, so no host is started for nothing.
fn partition(items: &[Item], est: &Estimates, hosts: usize) -> Split {
    let reuse = M5_WITH_EVIDENCE.iter().all(|&name| {
        items
            .iter()
            .any(|item| item.name == name && item.lane != Lane::Idle)
    });
    let mut units: Vec<(f64, &'static str, BTreeSet<usize>)> = UNITS
        .iter()
        .filter(|(unit, _)| match *unit {
            "demo-m5-evidence" => reuse,
            "demo-m5" | "test-two-process" => !reuse,
            _ => true,
        })
        .filter_map(|(unit, steps)| {
            let at: BTreeSet<usize> = items
                .iter()
                .enumerate()
                .filter(|(_, item)| steps.iter().any(|step| label_is(&item.label, step)))
                .map(|(n, _)| n)
                .collect();
            let runs = pick(items, &at).iter().any(|item| item.lane != Lane::Idle);
            runs.then(|| (finish(&pick(items, &at), est, true), *unit, at))
        })
        .collect();
    units.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(b.1)));
    let moving: BTreeSet<usize> = units
        .iter()
        .flat_map(|(_, _, at)| at.iter().copied())
        .collect();
    let mut shards: Vec<(BTreeSet<usize>, Vec<&'static str>)> =
        std::iter::repeat_with(|| (BTreeSet::new(), Vec::new()))
            .take(hosts.max(1))
            .collect();
    if let Some((first, _)) = shards.first_mut() {
        first.extend((0..items.len()).filter(|n| !moving.contains(n)));
    }
    for (_, unit, at) in &units {
        let mut best: Option<(f64, usize)> = None;
        for (shard, (set, _)) in shards.iter().enumerate() {
            let mut with = set.clone();
            with.extend(at.iter().copied());
            let secs = finish(&pick(items, &with), est, false);
            if best.is_none_or(|(low, _)| secs < low) {
                best = Some((secs, shard));
            }
        }
        if let Some((set, names)) = best.and_then(|(_, shard)| shards.get_mut(shard)) {
            set.extend(at.iter().copied());
            names.push(*unit);
        }
    }
    let mut kept = Vec::new();
    let mut dropped = 0;
    for (shard, (set, names)) in shards.into_iter().enumerate() {
        if shard > 0 && names.is_empty() {
            dropped += 1;
            continue;
        }
        kept.push((names, finish(&pick(items, &set), est, false)));
    }
    Split {
        shards: kept,
        dropped,
    }
}

/// Refuses a split whose shards do not run every step of `plans` exactly once, each shard's
/// selection applied as the shard applies it (release builds kept with their steps). Returns each
/// shard's labels.
///
/// # Errors
///
/// Returns the step that no shard or two shards would run, or a selection error.
fn check_cover(plans: &[Plan], split: &Split) -> Result<Vec<Vec<String>>, String> {
    let mut owner: BTreeMap<String, usize> = BTreeMap::new();
    let mut per_shard = Vec::new();
    for at in 0..split.shards.len() {
        let (kept, _) = split
            .selection(at)
            .apply_keeping(plans.to_vec(), &release_builds())
            .map_err(|why| format!("check batch --hosts: shard {}: {why}", at + 1))?;
        let labels: Vec<String> = kept.iter().map(|plan| step_label(&plan.step)).collect();
        for label in &labels {
            if let Some(other) = owner.insert(label.clone(), at) {
                return Err(format!(
                    "check batch --hosts: step {label} would run on shards {} and {}",
                    other + 1,
                    at + 1
                ));
            }
        }
        per_shard.push(labels);
    }
    if let Some(plan) = plans
        .iter()
        .find(|plan| !owner.contains_key(&step_label(&plan.step)))
    {
        return Err(format!(
            "check batch --hosts: no shard would run step {}",
            step_label(&plan.step)
        ));
    }
    Ok(per_shard)
}

/// The seconds of a whole `ok (<secs>s)` result.
fn ok_secs(result: &str) -> Option<f64> {
    seconds(result.strip_prefix("ok (")?.strip_suffix(')')?)
}

fn seconds(value: &str) -> Option<f64> {
    let secs = value.strip_suffix('s')?;
    if secs.is_empty() || !secs.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return None;
    }
    secs.parse::<f64>().ok().filter(|secs| secs.is_finite())
}

/// The step times of an earlier run's log: each whole `step <label>: ok (<secs>s)` line of a full
/// `check batch` log, and each `batch-index: step <label> ... result=ok (<secs>s) log=...` line of
/// a split `index.log`. A later line for a label wins.
///
/// # Errors
///
/// Returns why the log gives no time.
fn read_times(text: &str) -> Result<BTreeMap<String, f64>, String> {
    let mut times = BTreeMap::new();
    for line in text.lines() {
        let found = if let Some(rest) = line.strip_prefix("batch-index: step ") {
            rest.split_once(" shard=").and_then(|(label, tail)| {
                let result = tail.split_once(" result=")?.1.rsplit_once(" log=")?.0;
                Some((label, ok_secs(result)?))
            })
        } else {
            line.strip_prefix("step ")
                .and_then(|rest| rest.split_once(": "))
                .and_then(|(label, result)| Some((label, ok_secs(result)?)))
        };
        if let Some((label, secs)) = found.filter(|(label, _)| !label.is_empty()) {
            times.insert(label.to_owned(), secs);
        }
    }
    if times.is_empty() {
        return Err("no whole `step <label>: ok (<secs>s)` or `batch-index:` ok line".to_owned());
    }
    Ok(times)
}

/// Whether `path` is a file with an execute bit.
fn executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

/// Whether `commit` is 40 lowercase hex characters.
fn is_sha(commit: &str) -> bool {
    commit.len() == 40
        && commit
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The first 12 characters of a commit.
fn short(commit: &str) -> &str {
    commit.get(..12).unwrap_or(commit)
}

/// A new directory for this driver run, never one an earlier run wrote.
///
/// # Errors
///
/// Returns why it cannot be made.
fn run_dir(root: &Path, head: &str, from: &str) -> Result<PathBuf, String> {
    let parent = root.join(SPLIT_DIR);
    std::fs::create_dir_all(&parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    let mut last = String::new();
    for bump in 0..64_u128 {
        let dir = parent.join(format!(
            "{}-{}-{}-{}",
            short(head),
            short(from),
            std::process::id(),
            nanos.saturating_add(bump)
        ));
        match std::fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                last = dir.display().to_string();
            }
            Err(e) => return Err(format!("{}: {e}", dir.display())),
        }
    }
    Err(format!("{last}: every new run directory name is taken"))
}

/// One burst call to make.
struct Launch {
    shard: Shard,
    /// The command after `burst.sh run --`.
    command: Vec<String>,
}

/// One burst call made: its log and exit status.
struct Ran {
    shard: Shard,
    log: PathBuf,
    exit: i32,
    wall: f64,
}

/// The exit code of a child: its code, or 128 plus the signal that ended it.
fn exit_code(status: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt as _;
    status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal))
        .unwrap_or(NOT_STARTED_EXIT)
}

/// Copies whole lines from `pipe` to `sink` until the pipe ends.
fn copy_lines(pipe: impl Read, sink: &Mutex<File>) -> Result<(), String> {
    let mut reader = BufReader::new(pipe);
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = reader
            .read_until(b'\n', &mut line)
            .map_err(|e| e.to_string())?;
        if read == 0 {
            return Ok(());
        }
        if !line.ends_with(b"\n") {
            line.push(b'\n');
        }
        sink.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .write_all(&line)
            .map_err(|e| e.to_string())?;
    }
}

/// Runs `env BURST_GATE_MERGE_STREAMS=1 BURST_LOST_EXIT=76 <burst> run -- <command>` in `root`,
/// streaming its stdout and stderr into `temp` until both pipes end, and returns its exit code.
///
/// # Errors
///
/// Returns why the call could not start, or its output could not be kept whole.
fn capture(root: &Path, burst: &str, command: &[String], temp: &Path) -> Result<i32, String> {
    let file = File::create(temp).map_err(|e| format!("{}: {e}", temp.display()))?;
    let sink = Mutex::new(file);
    let mut child = Command::new("env")
        .arg("BURST_GATE_MERGE_STREAMS=1")
        .arg(format!(
            "BURST_LOST_EXIT={}",
            crate::merge::REMOTE_LOST_EXIT
        ))
        .arg(burst)
        .args(["run", "--"])
        .args(command)
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot start {burst}: {e}"))?;
    let mut pipes: Vec<Box<dyn Read + Send>> = Vec::with_capacity(2);
    if let Some(stdout) = child.stdout.take() {
        pipes.push(Box::new(stdout));
    }
    if let Some(stderr) = child.stderr.take() {
        pipes.push(Box::new(stderr));
    }
    let copied: Result<(), String> = std::thread::scope(|scope| {
        let mut readers = Vec::new();
        let mut started = Ok(());
        for pipe in pipes {
            let sink = &sink;
            match std::thread::Builder::new()
                .name("batch-split-pipe".to_owned())
                .spawn_scoped(scope, move || copy_lines(pipe, sink))
            {
                Ok(reader) => readers.push(reader),
                Err(e) => started = Err(format!("cannot start a pipe reader: {e}")),
            }
        }
        readers.into_iter().fold(started, |result, reader| {
            let copied = reader
                .join()
                .unwrap_or_else(|_| Err("a pipe reader panicked".to_owned()));
            result.and(copied)
        })
    });
    let status = child
        .wait()
        .map_err(|e| format!("cannot wait for {burst}: {e}"))?;
    copied.map_err(|why| format!("the log of {burst} is not whole: {why}"))?;
    Ok(exit_code(status))
}

/// Makes one burst call: its log ends with the `batch-transport:` line and is renamed to
/// `shard-<k>.log` once the call has ended and its pipes are drained.
fn run_shard(root: &Path, burst: &str, dir: &Path, launch: &Launch) -> Ran {
    let Shard { k, n } = launch.shard;
    let log = dir.join(format!("shard-{k}.log"));
    let temp = dir.join(format!("shard-{k}.log.tmp"));
    let started = Instant::now();
    let (exit, why) = match capture(root, burst, &launch.command, &temp) {
        Ok(code) => (code, None),
        Err(why) => (NOT_STARTED_EXIT, Some(why)),
    };
    let wall = started.elapsed().as_secs_f64();
    let transport = format!("batch-transport: shard={k}/{n} exit={exit} wall={wall:.1}s\n");
    let footer = match why {
        Some(why) => format!("batch-split: {why}\n{transport}"),
        None => transport,
    };
    let kept = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&temp)
        .and_then(|mut file| file.write_all(footer.as_bytes()))
        .and_then(|()| std::fs::rename(temp.as_path(), log.as_path()));
    if let Err(e) = kept {
        stderr_line(&format!(
            "batch-split: shard {k}/{n}: {}: {e}",
            log.display()
        ));
    }
    stderr_line(&format!(
        "batch-split: shard {k}/{n} ended: exit {exit} after {wall:.1}s ({})",
        log.display()
    ));
    Ran {
        shard: launch.shard,
        log,
        exit,
        wall,
    }
}

/// Makes every burst call at once and waits for all of them.
fn run_shards(root: &Path, burst: &str, dir: &Path, launches: &[Launch]) -> Vec<Ran> {
    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(launches.len());
        for launch in launches {
            handles.push(
                std::thread::Builder::new()
                    .name(format!("batch-shard-{}", launch.shard.k))
                    .spawn_scoped(scope, move || run_shard(root, burst, dir, launch)),
            );
        }
        handles
            .into_iter()
            .zip(launches)
            .map(|(handle, launch)| {
                handle
                    .ok()
                    .and_then(|handle| handle.join().ok())
                    .unwrap_or_else(|| Ran {
                        shard: launch.shard,
                        log: dir.join(format!("shard-{}.log", launch.shard.k)),
                        exit: NOT_STARTED_EXIT,
                        wall: 0.0,
                    })
            })
            .collect()
    })
}

/// The text of the log at `path`, with any byte that is not UTF-8 replaced; empty when it cannot
/// be read, which the join refuses as a log with no `batch-transport:` line.
fn read_lossy(path: &Path) -> String {
    let mut bytes = Vec::new();
    match File::open(path).and_then(|mut file| std::io::copy(&mut file, &mut bytes)) {
        Ok(_) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(_) => String::new(),
    }
}

/// One shard's finished log as the join reads it.
struct ShardLog {
    shard: Shard,
    path: String,
    text: String,
}

/// What one shard log shows.
#[derive(Default)]
struct Shown {
    host: Option<String>,
    plan: Option<String>,
    rows: Vec<(&'static str, String)>,
    oks: Vec<(String, String)>,
    results: Vec<(String, String)>,
}

/// The step state a `batch-step:` line names.
fn step_state(word: &str) -> Option<&'static str> {
    ["run", "skip", "held", "missing"]
        .into_iter()
        .find(|state| *state == word)
}

/// Keep the elapsed time so the summary must agree with the progress line.
fn ok_progress<'a>(line: &'a str, head: &str) -> Option<(&'a str, &'a str)> {
    let rest = line.strip_prefix("progress: step ")?;
    let (rest, line_head) = rest.rsplit_once(" head=")?;
    let (rest, at) = rest.rsplit_once(" at ")?;
    seconds(at)?;
    let (label, detail) = rest.strip_suffix(')')?.rsplit_once(": ok (")?;
    if line_head != head || label.is_empty() {
        return None;
    }
    if detail != "no mutable lines" {
        seconds(detail)?;
        batch_state::ok_label(line, head)?;
    }
    Some((label, detail))
}

/// Summary lines may include a note before the duration that progress omits.
fn summary_detail(result: &str) -> Option<&str> {
    let detail = result.strip_prefix("ok (")?.strip_suffix(')')?;
    Some(detail.rsplit_once("; ").map_or(detail, |(_, time)| time))
}

/// What a nonzero burst exit means.
fn burst_failure(code: i32) -> String {
    match code {
        BURST_REFUSED_EXIT => {
            "burst exit 75: nothing ran on the remote host; the shard is red".to_owned()
        }
        crate::merge::REMOTE_LOST_EXIT => "burst exit 76: contact or output was lost after the \
                                           remote run may have started; its log is no verdict"
            .to_owned(),
        NOT_STARTED_EXIT => {
            "exit 127: the burst call could not start, finish or keep its whole log".to_owned()
        }
        other => format!("burst exit {other}: the shard did not end green"),
    }
}

/// The exit code of a `batch-transport: shard=<k>/<n> exit=<code> wall=<secs>s` line for `shard`.
fn transport_exit(line: &str, shard: Shard) -> Result<i32, String> {
    let words: Vec<&str> = line
        .strip_prefix("batch-transport: ")
        .unwrap_or_default()
        .split(' ')
        .collect();
    let want = format!("shard={}/{}", shard.k, shard.n);
    match words.as_slice() {
        [named, exit, wall]
            if *named == want && wall.strip_prefix("wall=").and_then(seconds).is_some() =>
        {
            exit.strip_prefix("exit=")
                .and_then(|code| code.parse::<i32>().ok())
                .ok_or_else(|| format!("unreadable batch-transport line `{line}`"))
        }
        _ => Err(format!(
            "the batch-transport line `{line}` is not this shard's ({want})"
        )),
    }
}

/// Reads one shard log, adding each reason it is not a whole green shard to `problems`.
fn read_shard(log: &ShardLog, head: &str, problems: &mut Vec<String>) -> Shown {
    let Shard { k, n } = log.shard;
    let mut bad = |why: String| problems.push(format!("shard {k}/{n} ({}): {why}", log.path));
    let lines: Vec<&str> = log.text.lines().collect();
    let mut shown = Shown::default();

    let last = lines.iter().rposition(|line| !line.trim().is_empty());
    let transports: Vec<usize> = (0..lines.len())
        .filter(|n| {
            lines
                .get(*n)
                .is_some_and(|l| l.starts_with("batch-transport: "))
        })
        .collect();
    match transports.as_slice() {
        [at] if Some(*at) == last => {
            match transport_exit(lines.get(*at).copied().unwrap_or_default(), log.shard) {
                Ok(0) => {}
                Ok(code) => bad(burst_failure(code)),
                Err(why) => bad(why),
            }
        }
        [] => bad("no batch-transport line: the burst call's end was not recorded".to_owned()),
        _ => bad("the batch-transport line is not the one last line".to_owned()),
    }

    let shard_lines: Vec<&str> = lines
        .iter()
        .filter(|l| l.starts_with("batch-shard: "))
        .copied()
        .collect();
    let want = format!("batch-shard: {k}/{n} host=");
    match shard_lines.as_slice() {
        [line] => match line.strip_prefix(&want) {
            Some(id) => match valid_host(id) {
                Ok(()) => shown.host = Some(id.to_owned()),
                Err(why) => bad(format!("its host identity {why}")),
            },
            None => bad(format!("`{line}` is not shard {k}/{n}'s batch-shard line")),
        },
        _ => bad(format!("{} batch-shard lines, not one", shard_lines.len())),
    }

    let plans: Vec<usize> = (0..lines.len())
        .filter(|n| lines.get(*n).is_some_and(|l| l.starts_with("batch-plan: ")))
        .collect();
    let [plan_at] = plans.as_slice() else {
        bad(format!("{} batch-plan lines, not one", plans.len()));
        return shown;
    };
    let plan = lines.get(*plan_at).copied().unwrap_or_default();
    shown.plan = Some(plan.to_owned());
    let after: Vec<&str> = lines.iter().skip(plan_at + 1).copied().collect();
    for line in after.iter().filter(|l| l.starts_with("batch-step: ")) {
        let row = line
            .strip_prefix("batch-step: ")
            .and_then(|rest| rest.split_once(' '))
            .and_then(|(state, label)| Some((step_state(state)?, label.to_owned())))
            .filter(|(_, label)| !label.is_empty());
        match row {
            Some(row) => shown.rows.push(row),
            None => bad(format!("unreadable plan line `{line}`")),
        }
    }
    let steps = plan.rsplit_once(" steps=").map(|(_, count)| count);
    if steps != Some(shown.rows.len().to_string().as_str()) {
        bad(format!(
            "{} batch-step lines for `{plan}`",
            shown.rows.len()
        ));
    }
    if lines.iter().any(|l| l.starts_with("batch-green:")) {
        bad("a shard printed a batch-green record; only the join prints one".to_owned());
    }
    let results: Vec<&str> = lines
        .iter()
        .filter(|l| l.starts_with("check-result: "))
        .copied()
        .collect();
    let labels: BTreeSet<&str> = shown.rows.iter().map(|(_, label)| label.as_str()).collect();
    for line in &after {
        if line.starts_with("progress: step ") {
            match ok_progress(line, head) {
                Some((label, detail)) => shown.oks.push((label.to_owned(), detail.to_owned())),
                None => bad(format!("a step did not pass whole at this head: `{line}`")),
            }
        } else if let Some(rest) = line.strip_prefix("step ") {
            let Some((label, result)) = rest.split_once(": ") else {
                bad(format!("incomplete step summary `{line}`"));
                continue;
            };
            if !labels.contains(label) {
                bad(format!("unknown step `{label}`"));
            }
            if summary_detail(result).is_none() && !result.starts_with("skipped: ") {
                bad(format!("step {label}: {result}"));
            }
            shown.results.push((label.to_owned(), result.to_owned()));
        }
    }
    let count = shown.results.len();
    let clean = format!("check-result: selected={count} ok={count} failed=0 not_run=0 held=0");
    match results.as_slice() {
        [line] if *line == clean => {}
        [line] => bad(format!("expected `{clean}`, got `{line}`")),
        _ => bad(format!("{} check-result lines, not one", results.len())),
    }
    shown
}

/// The join of every shard log of one driver run.
struct Joined {
    /// One `batch-index:` line per step of the full plan, in plan order.
    index: Vec<String>,
    /// Each reason the batch is not green.
    problems: Vec<String>,
    /// The `batch-green:` record, only when there is no problem.
    record: Option<String>,
}

/// Joins `logs` for a batch at `head` diffed from `from`. The plan is the one every shard
/// printed, never the driver's own, which can differ on a host without the shards' tools;
/// `fallback` only names the steps in the index when no shard printed a plan.
fn join(head: &str, from: &str, logs: &[ShardLog], fallback: &[(&'static str, String)]) -> Joined {
    let mut problems = Vec::new();
    let n = logs.len();
    if !(2..=3).contains(&n) || !(1..=n).all(|k| logs.iter().any(|log| log.shard == Shard { k, n }))
    {
        problems.push("expected one log for each shard of a two or three host batch".to_owned());
    }
    for (name, commit) in [("head", head), ("base", from)] {
        if !is_sha(commit) {
            problems.push(format!(
                "the batch {name} `{commit}` is not 40 lowercase hex characters"
            ));
        }
    }
    let shown: Vec<Shown> = logs
        .iter()
        .map(|log| read_shard(log, head, &mut problems))
        .collect();
    let agreed = shown
        .iter()
        .find(|s| !s.rows.is_empty())
        .map(|s| s.rows.clone());
    let rows = agreed.clone().unwrap_or_else(|| fallback.to_vec());
    let key = Key::new(head, from, &rows);
    let want = batch_state::plan_line(&key, rows.len());
    if agreed.is_none() {
        problems.push("no shard printed a plan".to_owned());
    }
    for (log, read) in logs.iter().zip(&shown) {
        let Shard { k, n } = log.shard;
        if agreed
            .as_ref()
            .is_some_and(|agreed| read.plan.is_some() && *agreed != read.rows)
        {
            problems.push(format!(
                "shard {k}/{n} ({}) planned other steps than the first shard with a plan",
                log.path
            ));
        }
        if read.plan.as_ref().is_some_and(|plan| *plan != want) {
            problems.push(format!(
                "shard {k}/{n} ({}): its plan line is not `{want}`, the driver's head and base \
                 with the shards' steps",
                log.path
            ));
        }
    }
    if let Err(why) = batch_state::unique_labels(&rows) {
        problems.push(why);
    }
    let labels: BTreeSet<&str> = rows.iter().map(|(_, label)| label.as_str()).collect();
    for (log, read) in logs.iter().zip(&shown) {
        for (label, _) in read
            .oks
            .iter()
            .filter(|(label, _)| !labels.contains(label.as_str()))
        {
            problems.push(format!(
                "shard {}/{}: progress ok for `{label}`, which is not a step of the plan",
                log.shard.k, log.shard.n
            ));
        }
    }
    let mut found = Found::new();
    let mut index = Vec::new();
    for (state, label) in &rows {
        let oks: Vec<(usize, &str)> = shown
            .iter()
            .enumerate()
            .flat_map(|(at, read)| {
                read.oks
                    .iter()
                    .filter(|(ok, _)| ok == label)
                    .map(move |(_, detail)| (at, detail.as_str()))
            })
            .collect();
        let results: Vec<(usize, &str)> = shown
            .iter()
            .enumerate()
            .flat_map(|(at, read)| {
                read.results
                    .iter()
                    .filter(|(named, _)| named == label)
                    .map(move |(_, result)| (at, result.as_str()))
            })
            .collect();
        let whole = match (*state, oks.as_slice(), results.as_slice()) {
            ("run", [(ok_at, detail)], [(at, result)]) if ok_at == at => {
                summary_detail(result) == Some(*detail)
            }
            ("skip", [], [(_, result)]) => result
                .strip_prefix("skipped: ")
                .is_some_and(|reason| !reason.trim().is_empty()),
            ("run" | "skip", _, _) => false,
            (other, _, _) => {
                problems.push(format!("step {label} is {other} in the plan"));
                false
            }
        };
        if whole && *state == "run" {
            found.insert(label.clone(), Mark::Pass);
        } else if !whole && matches!(*state, "run" | "skip") {
            problems.push(format!(
                "step {label} ({state}): {} whole ok progress lines and {} result lines across \
                 the shards; it needs {} on one shard",
                oks.len(),
                results.len(),
                if *state == "run" {
                    "one of each"
                } else {
                    "one skip line and no ok"
                }
            ));
        }
        let attributed = match results.as_slice() {
            [(at, result)] => logs
                .get(*at)
                .zip(shown.get(*at).and_then(|read| read.host.as_deref()))
                .map(|(log, host)| {
                    format!(
                        "batch-index: step {label} shard={}/{} host={host} result={result} \
                         log={}",
                        log.shard.k, log.shard.n, log.path
                    )
                }),
            _ => None,
        };
        index.push(attributed.unwrap_or_else(|| {
            format!("batch-index: step {label} shard=- host=- result=unattributed log=-")
        }));
    }
    let record = if problems.is_empty() {
        match batch_state::record(&key, &rows, &found) {
            Ok(line) => Some(line),
            Err(left) => {
                problems.push(format!("steps with no ok result: {}", left.join(", ")));
                None
            }
        }
    } else {
        None
    };
    Joined {
        index,
        problems,
        record,
    }
}

/// The text of `index.log`: the run line, one line per step, the cost lines, each problem, and
/// the record last when the batch is green.
fn render_index(
    head: &str,
    from: &str,
    dir: &Path,
    ran: &[Ran],
    total: f64,
    joined: &Joined,
) -> String {
    let shards = ran.len();
    let mut lines = vec![format!(
        "batch-split: head={head} base={from} shards={shards} dir={}",
        dir.display()
    )];
    lines.extend(joined.index.iter().cloned());
    for run in ran {
        lines.push(format!(
            "batch-split-cost: shard={}/{} wall={:.1}s exit={}",
            run.shard.k, run.shard.n, run.wall, run.exit
        ));
    }
    let host_seconds: f64 = ran.iter().map(|run| run.wall).sum();
    lines.push(format!(
        "batch-split-cost: total wall={total:.1}s host-seconds={host_seconds:.1}s"
    ));
    lines.extend(
        joined
            .problems
            .iter()
            .map(|why| format!("batch-split-red: {why}")),
    );
    lines.extend(joined.record.iter().cloned());
    let mut text = lines.join("\n");
    text.push('\n');
    text
}

/// Each shard's `--except` or `--only` flag and comma-joined step names, as the driver would
/// launch them for the full plan `runner` gives at `--base HEAD` with the default step times.
///
/// # Errors
///
/// Returns a plan or cover error.
#[cfg(test)]
pub(super) fn selections_for(
    runner: &mut dyn BatchRunner,
    hosts: usize,
    flags: &BatchFlags,
) -> Result<Vec<(String, String)>, String> {
    let planned = plan_full(runner, Some("HEAD".to_owned()), flags)?;
    let model = items(&planned.plans);
    let split = partition(&model, &Estimates::new(&BTreeMap::new()), hosts);
    check_cover(&planned.plans, &split)?;
    Ok((0..split.shards.len())
        .map(|at| {
            let (flag, names) = split.filter(at);
            (flag.to_owned(), names.join(","))
        })
        .collect())
}

/// Writes one line to the driver's output.
fn say(out: &mut dyn Write, line: &str) -> Result<(), String> {
    writeln!(out, "{line}").map_err(|e| e.to_string())
}

/// Runs `check batch --hosts`: see the module docs. Returns true when the joined batch is green.
///
/// # Errors
///
/// Returns a usage or setup error (exit 2) before any burst call: no executable
/// `<PREFIX>_TRAIN_BURST`, an unreadable `--times` log, another batch holding the lock, a dirty
/// checkout, a plan error, or a split that would not run every step exactly once.
pub(super) fn drive(
    request: &Request,
    runner: &mut dyn BatchRunner,
    out: &mut dyn Write,
) -> Result<bool, String> {
    let burst = runner
        .env_var(&burst_env())
        .filter(|path| !path.is_empty())
        .ok_or_else(|| {
            format!(
                "check batch --hosts: {} is unset; it names burst.sh",
                burst_env()
            )
        })?;
    if !executable(Path::new(&burst)) {
        return Err(format!(
            "check batch --hosts: {} is not an executable file: {burst}",
            burst_env()
        ));
    }
    let times = match &request.times {
        Some(path) => {
            let text = runner.read_file(path)?.ok_or_else(|| {
                format!("check batch --hosts: cannot read the --times log {path}: not found")
            })?;
            read_times(&text)
                .map_err(|why| format!("check batch --hosts: --times {path}: {why}"))?
        }
        None => BTreeMap::new(),
    };
    let root = runner
        .root_dir()
        .ok_or("check batch --hosts: this runner has no checkout to run burst from")?;
    let _state_lock = runner.lock_state()?;
    if runner.dirty()? {
        return Err("working tree has changes outside target/; commit or stash first".to_owned());
    }
    let Planned {
        base,
        source,
        head,
        from,
        note,
        plans,
    } = plan_full(runner, Some(request.base.clone()), &request.flags)?;
    for (name, commit) in [("head", &head), ("base", &from)] {
        if !is_sha(commit) {
            return Err(format!(
                "check batch --hosts: the {name} commit `{commit}` is not 40 lowercase hex \
                 characters"
            ));
        }
    }
    let full = plan_steps(&plans);
    batch_state::unique_labels(&full)?;
    let model = items(&plans);
    let split = partition(&model, &Estimates::new(&times), request.hosts);
    let shards = split.shards.len();
    if shards < 2 {
        return Err(
            "check batch --hosts: the step times keep every long step on shard 1; run \
                    the single-host batch"
                .to_owned(),
        );
    }
    check_cover(&plans, &split)?;
    let dir = run_dir(&root, &head, &from)?;
    say(out, "scope: all")?;
    say(out, &format!("base: {base} ({source})"))?;
    if let Some(line) = &note {
        say(out, line)?;
    }
    if split.dropped > 0 {
        say(
            out,
            &format!(
                "note: {} of {} hosts got no long step and are not started",
                split.dropped, request.hosts
            ),
        )?;
    }
    let mut launches = Vec::new();
    for (at, (_, est)) in split.shards.iter().enumerate() {
        let shard = Shard {
            k: at + 1,
            n: shards,
        };
        let (flag, names) = split.filter(at);
        let names = names.join(",");
        say(
            out,
            &format!(
                "batch-split-plan: shard={}/{shards} est={est:.0}s {flag} {names}",
                at + 1
            ),
        )?;
        let mut command: Vec<String> = ["cargo", "xtask", "check", "batch", "--base"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        command.extend([
            request.base.clone(),
            "--shard".to_owned(),
            format!("{}/{shards}", at + 1),
            flag.to_owned(),
            names,
        ]);
        command.extend(request.flags.args());
        launches.push(Launch { shard, command });
    }
    out.flush().map_err(|e| e.to_string())?;
    let started = Instant::now();
    let ran = run_shards(&root, &burst, &dir, &launches);
    let total = started.elapsed().as_secs_f64();
    let logs: Vec<ShardLog> = ran
        .iter()
        .map(|run| ShardLog {
            shard: run.shard,
            path: run.log.display().to_string(),
            text: read_lossy(&run.log),
        })
        .collect();
    let joined = join(&head, &from, &logs, &full);
    let text = render_index(&head, &from, &dir, &ran, total, &joined);
    let index = dir.join("index.log");
    let temp = dir.join("index.log.tmp");
    File::create(&temp)
        .and_then(|mut file| file.write_all(text.as_bytes()))
        .and_then(|()| std::fs::rename(temp.as_path(), index.as_path()))
        .map_err(|e| format!("{}: {e}", index.display()))?;
    out.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
    Ok(joined.record.is_some())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};

    use crate::tempdir::TempDir;

    use super::super::batch_state::{self, Found, Key, Mark};
    use super::super::plan_batch::{BatchArgs, BatchFlags};
    use super::super::run_batch;
    use super::super::tests::TableBatchFake;
    use super::{
        Estimates, HOSTNAME_FILE, INSTANCE_ENV, Item, Joined, Lane, SPLIT_DIR, Shard, ShardLog,
        finish, host_identity, join, partition, read_times, selections_for, short,
    };

    const HEAD: &str = "1111111111111111111111111111111111111111";
    const FROM: &str = "2222222222222222222222222222222222222222";
    const HOSTS: [&str; 3] = ["i-0aaa1111", "i-0bbb2222", "host-c"];

    /// Seconds as compared: one decimal.
    fn secs(value: f64) -> String {
        format!("{value:.1}")
    }

    fn item(label: &str, name: &'static str, lane: Lane, shared: bool) -> Item {
        Item {
            label: label.to_owned(),
            name,
            lane,
            shared,
        }
    }

    fn est(times: &[(&str, f64)]) -> Estimates {
        let times: BTreeMap<String, f64> = times
            .iter()
            .map(|(label, secs)| ((*label).to_owned(), *secs))
            .collect();
        Estimates::new(&times)
    }

    fn all(items: &[Item]) -> Vec<&Item> {
        items.iter().collect()
    }

    fn units(split: &super::Split) -> Vec<(Vec<&'static str>, String)> {
        split
            .shards
            .iter()
            .map(|(units, est)| (units.clone(), secs(*est)))
            .collect()
    }

    /// #5677 C2: the pins unit is its build then its test, a chain that reaches the test late
    /// delays it, a shared-build step pays the `test` build once on a shard without `test`, and
    /// units go longest first (ties by name) to the shard that ends first (ties to the lowest).
    #[test]
    fn assignment_is_longest_first_and_models_dependencies() {
        let pins = [
            item(
                "build-mid-size-pins",
                "build-mid-size-pins",
                Lane::Detached,
                false,
            ),
            item(
                "test-mid-size-pins",
                "test-mid-size-pins",
                Lane::Beside,
                false,
            ),
        ];
        // 598 + 226, never max(598, 226) = 598.
        assert_eq!(secs(finish(&all(&pins), &est(&[]), false)), "824.0");
        let late = [
            pins[0].clone(),
            item("clippy", "clippy", Lane::Chain, false),
            pins[1].clone(),
        ];
        assert_eq!(
            secs(finish(&all(&late), &est(&[("clippy", 700.0)]), false)),
            "926.0",
            "the chain reaches the pins test at 700 s, after its build ended"
        );
        let shared = [
            item("test-two-process", "test-two-process", Lane::Beside, true),
            item(
                "test-filter-latency",
                "test-filter-latency",
                Lane::Beside,
                true,
            ),
        ];
        let costs = est(&[]);
        assert_eq!(
            secs(finish(&all(&shared), &costs, false)),
            "556.0",
            "310 + 246, once"
        );
        assert_eq!(secs(finish(&all(&shared), &costs, true)), "246.0");

        let plan = vec![
            item("fmt", "fmt", Lane::Chain, false),
            item("clippy", "clippy", Lane::Chain, false),
            item("test", "test", Lane::Chain, false),
            item("test-two-process", "test-two-process", Lane::Beside, true),
            item(
                "test-filter-latency",
                "test-filter-latency",
                Lane::Beside,
                true,
            ),
            item(
                "build-mid-size-pins",
                "build-mid-size-pins",
                Lane::Detached,
                false,
            ),
            item(
                "test-mid-size-pins",
                "test-mid-size-pins",
                Lane::Beside,
                false,
            ),
            item("demo-m2", "demo-m2", Lane::Chain, false),
            item("demo-m5", "demo-m5", Lane::Beside, false),
            item("fault-scan", "fault-scan", Lane::Beside, false),
            item("miri kiln", "miri", Lane::Detached, false),
            item("mutants", "mutants", Lane::Idle, false),
        ];
        let costs = est(&[
            ("fmt", 100.0),
            ("clippy", 600.0),
            ("demo-m2", 100.0),
            ("fault-scan", 50.0),
        ]);
        let three = partition(&plan, &costs, 3);
        assert_eq!(
            units(&three),
            [
                (Vec::new(), "1341.0".to_owned()),
                (vec!["pins"], "824.0".to_owned()),
                (
                    vec!["demo-m5", "miri", "test-two-process", "test-filter-latency"],
                    "556.0".to_owned()
                ),
            ]
        );
        assert_eq!(three.dropped, 0);
        assert_eq!(
            three.filter(0),
            (
                "--except",
                vec![
                    "build-mid-size-pins",
                    "test-mid-size-pins",
                    "demo-m5",
                    "miri",
                    "test-two-process",
                    "test-filter-latency"
                ]
            )
        );
        assert_eq!(
            three.filter(1),
            ("--only", vec!["build-mid-size-pins", "test-mid-size-pins",])
        );
        assert_eq!(
            partition(&plan, &costs, 3),
            three,
            "the same inputs, the same split"
        );
        let two = partition(&plan, &costs, 2);
        assert_eq!(
            units(&two).get(1).map(|(units, _)| units.clone()),
            Some(vec![
                "pins",
                "demo-m5",
                "miri",
                "test-two-process",
                "test-filter-latency"
            ])
        );

        // With a 200 s test step, keeping the shared test costs 446 s versus 556 s away.
        let short = vec![
            item("test", "test", Lane::Chain, false),
            item("test-two-process", "test-two-process", Lane::Beside, true),
        ];
        let kept = partition(&short, &est(&[("test", 200.0)]), 2);
        assert_eq!(
            units(&kept),
            [(vec!["test-two-process"], "446.0".to_owned())]
        );
        assert_eq!(kept.dropped, 1);

        // Equal times go by name, and an equal end goes to the lower shard.
        let tied = vec![
            item("clippy", "clippy", Lane::Chain, false),
            item("test-two-process", "test-two-process", Lane::Beside, true),
            item(
                "test-filter-latency",
                "test-filter-latency",
                Lane::Beside,
                true,
            ),
        ];
        let split = partition(
            &tied,
            &est(&[("clippy", 5000.0), ("test-two-process", 227.0)]),
            3,
        );
        assert_eq!(
            units(&split).get(1).map(|(units, _)| units.clone()),
            Some(vec!["test-filter-latency", "test-two-process"])
        );
        assert_eq!(split.dropped, 1);
    }

    /// #5677 C2: `--times` reads whole `ok (<secs>s)` lines from a full batch log or a split
    /// index, overrides the checked-in times and moves the split, and an unreadable or empty log
    /// is refused before any burst call.
    #[test]
    fn times_log_overrides_default_estimates() {
        let full = format!(
            "scope: all\nprogress: step demo-m5: ok (99.0s) at 5s head={HEAD}\n\
             step fmt: ok (2.5s)\nstep demo-m5: ok (100.0s)\nstep test: ok (50s)\n\
             step clippy: FAIL (3.0s)\nstep mutants: skipped: on demand (--mutants)\n\
             step doc: ok (a note; 9.0s)\nstep vet: ok (1.0s) trailing\n"
        );
        let times = read_times(&full).unwrap();
        let shown: Vec<(String, String)> = times
            .iter()
            .map(|(label, value)| (label.clone(), secs(*value)))
            .collect();
        assert_eq!(
            shown,
            [
                ("demo-m5".to_owned(), "100.0".to_owned()),
                ("fmt".to_owned(), "2.5".to_owned()),
                ("test".to_owned(), "50.0".to_owned())
            ]
        );
        let index = "batch-split: head=x base=y shards=3 dir=/t\n\
             batch-index: step miri kiln shard=3/3 host=i-0c result=ok (12.5s) log=/t/shard-3.log\n\
             batch-index: step mutants shard=1/3 host=i-0a result=skipped: on demand log=/t/shard-1.log\n\
             batch-index: step fmt shard=- host=- result=unattributed log=-\n";
        let from_index = read_times(index).unwrap();
        assert_eq!(from_index.keys().collect::<Vec<_>>(), ["miri kiln"]);
        assert_eq!(
            from_index.get("miri kiln").map(|v| secs(*v)),
            Some("12.5".to_owned())
        );
        read_times("").unwrap_err();
        read_times("step fmt: FAIL (1.0s)\n").unwrap_err();

        let plan = vec![
            item("demo-m5", "demo-m5", Lane::Beside, false),
            item("test", "test", Lane::Chain, false),
            item("clippy", "clippy", Lane::Chain, false),
            item("test-text-latency", "test-text-latency", Lane::Beside, true),
        ];
        let default = est(&[]);
        assert_eq!(secs(default.of(&plan[0])), "423.0");
        assert_eq!(secs(default.of(&plan[2])), "104.5");
        assert_eq!(secs(default.of(&plan[3])), "150.2");
        assert_eq!(secs(Estimates::new(&times).of(&plan[0])), "100.0");
        assert_eq!(partition(&plan, &default, 2).shards.len(), 2);
        assert_eq!(
            partition(&plan, &est(&[("test", 10.0)]), 2).shards.len(),
            1,
            "a short shard 1 keeps demo-m5"
        );

        let root = TempDir::with_prefix("xtask-split-times").unwrap();
        let stub = arm(&shard_outputs(3), &[], "/bin/sh");
        let mut fake = driver(root.path(), stub.path());
        fake.files
            .insert("nothing.log".to_owned(), "no step line here\n".to_owned());
        for log in ["missing.log", "nothing.log"] {
            let args = ["--hosts", "3", "--base", "HEAD", "--times", log].map(str::to_owned);
            let error = run_batch(&args, &mut fake, &mut Vec::new()).unwrap_err();
            assert!(error.contains("--times"), "{error}");
        }
        assert_eq!(calls(stub.path()), 0);
        assert!(run_dirs(root.path()).is_empty(), "bad times created a run");
    }

    /// #5677 C3: `--shard <k>/<n>` takes n 2 or 3, k from 1 to n and `--only` or `--except`,
    /// never `--from`, `--resume`, `--hosts` or `--times`, and prints its host, from
    /// `BURST_INSTANCE_ID` first and the kernel host name otherwise, before `batch-plan:`.
    #[test]
    fn shard_header_validates_flags_and_names_host() {
        let parse = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
            BatchArgs::parse(&args).map(|parsed| parsed.shard)
        };
        assert_eq!(
            parse(&["--shard", "2/3", "--only", "demo-m5"]),
            Ok(Some(Shard { k: 2, n: 3 }))
        );
        assert_eq!(
            parse(&["--shard", "1/2", "--except", "demo-m5"]),
            Ok(Some(Shard { k: 1, n: 2 }))
        );
        let refused: [&[&str]; 14] = [
            &["--shard", "2/3"],
            &["--shard", "2/3", "--from", "fmt"],
            &["--shard", "2/3", "--from", "fmt", "--resume", "earlier.log"],
            &[
                "--shard", "2/3", "--only", "fmt", "--hosts", "3", "--base", "HEAD",
            ],
            &["--shard", "2/3", "--only", "fmt", "--times", "earlier.log"],
            &["--shard", "0/3", "--only", "fmt"],
            &["--shard", "4/3", "--only", "fmt"],
            &["--shard", "1/1", "--only", "fmt"],
            &["--shard", "1/4", "--only", "fmt"],
            &["--shard", "a/3", "--only", "fmt"],
            &["--shard", "01/3", "--only", "fmt"],
            &["--shard", "2/03", "--only", "fmt"],
            &["--shard", "2", "--only", "fmt"],
            &["--only", "fmt", "--shard"],
        ];
        let mut fake = TableBatchFake::new(&[]);
        fake.env
            .insert(INSTANCE_ENV.to_owned(), "i-0bbb2222".to_owned());
        for args in refused {
            let error = parse(args).unwrap_err();
            assert!(
                error.contains("usage: cargo xtask check batch"),
                "{args:?}: {error}"
            );
            let owned: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
            assert!(
                run_batch(&owned, &mut fake, &mut Vec::new()).is_err(),
                "{args:?}"
            );
        }
        assert!(fake.ran().is_empty(), "a refused shard runs nothing");

        fake.files.insert(
            "/proc/meminfo".to_owned(),
            "MemTotal: 8388608 kB\n".to_owned(),
        );
        let args = ["--base", "HEAD", "--shard", "2/3", "--only", "demo-m5"].map(str::to_owned);
        let error = run_batch(&args, &mut fake, &mut Vec::new()).unwrap_err();
        assert!(error.contains("96 GiB"), "{error}");
        assert!(fake.ran().is_empty(), "a refused shard runs nothing");

        for (instance, hostname, want) in [
            (Some("i-0bbb2222"), Some("ip-10-1-2-3\n"), "i-0bbb2222"),
            (None, Some("ip-10-1-2-3\n"), "ip-10-1-2-3"),
        ] {
            let mut fake = TableBatchFake::new(&[]);
            if let Some(id) = instance {
                fake.env.insert(INSTANCE_ENV.to_owned(), id.to_owned());
            }
            if let Some(text) = hostname {
                fake.files.insert(HOSTNAME_FILE.to_owned(), text.to_owned());
            }
            let args = ["--base", "HEAD", "--shard", "2/3", "--only", "demo-m5"].map(str::to_owned);
            let mut out = Vec::new();
            assert!(run_batch(&args, &mut fake, &mut out).unwrap());
            let text = String::from_utf8(out).unwrap();
            let lines: Vec<&str> = text.lines().collect();
            let header = format!("batch-shard: 2/3 host={want}");
            let shard_at = lines.iter().position(|l| *l == header);
            let plan_at = lines.iter().position(|l| l.starts_with("batch-plan: "));
            assert!(
                shard_at.is_some() && shard_at < plan_at,
                "{header} before the plan: {text}"
            );
            assert_eq!(text.matches("batch-shard: ").count(), 1, "{text}");
        }
    }

    fn rows() -> Vec<(&'static str, String)> {
        [
            ("run", "fmt"),
            ("skip", "mutants"),
            ("run", "test"),
            ("run", "demo-m5"),
            ("skip", "fuzz"),
            ("run", "miri fable"),
            ("skip", "test-steady-intake-full"),
        ]
        .map(|(state, label)| (state, label.to_owned()))
        .to_vec()
    }

    /// The shard of each step of [`rows`]: a run and a skip step on every shard.
    const OWNERS: [usize; 7] = [0, 0, 0, 1, 1, 2, 2];

    /// The output of shard `at` of `n` that ran the steps `owners` gives it, as `check batch
    /// --shard` prints it with the progress lines spliced in, and the driver's transport line.
    fn shard_text(
        rows: &[(&'static str, String)],
        owners: &[usize],
        at: usize,
        n: usize,
        host: &str,
    ) -> String {
        let key = Key::new(HEAD, FROM, rows);
        let mut lines = vec![
            "scope: all".to_owned(),
            "base: HEAD (--base)".to_owned(),
            format!("batch-shard: {}/{n} host={host}", at + 1),
            batch_state::plan_line(&key, rows.len()),
        ];
        lines.extend(batch_state::step_lines(rows));
        let mine: Vec<&(&'static str, String)> = rows
            .iter()
            .zip(owners)
            .filter(|(_, owner)| **owner == at)
            .map(|(row, _)| row)
            .collect();
        for (state, label) in &mine {
            if *state == "run" {
                lines.push(format!(
                    "progress: step {label}: ok (1.5s) at 2s head={HEAD}"
                ));
            }
        }
        for (state, label) in &mine {
            lines.push(if *state == "run" {
                format!("step {label}: ok (1.5s)")
            } else {
                format!("step {label}: skipped: on demand")
            });
        }
        let selected = mine.len();
        lines.push(format!(
            "check-result: selected={selected} ok={selected} failed=0 not_run=0 held=0"
        ));
        lines.push(format!(
            "partial: {selected} of {} planned steps ran (--only or --from); not a full gate",
            rows.len()
        ));
        lines.push(format!(
            "batch-transport: shard={}/{n} exit=0 wall=3.0s",
            at + 1
        ));
        let mut text = lines.join("\n");
        text.push('\n');
        text
    }

    fn shard_texts(
        rows: &[(&'static str, String)],
        owners: &[usize],
        hosts: &[&str],
    ) -> Vec<String> {
        hosts
            .iter()
            .enumerate()
            .map(|(at, host)| shard_text(rows, owners, at, hosts.len(), host))
            .collect()
    }

    fn logs(texts: &[String]) -> Vec<ShardLog> {
        let n = texts.len();
        texts
            .iter()
            .enumerate()
            .map(|(at, text)| ShardLog {
                shard: Shard { k: at + 1, n },
                path: format!("/split/shard-{}.log", at + 1),
                text: text.clone(),
            })
            .collect()
    }

    fn join_all(texts: &[String]) -> Joined {
        join(HEAD, FROM, &logs(texts), &[])
    }

    fn progress(label: &str) -> String {
        format!("progress: step {label}: ok (1.5s) at 2s head={HEAD}\n")
    }

    /// #5677 C4 and D2: complete, consistent shards join into the record a single host prints
    /// for the same steps, with the key built from the shards' plan rows, never the driver's.
    #[test]
    fn join_accepts_only_complete_consistent_shards() {
        let rows = rows();
        let texts = shard_texts(&rows, &OWNERS, &HOSTS);
        let joined = join_all(&texts);
        assert!(joined.problems.is_empty(), "{:?}", joined.problems);
        let found: Found = rows
            .iter()
            .filter(|(state, _)| *state == "run")
            .map(|(_, label)| (label.clone(), Mark::Pass))
            .collect();
        let want = batch_state::record(&Key::new(HEAD, FROM, &rows), &rows, &found).unwrap();
        assert_eq!(joined.record.as_deref(), Some(want.as_str()));

        // A driver whose own plan differs (a macOS driver with no miri toolchain or Valgrind)
        // joins the same: the plan is the shards'.
        let local = vec![("missing", "miri".to_owned())];
        assert_eq!(
            join(HEAD, FROM, &logs(&texts), &local).record,
            joined.record
        );

        // Burst's own lines around a shard's output change nothing.
        let mut framed = texts;
        framed[1] = format!("burst: warm host reused\n{}", framed[1]);
        framed[1] = framed[1].replace(
            "step demo-m5: ok (1.5s)\n",
            "step demo-m5: ok (note; 1.5s)\n",
        );
        assert_eq!(join_all(&framed).record, joined.record);

        // Two shards.
        let two = shard_texts(&rows, &[0, 0, 0, 1, 1, 1, 1], &HOSTS[..2]);
        assert!(join_all(&two).record.is_some());

        // `--mutants` with no mutable lines passes, as a single-host run records it.
        let mut with_mutants = rows.clone();
        with_mutants[1] = ("run", "mutants".to_owned());
        let mut texts = shard_texts(&with_mutants, &OWNERS, &HOSTS);
        texts[0] = texts[0].replace("mutants: ok (1.5s)", "mutants: ok (no mutable lines)");
        assert!(texts[0].contains("progress: step mutants: ok (no mutable lines) at 2s"));
        let joined = join_all(&texts);
        assert!(joined.problems.is_empty(), "{:?}", joined.problems);
        assert!(joined.record.is_some());
    }

    /// Applies each `(shard, from, to)` replacement once to a copy of `texts`.
    fn edit(texts: &[String], edits: &[(usize, &str, &str)]) -> Vec<String> {
        let mut out = texts.to_vec();
        for (at, from, to) in edits {
            assert!(out[*at].contains(from), "shard {at} has no `{from}`");
            out[*at] = out[*at].replacen(from, to, 1);
        }
        out
    }

    /// #5677 C4: every incomplete, failed, duplicated, unknown or conflicting shard log keeps
    /// the batch red with a reason, and none of them yields a record.
    #[test]
    fn join_refuses_incomplete_or_conflicting_shard_logs() {
        let rows = rows();
        let good = shard_texts(&rows, &OWNERS, &HOSTS);
        assert!(join_all(&good).record.is_some());
        let demo = progress("demo-m5");
        let other_head = "3".repeat(40);
        let plan_digest = good[1]
            .lines()
            .find_map(|l| l.strip_prefix("batch-plan: "))
            .and_then(|l| l.split(' ').find_map(|w| w.strip_prefix("plan=")))
            .unwrap()
            .to_owned();
        let with_state = |state: &'static str| {
            let mut extended = rows.clone();
            extended.push((state, "deny".to_owned()));
            let mut owners = OWNERS.to_vec();
            owners.push(0);
            shard_texts(&extended, &owners, &HOSTS)
        };
        let mut other_rows = rows.clone();
        other_rows.push(("run", "vet".to_owned()));
        let mut drifted = good.clone();
        drifted[2] = shard_text(&other_rows, &[0, 0, 0, 1, 1, 2, 2, 0], 2, 3, HOSTS[2]);
        let mut empty = good.clone();
        empty[2] = String::new();
        let check_result = "check-result: selected=2 ok=2 failed=0 not_run=0 held=0";
        let demo = demo.as_str();
        let twice = format!("{demo}{demo}");
        let on_shard_three = format!("{demo}step demo-m5: ok (1.5s)\n{check_result}");
        let fmt_progress = progress("fmt");
        let with_bogus = format!("{fmt_progress}{}", progress("bogus"));
        let two_results = format!("{check_result}\n{check_result}");
        let digest = format!("plan={plan_digest}");
        let zero_digest = format!("plan={}", "0".repeat(64));
        let our_plan = format!("batch-plan: head={HEAD}");
        let other_plan = format!("batch-plan: head={other_head}");
        let our_progress = format!("ok (1.5s) at 2s head={HEAD}");
        let other_progress = format!("ok (1.5s) at 2s head={other_head}");
        let cases: Vec<(&str, Vec<String>)> = vec![
            (
                "a run step's progress line is missing",
                edit(&good, &[(1, demo, "")]),
            ),
            (
                "a step failed",
                edit(
                    &good,
                    &[
                        (
                            1,
                            "step demo-m5: ok (1.5s) at",
                            "step demo-m5: FAIL (1.5s) at",
                        ),
                        (
                            1,
                            "step demo-m5: ok (1.5s)\n",
                            "step demo-m5: FAIL (1.5s)\n",
                        ),
                    ],
                ),
            ),
            (
                "a step errored",
                edit(
                    &good,
                    &[(1, "demo-m5: ok (1.5s) at", "demo-m5: ERROR cannot spawn at")],
                ),
            ),
            (
                "a step did not run",
                edit(
                    &good,
                    &[(
                        1,
                        "demo-m5: ok (1.5s) at",
                        "demo-m5: not run (remote unavailable; 1.5s) at",
                    )],
                ),
            ),
            (
                "a summary says not_run",
                edit(
                    &good,
                    &[(
                        1,
                        "step demo-m5: ok (1.5s)\n",
                        "step demo-m5: not_run (no host)\n",
                    )],
                ),
            ),
            (
                "a truncated progress line",
                edit(&good, &[(1, demo, "progress: step demo-m5: ok (1.")]),
            ),
            (
                "a step ran twice on one shard",
                edit(&good, &[(1, demo, twice.as_str())]),
            ),
            (
                "a step ran on two shards",
                edit(&good, &[(2, check_result, on_shard_three.as_str())]),
            ),
            (
                "a progress ok for a step not in the plan",
                edit(&good, &[(0, fmt_progress.as_str(), with_bogus.as_str())]),
            ),
            (
                "a result for a step outside the plan",
                edit(
                    &good,
                    &[(1, "check-result:", "step bogus: ok (1.5s)\ncheck-result:")],
                ),
            ),
            (
                "summary and progress times disagree",
                edit(
                    &good,
                    &[(1, "step demo-m5: ok (1.5s)\n", "step demo-m5: ok (2.5s)\n")],
                ),
            ),
            (
                "the skip reason is missing",
                edit(
                    &good,
                    &[(1, "step fuzz: skipped: on demand", "step fuzz: skipped: ")],
                ),
            ),
            (
                "the selected count disagrees with the shard",
                edit(&good, &[(1, "selected=2", "selected=3")]),
            ),
            (
                "conflicting failure counts",
                edit(&good, &[(1, "failed=0", "failed=0 failed=1")]),
            ),
            (
                "a transport line with no wall time",
                edit(&good, &[(1, "wall=3.0s", "wall=s")]),
            ),
            ("a held step", with_state("held")),
            ("a missing step", with_state("missing")),
            (
                "a shard printed a record",
                edit(
                    &good,
                    &[(
                        0,
                        "check-result: ",
                        "batch-green: head=x base=y plan=z steps=7\ncheck-result: ",
                    )],
                ),
            ),
            (
                "a shard summary with a failure",
                edit(&good, &[(2, "failed=0", "failed=1")]),
            ),
            (
                "a shard summary with an unrun step",
                edit(&good, &[(2, "not_run=0", "not_run=1")]),
            ),
            (
                "a shard summary with a held step",
                edit(&good, &[(2, "held=0", "held=1")]),
            ),
            (
                "a full-gate summary on a shard",
                edit(&good, &[(2, "check-result: selected=2 ", "check-result: ")]),
            ),
            (
                "two check-result lines",
                edit(&good, &[(2, check_result, two_results.as_str())]),
            ),
            ("one shard planned other steps", drifted),
            (
                "another plan digest",
                edit(&good, &[(1, digest.as_str(), zero_digest.as_str())]),
            ),
            (
                "another head",
                edit(&good, &[(1, our_plan.as_str(), other_plan.as_str())]),
            ),
            (
                "a progress line at another head",
                edit(
                    &good,
                    &[(1, our_progress.as_str(), other_progress.as_str())],
                ),
            ),
            (
                "a batch-step line is missing",
                edit(&good, &[(0, "batch-step: run test\n", "")]),
            ),
            (
                "no batch-shard line",
                edit(&good, &[(1, "batch-shard: 2/3 host=i-0bbb2222\n", "")]),
            ),
            (
                "two batch-shard lines",
                edit(
                    &good,
                    &[(
                        1,
                        "batch-shard: 2/3 host=i-0bbb2222\n",
                        "batch-shard: 2/3 host=i-0bbb2222\nbatch-shard: 2/3 host=i-0bbb2222\n",
                    )],
                ),
            ),
            (
                "another shard's batch-shard line",
                edit(&good, &[(0, "batch-shard: 1/3", "batch-shard: 2/3")]),
            ),
            (
                "output after the transport line",
                edit(&good, &[(0, "wall=3.0s\n", "wall=3.0s\nlate output\n")]),
            ),
            (
                "two transport lines",
                edit(
                    &good,
                    &[(
                        0,
                        "batch-transport:",
                        "batch-transport: shard=1/3 exit=0 wall=1.0s\nbatch-transport:",
                    )],
                ),
            ),
            (
                "no transport line",
                edit(
                    &good,
                    &[(0, "batch-transport: shard=1/3 exit=0 wall=3.0s\n", "")],
                ),
            ),
            (
                "another shard's transport line",
                edit(
                    &good,
                    &[(
                        0,
                        "batch-transport: shard=1/3",
                        "batch-transport: shard=2/3",
                    )],
                ),
            ),
            ("a lost transport", edit(&good, &[(1, "exit=0", "exit=76")])),
            (
                "a refused transport",
                edit(&good, &[(1, "exit=0", "exit=75")]),
            ),
            ("an empty shard log", empty),
            (
                "a skip no shard reported",
                edit(&good, &[(1, "step fuzz: skipped: on demand\n", "")]),
            ),
            (
                "an ok on one shard and its result on another",
                edit(
                    &good,
                    &[
                        (1, "step demo-m5: ok (1.5s)\n", ""),
                        (
                            0,
                            "step fmt: ok (1.5s)\n",
                            "step fmt: ok (1.5s)\nstep demo-m5: ok (1.5s)\n",
                        ),
                    ],
                ),
            ),
            ("two of three shard logs", good[..2].to_vec()),
        ];
        for (name, texts) in cases {
            let joined = join_all(&texts);
            assert!(joined.record.is_none(), "{name} gave a record");
            assert!(!joined.problems.is_empty(), "{name} gave no reason");
            assert!(
                joined
                    .index
                    .iter()
                    .all(|line| !line.contains("batch-green:")),
                "{name}"
            );
        }
    }

    /// #5677 C6: each step of the full plan is attributed to the shard and host whose result
    /// line names it, skips from the owning shard's `skipped:` line, and a lost step to no host.
    #[test]
    fn index_attributes_every_step_to_its_reporting_host() {
        let rows = rows();
        for at in 0..3 {
            for state in ["run", "skip"] {
                assert!(
                    rows.iter()
                        .zip(OWNERS)
                        .any(|((s, _), owner)| owner == at && *s == state),
                    "shard {at} has a {state} step"
                );
            }
        }
        let joined = join_all(&shard_texts(&rows, &OWNERS, &HOSTS));
        assert!(joined.record.is_some(), "{:?}", joined.problems);
        let want: Vec<String> = rows
            .iter()
            .zip(OWNERS)
            .map(|((state, label), at)| {
                let result = if *state == "run" {
                    "ok (1.5s)"
                } else {
                    "skipped: on demand"
                };
                format!(
                    "batch-index: step {label} shard={}/3 host={} result={result} \
                     log=/split/shard-{}.log",
                    at + 1,
                    HOSTS[at],
                    at + 1
                )
            })
            .collect();
        assert_eq!(joined.index, want);

        // Swap the hosts of shards 2 and 3 and move demo-m5 to shard 3: the index follows the
        // lines each shard printed.
        let swapped = ["i-0aaa1111", "host-c", "i-0bbb2222"];
        let joined = join_all(&shard_texts(&rows, &[0, 0, 0, 2, 1, 2, 2], &swapped));
        assert!(joined.record.is_some(), "{:?}", joined.problems);
        for line in [
            "batch-index: step demo-m5 shard=3/3 host=i-0bbb2222 result=ok (1.5s) log=/split/shard-3.log",
            "batch-index: step fuzz shard=2/3 host=host-c result=skipped: on demand log=/split/shard-2.log",
            "batch-index: step mutants shard=1/3 host=i-0aaa1111 result=skipped: on demand log=/split/shard-1.log",
        ] {
            assert!(
                joined.index.iter().any(|l| l == line),
                "{line}: {:?}",
                joined.index
            );
        }

        // A step whose result never arrived is no host's.
        let lost = edit(
            &shard_texts(&rows, &OWNERS, &HOSTS),
            &[(1, "step demo-m5: ok (1.5s)\n", "")],
        );
        let joined = join_all(&lost);
        assert!(joined.record.is_none());
        assert!(
            joined
                .index
                .iter()
                .any(|l| l == "batch-index: step demo-m5 shard=- host=- result=unattributed log=-")
        );
    }

    /// #5677 C6: a missing, empty, malformed or placeholder identity stops a shard before it
    /// runs anything, and a shard log that names one keeps the join red with its steps
    /// unattributed.
    #[test]
    fn invalid_host_identity_fails_shard_and_join() {
        type Case = (
            Option<&'static str>,
            Result<Option<&'static str>, &'static str>,
        );
        assert_eq!(
            host_identity(
                Some("i-0aaa1111".to_owned()),
                Ok(Some("ip-10-0-0-1\n".to_owned()))
            ),
            Ok("i-0aaa1111".to_owned()),
            "BURST_INSTANCE_ID wins"
        );
        assert_eq!(
            host_identity(None, Ok(Some("ip-10-0-0-1\n".to_owned()))),
            Ok("ip-10-0-0-1".to_owned())
        );
        let refused: [Case; 9] = [
            (Some(""), Ok(Some("ip-10-0-0-1\n"))),
            (Some("unknown"), Ok(Some("ip-10-0-0-1\n"))),
            (Some("UNKNOWN"), Ok(None)),
            (Some("i 0aaa1111"), Ok(None)),
            (None, Ok(None)),
            (None, Ok(Some("  \n"))),
            (None, Ok(Some("localhost\n"))),
            (None, Ok(Some("unknown"))),
            (None, Err("permission denied")),
        ];
        for (instance, hostname) in refused {
            let result = host_identity(
                instance.map(str::to_owned),
                hostname
                    .map(|h| h.map(str::to_owned))
                    .map_err(str::to_owned),
            );
            assert!(result.is_err(), "{instance:?} {hostname:?}: {result:?}");
        }

        let args = ["--base", "HEAD", "--shard", "2/3", "--only", "demo-m5"].map(str::to_owned);
        for (instance, why) in [(Some("unknown"), "placeholder"), (None, "no host identity")] {
            let mut fake = TableBatchFake::new(&[]);
            if let Some(id) = instance {
                fake.env.insert(INSTANCE_ENV.to_owned(), id.to_owned());
            }
            let error = run_batch(&args, &mut fake, &mut Vec::new()).unwrap_err();
            assert!(error.contains(why), "{error}");
            assert!(fake.ran().is_empty(), "a refused shard runs nothing");
        }

        for host in ["unknown", "i-0 bbb2222", ""] {
            let texts = shard_texts(&rows(), &OWNERS, &["i-0aaa1111", host, "host-c"]);
            let joined = join_all(&texts);
            assert!(joined.record.is_none(), "{host:?}");
            assert!(
                joined.problems.iter().any(|p| p.starts_with("shard 2/3")),
                "{host:?}: {:?}",
                joined.problems
            );
            assert!(
                joined
                    .index
                    .iter()
                    .any(|l| l
                        == "batch-index: step demo-m5 shard=- host=- result=unattributed log=-")
            );
        }
    }

    const STUB: &str = r#"
dir=$(dirname "$0")
shard=
prev=
for arg in "$@"; do
    if [ "$prev" = "--shard" ]; then shard=${arg%%/*}; fi
    prev=$arg
done
printf '%s\n' "$*" >> "$dir/args-$shard"
printf 'BURST_GATE_MERGE_STREAMS=%s BURST_LOST_EXIT=%s\n' "${BURST_GATE_MERGE_STREAMS-unset}" "${BURST_LOST_EXIT-unset}" > "$dir/env-$shard"
for run in target/xtask/batch-split/*/; do
    if [ -e "${run}shard-$shard.log.tmp" ]; then
        if [ -e "${run}index.log" ] || [ -e "${run}index.log.tmp" ]; then
            echo present > "$dir/index-$shard"
        else
            echo absent > "$dir/index-$shard"
        fi
    fi
done
: > "$dir/started-$shard"
want=$(cat "$dir/hosts")
tries=0
while [ "$(ls "$dir" | grep -c '^started-')" -lt "$want" ]; do
    tries=$((tries + 1))
    if [ "$tries" -gt 600 ]; then echo "stub: the shards never ran at once"; exit 9; fi
    sleep 0.05
done
cat "$dir/out-$shard"
exit "$(cat "$dir/code-$shard")"
"#;

    fn write(path: &Path, text: &str) {
        std::fs::File::create(path)
            .and_then(|mut file| file.write_all(text.as_bytes()))
            .unwrap();
    }

    fn read(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap_or_default()
    }

    /// A burst stub that records its arguments and environment, waits until every shard has
    /// started (so the shards provably ran at once), prints its shard's output and exits with
    /// its shard's code. `interpreter` names the script's `#!` program.
    fn arm(outputs: &[(String, String)], codes: &[i32], interpreter: &str) -> TempDir {
        let stub = TempDir::with_prefix("xtask-split-stub").unwrap();
        let burst = stub.path().join("burst.sh");
        write(&burst, &format!("#!{interpreter}{STUB}"));
        std::fs::set_permissions(burst.as_path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        write(&stub.path().join("hosts"), &outputs.len().to_string());
        for (at, (_, text)) in outputs.iter().enumerate() {
            let code = codes.get(at).copied().unwrap_or(0);
            write(&stub.path().join(format!("out-{}", at + 1)), text);
            write(
                &stub.path().join(format!("code-{}", at + 1)),
                &code.to_string(),
            );
        }
        stub
    }

    fn base_fake() -> TableBatchFake {
        let mut fake = TableBatchFake::new(&["crates/fable/src/lib.rs"]);
        fake.has_unsafe = true;
        fake
    }

    /// The driver's runner: it plans what `base_fake` plans, on a host below the 96 GiB batch
    /// memory floor, which the driver never checks as it runs no step (#5677 D1).
    fn driver(root: &Path, stub: &Path) -> TableBatchFake {
        let mut fake = base_fake();
        fake.root = Some(root.to_path_buf());
        fake.env.insert(
            super::burst_env(),
            stub.join("burst.sh").display().to_string(),
        );
        fake.files.insert(
            "/proc/meminfo".to_owned(),
            "MemTotal: 8388608 kB\n".to_owned(),
        );
        fake
    }

    /// Each shard's expected burst arguments and output for the split the driver picks on
    /// `hosts` hosts: what `check batch --shard` prints there, with the progress lines it writes
    /// to stderr spliced in after the plan.
    fn shard_outputs(hosts: usize) -> Vec<(String, String)> {
        let selections = selections_for(&mut base_fake(), hosts, &BatchFlags::default()).unwrap();
        let n = selections.len();
        assert!(n >= 2, "{selections:?}");
        selections
            .iter()
            .enumerate()
            .map(|(at, (flag, names))| {
                let mut fake = base_fake();
                fake.env
                    .insert(INSTANCE_ENV.to_owned(), HOSTS[at].to_owned());
                let k = format!("{}/{n}", at + 1);
                let args: Vec<String> = [
                    "--base",
                    "HEAD",
                    "--shard",
                    k.as_str(),
                    flag.as_str(),
                    names.as_str(),
                ]
                .map(str::to_owned)
                .to_vec();
                let mut out = Vec::new();
                assert!(run_batch(&args, &mut fake, &mut out).unwrap());
                let text = String::from_utf8(out).unwrap();
                let progress: Vec<String> = text
                    .lines()
                    .filter_map(|line| line.strip_prefix("step ")?.split_once(": "))
                    .filter(|(_, result)| result.starts_with("ok ("))
                    .map(|(label, result)| {
                        format!("progress: step {label}: {result} at 1s head={HEAD}")
                    })
                    .collect();
                let last_step = text
                    .lines()
                    .enumerate()
                    .filter(|(_, l)| l.starts_with("batch-step: "))
                    .map(|(number, _)| number)
                    .last();
                let mut lines = Vec::new();
                for (number, line) in text.lines().enumerate() {
                    lines.push(line.to_owned());
                    if Some(number) == last_step {
                        lines.extend(progress.iter().cloned());
                    }
                }
                let mut spliced = lines.join("\n");
                spliced.push('\n');
                (
                    format!("run -- cargo xtask check batch {}", args.join(" ")),
                    spliced,
                )
            })
            .collect()
    }

    fn run_driver(fake: &mut TableBatchFake, hosts: usize) -> (Result<bool, String>, String) {
        let hosts = hosts.to_string();
        let args = ["--hosts", hosts.as_str(), "--base", "HEAD"].map(str::to_owned);
        let mut out = Vec::new();
        let result = run_batch(&args, fake, &mut out);
        (result, String::from_utf8(out).unwrap())
    }

    fn run_dirs(root: &Path) -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = std::fs::read_dir(root.join(SPLIT_DIR))
            .map_or_default(|entries| entries.filter_map(Result::ok).map(|e| e.path()).collect());
        dirs.sort();
        dirs
    }

    fn calls(stub: &Path) -> usize {
        std::fs::read_dir(stub)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with("args-"))
            .count()
    }

    /// #5677 C7 and D1: the driver runs every shard through burst at once, with the exact
    /// arguments and environment, from a host below the batch memory floor; each shard's log is
    /// its own file ending in its transport line, `index.log` is written once all have ended,
    /// and stdout carries the plan, the cost lines and the index. A usage error calls no host.
    #[test]
    fn driver_launches_concurrent_burst_shards_and_writes_index() {
        let outputs = shard_outputs(3);
        let n = outputs.len();
        let root = TempDir::with_prefix("xtask-split-root").unwrap();
        let stub = arm(&outputs, &[], "/bin/sh");
        let mut fake = driver(root.path(), stub.path());
        let (result, text) = run_driver(&mut fake, 3);
        assert_eq!(result, Ok(true), "{text}");
        assert!(fake.ran().is_empty(), "the driver runs no step itself");
        let dirs = run_dirs(root.path());
        let [dir] = dirs.as_slice() else {
            panic!("one run directory: {dirs:?}")
        };
        let name = dir.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            name.starts_with(&format!(
                "{}-{}-{}-",
                short(HEAD),
                short(FROM),
                std::process::id()
            )),
            "{name}"
        );
        for (at, (args, _)) in outputs.iter().enumerate() {
            let k = at + 1;
            assert_eq!(
                read(&stub.path().join(format!("args-{k}"))),
                format!("{args}\n"),
                "shard {k} is called once with these arguments"
            );
            assert_eq!(
                read(&stub.path().join(format!("env-{k}"))),
                "BURST_GATE_MERGE_STREAMS=1 BURST_LOST_EXIT=76\n"
            );
            assert_eq!(
                read(&stub.path().join(format!("index-{k}"))),
                "absent\n",
                "no index while the shards run"
            );
            let log = read(&dir.join(format!("shard-{k}.log")));
            assert!(
                log.lines().last().is_some_and(
                    |l| l.starts_with(&format!("batch-transport: shard={k}/{n} exit=0 wall="))
                ),
                "{log}"
            );
            assert!(!dir.join(format!("shard-{k}.log.tmp")).exists());
            assert!(
                text.contains(&format!("batch-split-plan: shard={k}/{n} est=")),
                "{text}"
            );
            assert!(
                text.contains(&format!("batch-split-cost: shard={k}/{n} wall=")),
                "{text}"
            );
            assert!(
                text.contains(&format!("host={}", HOSTS[at])),
                "shard {k}'s host is named: {text}"
            );
        }
        assert!(
            text.lines()
                .any(|l| l.starts_with("batch-split-cost: total wall=")
                    && l.contains(" host-seconds=")),
            "{text}"
        );
        let index = read(&dir.join("index.log"));
        assert!(index.starts_with("batch-split: "), "{index}");
        assert!(text.ends_with(&index), "stdout ends with the index: {text}");
        assert!(!dir.join("index.log.tmp").exists());

        let refused: [&[&str]; 9] = [
            &["--hosts", "4", "--base", "HEAD"],
            &["--hosts", "1", "--base", "HEAD"],
            &["--times", "earlier.log", "--base", "HEAD"],
            &["--hosts", "3"],
            &["--hosts", "3", "--base", "HEAD", "--only", "fmt"],
            &["--hosts", "3", "--base", "HEAD", "--except", "fmt"],
            &["--hosts", "3", "--base", "HEAD", "--from", "fmt"],
            &["--hosts", "3", "--base", "HEAD", "--shard", "1/3"],
            &[
                "--hosts",
                "3",
                "--base",
                "HEAD",
                "--from",
                "fmt",
                "--resume",
                "earlier.log",
            ],
        ];
        let root = TempDir::with_prefix("xtask-split-refused").unwrap();
        let stub = arm(&outputs, &[], "/bin/sh");
        for args in refused {
            let mut fake = driver(root.path(), stub.path());
            let owned: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
            let error = run_batch(&owned, &mut fake, &mut Vec::new()).unwrap_err();
            assert!(
                error.contains("usage: cargo xtask check batch"),
                "{args:?}: {error}"
            );
        }
        let mut unset = driver(root.path(), stub.path());
        unset.env.remove(&super::burst_env());
        let mut dirty = driver(root.path(), stub.path());
        dirty.dirty = true;
        let plain = stub.path().join("plain.sh");
        write(&plain, "#!/bin/sh\nexit 0\n");
        std::fs::set_permissions(&plain, std::fs::Permissions::from_mode(0o644)).unwrap();
        let mut not_executable = driver(root.path(), stub.path());
        not_executable
            .env
            .insert(super::burst_env(), plain.display().to_string());
        for (mut fake, why) in [
            (unset, "is unset"),
            (dirty, "working tree has changes"),
            (not_executable, "not an executable file"),
        ] {
            let (result, _) = run_driver(&mut fake, 3);
            let error = result.unwrap_err();
            assert!(error.contains(why), "{error}");
        }
        assert_eq!(calls(stub.path()), 0, "a usage error calls no host");
        assert!(run_dirs(root.path()).is_empty(), "bad input created a run");
    }

    /// #5677 C7: a refused (75), lost (76), red (1) or unstartable burst call keeps the batch
    /// red, names the exit, and is neither retried nor run locally.
    #[test]
    fn driver_keeps_refused_or_lost_shards_red() {
        let outputs = shard_outputs(3);
        let n = outputs.len();
        for code in [75, 76, 1] {
            let root = TempDir::with_prefix("xtask-split-red").unwrap();
            let stub = arm(&outputs, &[0, code], "/bin/sh");
            let mut fake = driver(root.path(), stub.path());
            let (result, text) = run_driver(&mut fake, 3);
            assert_eq!(result, Ok(false), "{code}: {text}");
            assert!(
                text.contains(&format!("burst exit {code}")),
                "{code}: {text}"
            );
            assert!(!text.contains("batch-green:"), "{text}");
            let dirs = run_dirs(root.path());
            let [dir] = dirs.as_slice() else {
                panic!("{dirs:?}")
            };
            let index = read(&dir.join("index.log"));
            assert!(!index.contains("batch-green:"), "{index}");
            assert!(index.contains("batch-split-red: "), "{index}");
            for k in 1..=n {
                assert_eq!(
                    read(&stub.path().join(format!("args-{k}"))).lines().count(),
                    1,
                    "{code}: shard {k} is called once, never retried"
                );
            }
            assert!(fake.ran().is_empty(), "no local fallback");
        }

        let root = TempDir::with_prefix("xtask-split-nostart").unwrap();
        let stub = arm(&outputs, &[], "/nonexistent/interpreter");
        let mut fake = driver(root.path(), stub.path());
        let (result, text) = run_driver(&mut fake, 3);
        assert_eq!(result, Ok(false), "{text}");
        assert!(!text.contains("batch-green:"), "{text}");
        assert!(text.contains("batch-split-red: shard 1/"), "{text}");
        assert_eq!(calls(stub.path()), 0);
        assert!(fake.ran().is_empty(), "no local fallback");
    }

    /// #5677 C4 and R1: a shard that printed its whole green partial summary and then lost its
    /// transport (burst exit 76) keeps the batch red; the same output with exit 0 is green.
    #[test]
    fn lost_transport_after_successful_summary_stays_red() {
        let outputs = shard_outputs(3);
        let n = outputs.len();
        let (_, lost_text) = &outputs[1];
        assert!(lost_text.contains("check-result: selected="), "{lost_text}");
        assert!(
            lost_text.contains("failed=0 not_run=0 held=0"),
            "{lost_text}"
        );
        let mut codes = vec![0; n];
        codes[1] = 76;
        let root = TempDir::with_prefix("xtask-split-lost").unwrap();
        let stub = arm(&outputs, &codes, "/bin/sh");
        let (result, text) = run_driver(&mut driver(root.path(), stub.path()), 3);
        assert_eq!(result, Ok(false), "{text}");
        assert!(
            text.contains(&format!("shard 2/{n}")) && text.contains("burst exit 76"),
            "{text}"
        );
        assert!(!text.contains("batch-green:"), "{text}");
        for dir in run_dirs(root.path()) {
            assert!(!read(&dir.join("index.log")).contains("batch-green:"));
        }

        let root = TempDir::with_prefix("xtask-split-kept").unwrap();
        let stub = arm(&outputs, &[], "/bin/sh");
        let (result, text) = run_driver(&mut driver(root.path(), stub.path()), 3);
        assert_eq!(result, Ok(true), "{text}");
        assert!(
            text.lines()
                .last()
                .is_some_and(|l| l.starts_with("batch-green: ")),
            "{text}"
        );
    }

    /// #5677 C5: the split batch's one record is byte for byte the record a single-host run of
    /// the same plan prints, last on stdout and in `index.log`, and never in a shard log; a red
    /// split prints none.
    #[test]
    fn joined_green_record_matches_single_host_record() {
        let mut single = base_fake();
        single.state = Some(Arc::new(Mutex::new(None)));
        let mut out = Vec::new();
        let args = ["--base", "HEAD"].map(str::to_owned);
        assert!(run_batch(&args, &mut single, &mut out).unwrap());
        let single_text = String::from_utf8(out).unwrap();
        let record = single_text.lines().last().unwrap().to_owned();
        let steps = single_text
            .lines()
            .filter(|l| l.starts_with("batch-step: "))
            .count();
        assert!(record.starts_with("batch-green: "), "{single_text}");
        assert!(record.ends_with(&format!(" steps={steps}")), "{record}");

        for hosts in [2, 3] {
            let outputs = shard_outputs(hosts);
            let root = TempDir::with_prefix("xtask-split-record").unwrap();
            let stub = arm(&outputs, &[], "/bin/sh");
            let (result, text) = run_driver(&mut driver(root.path(), stub.path()), hosts);
            assert_eq!(result, Ok(true), "{text}");
            assert_eq!(text.lines().last(), Some(record.as_str()), "{text}");
            assert_eq!(text.matches("batch-green:").count(), 1, "{text}");
            let dirs = run_dirs(root.path());
            let [dir] = dirs.as_slice() else {
                panic!("{dirs:?}")
            };
            let index = read(&dir.join("index.log"));
            assert_eq!(index.lines().last(), Some(record.as_str()));
            assert_eq!(index.matches("batch-green:").count(), 1);
            for k in 1..=outputs.len() {
                let log = read(&dir.join(format!("shard-{k}.log")));
                assert_ne!(log, "");
                assert!(!log.contains("batch-green:"), "shard {k}: {log}");
            }

            let mut codes = vec![0; outputs.len()];
            codes[0] = 1;
            let root = TempDir::with_prefix("xtask-split-norecord").unwrap();
            let stub = arm(&outputs, &codes, "/bin/sh");
            let (result, text) = run_driver(&mut driver(root.path(), stub.path()), hosts);
            assert_eq!(result, Ok(false), "{text}");
            assert!(!text.contains("batch-green:"), "{text}");
        }
    }

    /// #5677 C7 and R4: a rerun at the same head writes a directory of its own; while its
    /// shards run that directory holds no index, so a rerun cut off then exposes none, and when
    /// it fails it leaves the earlier run's index as it was and never names it.
    #[test]
    fn interrupted_or_failed_rerun_exposes_no_prior_index() {
        let outputs = shard_outputs(3);
        let n = outputs.len();
        let root = TempDir::with_prefix("xtask-split-rerun").unwrap();
        let stub = arm(&outputs, &[], "/bin/sh");
        let (first, _) = run_driver(&mut driver(root.path(), stub.path()), 3);
        assert_eq!(first, Ok(true));
        let dirs = run_dirs(root.path());
        let [first_dir] = dirs.as_slice() else {
            panic!("{dirs:?}")
        };
        let first_dir = first_dir.clone();
        let first_index = read(&first_dir.join("index.log"));
        assert!(first_index.contains("batch-green:"));

        let mut codes = vec![0; n];
        codes[n - 1] = 1;
        let stub = arm(&outputs, &codes, "/bin/sh");
        let (second, text) = run_driver(&mut driver(root.path(), stub.path()), 3);
        assert_eq!(second, Ok(false), "{text}");
        for k in 1..=n {
            assert_eq!(
                read(&stub.path().join(format!("index-{k}"))),
                "absent\n",
                "the rerun's directory held no index while shard {k} ran"
            );
        }
        let dirs = run_dirs(root.path());
        assert_eq!(dirs.len(), 2, "{dirs:?}");
        let second_dir = dirs.iter().find(|d| **d != first_dir).unwrap();
        let prefix = format!("{}-{}-{}-", short(HEAD), short(FROM), std::process::id());
        for dir in [&first_dir, second_dir] {
            let name = dir.file_name().unwrap().to_string_lossy().into_owned();
            assert!(name.starts_with(&prefix), "{name}");
        }
        assert_eq!(read(&first_dir.join("index.log")), first_index);
        assert!(!read(&second_dir.join("index.log")).contains("batch-green:"));
        assert!(!text.contains("batch-green:"), "{text}");
        assert!(
            !text.contains(&first_dir.display().to_string()),
            "the rerun never names the earlier run: {text}"
        );
    }
}
