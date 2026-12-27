//! The driver: runs a plan, serial chain beside detached steps, and prints the result lines.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use super::batch_state::Mark;
use super::deadline::{deadline_env, deadline_for, override_warning, step_deadline};
use super::runner::{CargoPhase, StepContext, clear_junit, run_train_step, step_command};
use super::select::{Partial, step_label};
use crate::config::Role;
use crate::run_log::Verdict;

use super::steps as spec;
use super::{DetachedRun, Runner, Step, StopHook};

#[path = "beside_product.rs"]
mod product;
use product::BesideProduct;

/// Set once when a step's thread ends; a step that reads that step's build waits on it.
#[derive(Default)]
struct Ended {
    done: Mutex<bool>,
    changed: Condvar,
}

impl Ended {
    fn set(&self) {
        *self.done.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.changed.notify_all();
    }

    fn wait(&self) {
        let done = self.done.lock().unwrap_or_else(PoisonError::into_inner);
        drop(
            self.changed
                .wait_while(done, |done| !*done)
                .unwrap_or_else(PoisonError::into_inner),
        );
    }
}

/// Sets its step's [`Ended`] flag when dropped, so the flag is set however the step thread ends.
struct SetOnDrop<'a>(Option<&'a Ended>);

impl Drop for SetOnDrop<'_> {
    fn drop(&mut self) {
        if let Some(ended) = self.0 {
            ended.set();
        }
    }
}

fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The stream a piece of step output belongs on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Stream {
    Out,
    Err,
}

/// Where published blocks go: the terminal in production, memory in tests.
pub(super) trait Terminal: Send {
    fn write(&mut self, stream: Stream, bytes: &[u8]) -> std::io::Result<()>;
}

/// The process's stdout and stderr, each flushed after every chunk.
struct Console;

impl Terminal for Console {
    fn write(&mut self, stream: Stream, bytes: &[u8]) -> std::io::Result<()> {
        match stream {
            Stream::Out => {
                let mut out = std::io::stdout().lock();
                out.write_all(bytes)?;
                out.flush()
            }
            Stream::Err => {
                let mut err = std::io::stderr().lock();
                err.write_all(bytes)?;
                err.flush()
            }
        }
    }
}

/// One step's output: chunks in arrival order, and the count of work phases still to end.
struct Block {
    chunks: Vec<(Stream, Vec<u8>)>,
    phases: usize,
}

struct Pending {
    blocks: Vec<Block>,
    next: usize,
}

struct Sink {
    terminal: Box<dyn Terminal>,
    error: Option<(usize, String)>,
}

/// One block per plan index. A block is published whole, and only after every earlier block, when
/// its last phase ends. Lock order is `sink`, then `pending`; a writer takes only `pending`, so a
/// slow terminal never stalls a step that is still running.
struct Blocks {
    pending: Mutex<Pending>,
    sink: Mutex<Sink>,
}

impl Blocks {
    /// `phases[i]` is the number of threads that do work for plan index `i`; 0 for a step that
    /// never starts, whose block is empty and finished.
    fn new(phases: Vec<usize>, terminal: Box<dyn Terminal>) -> Arc<Self> {
        let blocks = phases
            .into_iter()
            .map(|phases| Block {
                chunks: Vec::new(),
                phases,
            })
            .collect();
        Arc::new(Self {
            pending: Mutex::new(Pending { blocks, next: 0 }),
            sink: Mutex::new(Sink {
                terminal,
                error: None,
            }),
        })
    }

    fn push(&self, index: usize, stream: Stream, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if let Some(block) = locked(&self.pending).blocks.get_mut(index) {
            match block.chunks.last_mut() {
                Some((last, text)) if *last == stream => text.extend_from_slice(bytes),
                _ => block.chunks.push((stream, bytes.to_vec())),
            }
        }
    }

    /// Ends one phase of the block, then publishes every finished block at the head.
    fn release(&self, index: usize) {
        {
            let mut pending = locked(&self.pending);
            if let Some(block) = pending.blocks.get_mut(index) {
                debug_assert!(
                    block.phases > 0,
                    "step {index} ran work on more threads than its phase count"
                );
                block.phases = block.phases.saturating_sub(1);
            }
        }
        self.publish(false);
    }

    /// Writes blocks from the head of plan order: the finished ones, or all when `all`.
    fn publish(&self, all: bool) {
        let mut sink = locked(&self.sink);
        let ready = {
            let mut pending = locked(&self.pending);
            let mut ready = Vec::new();
            while let Some(block) = pending.blocks.get(pending.next) {
                if !all && block.phases > 0 {
                    break;
                }
                let at = pending.next;
                let chunks = pending
                    .blocks
                    .get_mut(at)
                    .map_or_default(|block| std::mem::take(&mut block.chunks));
                ready.push((at, chunks));
                pending.next += 1;
            }
            drop(pending);
            ready
        };
        for (index, chunks) in ready {
            for (stream, bytes) in chunks {
                if let Err(error) = sink.terminal.write(stream, &bytes)
                    && sink.error.is_none()
                {
                    sink.error = Some((index, format!("step output: {error}")));
                }
            }
        }
    }

    /// Publishes every block still open, in plan order, and returns the first write failure.
    fn drain(&self) -> Option<(usize, String)> {
        self.publish(true);
        locked(&self.sink).error.take()
    }
}

impl Drop for Blocks {
    /// A panic or an early return still prints every block that was held, in plan order.
    fn drop(&mut self) {
        self.publish(true);
    }
}

/// A step's block, as the threads that work for the step see it.
#[derive(Clone)]
pub(super) struct BlockHandle {
    blocks: Arc<Blocks>,
    index: usize,
}

impl BlockHandle {
    pub(super) fn write(&self, stream: Stream, bytes: &[u8]) {
        self.blocks.push(self.index, stream, bytes);
    }
}

thread_local! {
    /// The block of the step this thread is running, if any.
    static BOUND: std::cell::RefCell<Option<BlockHandle>> =
        const { std::cell::RefCell::new(None) };
}

/// The block of the step running on this thread, for a helper thread that writes for it.
pub(super) fn bound_block() -> Option<BlockHandle> {
    BOUND.with(|slot| slot.borrow().clone())
}

/// The stderr writer of the step on this thread: its block when bound, stderr otherwise. It holds
/// the block, so a helper thread that writes through it lands in the same block.
pub(super) enum StepOutput {
    Block(BlockHandle),
    Stderr(std::io::Stderr),
}

impl Write for StepOutput {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Block(block) => {
                block.write(Stream::Err, buf);
                Ok(buf.len())
            }
            Self::Stderr(stderr) => stderr.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Block(_) => Ok(()),
            Self::Stderr(stderr) => stderr.flush(),
        }
    }
}

pub(super) fn step_output() -> StepOutput {
    bound_block().map_or_else(|| StepOutput::Stderr(std::io::stderr()), StepOutput::Block)
}

/// Binds a step's block to the thread, and ends one phase of it when dropped, including on
/// unwind.
struct Bound(BlockHandle);

impl Bound {
    fn bind(handle: BlockHandle) -> Self {
        BOUND.with(|slot| *slot.borrow_mut() = Some(handle.clone()));
        Self(handle)
    }

    fn step(blocks: &Arc<Blocks>, index: usize) -> Self {
        Self::bind(BlockHandle {
            blocks: Arc::clone(blocks),
            index,
        })
    }
}

impl Drop for Bound {
    fn drop(&mut self) {
        BOUND.with(|slot| slot.borrow_mut().take());
        self.0.blocks.release(self.0.index);
    }
}

/// Counting permits that bound how many non-cargo steps run at once.
struct Permits {
    free: Mutex<usize>,
    freed: Condvar,
}

struct Permit<'a>(&'a Permits);

impl Permits {
    fn new(bound: usize) -> Self {
        Self {
            free: Mutex::new(bound.max(1)),
            freed: Condvar::new(),
        }
    }

    fn take(&self) -> Permit<'_> {
        let free = locked(&self.free);
        let mut free = self
            .freed
            .wait_while(free, |free| *free == 0)
            .unwrap_or_else(PoisonError::into_inner);
        *free -= 1;
        drop(free);
        Permit(self)
    }
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        *locked(&self.0.free) += 1;
        self.0.freed.notify_one();
    }
}

/// Production uses one permit per core, caps the beside steps as `gate.beside` says and prints
/// blocks on the terminal.
struct PoolConfig {
    bound: usize,
    /// How many beside steps run at once; `None` starts each when the chain reaches it.
    beside: Option<usize>,
    /// The test build that runs beside the product build, when the host and the plan allow it.
    product: Option<BesideProduct>,
    sink: Box<dyn Terminal>,
}

impl Default for PoolConfig {
    fn default() -> Self {
        let cores = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
        Self {
            bound: cores,
            beside: crate::config::active()
                .gate
                .beside
                .as_ref()
                .map(|cap| cap.bound(cores, host_memory_gib())),
            product: None,
            sink: Box::new(Console),
        }
    }
}

/// The host's memory in GiB: `MemTotal` on Linux, `hw.memsize` on macOS; `None` when unread.
fn host_memory_gib() -> Option<u64> {
    const GIB: u64 = 1024 * 1024 * 1024;
    if let Ok(text) = std::fs::read_to_string("/proc/meminfo") {
        return text
            .lines()
            .find_map(|line| line.strip_prefix("MemTotal:"))
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|kib| kib.parse::<u64>().ok())
            .map(|kib| kib * 1024 / GIB);
    }
    let out = std::process::Command::new("sysctl")
        .args(["-n", "hw.memsize"])
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<u64>()
        .ok()
        .map(|bytes| bytes / GIB)
}

/// Whether a detached step uses no cargo target directory: an in-process step, a program step
/// or `cargo fmt`.
fn is_bounded(step: &Step) -> bool {
    step.program.is_some()
        || step.args.first().is_some_and(|word| word == "fmt")
        || spec::lookup(step.name).is_some_and(|row| row.in_process.is_some())
}

/// What a step thread needs for the output blocks and the pool: the blocks, and the permits when
/// the step is bounded.
type Pool<'a> = (&'a Arc<Blocks>, Option<&'a Permits>);

/// A bounded sequential background group: its planned member indices in plan order.
struct StepGroup {
    name: &'static str,
    members: Vec<usize>,
}

/// Every runnable background group in `plans`, with each member's group index.
fn step_groups(plans: &[Plan]) -> (Vec<StepGroup>, Vec<Option<usize>>) {
    let mut groups: Vec<StepGroup> = Vec::new();
    let mut of = vec![None; plans.len()];
    for (index, plan) in plans.iter().enumerate() {
        if !matches!(plan.kind, Kind::Detached | Kind::Beside) {
            continue;
        }
        let Some(name) = spec::lookup(plan.step.name).and_then(|spec| spec.group) else {
            continue;
        };
        let group = if let Some(found) = groups.iter().position(|group| group.name == name) {
            found
        } else {
            let found = groups.len();
            groups.push(StepGroup {
                name,
                members: Vec::new(),
            });
            found
        };
        if let Some(entry) = groups.get_mut(group) {
            entry.members.push(index);
            if let Some(slot) = of.get_mut(index) {
                *slot = Some(group);
            }
        }
    }
    (groups, of)
}

/// Sets every group member's `ended` flag when dropped, and stops the chain on a thread unwind.
struct GroupEndGuard<'a> {
    members: Vec<usize>,
    ended: &'a [Ended],
    stop: &'a AtomicBool,
    hook: &'a StopHook,
}

impl Drop for GroupEndGuard<'_> {
    fn drop(&mut self) {
        for &index in &self.members {
            if let Some(ended) = self.ended.get(index) {
                ended.set();
            }
        }
        if std::thread::panicking() {
            self.stop.store(true, Ordering::SeqCst);
            let hook = self.hook;
            drop(std::panic::catch_unwind(AssertUnwindSafe(|| hook())));
        }
    }
}

/// What the driver does with one planned step.
#[derive(Clone)]
pub(super) enum Kind {
    /// Run it in order on the calling thread; these steps share Cargo's build lock.
    Run,
    /// Run beside the serial steps from the start. Live experiments share one thread.
    Detached,
    /// Start it on its own thread when the serial chain reaches it, unless the chain has failed;
    /// the chain goes on beside it.
    Beside,
    /// The scope has nothing for it: `held (scope none)`.
    Held,
    /// It does not apply: `skipped: <reason>`.
    Skip(String),
    /// A tool it needs is absent: `FAIL <message>`, and later steps do not run.
    Missing(String),
}

#[derive(Clone)]
pub(super) struct Plan {
    pub(super) step: Step,
    pub(super) kind: Kind,
}

/// Records one step's [`Mark`] under its label: `start` before the step runs, then its result the
/// moment it ends (`check batch` keeps them in its state, #4991). An error is the reason the mark
/// could not be kept.
pub(super) type Record<'a> = &'a (dyn Fn(&str, Mark) -> Result<(), String> + Sync);

/// Whether the driver writes a [`progress`] line as each step ends, and where.
#[derive(Clone, Copy)]
pub(super) enum Progress<'a> {
    /// Only the result lines, printed once every step has ended (`check pr`).
    Quiet,
    /// A `progress:` line per step the moment it ends, beside the result lines (`check batch`),
    /// handed to the sink ([`stderr_line`] outside tests). Each line names the commit tested, the
    /// second field (#4955). The third, when given, records each step's start before it runs
    /// and its result as it ends.
    Lines(fn(&str), &'a str, Option<Record<'a>>),
}

/// The `check batch` progress sink: one line on stderr, not stdout, so the result lines and their
/// readers are unchanged. A failed write is ignored, as a lost progress line loses no result.
pub(super) fn stderr_line(line: &str) {
    let written: std::io::Result<()> = writeln!(std::io::stderr(), "{line}");
    drop(written);
}

/// What one step that ran reports: whether it passed and how long it took.
type Outcome = Result<(super::StepResult, f64), String>;

type GroupResult = Vec<(usize, Option<Outcome>)>;
type GroupHandle<'scope> = (
    Vec<usize>,
    std::thread::ScopedJoinHandle<'scope, GroupResult>,
);

enum BuildResult {
    Ready { elapsed: Duration, limit: Duration },
    Failed(Outcome),
    Canceled,
}

#[derive(Default)]
struct EarlyBuild {
    result: Mutex<Option<BuildResult>>,
    finished: Condvar,
}

impl EarlyBuild {
    fn publish(&self, result: BuildResult) {
        *self.result.lock().unwrap_or_else(PoisonError::into_inner) = Some(result);
        self.finished.notify_all();
    }

    fn wait(&self) -> std::sync::MutexGuard<'_, Option<BuildResult>> {
        let result = self.result.lock().unwrap_or_else(PoisonError::into_inner);
        self.finished
            .wait_while(result, |result| result.is_none())
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn pending(&self) -> bool {
        self.result
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_none()
    }

    fn failure(&self) -> Option<Outcome> {
        let mut result = self.result.lock().unwrap_or_else(PoisonError::into_inner);
        if matches!(*result, Some(BuildResult::Failed(_)))
            && let Some(BuildResult::Failed(outcome)) = result.take()
        {
            return Some(outcome);
        }
        drop(result);
        None
    }
}

/// The target directory of the ignored-test release build its prebuild step builds, relative to
/// the root.
fn prebuild_target() -> Option<String> {
    crate::config::active()
        .steps
        .iter()
        .filter_map(|s| s.ignored.as_ref())
        .find_map(|i| match &i.build {
            crate::config::IgnoredBuild::Release { target_dir, .. } => Some(target_dir.clone()),
            crate::config::IgnoredBuild::Shared(_) => None,
        })
}

/// Automatic train admission and its per-run scratch space. Explicit schedules
/// can select other plan shapes and use the same execution path below.
pub(super) struct EarlyBuilds {
    root: PathBuf,
    scratch: crate::tempdir::TempDir,
    dev_node: Option<PathBuf>,
    lint_start: usize,
    release: usize,
    main: usize,
    m8: usize,
    main_build: EarlyBuild,
    m8_build: EarlyBuild,
}

impl EarlyBuilds {
    /// The structural plan check for early builds: a runnable `test`, a beside `test-lane-mock`, and
    /// a stock Cargo lint range from `clippy` to `release-check`, allowing the store feature
    /// clippy matrix's bounded beside group.
    pub(super) fn plan_shape(plans: &[Plan]) -> Option<(usize, usize, usize, usize)> {
        let main = plans.iter().position(|plan| {
            spec::is(plan.step.name, Role::Tests)
                && matches!(plan.kind, Kind::Run)
                && plan
                    .step
                    .args
                    .windows(2)
                    .any(|pair| pair == ["--retries", "1"])
        })?;
        let m8 = plans.iter().position(|plan| {
            spec::is(plan.step.name, Role::CompanionTests) && matches!(plan.kind, Kind::Beside)
        })?;
        let lint_start = plans
            .iter()
            .position(|plan| spec::is(plan.step.name, Role::Lint))?;
        let release = plans
            .iter()
            .position(|plan| spec::is(plan.step.name, Role::ReleaseCheck))?;
        let lint_is_stock = plans.get(lint_start..=release)?.iter().all(|plan| {
            let store_group = spec::is_matrix(plan.step.name) && matches!(plan.kind, Kind::Beside);
            (matches!(plan.kind, Kind::Run) || store_group) && plan.step.program.is_none()
        });
        if !(lint_start < release && release < m8 && m8 < main && lint_is_stock) {
            return None;
        }
        Some((lint_start, release, main, m8))
    }

    fn select(plans: &[Plan], partial: Option<&Partial>, progress: Progress<'_>) -> Option<Self> {
        // This is the merge child's exact PR dispatcher shape. The planner still determines which
        // work is selected and whether either nextest command can run.
        let argv = command_args(std::env::args_os().skip(1));
        if partial.is_some()
            || !matches!(progress, Progress::Quiet)
            || !on_train_host(std::thread::available_parallelism().ok()?.get())
            || !matches!(argv.as_slice(), [check, pr, train, base, _]
                if check == "check" && pr == "pr" && train == "--train" && base == "--base")
            || plans
                .iter()
                .any(|plan| matches!(plan.kind, Kind::Held | Kind::Missing(_)))
        {
            return None;
        }
        let (lint_start, release, main, m8) = Self::plan_shape(plans)?;
        let root = std::env::current_dir().ok()?.canonicalize().ok()?;
        if !root.join("rust-toolchain.toml").is_file() || !stock_build_dirs(&root) {
            return None;
        }
        let main_target = absolute_target(&root, &plans.get(main)?.step)?;
        let m8_target = absolute_target(&root, &plans.get(m8)?.step)?;
        if m8_target != main_target.join("lane-mock") {
            return None;
        }
        let scratch = crate::tempdir::TempDir::with_prefix("xtask-train-lint").ok()?;
        let lint = scratch.path().canonicalize().ok()?;
        if lint.starts_with(&main_target) || main_target.starts_with(&lint) {
            return None;
        }
        let dev_node = plans
            .iter()
            .any(|plan| spec::is(plan.step.name, Role::ProductBuild))
            .then(|| scratch.path().join(super::runner::product_bin()));
        Some(Self {
            root,
            scratch,
            dev_node,
            lint_start,
            release,
            main,
            m8,
            main_build: EarlyBuild::default(),
            m8_build: EarlyBuild::default(),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Jobs {
    main: usize,
    lint: usize,
    m8: usize,
    pins: usize,
}

impl Jobs {
    fn split(cpus: usize, companion: bool, pins: bool, arm: usize) -> Option<Self> {
        let weights: [[usize; 4]; 3] = match (companion, pins) {
            (false, false) => [[24, 8, 0, 0], [20, 12, 0, 0], [16, 16, 0, 0]],
            (true, false) => [[16, 8, 8, 0], [18, 8, 6, 0], [16, 12, 4, 0]],
            (false, true) => [[20, 8, 0, 4], [16, 12, 0, 4], [16, 8, 0, 8]],
            (true, true) => [[12, 8, 8, 4], [12, 10, 6, 4], [12, 8, 4, 8]],
        };
        let weights = *weights.get(arm)?;
        let mut counts = weights.map(|w| usize::from(w > 0));
        // Allocate each remaining job to the lane furthest below its weighted share.
        for _ in 0..cpus.checked_sub(counts.iter().sum())? {
            let (_, count) = weights
                .iter()
                .zip(&mut counts)
                .filter(|(w, _)| **w > 0)
                .max_by_key(|(w, n)| cpus * **w + 32 * (cpus - **n))?;
            *count += 1;
        }
        let [main, lint, m8, pins] = counts;
        Some(Self {
            main,
            lint,
            m8,
            pins,
        })
    }

    fn remaining(self, m8: bool, pins: bool, instr: bool) -> usize {
        self.main
            + if instr { 0 } else { self.lint }
            + if m8 { 0 } else { self.m8 }
            + if pins { 0 } else { self.pins }
    }

    fn e2e(self) -> usize {
        self.lint.min(super::runner::E2E_JOBS)
    }

    fn store(self) -> usize {
        let jobs = spec::specs()
            .iter()
            .find(|s| s.role == Some(Role::FeatureMatrix))
            .and_then(|s| s.jobs)
            .map_or(1, |jobs| usize::try_from(jobs).unwrap_or(1));
        (self.lint / 2).clamp(1, jobs.max(1))
    }
}

#[derive(Clone, Copy)]
struct Layout {
    lint_start: usize,
    last_store: Option<usize>,
    release: usize,
    main: usize,
    m8: Option<usize>,
    pins: Option<usize>,
    instr: Option<usize>,
    last_e2e: Option<usize>,
}

impl Layout {
    fn from_plans(plans: &[Plan], partial: Option<&Partial>) -> Option<Self> {
        if partial.is_some()
            || plans
                .iter()
                .any(|p| matches!(p.kind, Kind::Held | Kind::Missing(_)))
        {
            return None;
        }
        let unique = |role: Role| {
            let mut matches = plans
                .iter()
                .enumerate()
                .filter(|(_, p)| spec::is(p.step.name, role));
            let first = matches.next().map(|(i, _)| i);
            matches.next().is_none().then_some(first)
        };
        let lint_start = unique(Role::Lint)??;
        let release = unique(Role::ReleaseCheck)??;
        let main = unique(Role::Tests)??;
        let m8 = unique(Role::CompanionTests)?;
        let pins = unique(Role::IgnoredPrebuild)?;
        let instr = unique(Role::RunPrebuild)?;
        // These runs share a target and form one ordered lane, including across `test`.
        let last_e2e = plans
            .iter()
            .rposition(|p| matches!(p.kind, Kind::Beside) && spec::is_run(p.step.name));
        if let Some(i) = unique(Role::ProductBuild)?
            && (i <= release || i >= m8.unwrap_or(main) || !matches!(plans.get(i)?.kind, Kind::Run))
        {
            return None;
        }
        let suite = |plan: &Plan, profile: &str| {
            plan.step.program.is_none()
                && matches!(plan.step.args.as_slice(), [tool, run, ..] if tool == "nextest" && run == "run")
                && plan
                    .step
                    .args
                    .windows(2)
                    .any(|p| p == ["--profile", profile])
                && plan
                    .step
                    .args
                    .iter()
                    .filter(|a| a.starts_with("--profile"))
                    .count()
                    == 1
                && !plan
                    .step
                    .args
                    .iter()
                    .any(|a| matches!(a.as_str(), "--no-run" | "--"))
        };
        let test = plans.get(main)?;
        if lint_start >= release
            || release >= main
            || !matches!(test.kind, Kind::Run)
            || !suite(test, crate::test_budget::PROFILE)
        {
            return None;
        }
        if let Some(i) = m8 {
            let plan = plans.get(i)?;
            if i <= release
                || i >= main
                || !matches!(plan.kind, Kind::Beside)
                || !suite(plan, "default")
            {
                return None;
            }
        }
        if let Some(i) = pins {
            let plan = plans.get(i)?;
            if !matches!(plan.kind, Kind::Detached)
                || plan.step.program.is_some()
                || !plan.step.args.windows(2).any(|p| {
                    matches!(p, [flag, dir] if flag == "--target-dir"
                            && prebuild_target().as_deref() == Some(dir.as_str()))
                })
            {
                return None;
            }
        }
        if let Some(i) = instr
            && (i <= release || i >= main || !matches!(plans.get(i)?.kind, Kind::Beside))
        {
            return None;
        }
        let lint = plans.get(lint_start..=release)?;
        if !lint.iter().all(|p| {
            let tool = if spec::is(p.step.name, Role::ReleaseCheck) {
                "check"
            } else {
                "clippy"
            };
            (matches!(p.kind, Kind::Run)
                || (matches!(p.kind, Kind::Beside) && spec::is_matrix(p.step.name)))
                && p.step.program.is_none()
                && p.step.args.first().is_some_and(|a| a == tool)
        }) {
            return None;
        }
        Some(Self {
            lint_start,
            last_store: lint
                .iter()
                .rposition(|p| matches!(p.kind, Kind::Beside))
                .map(|i| lint_start + i),
            release,
            main,
            m8,
            pins,
            instr,
            last_e2e,
        })
    }
}

#[derive(Clone, Copy)]
struct Timing {
    start: Instant,
    sink: fn(&str),
}

fn event(timing: Option<Timing>, message: std::fmt::Arguments<'_>) {
    if let Some(timing) = timing {
        static OUTPUT: Mutex<()> = Mutex::new(());
        let _guard = OUTPUT.lock().unwrap_or_else(PoisonError::into_inner);
        (timing.sink)(&format!(
            "gate-timing: {message} at {:.6}s",
            timing.start.elapsed().as_secs_f64()
        ));
    }
}

type CargoRun = fn(
    &Path,
    &Step,
    CargoPhase<'_>,
    Option<Duration>,
    &AtomicBool,
    Option<&dyn Fn()>,
    (Option<&Path>, Option<&StepContext>),
) -> Result<super::StepResult, String>;

/// The command words after the program name, without the leading `xtask` that `cargo xtask`
/// passes to an installed `cargo-xtask`.
fn command_args(args: impl Iterator<Item = std::ffi::OsString>) -> Vec<std::ffi::OsString> {
    let mut args: Vec<_> = args.collect();
    if args.first().is_some_and(|first| first == "xtask") {
        args.remove(0);
    }
    args
}

/// Whether this host is the manifest's `[gate.train_host]`, given its CPU count.
fn on_train_host(cpus: usize) -> bool {
    crate::config::active()
        .gate
        .train_host
        .as_ref()
        .is_some_and(|host| host.matches(cfg!(target_os = "linux"), std::env::consts::ARCH, cpus))
}

/// The peak memory, in MiB, of the cgroup v2 a `/proc/self/cgroup` text names, read from
/// `memory.peak` under `sys` (`/sys/fs/cgroup`). `None` when the host does not report it.
fn cgroup_peak_mib(proc_cgroup: &str, sys: &Path) -> Option<u64> {
    let group = proc_cgroup
        .lines()
        .find_map(|line| line.strip_prefix("0::"))?;
    let peak = std::fs::read_to_string(sys.join(group.trim_start_matches('/')).join("memory.peak"))
        .ok()?;
    peak.trim()
        .parse::<u64>()
        .ok()
        .map(|bytes| bytes / (1024 * 1024))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Schedule {
    Serial,
    Scratch(usize),
    Warm(usize),
}

impl Schedule {
    fn parse(
        mode: Option<&std::ffi::OsStr>,
        split: Option<&std::ffi::OsStr>,
    ) -> Result<Option<Self>, String> {
        let arm = match split {
            None => 0,
            Some(s) if s == "1" => 0,
            Some(s) if s == "2" => 1,
            Some(s) if s == "3" => 2,
            _ => return Err("XTASK_GATE_SPLIT must be 1, 2 or 3".to_owned()),
        };
        match mode {
            None if arm == 0 => Ok(None),
            None => Err("XTASK_GATE_SPLIT needs XTASK_GATE_SCHEDULE=scratch or warm".to_owned()),
            Some(s) if s == "serial" => Ok(Some(Self::Serial)),
            Some(s) if s == "scratch" => Ok(Some(Self::Scratch(arm))),
            Some(s) if s == "warm" => Ok(Some(Self::Warm(arm))),
            _ => Err("XTASK_GATE_SCHEDULE must be serial, scratch or warm".to_owned()),
        }
    }

    /// `XTASK_GATE_SCHEDULE` and `XTASK_GATE_SPLIT` when set, else the manifest's `[gate]`
    /// `schedule` and `split`.
    fn resolve(
        mode: Option<&std::ffi::OsStr>,
        split: Option<&std::ffi::OsStr>,
        gate: &crate::config::GateConfig,
    ) -> Result<Option<Self>, String> {
        let mode = mode
            .map(std::ffi::OsStr::to_os_string)
            .or_else(|| gate.schedule.map(|s| s.word().into()));
        let split = split
            .map(std::ffi::OsStr::to_os_string)
            .or_else(|| gate.split.map(|n| n.to_string().into()));
        Self::parse(mode.as_deref(), split.as_deref())
    }

    /// The automatic train schedule: on the manifest's train host, a full quiet
    /// `check pr --train --base <rev>` with the companion suite and a retrying main suite.
    fn baseline(
        on_train_host: bool,
        argv: &[std::ffi::OsString],
        layout: Layout,
        test: &Step,
    ) -> bool {
        on_train_host
            && layout.m8.is_some()
            && layout.pins.is_none()
            && matches!(argv, [check, pr, train, base, _]
                if check == "check" && pr == "pr" && train == "--train" && base == "--base")
            && test.args.windows(2).any(|pair| pair == ["--retries", "1"])
    }
}

struct ScheduledBuilds {
    run: CargoRun,
    context: Option<Arc<StepContext>>,
    root: PathBuf,
    targets: Vec<PathBuf>,
    scratch: crate::tempdir::TempDir,
    _scratch_guard: Option<std::fs::File>,
    dev_node: Option<PathBuf>,
    layout: Layout,
    jobs: Jobs,
    warm: bool,
    timing: Option<Timing>,
    lease: Mutex<Option<super::lint_cache::Lease>>,
    main_build: EarlyBuild,
    m8_build: EarlyBuild,
    /// The output blocks of the run that starts the builds, set by `run_plan`.
    blocks: Option<Arc<Blocks>>,
}

impl ScheduledBuilds {
    fn prepare(
        plans: &[Plan],
        partial: Option<&Partial>,
        runner: &dyn Runner,
        schedule: Option<Schedule>,
    ) -> Option<Self> {
        let root = runner.early_build_root()?.canonicalize().ok()?;
        let layout = Layout::from_plans(plans, partial)?;
        let cpus = std::thread::available_parallelism().ok()?.get();
        let targets = build_targets(&root, plans, layout)?;
        let (arm, scratch, stage_node, main_build, m8_build) = match schedule {
            Some(Schedule::Serial) => return None,
            Some(Schedule::Scratch(arm) | Schedule::Warm(arm)) => {
                if !root.join("rust-toolchain.toml").is_file() || !stock_build_dirs(&root) {
                    return None;
                }
                let scratch = crate::tempdir::TempDir::with_prefix("xtask-train-lint").ok()?;
                let stage_node = plans
                    .iter()
                    .any(|p| spec::is(p.step.name, Role::ProductBuild));
                (
                    arm,
                    scratch,
                    stage_node,
                    EarlyBuild::default(),
                    EarlyBuild::default(),
                )
            }
            None => {
                let train = EarlyBuilds::select(plans, partial, Progress::Quiet)?;
                if train.root != root
                    || (train.lint_start, train.release, train.main, Some(train.m8))
                        != (layout.lint_start, layout.release, layout.main, layout.m8)
                    || !Schedule::baseline(
                        on_train_host(cpus),
                        &command_args(std::env::args_os().skip(1)),
                        layout,
                        &plans.get(layout.main)?.step,
                    )
                {
                    return None;
                }
                (
                    0,
                    train.scratch,
                    train.dev_node.is_some(),
                    train.main_build,
                    train.m8_build,
                )
            }
        };
        let jobs = Jobs::split(cpus, layout.m8.is_some(), layout.pins.is_some(), arm)?;
        let path = scratch.path().canonicalize().ok()?;
        if !super::lint_cache::disjoint(&path, &root, &targets) {
            return None;
        }
        let scratch_guard = super::lint_cache::guard_scratch(&path, &root, &targets).ok();
        let dev_node = stage_node.then(|| path.join(super::runner::product_bin()));
        Some(Self {
            run: run_train_step,
            context: None,
            root,
            targets,
            scratch,
            _scratch_guard: scratch_guard,
            dev_node,
            layout,
            jobs,
            warm: matches!(schedule, Some(Schedule::Warm(_))),
            timing: None,
            lease: Mutex::default(),
            main_build,
            m8_build,
            blocks: None,
        })
    }

    fn suites(&self) -> impl Iterator<Item = (usize, &EarlyBuild, usize)> {
        std::iter::once((self.layout.main, &self.main_build, self.jobs.main))
            .chain(self.layout.m8.map(|i| (i, &self.m8_build, self.jobs.m8)))
    }

    fn start<'scope, 'env: 'scope>(
        &'env self,
        scope: &'scope std::thread::Scope<'scope, 'env>,
        plans: &'env [Plan],
        stop: &'env AtomicBool,
        clock: Clock<'env>,
    ) {
        let jobs = self.jobs;
        event(
            self.timing,
            format_args!(
                "jobs main={} lint={} m8={} pins={}",
                jobs.main, jobs.lint, jobs.m8, jobs.pins
            ),
        );
        let mut started = Vec::new();
        for (index, slot, jobs) in self.suites() {
            if stop.load(Ordering::SeqCst) {
                break;
            }
            let Some(Plan { step, .. }) = plans.get(index) else {
                continue;
            };
            let prepare = begin(clock, step).and_then(|()| {
                if index == self.layout.main {
                    clear_junit(&crate::test_budget::junit_path(
                        &self.root,
                        crate::test_budget::PROFILE,
                    ))?;
                }
                Ok(())
            });
            if let Err(error) = prepare {
                slot.publish(BuildResult::Failed(Err(error)));
                stop.store(true, Ordering::SeqCst);
                break;
            }
            let bind = self.blocks.as_ref().map(|blocks| BlockHandle {
                blocks: Arc::clone(blocks),
                index,
            });
            let receiver = start_build(
                scope,
                step,
                slot,
                stop,
                (self.timing, bind),
                move |limit, sender| {
                    (self.run)(
                        &self.root,
                        step,
                        CargoPhase::Build(jobs),
                        Some(limit),
                        stop,
                        Some(sender),
                        (None, self.context.as_deref()),
                    )
                },
            );
            started.push(receiver);
        }
        for receiver in started {
            // Disconnect without a registration happens only after startup failure publication.
            let _ready_or_finished = receiver.recv();
        }
    }

    fn wait_main(&self) {
        let start = Instant::now();
        drop(self.main_build.wait());
        event(
            self.timing,
            format_args!("wait test seconds={:.6}", start.elapsed().as_secs_f64()),
        );
    }

    fn begin_lint(&self) {
        let lease = if self.warm {
            match super::lint_cache::Lease::acquire(&self.root, &self.targets) {
                Ok(lease) => Some(lease),
                Err(error) => {
                    stderr_line(&format!("lint cache unavailable, using scratch: {error}"));
                    None
                }
            }
        } else {
            None
        };
        match &lease {
            Some(lease) => event(
                self.timing,
                format_args!(
                    "lease {} bytes={}",
                    if lease.hit.is_some() { "hit" } else { "miss" },
                    lease.hit.unwrap_or_default()
                ),
            ),
            None => event(self.timing, format_args!("lease scratch")),
        }
        *self.lease.lock().unwrap_or_else(PoisonError::into_inner) = lease;
    }

    fn lint_ended(&self, passed: bool) {
        let lease = self
            .lease
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(lease) = lease {
            let result = if passed {
                lease.finish()
            } else {
                lease.invalidate().map(|()| None)
            };
            match result {
                Ok(Some(bytes)) => event(self.timing, format_args!("lease retained bytes={bytes}")),
                Ok(None) => event(self.timing, format_args!("lease evicted")),
                Err(e) => stderr_line(&format!("lint cache cleanup: {e}")),
            }
        }
    }

    fn execute(
        &self,
        index: usize,
        step: &Step,
        stop: &AtomicBool,
        ended: &[Ended],
        clock: Clock<'_>,
        otherwise: impl FnOnce() -> Outcome,
    ) -> Option<Outcome> {
        let layout = self.layout;
        let active = |index: Option<usize>| {
            index
                .and_then(|i| ended.get(i))
                .is_some_and(|flag| !*flag.done.lock().unwrap_or_else(PoisonError::into_inner))
        };
        // Reserve the lane through handoffs, even when its next worker is still waiting.
        let e2e_active = active(layout.instr) || active(layout.last_e2e);
        let mut remaining = self
            .jobs
            .remaining(active(layout.m8), active(layout.pins), false)
            - if e2e_active { self.jobs.e2e() } else { 0 };
        // The group shares lint capacity with release-check. After release it may
        // still be running while the chain borrows the main build's jobs.
        let mut lint_jobs = self.jobs.lint;
        if index >= layout.release
            && Some(index) != layout.pins
            && let Some(last) = layout.last_store
            && let Some(flag) = ended.get(last)
        {
            let jobs = self.jobs.store();
            let available = if index == layout.release {
                &mut lint_jobs
            } else {
                &mut remaining
            };
            if *available <= jobs {
                flag.wait();
                if stop.load(Ordering::SeqCst) {
                    return None;
                }
            } else if index == layout.release || active(layout.last_store) {
                *available -= jobs;
            }
        }
        let budget = if remaining < self.jobs.remaining(false, false, false) {
            CargoPhase::Limited(remaining)
        } else {
            CargoPhase::Stock
        };
        let (build, phase) = if index == layout.main {
            (&self.main_build, budget)
        } else if Some(index) == layout.m8 {
            (&self.m8_build, CargoPhase::Limited(self.jobs.m8))
        } else {
            let lint = (layout.lint_start..=layout.release).contains(&index);
            let pins = Some(index) == layout.pins;
            let e2e = Some(index) == layout.instr
                || (layout.last_e2e.is_some() && spec::is_run(step.name));
            if e2e
                && Some(index) != layout.instr
                && self.jobs.e2e() == super::runner::E2E_JOBS
                && !super::runner::reads_test_dev_node(step)
            {
                return Some(otherwise());
            }
            let stock = index > layout.release
                && step.program.is_none()
                && !step.args.is_empty()
                && (index < layout.main
                    || (matches!(budget, CargoPhase::Limited(_))
                        && spec::lookup(step.name).is_some_and(|s| {
                            s.lane == spec::Lane::Chain && s.in_process.is_none()
                        })));
            if !(lint || pins || e2e || stock) {
                return Some(otherwise());
            }
            if let Err(error) = begin(clock, step) {
                return Some(Err(error));
            }
            let path;
            let exited = std::cell::Cell::new(false);
            let phase = if lint && spec::is_matrix(step.name) {
                // The store group can outlive release-check and its warm lint lease.
                CargoPhase::ScheduledStore(self.scratch.path(), self.jobs.store())
            } else if lint {
                if index == layout.lint_start {
                    self.begin_lint();
                }
                path = self
                    .lease
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .as_ref()
                    .map_or_else(
                        || self.scratch.path().to_owned(),
                        |lease| lease.payload.clone(),
                    );
                CargoPhase::ScheduledLint(&path, lint_jobs, &exited)
            } else if pins {
                CargoPhase::Limited(self.jobs.pins)
            } else if e2e {
                CargoPhase::Limited(self.jobs.e2e())
            } else {
                budget
            };
            let outcome = timed(|| {
                (self.run)(
                    &self.root,
                    step,
                    phase,
                    step_deadline(step),
                    stop,
                    None,
                    (self.dev_node.as_deref(), self.context.as_deref()),
                )
            });
            if exited.get() {
                match &outcome {
                    Ok((super::StepResult::Failed, _)) => self.lint_ended(false),
                    Ok((super::StepResult::Ok(_), _)) if index == layout.release => {
                        self.lint_ended(true);
                    }
                    _ => {}
                }
            }
            if stop.load(Ordering::SeqCst) {
                progress(clock, step, &Err("canceled".to_owned()));
                return None;
            }
            return Some(outcome);
        };
        let started = Instant::now();
        let (elapsed, limit) = {
            let mut result = build.wait();
            if !matches!(*result, Some(BuildResult::Ready { .. })) || stop.load(Ordering::SeqCst) {
                return None;
            }
            let Some(BuildResult::Ready { elapsed, limit }) = result.replace(BuildResult::Canceled)
            else {
                return None;
            };
            drop(result);
            (elapsed, limit)
        };
        event(
            self.timing,
            format_args!(
                "suite-wait {} seconds={:.6}",
                step.name,
                started.elapsed().as_secs_f64()
            ),
        );
        let remaining = limit.saturating_sub(elapsed);
        if remaining.is_zero() {
            return Some(Ok((super::StepResult::Failed, elapsed.as_secs_f64())));
        }
        let outcome = timed(|| {
            (self.run)(
                &self.root,
                step,
                phase,
                Some(remaining),
                stop,
                None,
                (self.dev_node.as_deref(), self.context.as_deref()),
            )
        });
        (!stop.load(Ordering::SeqCst))
            .then(|| within_deadline(step, outcome, elapsed, limit))
    }

    fn finish(self) {
        let path = self.scratch.path();
        if let Err(error) = std::fs::remove_dir_all(path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            stderr_line(&format!(
                "xtask-train-lint: left {}: {error}",
                path.display()
            ));
        }
    }

    fn collect(&self, plans: &[Plan], clock: Clock<'_>, outcomes: &mut [Option<Outcome>]) {
        for (i, build, _) in self.suites() {
            let (Some(plan), Some(outcome)) = (plans.get(i), outcomes.get_mut(i)) else {
                continue;
            };
            if let Some(failure) = build.failure() {
                progress(clock, &plan.step, &failure);
                *outcome = Some(failure);
            } else if outcome.is_none() && !build.pending() {
                // Invalidate earlier batch state without promoting a compile to a suite result.
                progress(clock, &plan.step, &Err("canceled".to_owned()));
            }
        }
    }
}

/// The outcome of a suite that had what its build left of the deadline they share: the seconds of
/// both, and a failure when a pass came after the deadline.
fn within_deadline(step: &Step, outcome: Outcome, built: Duration, limit: Duration) -> Outcome {
    let (result, seconds) = outcome?;
    let seconds = built.as_secs_f64() + seconds;
    if matches!(result, super::StepResult::Ok(_)) && seconds >= limit.as_secs_f64() {
        // A diagnostics line that cannot be written must not hide the failure.
        drop(writeln!(
            step_output(),
            "step {}: passed after its {}s deadline, which covers its build and its run",
            step.name,
            limit.as_secs()
        ));
        return Ok((super::StepResult::Failed, seconds));
    }
    Ok((result, seconds))
}

fn start_build<'scope, 'env: 'scope, F>(
    scope: &'scope std::thread::Scope<'scope, 'env>,
    step: &'env Step,
    slot: &'env EarlyBuild,
    stop: &'env AtomicBool,
    (timing, bind): (Option<Timing>, Option<BlockHandle>),
    run: F,
) -> Receiver<()>
where
    F: FnOnce(Duration, &dyn Fn()) -> Result<super::StepResult, String> + Send + 'env,
{
    let (sender, started) = channel();
    let spawned = std::thread::Builder::new()
        .name(format!("build-{}", step.name))
        .spawn_scoped(scope, move || {
            // Dropped last, after the slot is published: the build is one phase of the step's
            // block, and the suite that follows is the other.
            let _bound = bind.map(Bound::bind);
            let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
                let raw = deadline_env(step).and_then(|key| std::env::var(key).ok());
                let limit =
                    deadline_for(step, raw.as_deref()).ok_or("the test step has no deadline")?;
                if let Some(warning) =
                    deadline_env(step).and_then(|key| override_warning(key, raw.as_deref()))
                {
                    // A diagnostics line that cannot be written must not stop the build.
                    drop(writeln!(step_output(), "{warning}"));
                }
                let start = Instant::now();
                let verdict = run(limit, &|| {
                    event(timing, format_args!("registered {}", step.name));
                    let _registered = sender.send(());
                });
                Ok((limit, start.elapsed(), verdict))
            }))
            .unwrap_or_else(|_| Err("early test build panicked".to_owned()));
            let result = match result {
                _ if stop.load(Ordering::SeqCst) => BuildResult::Canceled,
                Ok((limit, elapsed, Ok(super::StepResult::Ok(_)))) if elapsed >= limit => {
                    BuildResult::Failed(Ok((super::StepResult::Failed, elapsed.as_secs_f64())))
                }
                Ok((limit, elapsed, Ok(super::StepResult::Ok(_)))) => {
                    BuildResult::Ready { elapsed, limit }
                }
                Ok((_, elapsed, verdict)) => {
                    BuildResult::Failed(verdict.map(|result| (result, elapsed.as_secs_f64())))
                }
                Err(error) => BuildResult::Failed(Err(error)),
            };
            if matches!(result, BuildResult::Failed(_)) {
                stop.store(true, Ordering::SeqCst);
            }
            event(timing, format_args!("completed {}", step.name));
            slot.publish(result);
        });
    if let Err(error) = spawned {
        stop.store(true, Ordering::SeqCst);
        slot.publish(BuildResult::Failed(Err(format!(
            "cannot start a build thread: {error}"
        ))));
    }
    started
}

/// Refuse layouts whose Cargo build directory or jobserver cannot be inferred from the
/// standard command and environment. Cargo's config files can override both.
fn stock_build_dirs(root: &Path) -> bool {
    const OVERRIDES: &[&str] = &[
        "CARGO_BUILD_TARGET_DIR",
        "CARGO_BUILD_BUILD_DIR",
        "CARGO_BUILD_JOBS",
        "CARGO_MAKEFLAGS",
        "MAKEFLAGS",
        "MFLAGS",
        "NEXTEST_BUILD_JOBS",
    ];
    if OVERRIDES
        .iter()
        .any(|name| std::env::var_os(name).is_some())
    {
        return false;
    }
    let home = std::env::var_os("CARGO_HOME")
        .map(|path| root.join(path))
        .or_else(|| std::env::var_os("HOME").map(|path| PathBuf::from(path).join(".cargo")));
    let Some(home) = home else {
        return false;
    };
    root.ancestors()
        .map(|dir| dir.join(".cargo"))
        .chain(std::iter::once(home))
        .all(|dir| {
            ["config", "config.toml"].iter().all(|name| {
                let path = dir.join(name);
                let text = match std::fs::read_to_string(&path) {
                    Ok(text) => text,
                    Err(e) => return e.kind() == std::io::ErrorKind::NotFound,
                };
                text.parse::<toml::Table>().is_ok_and(|config| {
                    !config.contains_key("include")
                        && config.get("build").is_none_or(|build| {
                            ["target-dir", "build-dir", "jobs", "rustc"]
                                .iter()
                                .all(|key| build.get(key).is_none())
                        })
                        && config.get("env").is_none_or(|env| {
                            env.get("CARGO_TARGET_DIR").is_none()
                                && env.get("RUSTC").is_none()
                                && env.get("CARGO_BUILD_RUSTC").is_none()
                                && OVERRIDES.iter().all(|key| env.get(key).is_none())
                        })
                })
            })
        })
}

fn build_targets(root: &Path, plans: &[Plan], layout: Layout) -> Option<Vec<PathBuf>> {
    let main = absolute_target(root, &plans.get(layout.main)?.step)?;
    let mut targets = vec![main.clone()];
    let workspace_target = resolve_directory(&root.join("target"))?;
    for (i, plan) in plans.iter().enumerate() {
        let step = &plan.step;
        if step.program.is_some() || !matches!(plan.kind, Kind::Run | Kind::Beside | Kind::Detached)
        {
            continue;
        }
        let mut args = step.args.iter().take_while(|a| a.as_str() != "--");
        let mut explicit = None;
        while let Some(arg) = args.next() {
            if arg == "--target-dir" {
                if explicit.is_some() {
                    return None;
                }
                explicit = Some(args.next()?);
            } else if arg.starts_with("--target-dir=")
                || arg == "--config"
                || arg.starts_with("--config=")
                || ((i <= layout.main || Some(i) == layout.pins)
                    && (arg.starts_with("--jobs") || arg.starts_with("-j")))
                || arg.starts_with("--build-dir")
            {
                return None;
            }
        }
        if let Some(path) = explicit {
            if (layout.lint_start..=layout.release).contains(&i)
                || i == layout.main
                || Some(i) == layout.m8
            {
                return None;
            }
            let target = resolve_directory(&root.join(path))?;
            if Some(i) == layout.pins
                && (target == main
                    || prebuild_target()
                        .and_then(|t| Path::new(&t).file_name().map(|n| workspace_target.join(n)))
                        .is_none_or(|want| target != want)
                    || main.starts_with(&target))
            {
                return None;
            }
            targets.push(target);
        }
        let suffix = if spec::is(step.name, Role::ProductBuild) {
            Some("demo")
        } else if spec::is(step.name, Role::CompanionTests) {
            spec::lookup(step.name).and_then(|s| s.target_dir)
        } else {
            None
        };
        if let Some(suffix) = suffix {
            let target = resolve_directory(&main.join(suffix))?;
            if target != main.join(suffix) {
                return None;
            }
            targets.push(target);
        }
    }
    // Even a redirected Cargo target leaves reports and batch state under workspace target.
    targets.push(workspace_target);
    Some(targets)
}

fn absolute_target(root: &Path, step: &Step) -> Option<PathBuf> {
    let command = step_command(root, step, false);
    let target = command
        .get_envs()
        .find(|(name, _)| *name == "CARGO_TARGET_DIR")
        .and_then(|(_, value)| value.map(PathBuf::from))
        .or_else(|| std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("target"));
    if target.as_os_str().is_empty() {
        return None;
    }
    resolve_directory(&root.join(target))
}

fn resolve_directory(target: &Path) -> Option<PathBuf> {
    // Resolve the nearest existing directory before adding a cold target's missing suffix.
    let mut existing = target;
    let mut suffix = Vec::new();
    loop {
        match existing.canonicalize() {
            Ok(path) if path.is_dir() => {
                return Some(
                    suffix
                        .into_iter()
                        .rev()
                        .fold(path, |dir, name| dir.join(name)),
                );
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if existing.symlink_metadata().is_ok() {
                    return None;
                }
                suffix.push(existing.file_name()?);
                existing = existing.parent()?;
            }
            _ => return None,
        }
    }
}

fn timed(run: impl FnOnce() -> Result<super::StepResult, String>) -> Outcome {
    let started = Instant::now();
    run().map(|passed| (passed, started.elapsed().as_secs_f64()))
}

/// The start of the plan, the sink of its [`progress`] lines, the commit they name and the
/// recorder of each result.
type Clock<'a> = Option<(Instant, fn(&str), &'a str, Option<Record<'a>>)>;

/// What a step thread shares with the driver: the runner, the stop flag, its hook, the
/// progress clock and one flag per planned step that is set when that step's thread ends.
type Shared<'a> = (
    &'a DetachedRun,
    &'a AtomicBool,
    &'a StopHook,
    Clock<'a>,
    &'a [Ended],
    Option<&'a ScheduledBuilds>,
    Option<&'a super::test_cache::Session>,
);

/// Only detached and beside steps have completion flags. A filtered or unstarted
/// predecessor must never hold up its reader.
fn dependencies<'a>(
    step: &Step,
    plans: &[Plan],
    started: &[bool],
    ended: &'a [Ended],
) -> Vec<&'a Ended> {
    let Some(spec) = spec::lookup(step.name) else {
        return Vec::new();
    };
    if spec.after.is_none() && spec.reads.is_empty() {
        return Vec::new();
    }
    plans
        .iter()
        .zip(started)
        .zip(ended)
        .filter_map(|((plan, started), ended)| {
            let name = plan.step.name;
            (*started && (spec.after == Some(name) || spec.reads.contains(&name))).then_some(ended)
        })
        .collect()
}

/// A queued follower stays unrun if any lane failed while it was waiting.
fn ready_to_run(waits: &[&Ended], stop: &AtomicBool) -> bool {
    for input in waits {
        input.wait();
    }
    waits.is_empty() || !stop.load(Ordering::SeqCst)
}

/// With a progress clock (`check batch`, #4955), hands `progress: step <label>: <result>
/// (<secs>s) at <secs>s head=<commit>` to its sink the moment a step ends, so a run cut off before
/// its result lines still names the steps that finished at that head. `at` counts from the start
/// of the plan.
fn progress(clock: Clock<'_>, step: &Step, outcome: &Outcome) {
    let Some((started, sink, head, record)) = clock else {
        return;
    };
    let label = step_label(step);
    sink(&progress_line(
        &label,
        outcome,
        started.elapsed().as_secs_f64(),
        head,
    ));
    if let Some(record) = record {
        let mark = if matches!(outcome, Ok((super::StepResult::Ok(_), _))) {
            Mark::Pass
        } else {
            Mark::Fail
        };
        if let Err(why) = record(&label, mark) {
            sink(&format!("note: {why}"));
        }
    }
}

/// With a recorder (`check batch`, #4991), records the step's start before it runs, so a run
/// killed while it runs, or a result that cannot be written, leaves the step without an `ok`. An
/// error is an outcome of its own: the step does not run, and the driver stops as for any error.
fn begin(clock: Clock<'_>, step: &Step) -> Result<(), String> {
    match clock {
        Some((_, _, _, Some(record))) => record(&step_label(step), Mark::Start),
        _ => Ok(()),
    }
}

/// The [`progress`] line for the step labeled `label` that ended `at` seconds into the plan of a
/// run at commit `head`. An error message is kept on the one line, so a reader that matches whole
/// lines never misses a failure.
pub(super) fn progress_line(label: &str, outcome: &Outcome, at: f64, head: &str) -> String {
    let result = match outcome {
        // Batch resume accepts a pass only when the parentheses contain a duration.
        Ok((super::StepResult::Ok(_), seconds)) => format!("ok ({seconds:.1}s)"),
        Ok((result, seconds)) => result_line(result, *seconds, None),
        Err(message) => format!("ERROR {}", message.replace(['\n', '\r'], " ")),
    };
    format!("progress: step {label}: {result} at {at:.0}s head={head}")
}

fn result_line(result: &super::StepResult, seconds: f64, fail_note: Option<&str>) -> String {
    match result {
        super::StepResult::Ok(Some(note)) => format!("ok ({note}; {seconds:.1}s)"),
        super::StepResult::Ok(None) => format!("ok ({seconds:.1}s)"),
        super::StepResult::Warn(reason) => format!("warn ({})", reason.replace(['\n', '\r'], " ")),
        super::StepResult::NotRun(reason) => format!(
            "not run ({}; {seconds:.1}s)",
            reason.replace(['\n', '\r'], " ")
        ),
        super::StepResult::Failed => match fail_note {
            Some(note) => format!("FAIL ({note}; {seconds:.1}s)"),
            None => format!("FAIL ({seconds:.1}s)"),
        },
    }
}

/// Starts one step on its own thread after waiting for its inputs there. A panic
/// fails the step and stops the chain like any other failure. A thread
/// that cannot start is an error outcome ([`not_started`]). Either way the step's `ended` flag is
/// set, by a drop guard on the thread, so a step waiting on it never waits forever.
fn spawn_step<'scope, 'env: 'scope>(
    scope: &'scope std::thread::Scope<'scope, 'env>,
    (index, waits, (blocks, permits)): (usize, Vec<&'env Ended>, Pool<'env>),
    (run, stop, hook, clock, ended, early, cache): Shared<'env>,
    step: &'env Step,
    handles: &mut Vec<(
        usize,
        std::thread::ScopedJoinHandle<'scope, Option<Outcome>>,
    )>,
    outcomes: &mut [Option<Outcome>],
) {
    let spawned = std::thread::Builder::new()
        .name(format!("step-{}", step.name))
        .spawn_scoped(scope, move || {
            // Dropped last: the permit goes, the step is marked ended, then the block is released.
            let _block = Bound::step(blocks, index);
            let _ended = SetOnDrop(ended.get(index));
            if !ready_to_run(&waits, stop) {
                return None;
            }
            // The permit comes after the waits: a reader holding one while it waits for its
            // producer would deadlock a pool of one.
            let _permit = permits.map(Permits::take);
            let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| {
                let run = || {
                    begin(clock, step)?;
                    timed(|| {
                        cache
                            .and_then(|c| c.run(step))
                            .unwrap_or_else(|| run(step))
                            .map(|passed| super::StepResult::from_passed(passed, None))
                    })
                };
                early.map_or_else(
                    || Some(run()),
                    |early| early.execute(index, step, stop, ended, clock, run),
                )
            }))
            .unwrap_or_else(|_| Some(Err("step panicked".to_owned())))?;
            progress(clock, step, &outcome);
            if !matches!(&outcome, Ok((result, _)) if result.allows_continuing()) {
                stop.store(true, Ordering::SeqCst);
                hook();
            }
            Some(outcome)
        });
    match spawned {
        Ok(handle) => handles.push((index, handle)),
        Err(e) => {
            let outcome = not_started(clock, step, &e, (stop, hook), ended.get(index));
            if let Some(slot) = outcomes.get_mut(index) {
                *slot = Some(outcome);
            }
        }
    }
}

/// The outcome of a step whose thread could not start: an error with its [`progress`] line and
/// its recorded result, so a run log shows the failure beside the steps that ended and the batch
/// state holds it (#4991). It sets the stop flag and runs its hook, so no later chain step
/// starts, and sets the step's `ended` flag, so a step waiting on it never waits forever.
fn not_started(
    clock: Clock<'_>,
    step: &Step,
    error: &std::io::Error,
    (stop, hook): (&AtomicBool, &StopHook),
    ended: Option<&Ended>,
) -> Outcome {
    let outcome = Err(format!("cannot start a thread: {error}"));
    progress(clock, step, &outcome);
    stop.store(true, Ordering::SeqCst);
    hook();
    if let Some(flag) = ended {
        flag.set();
    }
    outcome
}

/// Starts one bounded background group on a single worker thread. Members run one at a time in
/// plan order; a failure or stop skips the rest, and a drop guard sets every member's `ended`
/// flag even when the thread unwinds, so a barrier or `after` wait never deadlocks.
fn spawn_group<'scope, 'env: 'scope>(
    scope: &'scope std::thread::Scope<'scope, 'env>,
    group: &StepGroup,
    started: &[bool],
    (run, stop, hook, clock, ended, early, cache): Shared<'env>,
    (plans, blocks, permits): (&'env [Plan], &'env Arc<Blocks>, Option<&'env Permits>),
    handles: &mut Vec<GroupHandle<'scope>>,
    outcomes: &mut [Option<Outcome>],
) {
    let members = group.members.clone();
    let waits: Vec<_> = members
        .iter()
        .map(|&index| {
            plans
                .get(index)
                .map_or_default(|plan| dependencies(&plan.step, plans, started, ended))
        })
        .collect();
    let thread_members = members.clone();
    let spawned = std::thread::Builder::new()
        .name(format!("group-{}", group.name))
        .spawn_scoped(scope, move || {
            let _ended = GroupEndGuard {
                members: thread_members.clone(),
                ended,
                stop,
                hook,
            };
            let mut results = Vec::with_capacity(thread_members.len());
            for (&index, waits) in thread_members.iter().zip(waits) {
                let Some(plan) = plans.get(index) else {
                    results.push((index, None));
                    continue;
                };
                if stop.load(Ordering::SeqCst) || !ready_to_run(&waits, stop) {
                    if let Some(flag) = ended.get(index) {
                        flag.set();
                    }
                    results.push((index, None));
                    continue;
                }
                let step = &plan.step;
                // Ends this member's block phase after its outcome and ended flag are set.
                let _block = Bound::step(blocks, index);
                // A beside group takes one beside permit per member, after its waits.
                let _permit = permits.map(Permits::take);
                let executed = std::panic::catch_unwind(AssertUnwindSafe(|| -> Option<Outcome> {
                    let run = || {
                        begin(clock, step)?;
                        timed(|| {
                            cache
                                .and_then(|c| c.run(step))
                                .unwrap_or_else(|| run(step))
                                .map(|passed| super::StepResult::from_passed(passed, None))
                        })
                    };
                    let outcome = early.map_or_else(
                        || Some(run()),
                        |early| early.execute(index, step, stop, ended, clock, run),
                    )?;
                    progress(clock, step, &outcome);
                    if !matches!(&outcome, Ok((result, _)) if result.allows_continuing()) {
                        stop.store(true, Ordering::SeqCst);
                        hook();
                    }
                    Some(outcome)
                }));
                let outcome = if let Ok(outcome) = executed {
                    outcome
                } else {
                    let outcome = Err("step panicked".to_owned());
                    drop(std::panic::catch_unwind(AssertUnwindSafe(|| {
                        progress(clock, step, &outcome);
                    })));
                    stop.store(true, Ordering::SeqCst);
                    drop(std::panic::catch_unwind(AssertUnwindSafe(|| hook())));
                    Some(outcome)
                };
                if let Some(flag) = ended.get(index) {
                    flag.set();
                }
                results.push((index, outcome));
            }
            results
        });
    match spawned {
        Ok(handle) => handles.push((members, handle)),
        Err(error) => not_started_group(
            clock,
            plans,
            &members,
            &error,
            (stop, hook),
            ended,
            outcomes,
        ),
    }
}

/// The outcome of a group worker that could not start: every member gets an error with its
/// progress line and recorded result, every ended flag is set, and the chain stops.
fn not_started_group(
    clock: Clock<'_>,
    plans: &[Plan],
    members: &[usize],
    error: &std::io::Error,
    (stop, hook): (&AtomicBool, &StopHook),
    ended: &[Ended],
    outcomes: &mut [Option<Outcome>],
) {
    let message = format!("cannot start a thread: {error}");
    for &index in members {
        let outcome = Err(message.clone());
        if let Some(plan) = plans.get(index) {
            progress(clock, &plan.step, &outcome);
        }
        if let Some(slot) = outcomes.get_mut(index) {
            *slot = Some(outcome);
        }
        if let Some(flag) = ended.get(index) {
            flag.set();
        }
    }
    stop.store(true, Ordering::SeqCst);
    hook();
}

/// Where a gate creates its shared experiment build directory: `xtask/` under the gate's target
/// root (`CARGO_TARGET_DIR`, relative to `root` when relative, else `<root>/target`).
fn experiment_scratch_base(root: &Path) -> PathBuf {
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .filter(|dir| !dir.is_empty())
        .map_or_else(|| root.join("target"), |dir| root.join(dir));
    target.join("xtask")
}

/// The planned experiments whose package name and version another planned experiment also has,
/// read from each one's `Cargo.toml`. One that cannot be read or has no `[package]` is left out:
/// its step fails on its own.
///
/// # Errors
///
/// Returns a message when a manifest exists but cannot be read.
fn colliding_experiments(
    plans: &[Plan],
    runner: &mut dyn Runner,
) -> Result<BTreeSet<String>, String> {
    let names: BTreeSet<&str> = plans
        .iter()
        .filter(|plan| spec::experiment_member(plan.step.name))
        .filter_map(|plan| plan.step.target.as_deref())
        .collect();
    let mut by_package: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
    for name in names {
        let manifest = format!("{}/{name}/Cargo.toml", crate::experiments::dir());
        let Some(text) = runner.read_file(&manifest)? else {
            continue;
        };
        let Ok(table) = toml::from_str::<toml::Table>(&text) else {
            continue;
        };
        let Some(package) = table.get("package").and_then(toml::Value::as_table) else {
            continue;
        };
        // A `version.workspace = true` table reads as its debug form, which still compares.
        let field = |key: &str| package.get(key).map_or_default(|v| format!("{v:?}"));
        by_package
            .entry((field("name"), field("version")))
            .or_default()
            .push(name.to_owned());
    }
    Ok(by_package
        .into_values()
        .filter(|names| names.len() > 1)
        .flatten()
        .collect())
}

/// Selected live experiments run on one thread. Keep their original indices so partial plans
/// and stopped groups use exactly the same result slots as the workspace.
struct ExperimentLane<'a> {
    /// Where the lane's shared build directory is created: under the gate's target root, or the
    /// system temporary directory for a runner with no checkout.
    scratch_base: Option<PathBuf>,
    /// Experiments that build in a directory of their own: two experiments with the same package
    /// name and version would share Cargo fingerprints in one directory, so either could be
    /// taken as already checked.
    isolated: BTreeSet<String>,
    run: &'a DetachedRun,
    stop: &'a AtomicBool,
    hook: &'a StopHook,
    clock: Clock<'a>,
    blocks: &'a Arc<Blocks>,
    completed: Vec<(usize, Outcome)>,
    disk_full: bool,
}

impl ExperimentLane<'_> {
    fn fail(&self) {
        self.stop.store(true, Ordering::SeqCst);
        (self.hook)();
    }

    fn io_error(&mut self, action: &str, error: &std::io::Error) -> String {
        self.disk_full |= error.kind() == std::io::ErrorKind::StorageFull;
        format!("{action} experiment scratch: {error}")
    }

    /// A new scratch directory for experiment builds.
    fn scratch(&self) -> std::io::Result<crate::tempdir::TempDir> {
        match &self.scratch_base {
            Some(base) => crate::tempdir::TempDir::with_prefix_in(base, "experiments"),
            None => crate::tempdir::TempDir::with_prefix("xtask-experiment"),
        }
    }

    /// Runs the selected experiments in order. Every experiment builds in one directory shared
    /// by the whole lane, so the path dependencies they share compile once per gate; an
    /// experiment in [`ExperimentLane::isolated`] builds in a directory of its own. Each
    /// directory is removed when its last experiment ends.
    fn execute(&mut self, members: &[(usize, &Step)]) {
        let mut shared: Option<crate::tempdir::TempDir> = None;
        let mut last_shared = None;
        for group in members.chunk_by(|a, b| a.1.target == b.1.target) {
            if self.stop.load(Ordering::SeqCst) {
                break;
            }
            let Some(&(first, step)) = group.first() else {
                continue;
            };
            let own = step
                .target
                .as_ref()
                .is_some_and(|name| self.isolated.contains(name));
            let created = if own || shared.is_none() {
                match self.scratch() {
                    Ok(dir) => Some(dir),
                    Err(error) => {
                        let outcome = Err(self.io_error("create", &error));
                        self.fail();
                        progress(self.clock, step, &outcome);
                        self.completed.push((first, outcome));
                        break;
                    }
                }
            } else {
                None
            };
            let scratch = match (own, created) {
                (true, Some(dir)) => Some(dir),
                (false, Some(dir)) => {
                    shared = Some(dir);
                    None
                }
                (_, None) => None,
            };
            let Some(dir) = scratch.as_ref().or(shared.as_ref()) else {
                continue;
            };
            let dir = dir.path().to_path_buf();
            let mut last = None;
            for &(index, member) in group {
                if self.stop.load(Ordering::SeqCst) {
                    break;
                }
                // Ends this member's block phase when the iteration ends.
                let _block = Bound::step(self.blocks, index);
                let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| {
                    begin(self.clock, member)?;
                    let path =
                        std::path::absolute(&dir).map_err(|e| self.io_error("resolve", &e))?;
                    let bound = super::plan_pr::bind_experiment_target(member, &path)?;
                    timed(|| {
                        super::runner::experiment_verdict((self.run)(&bound), &mut self.disk_full)
                            .map(|passed| super::StepResult::from_passed(passed, None))
                    })
                }))
                .unwrap_or_else(|_| Err("step panicked".to_owned()));
                if !matches!(&outcome, Ok((result, _)) if result.allows_continuing()) {
                    self.fail();
                }
                progress(self.clock, member, &outcome);
                self.completed.push((index, outcome));
                last = Some(member);
            }
            match scratch {
                Some(own) => self.remove(&own, last, (first, step)),
                None => last_shared = last.map(|member| (first, member)).or(last_shared),
            }
        }
        if let Some(shared) = shared
            && let Some((first, member)) =
                last_shared.or_else(|| members.first().map(|&(index, step)| (index, step)))
        {
            self.remove(&shared, Some(member), (first, member));
        }
    }

    /// Removes one scratch directory. The guard stays for unwinding, but a failed removal fails
    /// the lane on the last step that used it rather than being masked by a best-effort drop.
    fn remove(
        &mut self,
        scratch: &crate::tempdir::TempDir,
        last: Option<&Step>,
        (first, step): (usize, &Step),
    ) {
        if let Err(error) = std::fs::remove_dir_all(scratch.path())
            && error.kind() != std::io::ErrorKind::NotFound
        {
            self.fail();
            let cleanup = self.io_error("remove", &error);
            if let Some(member) = last
                && let Some((_, outcome)) = self.completed.last_mut()
            {
                *outcome = Err(match outcome {
                    Err(original) => format!("{original}; {cleanup}"),
                    Ok((result, seconds)) if !result.allows_continuing() => {
                        format!("{}; {cleanup}", result_line(result, *seconds, None))
                    }
                    Ok(_) => cleanup,
                });
                progress(self.clock, member, outcome);
            } else {
                let outcome = Err(cleanup);
                progress(self.clock, step, &outcome);
                self.completed.push((first, outcome));
            }
        }
    }
}

/// Step outcomes counted by `drive` for the final `check-result:` line.
#[derive(Default)]
struct StepCounts {
    ok: u32,
    warn: u32,
    not_run: u32,
    failed: u32,
    held: u32,
}

/// How the driver counts one printed step line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LineKind {
    /// The step passed.
    Ok,
    /// The step warned without passing or failing.
    Warn,
    /// The step did not start.
    NotRun,
    /// The step failed.
    Failed,
}

/// Classifies a printed step line by its result marker. Text after the marker is diagnostic.
pub(super) fn classify(line: &str) -> LineKind {
    match line.split_once(": ").map(|(_, result)| result) {
        Some("not run") => LineKind::NotRun,
        Some(result) if result.starts_with("not_run (") => LineKind::NotRun,
        Some(result) if result.starts_with("not run (") => LineKind::NotRun,
        Some(result) if result.starts_with("warn (") => LineKind::Warn,
        Some(result) if result.starts_with("FAIL ") || result.starts_with("ERROR ") => {
            LineKind::Failed
        }
        _ => LineKind::Ok,
    }
}

/// Runs the plans and prints one line each, in plan order. Detached steps start at once on
/// their own threads; the other steps run in order on this one and stop once any step has
/// failed. A beside step starts on its own thread when the chain reaches it. After a missing
/// tool no later step starts. A step that did not start is `not run`; one that ran reports its
/// own result even when it follows a failure in plan order. A step
/// that could not run, or panicked, prints `ERROR <message>` and counts as failed; the first such
/// message in plan order is returned as the error once every line is printed. Returns true when
/// nothing failed. The last line is `check-result: ok=<n> failed=<n> not_run=<n> held=<n>`;
/// `ok` includes held steps. When there are warnings the line appends `warn=<n>`.
pub(super) fn drive(
    plans: Vec<Plan>,
    runner: &mut dyn Runner,
    out: &mut dyn Write,
) -> Result<bool, String> {
    drive_selected(plans, None, Progress::Quiet, runner, out)
}

/// [`drive`] over a plan `--only`, `--except` or `--from` filtered from a full plan (`partial`;
/// `None` for a full gate). A partial run's line is `check-result: selected=<n> ok=<n> ...`, so the
/// `check-result: ok=` readers never take it for a full gate, and the trailing `partial:` line
/// makes `merge::is_green` read it as red. With [`Progress::Lines`], each step that ends also
/// hands a [`progress`] line to its sink at once.
pub(super) fn drive_selected(
    plans: Vec<Plan>,
    partial: Option<&Partial>,
    progress_lines: Progress<'_>,
    runner: &mut dyn Runner,
    out: &mut dyn Write,
) -> Result<bool, String> {
    drive_cached(plans, partial, progress_lines, runner, out, None)
}

pub(super) fn drive_cached(
    plans: Vec<Plan>,
    partial: Option<&Partial>,
    progress_lines: Progress<'_>,
    runner: &mut dyn Runner,
    out: &mut dyn Write,
    cache: Option<&super::test_cache::Session>,
) -> Result<bool, String> {
    drive_selected_with(plans, partial, progress_lines, runner, out, cache, None)
}

/// Run the selected plan with the cache and the batch's shared evidence, when present.
pub(super) fn drive_selected_with(
    plans: Vec<Plan>,
    partial: Option<&Partial>,
    progress_lines: Progress<'_>,
    runner: &mut dyn Runner,
    out: &mut dyn Write,
    cache: Option<&super::test_cache::Session>,
    context: Option<&Arc<StepContext>>,
) -> Result<bool, String> {
    let start = Instant::now();
    let measuring = std::env::var("XTASK_GATE_MEASURE").as_deref() == Ok("1");
    let timing = measuring.then_some(Timing {
        start,
        sink: stderr_line,
    });
    let clock: Clock<'_> = match progress_lines {
        Progress::Quiet if measuring => Some((start, stderr_line, "pr", None)),
        Progress::Quiet => None,
        Progress::Lines(sink, head, record) => Some((start, sink, head, record)),
    };
    let schedule = Schedule::resolve(
        std::env::var_os("XTASK_GATE_SCHEDULE").as_deref(),
        std::env::var_os("XTASK_GATE_SPLIT").as_deref(),
        &crate::config::active().gate,
    )?;
    // A cache session owns suite selection, execution and dev-node staging. Running the
    // original commands through ScheduledBuilds would bypass its evidence and deadline checks.
    let mut early =
        if cache.is_none() && (schedule.is_some() || matches!(progress_lines, Progress::Quiet)) {
            ScheduledBuilds::prepare(&plans, partial, runner, schedule)
        } else {
            None
        };
    if let Some(builds) = &mut early {
        builds.timing = timing;
        builds.context = context.cloned();
    }
    // `check pr` only: the batch records each step's start and end in its state.
    let mut product =
        if early.is_none() && cache.is_none() && matches!(progress_lines, Progress::Quiet) {
            BesideProduct::prepare(&plans, runner, schedule, context.cloned())
        } else {
            None
        };
    if let Some(product) = &mut product {
        product.timing = timing;
    }
    let pool = PoolConfig {
        product,
        ..PoolConfig::default()
    };
    run_plan(
        plans,
        partial,
        runner,
        out,
        (clock, timing),
        early,
        (cache, context, pool),
    )
}

/// Run simulated builds without opening a system test-cache session.
#[cfg(test)]
fn drive_plan(
    plans: Vec<Plan>,
    partial: Option<&Partial>,
    runner: &mut dyn Runner,
    out: &mut dyn Write,
    clock: Clock<'_>,
    timing: Option<Timing>,
    early: Option<ScheduledBuilds>,
) -> Result<bool, String> {
    run_plan(
        plans,
        partial,
        runner,
        out,
        (clock, timing),
        early,
        (None, None, PoolConfig::default()),
    )
}

fn run_plan(
    plans: Vec<Plan>,
    partial: Option<&Partial>,
    runner: &mut dyn Runner,
    out: &mut dyn Write,
    (clock, timing): (Clock<'_>, Option<Timing>),
    mut early: Option<ScheduledBuilds>,
    (
        cache,
        context,
        PoolConfig {
            bound,
            beside,
            mut product,
            sink,
        },
    ): (
        Option<&super::test_cache::Session>,
        Option<&Arc<StepContext>>,
        PoolConfig,
    ),
) -> Result<bool, String> {
    let selected = plans.len();
    let (mut blocked, mut counts) = (false, StepCounts::default());
    let starts: Vec<bool> = plans
        .iter()
        .map(|p| match p.kind {
            Kind::Missing(_) => {
                blocked = true;
                false
            }
            Kind::Run | Kind::Detached | Kind::Beside => !blocked,
            Kind::Held | Kind::Skip(_) => false,
        })
        .collect();
    let stop = AtomicBool::new(false);
    let ended: Vec<Ended> = plans.iter().map(|_| Ended::default()).collect();
    let (groups, group_of) = step_groups(&plans);
    let permits = Permits::new(bound);
    let beside_permits = beside.map(Permits::new);
    // A step's block ends when every thread that works for it has ended: two for a suite whose
    // build runs on its own thread, one for any other started step, none for a step that never
    // starts.
    let mut suites: Vec<usize> = early
        .as_ref()
        .map_or_default(|early| early.suites().map(|(index, _, _)| index).collect());
    suites.extend(product.as_ref().map(|product| product.main));
    let blocks = Blocks::new(
        starts
            .iter()
            .enumerate()
            .map(|(index, &runs)| {
                if suites.contains(&index) {
                    2
                } else {
                    usize::from(runs)
                }
            })
            .collect(),
        sink,
    );
    if let Some(early) = early.as_mut() {
        early.blocks = Some(Arc::clone(&blocks));
    }
    if let Some(product) = product.as_mut() {
        product.blocks = Some(Arc::clone(&blocks));
    }
    let product = product;
    let mut group_started = vec![false; groups.len()];
    let mut group_joined = vec![false; groups.len()];
    // Detached steps all start in the first pass. A beside step becomes a
    // dependency only once the chain has reached and spawned it.
    let mut started: Vec<bool> = plans
        .iter()
        .zip(&starts)
        .map(|(p, s)| *s && matches!(p.kind, Kind::Detached))
        .collect();
    let detached = match context {
        Some(context) => runner.detached_in(Some(Arc::clone(context))),
        None => runner.detached(),
    };
    let hook = runner.stop_hook();
    if early.is_none() && product.is_none() {
        event(timing, format_args!("serial"));
    }
    let dev_node = if let Some(product) = &product {
        Some(product.reader())
    } else if cache.is_none()
        && early.is_none()
        && plans
            .iter()
            .any(|p| spec::is(p.step.name, Role::ProductBuild))
    {
        runner.test_dev_node_runner()?
    } else {
        None
    };
    let dev_node_runner = |step: &Step| {
        dev_node.as_ref().filter(|_| {
            spec::is(step.name, Role::ProductBuild) || super::runner::reads_test_dev_node(step)
        })
    };
    let mut outcomes: Vec<Option<Outcome>> = plans.iter().map(|_| None).collect();
    let mut lane = ExperimentLane {
        scratch_base: runner.standalone_root().map(experiment_scratch_base),
        isolated: colliding_experiments(&plans, runner)?,
        run: &detached,
        stop: &stop,
        hook: &hook,
        clock,
        blocks: &blocks,
        completed: Vec::new(),
        disk_full: false,
    };
    let mut experiments = Vec::new();
    let worker_panicked = std::thread::scope(|scope| {
        let mut handles = Vec::new();
        let mut group_handles = Vec::new();
        let mut reaped_main_build = false;
        for (index, plan) in plans.iter().enumerate() {
            if starts.get(index).copied().unwrap_or(false) && matches!(plan.kind, Kind::Detached) {
                if let Some(group) = group_of.get(index).copied().flatten() {
                    let started_group = group_started.get(group).copied().unwrap_or(true);
                    if !started_group && let Some(group_spec) = groups.get(group) {
                        spawn_group(
                            scope,
                            group_spec,
                            &started,
                            (&detached, &stop, &hook, clock, &ended, None, cache),
                            (&plans, &blocks, None),
                            &mut group_handles,
                            &mut outcomes,
                        );
                        if let Some(slot) = group_started.get_mut(group) {
                            *slot = true;
                        }
                        for &member in &group_spec.members {
                            if let Some(slot) = started.get_mut(member) {
                                *slot = true;
                            }
                        }
                    }
                    continue;
                }
                if spec::experiment_member(plan.step.name) {
                    experiments.push((index, &plan.step));
                    continue;
                }
                spawn_step(
                    scope,
                    (
                        index,
                        dependencies(&plan.step, &plans, &started, &ended),
                        (&blocks, is_bounded(&plan.step).then_some(&permits)),
                    ),
                    (
                        &detached,
                        &stop,
                        &hook,
                        clock,
                        &ended,
                        early.as_ref().filter(|e| e.layout.pins == Some(index)),
                        cache,
                    ),
                    &plan.step,
                    &mut handles,
                    &mut outcomes,
                );
            }
        }
        let worker = if let Some(&(index, step)) = experiments.first() {
            match std::thread::Builder::new()
                .name("step-experiments".to_owned())
                .spawn_scoped(scope, || {
                    let result =
                        std::panic::catch_unwind(AssertUnwindSafe(|| lane.execute(&experiments)));
                    if result.is_err() {
                        lane.fail();
                    }
                    result.is_err()
                }) {
                Ok(handle) => Some(handle),
                Err(error) => {
                    let outcome =
                        not_started(clock, step, &error, (&stop, &hook), ended.get(index));
                    if let Some(slot) = outcomes.get_mut(index) {
                        *slot = Some(outcome);
                    }
                    None
                }
            }
        } else {
            None
        };
        'plans: for (index, plan) in plans.iter().enumerate() {
            let chained = starts.get(index).copied().unwrap_or(false)
                && matches!(plan.kind, Kind::Run | Kind::Beside);
            if !chained || stop.load(Ordering::SeqCst) {
                continue;
            }
            if let Some(early) = &early {
                if index == early.layout.lint_start {
                    early.start(scope, &plans, &stop, clock);
                }
                if index > early.layout.release
                    && !reaped_main_build
                    && plan.step.program.is_none()
                    && !plan.step.args.is_empty()
                {
                    // All the remaining stock Cargo checks can use the main lock.
                    early.wait_main();
                    reaped_main_build = true;
                }
                if stop.load(Ordering::SeqCst) {
                    continue;
                }
            }
            for (group, group_spec) in groups.iter().enumerate() {
                if group_started.get(group).copied().unwrap_or(false)
                    && !group_joined.get(group).copied().unwrap_or(true)
                    && spec::joins_group_before(group_spec.name, plan.step.name)
                    && group_spec
                        .members
                        .first()
                        .is_some_and(|&first| first < index)
                    && let Some(&last) = group_spec.members.last()
                    && let Some(ended_last) = ended.get(last)
                {
                    ended_last.wait();
                    if let Some(slot) = group_joined.get_mut(group) {
                        *slot = true;
                    }
                    if stop.load(Ordering::SeqCst) {
                        continue 'plans;
                    }
                }
            }
            if let Some(group) = group_of.get(index).copied().flatten() {
                let started_group = group_started.get(group).copied().unwrap_or(true);
                if !started_group && let Some(group_spec) = groups.get(group) {
                    spawn_group(
                        scope,
                        group_spec,
                        &started,
                        (
                            dev_node_runner(&plan.step).unwrap_or(&detached),
                            &stop,
                            &hook,
                            clock,
                            &ended,
                            early.as_ref(),
                            cache,
                        ),
                        (&plans, &blocks, beside_permits.as_ref()),
                        &mut group_handles,
                        &mut outcomes,
                    );
                    if let Some(slot) = group_started.get_mut(group) {
                        *slot = true;
                    }
                    for &member in &group_spec.members {
                        if let Some(slot) = started.get_mut(member) {
                            *slot = true;
                        }
                    }
                }
                continue;
            }
            let waits = dependencies(&plan.step, &plans, &started, &ended);
            if matches!(plan.kind, Kind::Beside) {
                spawn_step(
                    scope,
                    (index, waits, (&blocks, beside_permits.as_ref())),
                    (
                        dev_node_runner(&plan.step).unwrap_or(&detached),
                        &stop,
                        &hook,
                        clock,
                        &ended,
                        // The detached runner selects the separate batch documentation target.
                        early.as_ref().filter(|_| !spec::is_doc(plan.step.name)),
                        cache,
                    ),
                    &plan.step,
                    &mut handles,
                    &mut outcomes,
                );
                if let Some(slot) = started.get_mut(index) {
                    *slot = true;
                }
                continue;
            }
            // Binds the step's block for the whole iteration, outcome included, and ends this
            // thread's phase of it on every path out.
            let _block = Bound::step(&blocks, index);
            if !ready_to_run(&waits, &stop) {
                continue;
            }
            if let Some(product) = &product
                && product.starts_at(index)
            {
                product.start(scope, &stop);
            }
            let mut run = || {
                begin(clock, &plan.step)?;
                timed(|| {
                    if let Some(result) = cache.and_then(|c| c.run(&plan.step)) {
                        return result.map(|passed| super::StepResult::from_passed(passed, None));
                    }
                    match dev_node_runner(&plan.step) {
                        Some(run) => run(&plan.step)
                            .map(|passed| super::StepResult::from_passed(passed, None)),
                        None => match context {
                            Some(context) => {
                                runner.run_for_gate_in(&plan.step, Some(context.as_ref()))
                            }
                            None => runner.run_for_gate(&plan.step),
                        },
                    }
                })
            };
            let outcome = if let Some(early) = &early {
                std::panic::catch_unwind(AssertUnwindSafe(|| {
                    early.execute(index, &plan.step, &stop, &ended, clock, run)
                }))
                .unwrap_or_else(|_| Some(Err("step panicked".to_owned())))
            } else if let Some(product) = product.as_ref().filter(|p| p.main == index) {
                product.run_tests(&plan.step)
            } else {
                Some(run())
            };
            let Some(outcome) = outcome else {
                continue;
            };
            progress(clock, &plan.step, &outcome);
            if !matches!(&outcome, Ok((result, _)) if result.allows_continuing()) {
                stop.store(true, Ordering::SeqCst);
                hook();
            }
            if let Some(slot) = outcomes.get_mut(index) {
                *slot = Some(outcome);
            }
        }
        for (index, handle) in handles {
            // The thread catches a panic in its step and prints that step's progress line; a panic
            // after that (in the sink or the stop hook) is an error with a progress line of its
            // own, so the run log never shows only the step's earlier result (#4991).
            let outcome = handle.join().unwrap_or_else(|_| {
                let outcome = Err("step panicked".to_owned());
                if let Some(plan) = plans.get(index) {
                    progress(clock, &plan.step, &outcome);
                }
                Some(outcome)
            });
            if let Some(slot) = outcomes.get_mut(index) {
                *slot = outcome;
            }
        }
        for (members, handle) in group_handles {
            let results = handle.join().unwrap_or_else(|_| {
                members
                    .iter()
                    .map(|&index| {
                        let outcome = Err("step panicked".to_owned());
                        if let Some(plan) = plans.get(index) {
                            progress(clock, &plan.step, &outcome);
                        }
                        (index, Some(outcome))
                    })
                    .collect()
            });
            for (index, outcome) in results {
                if let Some(slot) = outcomes.get_mut(index) {
                    *slot = outcome;
                }
            }
        }
        worker.is_some_and(|handle| handle.join().unwrap_or(true))
    });
    // Every thread has joined, so no write can follow. A block whose phases never all started
    // (a stop, a failed spawn) is still open: publish those in plan order, before the result lines.
    let publish_error = blocks.drain();
    if worker_panicked
        && let Some(&(index, step)) = experiments
            .get(lane.completed.len())
            .or_else(|| experiments.last())
    {
        let outcome = Err("step panicked".to_owned());
        progress(clock, step, &outcome);
        lane.completed.push((index, outcome));
    }
    for (index, outcome) in lane.completed {
        if let Some(slot) = outcomes.get_mut(index) {
            *slot = Some(outcome);
        }
    }
    if let Some(early) = early {
        early.collect(&plans, clock, &mut outcomes);
        early.finish();
    }
    if let Some(product) = &product
        && let Some(failure) = product.failure()
        && let Some(slot) = outcomes.get_mut(product.main)
    {
        *slot = Some(failure);
    }
    // Revoke completion before tallying the logical step if inputs moved.
    if let Some(session) = cache
        && let Err(why) = session.verify()
    {
        let index = plans
            .iter()
            .position(|p| spec::is(p.step.name, Role::Tests))
            .ok_or("missing test step")?;
        let label = plans
            .get(index)
            .map(|p| step_label(&p.step))
            .ok_or("missing test step")?;
        if let Some((_, sink, _, Some(record))) = clock
            && let Err(e) = record(&label, Mark::Fail)
        {
            sink(&format!("note: {e}"));
        }
        *outcomes.get_mut(index).ok_or("missing test outcome")? = Some(Err(why));
    }
    // A step whose block could not be printed fails with that error, unless it already failed.
    if let Some((index, error)) = publish_error
        && let Some(slot) = outcomes.get_mut(index)
        && matches!(slot, Some(Ok((result, _))) if result.allows_continuing())
    {
        *slot = Some(Err(error));
    }
    event(timing, format_args!("finished"));
    if timing.is_some()
        && let Some(mib) = std::fs::read_to_string("/proc/self/cgroup")
            .ok()
            .and_then(|text| cgroup_peak_mib(&text, Path::new("/sys/fs/cgroup")))
    {
        event(timing, format_args!("memory cgroup-peak-mib={mib}"));
    }
    let mut failed = false;
    let mut first_error = None;
    let (mut experiment_builds, mut experiment_seconds) = (0_u32, 0.0_f64);
    for (Plan { step, kind }, outcome) in plans.into_iter().zip(outcomes) {
        let is_held = matches!(kind, Kind::Held);
        // A skip or a held step is ok by its plan kind, never by the text it prints, so a
        // reason that happens to hold `: not run`, `: FAIL` or `: ERROR` cannot miscount (#2862).
        let ok_by_kind = matches!(kind, Kind::Skip(_) | Kind::Held);
        let label = step_label(&step);
        let (line, logged) = match (kind, outcome) {
            (Kind::Skip(reason), _) => (
                format!("step {label}: skipped: {reason}"),
                (Verdict::Skipped, None, None),
            ),
            (Kind::Missing(_), _) if failed => (
                format!("step {label}: not run"),
                (Verdict::NotRun, None, None),
            ),
            (Kind::Missing(message), _) => {
                failed = true;
                let line = format!("step {label}: FAIL {message}");
                (line, (Verdict::Fail, None, Some(message)))
            }
            (Kind::Held, _) => (
                format!("step {label}: held (scope none)"),
                (Verdict::Held, None, None),
            ),
            (_, None) => (
                format!("step {label}: not run"),
                (Verdict::NotRun, None, None),
            ),
            (_, Some(Err(message))) => {
                failed = true;
                let line = format!("step {label}: ERROR {message}");
                let logged = (Verdict::Fail, None, Some(message.clone()));
                first_error.get_or_insert(message);
                (line, logged)
            }
            (_, Some(Ok((result, seconds)))) => {
                failed |= !result.allows_continuing();
                if step.name == "experiments" {
                    experiment_builds += 1;
                    experiment_seconds += seconds;
                }
                let fail_note = super::steps::lookup(step.name).and_then(|spec| spec.fail_note);
                let verdict = match &result {
                    super::StepResult::Ok(_) => Verdict::Ok,
                    super::StepResult::Warn(_) => Verdict::Warn,
                    super::StepResult::NotRun(_) => Verdict::NotRun,
                    super::StepResult::Failed => Verdict::Fail,
                };
                let line = format!("step {label}: {}", result_line(&result, seconds, fail_note));
                (line, (verdict, Some(seconds), None))
            }
        };
        let (verdict, seconds, error) = logged;
        crate::run_log::step(&label, verdict, seconds, error.as_deref());
        writeln!(out, "{line}").map_err(|e| e.to_string())?;
        if ok_by_kind {
            counts.ok += 1;
        } else {
            let line_kind = classify(&line);
            counts.ok += u32::from(line_kind == LineKind::Ok);
            counts.warn += u32::from(line_kind == LineKind::Warn);
            counts.not_run += u32::from(line_kind == LineKind::NotRun);
            counts.failed += u32::from(line_kind == LineKind::Failed);
        }
        counts.held += u32::from(is_held);
    }
    if experiment_builds > 0 {
        writeln!(
            out,
            "experiments total: {experiment_builds} builds, {experiment_seconds:.1}s"
        )
        .map_err(|e| e.to_string())?;
    }
    let StepCounts {
        ok,
        warn,
        not_run,
        failed: bad,
        held,
    } = counts;
    if let Some(session) = cache {
        if held != 0 || warn != 0 || bad != 0 || not_run != 0 {
            session.reject();
        }
        session.report(out)?;
    }
    let mut counted = format!("ok={ok} failed={bad} not_run={not_run} held={held}");
    if warn != 0 {
        use std::fmt::Write as _;
        write!(counted, " warn={warn}").map_err(|e| e.to_string())?;
    }
    if lane.disk_full {
        counted.push_str(" disk_full=experiments");
    }
    match partial {
        None => writeln!(out, "check-result: {counted}"),
        Some(Partial { total, flags, .. }) => writeln!(
            out,
            "check-result: selected={selected} {counted}\n\
             partial: {selected} of {total} planned steps ran ({flags}); not a full gate"
        ),
    }
    .map_err(|e| e.to_string())?;
    // Every line is printed first; a step that could not run at all is a setup error, exit 2.
    // A step counted as `not run` stays red too: the run is not green when anything was unrun.
    first_error.map_or(Ok(!failed && not_run == 0), Err)
}

pub(super) fn required(runner: &mut dyn Runner, relative: &str) -> Result<String, String> {
    runner
        .read_file(relative)?
        .ok_or_else(|| format!("{relative} is missing"))
}

pub(super) fn cargo_step(name: &'static str, args: &[&str], target: Option<String>) -> Step {
    Step {
        name,
        args: args.iter().map(|a| (*a).to_owned()).collect(),
        target,
        rustdocflags: false,
        program: None,
    }
}

/// Plans `step` with the tool [`spec::step_tool`] names for it: the step runs when any version of
/// the tool is installed, and is [`absent`] otherwise. The tool need not be listed in the tools
/// file, and no version is compared (#6163).
pub(super) fn needing(runner: &mut dyn Runner, step: Step) -> Plan {
    let kind = match spec::step_tool(&step) {
        // A merge gate is never green without its advisories check (#12).
        Some(tool) if runner.tool_version(tool).is_none() => {
            absent(tool, spec::is(step.name, Role::Advisories))
        }
        _ => Kind::Run,
    };
    Plan { step, kind }
}

/// The kind of a step whose `tool` is not installed (#6163). A tool in [`spec::REQUIRED_TOOLS`],
/// or one the step cannot pass without (`required`), fails with the setup hint and blocks the
/// later steps; any other tool skips the step and names its install command, and the later steps
/// still run.
pub(super) fn absent(tool: &str, required: bool) -> Kind {
    if required || spec::REQUIRED_TOOLS.contains(&tool) {
        Kind::Missing(format!("tool {tool} not installed; run scripts/setup.sh"))
    } else {
        Kind::Skip(format!(
            "tool {tool} not installed; install: {}",
            spec::install_command(tool)
        ))
    }
}

/// The kind of a step whose nightly toolchain, or its Miri when `miri`, is not installed: the
/// nightly is optional, so the step is skipped with the install command (#6163).
pub(super) fn nightly_absent(nightly: &str, miri: bool) -> Kind {
    let what = if miri {
        format!("{nightly} (miri)")
    } else {
        nightly.to_owned()
    };
    Kind::Skip(format!(
        "tool {what} not installed; install: {}",
        spec::install_command(nightly)
    ))
}

pub(super) fn skipped(name: &'static str, reason: &str) -> Plan {
    Plan {
        step: cargo_step(name, &[], None),
        kind: Kind::Skip(reason.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Instant;

    use super::{
        BuildResult, EarlyBuild, Ended, Kind, Plan, Progress, cargo_step, drive_selected,
        not_started, not_started_group, start_build,
    };

    struct Fake;
    impl crate::check::Runner for Fake {
        fn changed(&mut self, _base: &str) -> Result<Vec<std::path::PathBuf>, String> {
            Ok(Vec::new())
        }
        fn graph(&mut self) -> Result<crate::check::WorkspaceGraph, String> {
            Ok(crate::check::WorkspaceGraph { crates: Vec::new() })
        }
        fn read_file(&mut self, _relative: &str) -> Result<Option<String>, String> {
            Ok(None)
        }
        fn tool_version(&mut self, _tool: &str) -> Option<String> {
            None
        }
        fn run(&mut self, _step: &crate::check::Step) -> Result<bool, String> {
            Ok(true)
        }
        fn detached(&self) -> crate::check::DetachedRun {
            Arc::new(|_| Ok(true))
        }
    }

    /// The commit the progress lines name.
    const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";

    /// The lines [`record`] received.
    static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());

    fn record(line: &str) {
        LINES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(line.to_owned());
    }

    /// A thread that cannot start prints a progress ERROR naming the step and the head, stops the
    /// chain through its hook and sets the step's ended flag (#4991 round 2).
    #[test]
    fn a_step_whose_thread_cannot_start_prints_a_progress_error() {
        LINES.lock().unwrap().clear();
        let step = cargo_step("deny", &["deny", "check"], None);
        let stop = AtomicBool::new(false);
        let hooked = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&hooked);
        let hook: crate::check::StopHook = Arc::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        let ended = Ended::default();
        let error = std::io::Error::other("Resource temporarily unavailable");
        let outcome = not_started(
            Some((Instant::now(), record, HEAD, None)),
            &step,
            &error,
            (&stop, &hook),
            Some(&ended),
        );
        let message = "cannot start a thread: Resource temporarily unavailable";
        assert_eq!(outcome, Err(message.to_owned()));
        assert_eq!(
            LINES.lock().unwrap().as_slice(),
            [format!(
                "progress: step deny: ERROR {message} at 0s head={HEAD}"
            )]
        );
        assert!(stop.load(Ordering::SeqCst));
        assert_eq!(hooked.load(Ordering::SeqCst), 1);
        ended.wait();
    }

    /// The sink of [`a_panic_after_the_step_prints_a_progress_error`]: it panics on the first
    /// line, which the step thread hands it, and records every other line in [`AFTER_PANIC`].
    static PANICKED: AtomicBool = AtomicBool::new(false);
    static AFTER_PANIC: Mutex<Vec<String>> = Mutex::new(Vec::new());

    fn panic_once(line: &str) {
        assert!(
            PANICKED.swap(true, Ordering::SeqCst),
            "sink fails on {line}"
        );
        AFTER_PANIC
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(line.to_owned());
    }

    /// A detached step thread that panics after its step ended ok, in the sink here, ends in a
    /// progress ERROR for that step, so the log's last word on it is the failure (#4991 round 2).
    #[test]
    fn a_panic_after_the_step_prints_a_progress_error() {
        let plans = vec![Plan {
            step: cargo_step("deny", &["deny", "check"], None),
            kind: Kind::Detached,
        }];
        let mut out = Vec::new();
        let result = drive_selected(
            plans,
            None,
            Progress::Lines(panic_once, HEAD, None),
            &mut Fake,
            &mut out,
        );
        assert_eq!(result, Err("step panicked".to_owned()));
        let lines = AFTER_PANIC.lock().unwrap().clone();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].starts_with("progress: step deny: ERROR step panicked at "),
            "{lines:?}"
        );
        assert!(lines[0].ends_with(&format!(" head={HEAD}")), "{lines:?}");
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("check-result: ok=0 failed=1 "), "{text}");
    }

    #[test]
    fn early_build_worker_publishes_spawn_error_and_panic() {
        let step = cargo_step("test", &["nextest", "run"], None);
        for (expected, trigger_panic) in
            [("cannot spawn", false), ("early test build panicked", true)]
        {
            let slot = EarlyBuild::default();
            let stop = AtomicBool::new(false);
            std::thread::scope(|scope| {
                let started = start_build(scope, &step, &slot, &stop, (None, None), move |_, _| {
                    assert!(!trigger_panic, "early build boom");
                    Err("cannot spawn".to_owned())
                });
                assert_eq!(started.recv(), Err(std::sync::mpsc::RecvError));
                let result = slot.wait();
                assert!(matches!(
                    result.as_ref(),
                    Some(BuildResult::Failed(Err(message))) if message == expected
                ));
                drop(result);
            });
            assert!(stop.load(Ordering::SeqCst));
            assert_eq!(slot.failure(), Some(Err(expected.to_owned())));
            assert_eq!(slot.failure(), None);
        }
    }

    static GROUP_LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());

    fn record_group(line: &str) {
        GROUP_LINES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(line.to_owned());
    }

    struct GroupPanicRunner {
        panicking: &'static str,
        ran: Arc<Mutex<Vec<String>>>,
    }

    impl crate::check::Runner for GroupPanicRunner {
        fn changed(&mut self, _base: &str) -> Result<Vec<std::path::PathBuf>, String> {
            Ok(Vec::new())
        }
        fn graph(&mut self) -> Result<crate::check::WorkspaceGraph, String> {
            Ok(crate::check::WorkspaceGraph { crates: Vec::new() })
        }
        fn read_file(&mut self, _relative: &str) -> Result<Option<String>, String> {
            Ok(None)
        }
        fn tool_version(&mut self, _tool: &str) -> Option<String> {
            None
        }
        fn run(&mut self, step: &crate::check::Step) -> Result<bool, String> {
            self.ran
                .lock()
                .map_err(|e| e.to_string())?
                .push(step.name.to_owned());
            Ok(true)
        }
        fn detached(&self) -> crate::check::DetachedRun {
            let ran = Arc::clone(&self.ran);
            let panicking = self.panicking;
            Arc::new(move |step| {
                ran.lock()
                    .map_err(|e| e.to_string())?
                    .push(step.name.to_owned());
                assert!(step.name != panicking, "group step panics");
                Ok(true)
            })
        }
    }

    /// A group worker panic prints its step's progress error, stops the remaining members and the
    /// chain, and sets every member's ended flag so the barrier wakes; a group spawn error marks
    /// every member and stops the chain too.
    #[test]
    fn group_thread_panic_and_spawn_error_mark_all_members_and_stop_chain() {
        let members: Vec<&'static str> = super::super::steps::specs()
            .iter()
            .filter(|spec| spec.role == Some(crate::config::Role::FeatureMatrix))
            .map(|spec| spec.name)
            .collect();
        assert_eq!(members.len(), 9, "{members:?}");
        let make_plans = || {
            let mut plans: Vec<Plan> = members
                .iter()
                .map(|&name| Plan {
                    step: cargo_step(name, &[], None),
                    kind: Kind::Beside,
                })
                .collect();
            plans.push(Plan {
                step: cargo_step("test", &["nextest", "run"], None),
                kind: Kind::Run,
            });
            plans
        };

        GROUP_LINES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        let panicking = "clippy-sprout-s3-only";
        let plans = make_plans();
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut runner = GroupPanicRunner {
                panicking,
                ran: Arc::new(Mutex::new(Vec::new())),
            };
            let mut out = Vec::new();
            let result = drive_selected(
                plans,
                None,
                Progress::Lines(record_group, HEAD, None),
                &mut runner,
                &mut out,
            );
            let ran = runner
                .ran
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            drop(send.send((result, String::from_utf8(out).unwrap_or_default(), ran)));
        });
        let (result, text, ran) = receive
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("group barrier waited forever");
        assert_eq!(result, Err("step panicked".to_owned()));
        assert!(
            text.contains("step clippy-sprout-no-features: ok ("),
            "{text}"
        );
        assert!(
            text.contains("step clippy-sprout-s3-only: ERROR step panicked"),
            "{text}"
        );
        assert!(
            text.contains("step clippy-sprout-gcs-only: not run"),
            "{text}"
        );
        assert!(text.contains("step test: not run"), "{text}");
        assert_eq!(
            ran,
            vec![
                "clippy-sprout-no-features".to_owned(),
                "clippy-sprout-s3-only".to_owned()
            ],
            "{ran:?}"
        );
        let lines = GROUP_LINES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert!(
            lines.iter().any(|line| {
                line.starts_with("progress: step clippy-sprout-s3-only: ERROR step panicked at ")
            }),
            "{lines:?}"
        );

        let error = std::io::Error::other("Resource temporarily unavailable");
        let stop = AtomicBool::new(false);
        let hooked = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&hooked);
        let hook: crate::check::StopHook = Arc::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        let planned = make_plans();
        let ended: Vec<Ended> = planned.iter().map(|_| Ended::default()).collect();
        let mut outcomes: Vec<Option<super::Outcome>> = planned.iter().map(|_| None).collect();
        let group_members: Vec<usize> = (0..members.len()).collect();
        GROUP_LINES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        not_started_group(
            Some((Instant::now(), record_group, HEAD, None)),
            &planned,
            &group_members,
            &error,
            (&stop, &hook),
            &ended,
            &mut outcomes,
        );
        let message = "cannot start a thread: Resource temporarily unavailable".to_owned();
        for &index in &group_members {
            assert_eq!(outcomes[index], Some(Err(message.clone())), "{index}");
        }
        assert_eq!(outcomes[members.len()], None);
        assert!(stop.load(Ordering::SeqCst));
        assert_eq!(hooked.load(Ordering::SeqCst), 1);
        let lines = GROUP_LINES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for name in &members {
            assert!(
                lines.iter().any(|line| {
                    line.starts_with(&format!(
                        "progress: step {name}: ERROR cannot start a thread"
                    ))
                }),
                "{name}: {lines:?}"
            );
        }
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for index in group_members {
                ended[index].wait();
            }
            let _closed = done.send(());
        });
        finished
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("group ended flag never set");
    }

    fn gate(batch: bool, companion: bool) -> Vec<Plan> {
        let mut plans = vec![
            Plan {
                step: cargo_step(
                    "clippy",
                    &["clippy", "--locked", "--", "-D", "warnings"],
                    None,
                ),
                kind: Kind::Run,
            },
            Plan {
                step: cargo_step("release-check", &["check", "--release", "--locked"], None),
                kind: Kind::Run,
            },
        ];
        if companion {
            plans.push(Plan {
                step: cargo_step(
                    super::spec::name_of(crate::config::Role::CompanionTests).unwrap(),
                    &[
                        "nextest",
                        "run",
                        "--locked",
                        "-p",
                        "ember",
                        "--profile",
                        "default",
                        "-E",
                        "test(stub)",
                    ],
                    None,
                ),
                kind: Kind::Beside,
            });
        }
        let graph = crate::check::WorkspaceGraph { crates: Vec::new() };
        let mut step = crate::check::plan_pr::steps(
            &crate::check::Scope::All,
            &graph,
            if batch { None } else { Some(&[]) },
            companion,
            batch,
            true,
        )
        .into_iter()
        .find(|step| step.name == "test")
        .unwrap();
        if !batch {
            step.args
                .extend(["-E".to_owned(), "not test(heavy)".to_owned()]);
        }
        plans.push(Plan {
            step,
            kind: Kind::Run,
        });
        if batch {
            plans.push(Plan {
                step: cargo_step(
                    "build-mid-size-pins",
                    &["test", "--target-dir", "target/mid-size-pins", "--no-run"],
                    None,
                ),
                kind: Kind::Detached,
            });
        }
        plans
    }

    fn simulated(plans: &[Plan], root: &std::path::Path) -> super::ScheduledBuilds {
        let layout = super::Layout::from_plans(plans, None).unwrap();
        let jobs = super::Jobs::split(32, layout.m8.is_some(), layout.pins.is_some(), 0).unwrap();
        super::ScheduledBuilds {
            context: None,
            root: root.to_owned(),
            targets: Vec::new(),
            scratch: crate::tempdir::TempDir::new().unwrap(),
            _scratch_guard: None,
            dev_node: None,
            layout,
            jobs,
            warm: false,
            timing: None,
            lease: Mutex::default(),
            main_build: EarlyBuild::default(),
            m8_build: EarlyBuild::default(),
            blocks: None,
            run: |root, step, phase, _, _, sender, _| {
                use std::io::Write as _;
                let mut command = super::step_command(root, step, cfg!(target_os = "macos"));
                phase.configure(&mut command);
                let build = matches!(phase, super::CargoPhase::Build(_));
                let mode = if build { "build" } else { "run" };
                let mut file =
                    std::fs::File::create_new(root.join(format!("{mode}-{}", step.name)))
                        .map_err(|e| e.to_string())?;
                for arg in command.get_args() {
                    writeln!(file, "{}", arg.to_string_lossy()).map_err(|e| e.to_string())?;
                }
                if let Some(sender) = sender {
                    sender();
                }
                if step.name == "clippy" {
                    assert!(root.join("build-test").exists());
                }
                if build && root.join("fail").exists() {
                    return Ok(crate::check::StepResult::Failed);
                }
                Ok(crate::check::StepResult::Ok(None))
            },
        }
    }

    #[test]
    fn scheduled_store_commands_and_layout_keep_the_group_isolated() {
        let scratch = std::path::Path::new("/tmp/xtask-sprout-clippy-test");
        let mut lint = std::process::Command::new("cargo");
        let mut store = std::process::Command::new("cargo");
        super::CargoPhase::ScheduledLint(scratch, 8, &std::cell::Cell::new(false))
            .configure(&mut lint);
        super::CargoPhase::ScheduledStore(scratch, 4).configure(&mut store);
        for (key, ordinary, grouped) in [
            ("CARGO_TARGET_DIR", "target", "matrix-target"),
            ("CARGO_BUILD_BUILD_DIR", "build", "matrix-build"),
        ] {
            for (command, dir) in [(&lint, ordinary), (&store, grouped)] {
                let value = command.get_envs().find(|(name, _)| *name == key).unwrap().1;
                assert_eq!(value, Some(scratch.join(dir).as_os_str()));
            }
        }
        assert!(store.get_envs().any(|(key, value)| {
            key == "CARGO_BUILD_JOBS" && value == Some(std::ffi::OsStr::new("4"))
        }));

        let store_steps = crate::check::plan_pr::matrix_steps_all();
        let mut plans = gate(false, true);
        drop(plans.splice(
            1..1,
            store_steps.into_iter().map(|step| Plan {
                step,
                kind: Kind::Beside,
            }),
        ));
        let layout = super::Layout::from_plans(&plans, None).unwrap();
        assert_eq!(layout.last_store, Some(9));
        assert_eq!(
            (layout.lint_start, layout.release, layout.main, layout.m8),
            (0, 10, 12, Some(11))
        );
        plans[1].step = cargo_step("doc", &["doc"], None);
        assert!(super::Layout::from_plans(&plans, None).is_none());
    }

    #[test]
    fn early_build_selection_by_plan() {
        use super::{Layout, Partial, ScheduledBuilds};
        let partial = Partial {
            total: 4,
            flags: "--only",
            notes: Vec::new(),
        };
        for (batch, m8) in [(false, false), (false, true), (true, false)] {
            let mut plans = gate(batch, m8);
            assert!(ScheduledBuilds::prepare(&plans, None, &Fake, None).is_none());
            assert!(Layout::from_plans(&plans, Some(&partial)).is_none());
            let layout = Layout::from_plans(&plans, None).unwrap();
            assert_eq!(layout.m8.is_some(), m8);
            assert_eq!(layout.pins.is_some(), batch);
            for cpus in [4, 16, 32, 64] {
                assert!(super::Jobs::split(cpus, m8, batch, 0).is_some());
            }
            plans.swap(0, 1);
            assert!(Layout::from_plans(&plans, None).is_none());
            plans.swap(0, 1);
            for kind in [
                Kind::Missing("nextest".to_owned()),
                Kind::Held,
                Kind::Skip("skip".to_owned()),
            ] {
                plans[layout.main].kind = kind;
                assert!(Layout::from_plans(&plans, None).is_none());
            }
            plans[layout.main].kind = Kind::Run;
            plans.push(Plan {
                step: plans[layout.main].step.clone(),
                kind: Kind::Run,
            });
            assert!(Layout::from_plans(&plans, None).is_none());
            drop(plans.pop());
            plans[layout.main].step.args.push("--no-run".to_owned());
            assert!(Layout::from_plans(&plans, None).is_none());
        }
    }

    #[test]
    fn ordinary_and_batch_build_exact_selected_commands() {
        for (batch, companion) in [(false, false), (false, true), (true, false)] {
            let tmp = crate::tempdir::TempDir::new().unwrap();
            let plans = gate(batch, companion);
            let early = simulated(&plans, tmp.path());
            let mut output = Vec::new();
            assert_eq!(
                super::drive_plan(plans, None, &mut Fake, &mut output, None, None, Some(early)),
                Ok(true)
            );
            let mut serial = Vec::new();
            assert_eq!(
                super::drive_plan(
                    gate(batch, companion),
                    None,
                    &mut Fake,
                    &mut serial,
                    None,
                    None,
                    None
                ),
                Ok(true)
            );
            let normalized = |bytes: Vec<u8>| {
                String::from_utf8(bytes)
                    .unwrap()
                    .lines()
                    .map(|s| s.split(" (").next().unwrap().to_owned())
                    .collect::<Vec<_>>()
            };
            assert_eq!(normalized(output), normalized(serial));
            for plan in gate(batch, companion) {
                let name = plan.step.name;
                let run = std::fs::read_to_string(tmp.path().join(format!("run-{name}"))).unwrap();
                assert_eq!(run.lines().collect::<Vec<_>>(), plan.step.args);
                let build = tmp.path().join(format!("build-{name}"));
                if name == "test" || super::spec::is(name, crate::config::Role::CompanionTests) {
                    assert_eq!(
                        std::fs::read_to_string(build).unwrap(),
                        format!("{run}--no-run\n")
                    );
                } else {
                    assert!(!build.exists());
                }
            }
        }
    }

    #[test]
    fn the_manifest_gate_table_selects_a_schedule_the_environment_overrides() {
        use super::Schedule;
        use crate::config::{GateConfig, GateSchedule};
        use std::ffi::OsStr;
        let resolve = |mode: Option<&str>, split: Option<&str>, gate: &GateConfig| {
            Schedule::resolve(mode.map(OsStr::new), split.map(OsStr::new), gate)
        };
        let none = GateConfig::default();
        assert_eq!(resolve(None, None, &none), Ok(None));
        assert_eq!(
            resolve(Some("warm"), None, &none),
            Ok(Some(Schedule::Warm(0)))
        );
        let warm = GateConfig {
            schedule: Some(GateSchedule::Warm),
            split: Some(2),
            ..GateConfig::default()
        };
        assert_eq!(resolve(None, None, &warm), Ok(Some(Schedule::Warm(1))));
        assert_eq!(resolve(None, Some("3"), &warm), Ok(Some(Schedule::Warm(2))));
        assert_eq!(
            resolve(Some("scratch"), None, &warm),
            Ok(Some(Schedule::Scratch(1)))
        );
        assert_eq!(
            resolve(Some("serial"), None, &warm),
            Ok(Some(Schedule::Serial))
        );
        let scratch = GateConfig {
            schedule: Some(GateSchedule::Scratch),
            ..GateConfig::default()
        };
        assert_eq!(
            resolve(None, None, &scratch),
            Ok(Some(Schedule::Scratch(0)))
        );
    }

    #[test]
    fn the_train_shape_ignores_the_leading_xtask_of_cargo_xtask() {
        use std::ffi::OsString;
        let words = |w: &[&str]| w.iter().map(OsString::from).collect::<Vec<_>>();
        let train = words(&["check", "pr", "--train", "--base", "HEAD"]);
        let cargo = words(&["xtask", "check", "pr", "--train", "--base", "HEAD"]);
        assert_eq!(super::command_args(cargo.into_iter()), train);
        assert_eq!(super::command_args(train.clone().into_iter()), train);
    }

    #[test]
    fn cgroup_peak_memory_reads_the_v2_group() {
        let sys = crate::tempdir::TempDir::new().unwrap();
        let group = sys.path().join("gate.slice/run-1.scope");
        std::fs::create_dir_all(&group).unwrap();
        let peak = group.join("memory.peak");
        std::io::Write::write_all(&mut std::fs::File::create(&peak).unwrap(), b"3221225472\n")
            .unwrap();
        let text = "1:name=systemd:/x\n0::/gate.slice/run-1.scope\n";
        assert_eq!(super::cgroup_peak_mib(text, sys.path()), Some(3072));
        assert_eq!(super::cgroup_peak_mib("0::/other\n", sys.path()), None);
        assert_eq!(super::cgroup_peak_mib("1:cpu:/x\n", sys.path()), None);
    }

    #[test]
    fn unmeasured_schedules_require_explicit_selection() {
        use super::{Layout, Schedule};
        use std::ffi::OsStr;
        let parse = |mode: Option<&str>, split: Option<&str>| {
            Schedule::parse(mode.map(OsStr::new), split.map(OsStr::new))
        };
        assert_eq!(parse(None, None), Ok(None));
        assert_eq!(parse(Some("serial"), None), Ok(Some(Schedule::Serial)));
        assert_eq!(
            parse(Some("scratch"), Some("2")),
            Ok(Some(Schedule::Scratch(1)))
        );
        assert_eq!(parse(Some("warm"), Some("3")), Ok(Some(Schedule::Warm(2))));
        assert!(
            parse(Some("wam"), None)
                .unwrap_err()
                .contains("XTASK_GATE_SCHEDULE")
        );
        assert!(
            parse(Some("warm"), Some("4"))
                .unwrap_err()
                .contains("XTASK_GATE_SPLIT")
        );
        parse(None, Some("2")).unwrap_err();

        let args = ["check", "pr", "--train", "--base", "HEAD"].map(std::ffi::OsString::from);
        let plans = gate(false, true);
        let layout = Layout::from_plans(&plans, None).unwrap();
        let step = &plans[layout.main].step;
        assert!(Schedule::baseline(true, &args, layout, step));
        assert!(!Schedule::baseline(false, &args, layout, step));
        assert!(!Schedule::baseline(true, &args[..2], layout, step));
        for plans in [gate(false, false), gate(true, false)] {
            let layout = Layout::from_plans(&plans, None).unwrap();
            assert!(!Schedule::baseline(
                true,
                &args,
                layout,
                &plans[layout.main].step
            ));
        }
    }

    #[test]
    fn ordered_batch_reserves_one_capped_e2e_lane() {
        use crate::check::{StepResult, plan_batch};
        let plans = plan_batch::ordered_build_plan();
        let tmp = crate::tempdir::TempDir::new().unwrap();
        let mut early = simulated(&plans, tmp.path());
        let layout = early.layout;
        let index = |name: &str| plans.iter().position(|p| p.step.name == name).unwrap();
        for name in ["doc", "instr", "demo-m2"] {
            assert!(index(name) < layout.main && matches!(plans[index(name)].kind, Kind::Beside));
        }
        assert!(index("demo-m5") > layout.main);
        let ended: Vec<_> = plans.iter().map(|_| Ended::default()).collect();
        let stop = AtomicBool::new(false);
        early.context = Some(Arc::new(super::StepContext {
            seeds: 200,
            evidence: None,
        }));
        early.run = |root, step, phase, _, _, _, (_, context)| {
            use std::io::Write as _;
            if step.name == "demo-m5" {
                let seeds = context.unwrap().seeds.to_string();
                assert!(
                    step.args
                        .windows(2)
                        .any(|args| args == ["--seeds", seeds.as_str()])
                );
            }
            let mut command = super::step_command(root, step, false);
            phase.configure(&mut command);
            let jobs = command
                .get_envs()
                .find(|(key, _)| *key == "CARGO_BUILD_JOBS")
                .and_then(|(_, value)| value?.to_str())
                .ok_or_else(|| format!("missing job budget for {}", step.name))?;
            std::fs::File::create(root.join(step.name))
                .and_then(|mut file| file.write_all(jobs.as_bytes()))
                .map_err(|e| e.to_string())?;
            Ok(StepResult::Ok(None))
        };
        let run = |early: &super::ScheduledBuilds, name: &str| {
            let i = index(name);
            let step = &plans[i].step;
            let outcome = early.execute(i, step, &stop, &ended, None, || {
                assert!(super::spec::is_run(name));
                let result = (early.run)(
                    tmp.path(),
                    step,
                    super::CargoPhase::Beside,
                    None,
                    &stop,
                    None,
                    (None, early.context.as_deref()),
                )?;
                Ok((result, 0.0))
            });
            assert!(matches!(outcome, Some(Ok((StepResult::Ok(_), _)))));
            std::fs::read_to_string(tmp.path().join(name))
                .unwrap()
                .parse::<usize>()
                .unwrap()
        };
        let last_store = index("clippy-sprout-conformance");
        assert_eq!(layout.last_store, Some(last_store));
        assert_eq!(run(&early, "clippy-sprout-conformance"), 4);
        assert_eq!(run(&early, "release-check"), 4);
        // Pins, e2e and the unfinished store group still own 4 + 8 + 4 jobs.
        assert_eq!(run(&early, "test-compile"), 16);
        ended[last_store].set();
        assert_eq!(run(&early, "test-compile"), 20);
        for cpus in [3, 8, 32, 64] {
            for arm in 0..3 {
                early.jobs = super::Jobs::split(cpus, false, true, arm).unwrap();
                let pins = run(&early, "build-mid-size-pins");
                let chain = run(&early, "test-compile");
                for name in [
                    "build-instr-stage",
                    "instr",
                    "demo-m2",
                    "demo-m5",
                    "fault-scan",
                ] {
                    let jobs = run(&early, name);
                    assert!((1..=8).contains(&jobs));
                    assert_eq!(pins + chain + jobs, cpus);
                    if cpus == 32 && arm == 0 {
                        assert_eq!((pins, chain, jobs), (4, 20, 8));
                    }
                }
            }
        }
        ended[index("build-instr-stage")].set();
        assert_eq!(run(&early, "test-compile"), 64 - early.jobs.pins - 8);
        ended[index("fault-scan")].set();
        assert_eq!(run(&early, "test-compile"), 64 - early.jobs.pins);
    }

    #[test]
    fn early_batch_keeps_beside_docs_on_the_detached_runner() {
        let tmp = crate::tempdir::TempDir::new().unwrap();
        let mut plans = gate(true, false);
        plans.insert(
            2,
            Plan {
                step: cargo_step("doc", &["doc"], None),
                kind: Kind::Beside,
            },
        );
        let early = simulated(&plans, tmp.path());
        let mut output = Vec::new();
        assert_eq!(
            super::drive_plan(plans, None, &mut Fake, &mut output, None, None, Some(early)),
            Ok(true)
        );
        assert!(String::from_utf8(output).unwrap().contains("step doc: ok"));
        assert!(!tmp.path().join("run-doc").exists());
    }

    #[test]
    fn early_targets_are_disjoint_and_predecessors_hold() {
        use super::{dependencies, resolve_directory};
        use std::os::unix::fs::symlink;
        let tmp = crate::tempdir::TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("repo")).unwrap();
        symlink("repo", root.join("alias")).unwrap();
        let target = resolve_directory(&root.join("alias/cold/target")).unwrap();
        assert_eq!(target, root.join("repo/cold/target"));
        symlink("absent", root.join("broken")).unwrap();
        assert!(resolve_directory(&root.join("broken/sub")).is_none());
        for path in [target.clone(), target.join("sub"), root.join("repo/cold")] {
            assert!(!crate::check::lint_cache::disjoint(
                &path,
                &root.join("other"),
                std::slice::from_ref(&target)
            ));
        }
        let mut plans = gate(true, false);
        let instr = Plan {
            step: cargo_step("instr", &["run"], None),
            kind: Kind::Run,
        };
        let prebuild = super::spec::specs()
            .iter()
            .find(|s| s.role == Some(crate::config::Role::RunPrebuild))
            .unwrap();
        plans.insert(
            2,
            Plan {
                step: crate::check::plan_pr::plain_step(prebuild.def, 0),
                kind: Kind::Beside,
            },
        );
        plans.push(instr);
        plans.push(Plan {
            step: cargo_step("test-mid-size-pins", &["test"], None),
            kind: Kind::Beside,
        });
        let layout = super::Layout::from_plans(&plans, None).unwrap();
        let ended: Vec<_> = plans.iter().map(|_| Ended::default()).collect();
        let started = vec![true; plans.len()];
        for (index, predecessor) in [(5, layout.instr), (6, layout.pins)] {
            let waits = dependencies(&plans[index].step, &plans, &started, &ended);
            assert_eq!(waits.len(), 1);
            assert!(std::ptr::eq(
                waits[0],
                &raw const ended[predecessor.unwrap()]
            ));
        }
        plans[0]
            .step
            .args
            .insert(1, "--config=build.jobs=64".to_owned());
        assert!(super::build_targets(&root, &plans, layout).is_none());
    }

    #[test]
    fn cargo_job_splits_fit_the_active_lanes() {
        use super::Jobs;
        for cpus in 1..=128 {
            for (m8, pins) in [(false, false), (true, false), (false, true), (true, true)] {
                for arm in 0..3 {
                    let split = Jobs::split(cpus, m8, pins, arm);
                    if cpus < 2 + usize::from(m8) + usize::from(pins) {
                        assert!(split.is_none());
                        continue;
                    }
                    let jobs = split.unwrap();
                    assert!(jobs.main > 0 && jobs.lint > 0);
                    assert_eq!(jobs.m8 > 0, m8);
                    assert_eq!(jobs.pins > 0, pins);
                    assert_eq!(jobs.main + jobs.lint + jobs.m8 + jobs.pins, cpus);
                    for mask in 0..8 {
                        let left = jobs.remaining(mask & 1 != 0, mask & 2 != 0, mask & 4 != 0);
                        assert!(left > 0);
                        let concurrent = usize::from(mask & 1 != 0) * jobs.m8
                            + usize::from(mask & 2 != 0) * jobs.pins
                            + usize::from(mask & 4 != 0) * jobs.lint;
                        assert_eq!(left + concurrent, cpus);
                    }
                }
            }
        }
        for (m8, pins, expected) in [
            (false, false, [24, 8, 0, 0]),
            (true, false, [16, 8, 8, 0]),
            (false, true, [20, 8, 0, 4]),
        ] {
            let jobs = Jobs::split(32, m8, pins, 0).unwrap();
            assert_eq!([jobs.main, jobs.lint, jobs.m8, jobs.pins], expected);
        }
    }

    #[test]
    fn single_and_paired_build_failures_are_terminal() {
        for paired in [false, true] {
            let plans = gate(false, paired);
            let tmp = crate::tempdir::TempDir::new().unwrap();
            std::fs::File::create(tmp.path().join("fail")).unwrap();
            let early = simulated(&plans, tmp.path());
            let mut output = Vec::new();
            assert_eq!(
                super::drive_plan(plans, None, &mut Fake, &mut output, None, None, Some(early)),
                Ok(false)
            );
            let text = String::from_utf8(output).unwrap();
            assert!(
                text.contains("step test: FAIL") || text.contains("step test-lane-mock: FAIL"),
                "{text}"
            );
            assert!(
                !tmp.path().join("run-test").exists()
                    && !tmp.path().join("run-test-lane-mock").exists()
            );
        }
        let tmp = crate::tempdir::TempDir::new().unwrap();
        let plans = gate(false, false);
        let early = simulated(&plans, tmp.path());
        let stop = AtomicBool::new(false);
        let step = &plans[early.layout.main].step;
        std::thread::scope(|scope| {
            let registered = start_build(
                scope,
                step,
                &early.main_build,
                &stop,
                (None, None),
                |_, sender| {
                    stop.store(true, Ordering::SeqCst);
                    sender();
                    Ok(crate::check::StepResult::Ok(None))
                },
            );
            registered.recv().unwrap();
        });
        assert!(matches!(
            *early.main_build.wait(),
            Some(BuildResult::Canceled)
        ));
        stop.store(false, Ordering::SeqCst);
        early.main_build.publish(BuildResult::Ready {
            elapsed: std::time::Duration::from_secs(1),
            limit: std::time::Duration::from_secs(1),
        });
        let result = early.execute(early.layout.main, step, &stop, &[], None, || {
            Err("unplanned".to_owned())
        });
        assert_eq!(result, Some(Ok((crate::check::StepResult::Failed, 1.0))));
        assert!(!tmp.path().join("run-test").exists());
    }

    static BATCH_LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());

    fn batch_line(line: &str) {
        BATCH_LOG.lock().unwrap().push(line.to_owned());
    }

    #[test]
    fn batch_early_build_cannot_seed_an_unrun_suite() {
        use crate::check::batch_state::{self, Found, Key, Mark};
        let steps = [("run", "test".to_owned())];
        let key = Key::new(HEAD, HEAD, &steps);
        for scenario in ["interrupt", "record", "failure", "success"] {
            let plans = gate(true, false);
            let tmp = crate::tempdir::TempDir::new().unwrap();
            let early = simulated(&plans, tmp.path());
            let mut state = Found::new();
            state.insert("test".to_owned(), Mark::Pass);
            let found = Mutex::new(state);
            let marks = Mutex::new(Vec::new());
            let recorder = |label: &str, mark: Mark| {
                if label == "test" {
                    marks.lock().unwrap().push(mark);
                    if scenario == "record" && mark == Mark::Start {
                        return Err("record failed".to_owned());
                    }
                }
                found.lock().unwrap().insert(label.to_owned(), mark);
                Ok(())
            };
            BATCH_LOG.lock().unwrap().clear();
            batch_line(&batch_state::plan_line(&key, 1));
            let clock: super::Clock<'_> = Some((Instant::now(), batch_line, HEAD, Some(&recorder)));
            let stop = AtomicBool::new(false);
            if scenario == "failure" {
                std::fs::File::create(tmp.path().join("fail")).unwrap();
            }
            std::thread::scope(|scope| early.start(scope, &plans, &stop, clock));
            assert_eq!(tmp.path().join("build-test").exists(), scenario != "record");
            let i = early.layout.main;
            let mut outcomes: Vec<_> = plans.iter().map(|_| None).collect();
            if scenario == "success" {
                let result = early
                    .execute(i, &plans[i].step, &stop, &[], clock, || {
                        Err("unexpected".to_owned())
                    })
                    .unwrap();
                super::progress(clock, &plans[i].step, &result);
                outcomes[i] = Some(result);
            }
            if scenario != "interrupt" {
                early.collect(&plans, clock, &mut outcomes);
            }
            let state = batch_state::render(&key, &found.lock().unwrap());
            let restored = batch_state::results(&state, &key).unwrap();
            let log = BATCH_LOG.lock().unwrap().join("\n");
            let resumed = batch_state::resume(&log, &key, &["test"]).unwrap();
            let passed = scenario == "success";
            assert_eq!(batch_state::record(&key, &steps, &restored).is_ok(), passed);
            assert_eq!(resumed.passed == ["test"], passed);
            assert_eq!(tmp.path().join("run-test").exists(), passed);
            let expected = match scenario {
                "interrupt" => vec![Mark::Start],
                "success" => vec![Mark::Start, Mark::Pass],
                _ => {
                    assert_eq!(resumed.unfinished, ["test"]);
                    vec![Mark::Start, Mark::Fail]
                }
            };
            assert_eq!(*marks.lock().unwrap(), expected);
        }
    }

    static METRICS: Mutex<Vec<String>> = Mutex::new(Vec::new());

    fn metric(line: &str) {
        METRICS.lock().unwrap().push(line.to_owned());
    }

    #[test]
    fn measurement_lines_preserve_gate_and_resume_output() {
        use crate::check::batch_state::{self, Key};
        let key = Key::new(HEAD, HEAD, &[("run", "test".to_owned())]);
        let mut control = Vec::new();
        for enabled in [false, true] {
            METRICS.lock().unwrap().clear();
            let plans = gate(false, false);
            let tmp = crate::tempdir::TempDir::new().unwrap();
            let mut early = simulated(&plans, tmp.path());
            let start = Instant::now();
            let timing = enabled.then_some(super::Timing {
                start,
                sink: metric,
            });
            early.timing = timing;
            let clock: super::Clock<'_> = enabled.then_some((start, metric, HEAD, None));
            let mut output = Vec::new();
            assert_eq!(
                super::drive_plan(
                    plans,
                    None,
                    &mut Fake,
                    &mut output,
                    clock,
                    timing,
                    Some(early)
                ),
                Ok(true)
            );
            let text = String::from_utf8(output).unwrap();
            let results: Vec<_> = text
                .lines()
                .map(|line| line.split(" (").next().unwrap().to_owned())
                .collect();
            let lines = METRICS.lock().unwrap().clone();
            if !enabled {
                assert!(lines.is_empty(), "{lines:?}");
                control = results;
                continue;
            }
            assert_eq!(control, results);
            assert!(
                lines
                    .iter()
                    .any(|s| s.starts_with("progress: step test: ok "))
            );
            let mut log = batch_state::plan_line(&key, 1);
            let mut last = 0.0;
            for line in lines.iter().filter(|s| s.starts_with("gate-timing: ")) {
                let at = line
                    .rsplit_once(" at ")
                    .unwrap()
                    .1
                    .trim_end_matches('s')
                    .parse::<f64>()
                    .unwrap();
                assert!(at >= last);
                last = at;
                log.push('\n');
                log.push_str(line);
            }
            for phase in [
                "lease",
                "registered test",
                "completed test",
                "wait test",
                "finished",
            ] {
                assert!(log.contains(phase), "{log}");
            }
            let resumed = batch_state::resume(&log, &key, &["test"]).unwrap();
            assert!(resumed.passed.is_empty() && resumed.unfinished.is_empty());
        }
    }

    /// A runner whose detached steps and chain steps run the given closures.
    struct Scripted {
        detached: crate::check::DetachedRun,
        chain: crate::check::DetachedRun,
    }

    impl crate::check::Runner for Scripted {
        fn changed(&mut self, _base: &str) -> Result<Vec<std::path::PathBuf>, String> {
            Ok(Vec::new())
        }
        fn graph(&mut self) -> Result<crate::check::WorkspaceGraph, String> {
            Ok(crate::check::WorkspaceGraph { crates: Vec::new() })
        }
        fn read_file(&mut self, _relative: &str) -> Result<Option<String>, String> {
            Ok(None)
        }
        fn tool_version(&mut self, _tool: &str) -> Option<String> {
            Some("9.9.9".to_owned())
        }
        fn run(&mut self, step: &crate::check::Step) -> Result<bool, String> {
            (self.chain)(step)
        }
        fn detached(&self) -> crate::check::DetachedRun {
            Arc::clone(&self.detached)
        }
    }

    /// Records every sink write with its stream. `fail_first` makes the first write a broken pipe.
    #[derive(Clone, Default)]
    struct Memory {
        writes: Arc<Mutex<Vec<(super::Stream, String)>>>,
        fail_first: bool,
        failed: Arc<AtomicBool>,
    }

    impl Memory {
        fn text(&self, stream: super::Stream) -> String {
            self.writes
                .lock()
                .unwrap()
                .iter()
                .filter(|(s, _)| *s == stream)
                .map(|(_, text)| text.as_str())
                .collect()
        }

        fn sink(&self) -> Box<dyn super::Terminal> {
            Box::new(self.clone())
        }
    }

    impl super::Terminal for Memory {
        fn write(&mut self, stream: super::Stream, bytes: &[u8]) -> std::io::Result<()> {
            if self.fail_first && !self.failed.swap(true, Ordering::SeqCst) {
                return Err(std::io::ErrorKind::BrokenPipe.into());
            }
            super::locked(&self.writes).push((stream, String::from_utf8_lossy(bytes).into_owned()));
            Ok(())
        }
    }

    const GUARD: std::time::Duration = std::time::Duration::from_secs(5);

    fn await_signal(signal: &Ended) {
        let (done, _) = signal
            .changed
            .wait_timeout_while(signal.done.lock().unwrap(), GUARD, |done| !*done)
            .unwrap();
        let ran = *done;
        drop(done);
        assert!(ran, "clippy did not run beside the detached steps");
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "a test polls a file or a sink written by another thread"
    )]
    fn nap() {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }

    #[test]
    fn non_cargo_steps_never_exceed_the_core_bound() {
        let peak = Arc::new(AtomicUsize::new(0));
        let highest = Arc::clone(&peak);
        let inside = AtomicUsize::new(0);
        let release = Arc::new(Ended::default());
        let released = Arc::clone(&release);
        let (started, entries) = std::sync::mpsc::channel();
        let entries = Mutex::new(entries);
        let mut runner = Scripted {
            detached: Arc::new(move |_| {
                let at = inside.fetch_add(1, Ordering::SeqCst) + 1;
                highest.fetch_max(at, Ordering::SeqCst);
                started.send(()).unwrap();
                await_signal(&released);
                inside.fetch_sub(1, Ordering::SeqCst);
                Ok(true)
            }),
            chain: Arc::new(move |_| {
                for _ in 0..2 {
                    entries.lock().unwrap().recv_timeout(GUARD).unwrap();
                }
                release.set();
                Ok(true)
            }),
        };
        let mut plans: Vec<_> = ["command-table", "doc-links", "diff-check", "heavy-report"]
            .into_iter()
            .map(|name| Plan {
                step: cargo_step(name, &[], None),
                kind: Kind::Detached,
            })
            .collect();
        plans.push(Plan {
            step: cargo_step("clippy", &["clippy"], None),
            kind: Kind::Run,
        });
        let result = super::run_plan(
            plans,
            None,
            &mut runner,
            &mut Vec::new(),
            (None, None),
            None,
            (
                None,
                None,
                super::PoolConfig {
                    bound: 2,
                    beside: None,
                    product: None,
                    sink: Memory::default().sink(),
                },
            ),
        );
        assert_eq!(result, Ok(true));
        assert_eq!(peak.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn beside_steps_never_exceed_the_beside_bound() {
        let peak = Arc::new(AtomicUsize::new(0));
        let highest = Arc::clone(&peak);
        let inside = AtomicUsize::new(0);
        let release = Arc::new(Ended::default());
        let released = Arc::clone(&release);
        let (started, entries) = std::sync::mpsc::channel();
        let entries = Mutex::new(entries);
        let mut runner = Scripted {
            detached: Arc::new(move |_| {
                let at = inside.fetch_add(1, Ordering::SeqCst) + 1;
                highest.fetch_max(at, Ordering::SeqCst);
                started.send(()).unwrap();
                await_signal(&released);
                inside.fetch_sub(1, Ordering::SeqCst);
                Ok(true)
            }),
            chain: Arc::new(move |_| {
                // Two beside steps are running before the chain lets any of them end.
                for _ in 0..2 {
                    entries.lock().unwrap().recv_timeout(GUARD).unwrap();
                }
                release.set();
                Ok(true)
            }),
        };
        let mut plans: Vec<_> = ["base-red", "test-lane-mock", "release-check"]
            .into_iter()
            .map(|name| Plan {
                step: cargo_step(name, &["check"], None),
                kind: Kind::Beside,
            })
            .collect();
        plans.push(Plan {
            step: cargo_step("clippy", &["clippy"], None),
            kind: Kind::Run,
        });
        let result = super::run_plan(
            plans,
            None,
            &mut runner,
            &mut Vec::new(),
            (None, None),
            None,
            (
                None,
                None,
                super::PoolConfig {
                    bound: 8,
                    beside: Some(2),
                    product: None,
                    sink: Memory::default().sink(),
                },
            ),
        );
        assert_eq!(result, Ok(true));
        assert_eq!(peak.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn only_steps_without_a_cargo_target_directory_are_bounded() {
        assert!(super::is_bounded(&cargo_step(
            "fmt",
            &["fmt", "--all", "--check"],
            None
        )));
        assert!(super::is_bounded(&cargo_step("doc-links", &[], None)));
        let mut program = cargo_step("hygiene", &["fmt", "--check"], Some("taplo".to_owned()));
        program.program = Some("taplo");
        assert!(super::is_bounded(&program));
        assert!(!super::is_bounded(&cargo_step("clippy", &["clippy"], None)));
        assert!(!super::is_bounded(&cargo_step("fmt", &["check"], None)));
    }

    /// Exercise the actual step threads with explicit dependencies, including edges that
    /// the current PR plan never needs between its detached steps.
    fn run_bounded(
        bound: usize,
        steps: [(&'static str, Option<usize>); 3],
        run: crate::check::DetachedRun,
    ) -> Memory {
        let memory = Memory::default();
        let sink = memory.sink();
        let (done, finished) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let hook: crate::check::StopHook = Arc::new(|| {});
            let stop = AtomicBool::new(false);
            let ended = steps.map(|_| Ended::default());
            let permits = super::Permits::new(bound);
            let steps = steps.map(|(name, input)| (cargo_step(name, &[], None), input));
            let blocks = super::Blocks::new(vec![1; steps.len()], sink);
            std::thread::scope(|scope| {
                let mut handles = Vec::new();
                let mut outcomes = [None, None, None];
                for (index, (step, input)) in steps.iter().enumerate() {
                    let waits = input.map(|i| &ended[i]).into_iter().collect();
                    super::spawn_step(
                        scope,
                        (index, waits, (&blocks, Some(&permits))),
                        (&run, &stop, &hook, None, &ended[..], None, None),
                        step,
                        &mut handles,
                        &mut outcomes[..],
                    );
                }
                for (index, handle) in handles {
                    let outcome = handle.join().unwrap().unwrap();
                    if steps[index].0.name == "boom" {
                        assert_eq!(outcome.unwrap_err(), "step panicked");
                    } else {
                        outcome.unwrap();
                    }
                }
            });
            assert_eq!(*permits.free.lock().unwrap(), bound);
            assert_eq!(blocks.drain(), None);
            done.send(()).unwrap();
        });
        finished.recv_timeout(GUARD).expect("the pool deadlocked");
        worker.join().unwrap();
        memory
    }

    #[test]
    fn bounded_reader_waits_without_holding_a_permit() {
        use std::io::Write as _;

        let ran = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&ran);
        let memory = run_bounded(
            1,
            [("reader", Some(1)), ("producer", None), ("boom", Some(0))],
            Arc::new(move |step| {
                seen.lock().unwrap().push(step.name);
                writeln!(super::step_output(), "{}", step.name).unwrap();
                assert!(step.name != "boom", "step panics");
                Ok(true)
            }),
        );
        assert_eq!(*ran.lock().unwrap(), ["producer", "reader", "boom"]);
        assert_eq!(memory.text(super::Stream::Err), "reader\nproducer\nboom\n");
    }

    #[test]
    fn non_cargo_steps_finish_while_clippy_runs() {
        use std::io::Write as _;

        const EXPECTED: [&str; 5] = [
            "fmt",
            "hygiene taplo",
            "hygiene typos",
            "command-table",
            "doc-links",
        ];
        let scope = crate::check::Scope::Crates(vec!["fable".to_owned()]);
        let graph = crate::check::WorkspaceGraph { crates: Vec::new() };
        let mut steps = crate::check::plan_pr::steps(&scope, &graph, None, false, false, true);
        let clippy = steps.iter().position(|s| s.name == "clippy").unwrap();
        steps.truncate(clippy + 1);
        let memory = Memory::default();
        let probe = memory.clone();
        let running = Arc::new(Ended::default());
        let started = Arc::clone(&running);
        let mut runner = Scripted {
            detached: Arc::new(move |step| {
                await_signal(&started);
                write!(super::step_output(), "{}", super::step_label(step)).unwrap();
                Ok(true)
            }),
            chain: Arc::new(move |step| {
                assert_eq!(step.name, "clippy");
                running.set();
                // Clippy returns only once all five blocks reached the sink, so they ended while
                // it ran.
                let start = Instant::now();
                while probe.text(super::Stream::Err) != EXPECTED.concat() {
                    assert!(start.elapsed() < GUARD, "the blocks were not published");
                    nap();
                }
                Ok(true)
            }),
        };
        let plans = crate::check::plan_pr::classify_pr_steps(
            steps
                .into_iter()
                .map(crate::check::plan_pr::Out::Step)
                .collect(),
            &scope,
            &mut runner,
        )
        .unwrap();
        let mut out = Vec::new();
        let config = super::PoolConfig {
            bound: 2,
            beside: None,
            product: None,
            sink: memory.sink(),
        };
        let result = super::run_plan(
            plans,
            None,
            &mut runner,
            &mut out,
            (None, None),
            None,
            (None, None, config),
        );
        assert_eq!(result, Ok(true));
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<_> = text
            .lines()
            .filter(|line| line.starts_with("step "))
            .map(|line| line.split(" (").next().unwrap_or(line))
            .collect();
        let expected: Vec<_> = EXPECTED
            .into_iter()
            .chain(["clippy"])
            .map(|label| format!("step {label}: ok"))
            .collect();
        assert_eq!(lines, expected);
    }

    #[test]
    fn bounded_step_blocks_publish_in_plan_order_on_reverse_completion() {
        use std::io::Write as _;

        let memory = run_bounded(
            3,
            [
                ("fmt", Some(1)),
                ("doc-links", Some(2)),
                ("command-table", None),
            ],
            Arc::new(|step| {
                let mut diagnostics = super::step_output();
                if step.name == "fmt" {
                    let mut child = std::process::Command::new("sh")
                        .args([
                            "-c",
                            "n=1; while [ $n -le 50 ]; do echo \"fmt line $n\" >&2; n=$((n+1)); done",
                        ])
                        .stderr(std::process::Stdio::piped())
                        .spawn().unwrap();
                    let source = child.stderr.take().unwrap();
                    let captured =
                        crate::check::runner::capture_stderr(source, &mut diagnostics, false);
                    assert!(child.wait().unwrap().success());
                    captured.unwrap();
                } else {
                    for n in 1..=50 {
                        writeln!(diagnostics, "{} line {n}", step.name).unwrap();
                    }
                }
                Ok(true)
            }),
        );
        let expected = ["fmt", "doc-links", "command-table"].map(|name| {
            (1..=50).fold(String::new(), |mut text, n| {
                use std::fmt::Write as _;
                writeln!(text, "{name} line {n}").unwrap();
                text
            })
        });
        // One write per block, each whole, in plan order.
        let writes: Vec<_> = memory.writes.lock().unwrap().clone();
        assert_eq!(
            writes,
            expected.map(|text| (super::Stream::Err, text)).to_vec()
        );
    }

    /// A step that writes both streams: a `sh` child under the real runner, so the child's stdout
    /// and stderr both reach the block.
    fn shell(name: &'static str, target: Option<&str>, script: &str) -> Plan {
        let mut step = cargo_step(name, &["-c", script], target.map(str::to_owned));
        step.program = Some("/bin/sh");
        Plan {
            step,
            kind: if name == "clippy" {
                Kind::Run
            } else {
                Kind::Detached
            },
        }
    }

    #[test]
    fn pr_step_output_stays_in_plan_order_across_streams() {
        let tmp = crate::tempdir::TempDir::new().unwrap();
        let wait = "while [ ! -f marker ]; do sleep 0.01; done";
        let plans = vec![
            shell(
                "fmt",
                None,
                &format!("{wait}; echo fmt-diff; echo fmt-error >&2; exit 1"),
            ),
            shell(
                "hygiene",
                Some("typos"),
                &format!("{wait}; echo typos-error >&2; exit 1"),
            ),
            shell(
                "clippy",
                None,
                "echo clippy-out; echo clippy-err >&2; touch marker",
            ),
        ];
        let memory = Memory::default();
        let mut runner = crate::check::SystemRunner {
            root: tmp.path().to_owned(),
        };
        let mut out = Vec::new();
        let config = super::PoolConfig {
            bound: 2,
            beside: None,
            product: None,
            sink: memory.sink(),
        };
        let result = super::run_plan(
            plans,
            None,
            &mut runner,
            &mut out,
            (None, None),
            None,
            (None, None, config),
        );
        assert_eq!(result, Ok(false));
        let writes = memory.writes.lock().unwrap().clone();
        // Each block is contiguous: the block of a step never follows a later step's.
        let owner = |text: &str| {
            ["fmt", "typos", "clippy"]
                .iter()
                .position(|name| text.contains(name))
                .unwrap()
        };
        let owners: Vec<_> = writes.iter().map(|(_, text)| owner(text)).collect();
        assert!(owners.is_sorted(), "{writes:?}");
        assert_eq!(owners.first(), Some(&0));
        assert_eq!(owners.last(), Some(&2));
        // Every stdout byte reaches stdout only.
        assert_eq!(memory.text(super::Stream::Out), "fmt-diff\nclippy-out\n");
        let errors = memory.text(super::Stream::Err);
        for line in ["fmt-error\n", "typos-error\n", "clippy-err\n"] {
            assert!(errors.contains(line), "{errors}");
        }
        assert!(
            !errors.contains("-diff") && !errors.contains("clippy-out"),
            "{errors}"
        );
        let text = String::from_utf8(out).unwrap();
        let results: Vec<_> = text
            .lines()
            .filter(|line| line.starts_with("step "))
            .map(|line| line.split(" (").next().unwrap_or(line).to_owned())
            .collect();
        assert_eq!(results.len(), 3, "{text}");
        assert!(results[0].starts_with("step fmt: FAIL"), "{text}");
        assert!(results[1].starts_with("step hygiene typos: FAIL"), "{text}");
        assert!(results[2].starts_with("step clippy: ok"), "{text}");
    }

    #[test]
    fn publisher_failure_marks_first_bounded_step_error() {
        use std::io::Write as _;

        let memory = Memory {
            fail_first: true,
            ..Memory::default()
        };
        let mut runner = Scripted {
            detached: Arc::new(|_| {
                writeln!(super::step_output(), "diff").unwrap();
                Ok(true)
            }),
            chain: Arc::new(|_| Ok(true)),
        };
        let plans = vec![
            Plan {
                step: cargo_step("fmt", &[], None),
                kind: Kind::Detached,
            },
            Plan {
                step: cargo_step("clippy", &["clippy"], None),
                kind: Kind::Run,
            },
        ];
        let mut out = Vec::new();
        let config = super::PoolConfig {
            bound: 2,
            beside: None,
            product: None,
            sink: memory.sink(),
        };
        let result = super::run_plan(
            plans,
            None,
            &mut runner,
            &mut out,
            (None, None),
            None,
            (None, None, config),
        );
        assert_eq!(result, Err("step output: broken pipe".to_owned()));
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("step fmt: ERROR step output: broken pipe\n"),
            "{text}"
        );
        assert!(text.contains("step clippy: ok"), "{text}");
    }

    #[test]
    fn early_build_and_suite_share_one_block() {
        for fail in [false, true] {
            let tmp = crate::tempdir::TempDir::new().unwrap();
            let plans = gate(false, true);
            let mut early = simulated(&plans, tmp.path());
            early.run = |root, step, phase, _, stop, sender, _| {
                use std::io::Write as _;
                let m8 = super::spec::name_of(crate::config::Role::CompanionTests).unwrap();
                let build = matches!(phase, super::CargoPhase::Build(_));
                if step.name == "test" || step.name == m8 {
                    let kind = if build { "build" } else { "suite" };
                    writeln!(super::step_output(), "{kind} {}", step.name)
                        .map_err(|e| e.to_string())?;
                }
                if build {
                    std::fs::File::create(root.join(format!("built-{}", step.name)))
                        .map_err(|e| e.to_string())?;
                }
                if let Some(sender) = sender {
                    sender();
                }
                if step.name == "clippy" {
                    // The plan head reaches the suites before either suite starts.
                    let start = Instant::now();
                    while !(root.join("built-test").exists()
                        && root.join(format!("built-{m8}")).exists())
                    {
                        assert!(start.elapsed() < GUARD, "the builds never ended");
                        nap();
                    }
                    // A failed build stops the chain before it reaches either suite.
                    while root.join("fail").exists() && !stop.load(Ordering::SeqCst) {
                        assert!(start.elapsed() < GUARD, "the failed build never stopped");
                        nap();
                    }
                }
                if build && step.name == m8 && root.join("fail").exists() {
                    return Ok(crate::check::StepResult::Failed);
                }
                Ok(crate::check::StepResult::Ok(None))
            };
            if fail {
                std::fs::File::create(tmp.path().join("fail")).unwrap();
            }
            let memory = Memory::default();
            let mut out = Vec::new();
            let config = super::PoolConfig {
                bound: 2,
                beside: None,
                product: None,
                sink: memory.sink(),
            };
            let result = super::run_plan(
                plans,
                None,
                &mut Fake,
                &mut out,
                (None, None),
                Some(early),
                (None, None, config),
            );
            assert_eq!(result, Ok(!fail));
            let m8 = super::spec::name_of(crate::config::Role::CompanionTests).unwrap();
            let expected = if fail {
                format!("build {m8}\nbuild test\n")
            } else {
                format!("build {m8}\nsuite {m8}\nbuild test\nsuite test\n")
            };
            assert_eq!(memory.text(super::Stream::Err), expected);
            // Each step's block is one whole write, published once.
            let writes = memory.writes.lock().unwrap().len();
            assert_eq!(writes, 2, "{:?}", memory.writes.lock().unwrap());
        }
    }
}
