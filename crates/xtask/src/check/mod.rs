//! `cargo xtask check pr` runs fmt, repo hygiene, clippy, compile checks and nextest. Ordinary
//! PRs defer the manifest's `deferred` steps (release checks, docs, doctests, the companion suite)
//! to the batch. Durability and format changes, `--train` and `--all` keep them. Hygiene runs in
//! every scope. `check batch` combines the train plan for the diff with whole-workspace checks,
//! deny, vet and miri, plus fuzz on request.
//! fmt, deny and vet do not take Cargo's build lock and run beside the clippy, test and doc
//! chain; the chain stays serial.
//! Failed processes print their exit status (or signal) and the last 2 KiB of stderr,
//! including an explicit empty marker. Stderr also streams while each step runs.

use std::io::Write;

use std::path::{Path, PathBuf};
use std::sync::Arc;

mod advisories;
/// The prefix of the advisory step's finding lines, which a merge refusal repeats.
pub use advisories::PREFIX as ADVISORY_PREFIX;
pub mod base_red;
mod batch_state;
mod cargo_scope;
mod deadline;
mod drive;
mod features;
mod fixed_release;
mod graph;
mod lint_cache;
mod narrow;
mod parity;
mod plan_batch;
pub mod plan_only;
mod plan_pr;
mod runner;
mod scope;
mod select;
mod split;
pub(crate) mod steps;
mod test_cache;

use crate::test_budget;
pub use cargo_scope::{BaseHead, CargoInputs};
pub use deadline::{deadline_for, override_warning, step_deadline};
pub use graph::{
    CrateNode, DocReaders, WorkspaceGraph, doc_refs, graph_from_manifests, include_refs,
    scan_doc_readers,
};
pub(crate) use runner::kill_step_tree;
pub use runner::{
    BATCH_EVIDENCE_DIR, Evidence, EvidenceRun, StepContext, SystemRunner, parse_batch_base,
    run_step_overridden, run_step_within, step_command, test_profile_env, wrap_command,
};
#[cfg(test)]
use runner::{run_step, toolchain_matches};

pub use narrow::{NAMED_PROFILE, durability_or_format, missing_named, parse_test_name, references};
pub use scope::{Scope, Tier, TierChoice, direct_crates, scope_for, tier_for};
pub use select::Selection;

pub use steps::{
    BASE_RED_DEADLINE, BASE_RED_DEADLINE_ENV, EXPERIMENT_DEADLINE_ENV, EXPERIMENT_DEADLINE_SECS,
    REQUIRED_TOOLS, SHELL_DEADLINE_ENV, SHELL_DEADLINE_SECS, TEST_DEADLINE_ENV, TEST_DEADLINE_SECS,
    install_command,
};

/// Result of one check step after execution.
#[derive(Debug, PartialEq, Eq)]
pub enum StepResult {
    /// The step passed, with an optional note.
    Ok(Option<&'static str>),
    /// The step completed without a verdict. The gate may continue.
    Warn(String),
    /// The step could not run, for a reason the gate reports as `not run (<reason>; <s>s)`.
    /// A `not_run` step keeps the chain going but never makes the gate green.
    NotRun(&'static str),
    /// The step failed.
    Failed,
}

impl StepResult {
    /// The passed result with `note`, or `Failed`.
    const fn from_passed(passed: bool, note: Option<&'static str>) -> Self {
        if passed { Self::Ok(note) } else { Self::Failed }
    }

    pub(crate) const fn allows_continuing(&self) -> bool {
        !matches!(self, Self::Failed)
    }
}

/// Usage text printed with every argument error.
pub const USAGE: &str = "usage: cargo xtask check pr [--base <rev>] [--no-test-cache] [--all] [--train] [--no-fail-fast] [--base-red] [--plan-only] [--tests touched|scope] [--test-name <crate::path::test>]... [--only <step>[,<step>...] | --except <step>[,<step>...] | --from <step> | --rules]";

/// Whether `flag` is a `--` flag listed in [`USAGE`] or [`BATCH_USAGE`], or a `check batch`
/// on-demand flag a manifest step declares, so `main` wraps valid `check` runs under `$TESTSLOT`
/// and lets unknown flags fail directly with the usage error.
#[must_use]
pub fn is_known_flag(flag: &str) -> bool {
    flag.starts_with("--")
        && ([USAGE, BATCH_USAGE]
            .into_iter()
            .flat_map(|usage| usage.split(['[', ']', ' ']))
            .any(|token| token == flag)
            || plan_batch::demand_flag(flag))
}

/// The package of a nextest binary id: `flow` for `flow::it`.
#[must_use]
pub fn binary_package(binary: &str) -> &str {
    binary
        .split_once("::")
        .map_or(binary, |(package, _)| package)
}

/// The packages among `clippy_only` the manifest lists in `packages.train_pr`, in their given
/// order: train-tier packages that run their non-heavy tests when scoped as clippy-only
/// dependents (#4486, #5074).
#[must_use]
pub fn pr_tested_train_packages<'a>(clippy_only: &[&'a str]) -> Vec<&'a str> {
    let train_pr = &crate::config::active().packages.train_pr;
    clippy_only
        .iter()
        .copied()
        .filter(|name| train_pr.iter().any(|t| t == name))
        .collect()
}

/// The exact nextest filter matching the manifest's `[[train_deferred]]` tests in `packages`,
/// or `None` when there are no matches.
#[must_use]
pub fn train_deferred_filter(packages: &[&str]) -> Option<String> {
    let tests = crate::config::active()
        .train_deferred
        .iter()
        .filter(|entry| packages.contains(&binary_package(&entry.binary)))
        .map(|entry| format!("(binary_id(={}) & test(={}))", entry.binary, entry.test))
        .collect::<Vec<_>>();
    (!tests.is_empty()).then(|| tests.join(" | "))
}

pub use batch_state::{BATCH_LOCK, BATCH_STATE};
#[cfg(test)]
use drive::cargo_step;
use drive::{Kind, Plan, drive, needing, required};
#[cfg(test)]
use drive::{LineKind, Progress, classify, drive_selected, skipped};
pub use gatekit::step::Step;
use plan_batch::LAST_BATCH;
pub use plan_batch::{
    BATCH_USAGE, BatchDiff, BatchRunner, StateLock, StateWrite, counted,
    manifest_leaves_unsafe_lint, opts_into_unsafe, run_batch,
};
use plan_pr::validate_plans;
pub use plan_pr::{
    BATCH_REMAINDER_NONE, PRECHECK_USAGE, run_batch_remainder, run_check, run_precheck,
    simd_changed,
};

/// What a green `check batch` log proves for its checked commit (#6063).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchCoverage {
    /// The commit the batch's diff is from, as its `batch-green:` record names it.
    pub base: String,
    /// The number of steps in the batch's full plan.
    pub steps: usize,
    /// The labels of the full plan's `run` steps, each with an `ok` result at the checked commit.
    pub covered: std::collections::BTreeSet<String>,
}

/// The coverage a `check batch` log proves for the checked commit `head` (#6063). The log must
/// hold exactly one `batch-green:` record in the grammar `work.py done --to green` reads, naming
/// `head`, and exactly one `batch-plan:` line, the line the record's head, base, plan digest and
/// step count give, followed by that many `batch-step:` lines with unique labels whose digest is
/// the record's. Only `run` steps count as covered.
///
/// # Errors
///
/// Returns why the log proves nothing for `head`.
pub fn batch_coverage(log: &str, head: &str) -> Result<BatchCoverage, String> {
    let mut records = log
        .lines()
        .enumerate()
        .filter_map(|(at, line)| green_record(line).map(|record| (at, record)));
    let Some((green_at, [green_head, base, plan, steps])) = records.next() else {
        return Err("0 batch-green records, not one".to_owned());
    };
    let total = 1 + records.count();
    if total != 1 {
        return Err(format!("{total} batch-green records, not one"));
    }
    if green_head != head {
        return Err(format!(
            "the batch-green record names head {green_head}, not the checked commit {head}"
        ));
    }
    let count: usize = steps
        .parse()
        .map_err(|e| format!("the batch-green record has steps={steps}: {e}"))?;
    let mut lines = log.lines().enumerate();
    let Some((at, header)) = lines.find(|(_, line)| line.starts_with("batch-plan: ")) else {
        return Err("no batch-plan line".to_owned());
    };
    if count == 0 || green_at <= at + count {
        return Err("the batch-green record must follow a nonempty plan".to_owned());
    }
    if log
        .lines()
        .filter(|line| line.starts_with("batch-step: "))
        .count()
        != count
    {
        return Err(format!("expected exactly {count} batch-step lines"));
    }
    let mut rows = Vec::with_capacity(count);
    for (_, line) in lines.by_ref().take(count) {
        let row = line
            .strip_prefix("batch-step: ")
            .and_then(|rest| rest.split_once(' '))
            .and_then(|(state, label)| {
                // batch_state::record cannot emit green for held or missing steps.
                let state = ["run", "skip"].into_iter().find(|known| *known == state)?;
                (!label.is_empty()).then(|| (state, label.to_owned()))
            });
        rows.push(row.ok_or_else(|| format!("not a batch-step line after the plan: `{line}`"))?);
    }
    if lines.any(|(_, line)| line.starts_with("batch-plan: ")) {
        return Err("multiple batch-plan lines".to_owned());
    }
    batch_state::unique_labels(&rows)?;
    let key = batch_state::Key::new(head, base, &rows);
    if key.plan() != plan {
        return Err("the batch-step lines do not hash to the record's plan digest".to_owned());
    }
    let want = batch_state::plan_line(&key, count);
    if header != want {
        return Err(format!("the batch-plan line is not `{want}`"));
    }
    Ok(BatchCoverage {
        base: base.to_owned(),
        steps: count,
        covered: rows
            .into_iter()
            .filter(|(state, _)| *state == "run")
            .map(|(_, label)| label)
            .collect(),
    })
}

/// The head, base, plan digest and step count of a `batch-green:` line in the grammar `work.py`
/// reads: 40, 40 and 64 lowercase hex characters, then 1 to 6 digits.
fn green_record(line: &str) -> Option<[&str; 4]> {
    let line = line.trim_end_matches('\r');
    let mut words = line.strip_prefix("batch-green: ")?.split(' ');
    let record = [
        green_field(words.next(), "head=", Some(40))?,
        green_field(words.next(), "base=", Some(40))?,
        green_field(words.next(), "plan=", Some(64))?,
        green_field(words.next(), "steps=", None)?,
    ];
    words.next().is_none().then_some(record)
}

/// One `name=value` word of a `batch-green:` record: `hex` lowercase hex characters, or with
/// `None` 1 to 6 digits.
fn green_field<'a>(word: Option<&'a str>, name: &str, hex: Option<usize>) -> Option<&'a str> {
    let value = word?.strip_prefix(name)?;
    let valid = match hex {
        Some(len) => {
            value.len() == len
                && value
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        }
        None => (1..=6).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_digit()),
    };
    valid.then_some(value)
}

#[cfg(test)]
use plan_pr::{classify_pr_steps, experiment_step, selector_without, steps};
#[cfg(test)]
use select::step_label;

/// Runs one step from any thread; true when it passed. See [`Runner::detached`].
pub type DetachedRun = Arc<dyn Fn(&Step) -> Result<bool, String> + Send + Sync>;

/// Called right after the driver sets its stop flag. See [`Runner::stop_hook`].
pub type StopHook = Arc<dyn Fn() + Send + Sync>;

/// Where the gate gets its inputs and runs its steps; tests use a stub.
pub trait Runner {
    /// Workspace for a system launch. The cache verifies OS authority separately.
    fn standalone_root(&self) -> Option<&Path> {
        None
    }
    /// Isolated fixture for the recording batch runner.
    #[cfg(test)]
    fn fixture_cache(&self) -> Option<&Path> {
        None
    }

    /// Paths changed since the merge base of `HEAD` and `base`, relative to the root.
    ///
    /// # Errors
    ///
    /// Returns a message when git fails.
    fn changed(&mut self, base: &str) -> Result<Vec<PathBuf>, String>;
    /// The workspace graph.
    ///
    /// # Errors
    ///
    /// Returns a message when a manifest cannot be read.
    fn graph(&mut self) -> Result<WorkspaceGraph, String>;
    /// The docs paths each crate's sources name. The default names none.
    ///
    /// # Errors
    ///
    /// Returns a message when a source directory cannot be read.
    fn doc_readers(&mut self, _graph: &WorkspaceGraph) -> Result<DocReaders, String> {
        Ok(DocReaders::default())
    }
    /// Reads a file relative to the root; `None` when it does not exist.
    ///
    /// # Errors
    ///
    /// Returns a message when the file exists but cannot be read.
    fn read_file(&mut self, relative: &str) -> Result<Option<String>, String>;
    /// Why the step with this readiness query does not run on this host, or `None` when it
    /// runs ([`crate::config::Readiness`]). The default answers that it runs.
    ///
    /// # Errors
    ///
    /// Returns a message when the query cannot run or its reply is bad.
    fn readiness(
        &mut self,
        _query: &crate::config::Readiness,
        _file: Option<&str>,
    ) -> Result<Option<String>, String> {
        Ok(None)
    }
    /// The text of a file relative to the root at the merge base of `HEAD` and `base`; `None`
    /// when the path does not exist there. The default cannot read the base, so a runner without
    /// it widens a root `Cargo.toml` or `Cargo.lock` change to the whole workspace.
    ///
    /// # Errors
    ///
    /// Returns a message when the base cannot be read.
    fn base_file(&mut self, _base: &str, relative: &str) -> Result<Option<String>, String> {
        Err(format!(
            "this runner cannot read {relative} at the merge base"
        ))
    }
    /// Whether a file exists relative to the root; true for a binary file too. The default reads
    /// it as text.
    ///
    /// # Errors
    ///
    /// Returns a message when the lookup fails.
    fn exists(&mut self, relative: &str) -> Result<bool, String> {
        Ok(self.read_file(relative)?.is_some())
    }
    /// The installed version of a tool named in `tools.toml`, `None` when it cannot be run.
    fn tool_version(&mut self, tool: &str) -> Option<String>;
    /// The value of the manifest's seed variable (`repo.seeds.env`) for this run, `None` when
    /// unset or when the manifest names none. The batch parses it once and uses the same count
    /// for every step that takes `{seeds}` (#5757).
    ///
    /// # Errors
    ///
    /// Returns a message when the value cannot be read.
    fn seeds(&mut self) -> Result<Option<String>, String> {
        Ok(crate::config::active()
            .repo
            .seeds
            .as_ref()
            .and_then(|seeds| std::env::var(&seeds.env).ok()))
    }
    /// Every `.rs` file under `<dir>/tests` (`dir` is a crate directory relative to the root),
    /// relative to the root, in name order; empty when the crate has no `tests` directory. The
    /// default cannot list them, so `check pr --tests touched` widens to the full test scope.
    ///
    /// # Errors
    ///
    /// Returns a message when the directory cannot be listed or holds a symlink.
    fn test_sources(&mut self, dir: &str) -> Result<Vec<PathBuf>, String> {
        Err(format!("this runner cannot list {dir}/tests"))
    }
    /// Test module prefixes for `*_tests.rs` files under this crate's `src`, keyed by repository
    /// path.
    ///
    /// # Errors
    ///
    /// Returns a message when the declarations cannot be resolved safely.
    fn sibling_modules(
        &mut self,
        dir: &str,
    ) -> Result<std::collections::BTreeMap<PathBuf, Vec<String>>, String> {
        Err(format!(
            "this runner cannot resolve modules under {dir}/src"
        ))
    }
    /// Every experiment folder read from its README, in name order. The default names none.
    ///
    /// # Errors
    ///
    /// Returns a message when an experiment folder or README cannot be read.
    fn experiment_inventory(&mut self) -> Result<Vec<crate::experiments::Experiment>, String> {
        Ok(Vec::new())
    }
    /// Every `*.rs`, `Cargo.toml` and `Cargo.lock` file under the experiments folder, tracked or
    /// untracked and not ignored, relative to the root, in name order: the sources `check pr`
    /// scans for the files each experiment reaches (#6176). The default lists none, so no
    /// experiment is reached.
    ///
    /// # Errors
    ///
    /// Returns a message when the files cannot be listed.
    fn experiment_files(&mut self) -> Result<Vec<PathBuf>, String> {
        Ok(Vec::new())
    }
    /// The features Cargo resolves for each package a build of `selection` (package and feature
    /// flags) reaches, as `cargo tree` reports them; `dev` adds dev-dependencies, as a build of
    /// test targets does. The default cannot resolve, so every package keeps its own compile
    /// passes (`[gate] per_crate_compile`).
    ///
    /// # Errors
    ///
    /// Returns a message when the resolution cannot be read.
    fn resolved_features(
        &mut self,
        selection: &[String],
        _dev: bool,
    ) -> Result<std::collections::BTreeMap<String, std::collections::BTreeSet<String>>, String>
    {
        Err(format!(
            "this runner cannot resolve the features of {}",
            selection.join(" ")
        ))
    }
    /// Whether the library of the crate in `dir` may hold a doctest (`[gate] doctests`). The
    /// default says it may.
    ///
    /// # Errors
    ///
    /// Returns a message when its sources cannot be read.
    fn may_hold_doctests(&mut self, _dir: &str) -> Result<bool, String> {
        Ok(true)
    }
    /// Whether the pinned toolchain and its Miri component are installed for direct SIMD tests.
    fn simd_miri_ready(&mut self, _nightly: &str) -> bool {
        false
    }
    /// The production workspace for supervised early Cargo builds. Synthetic runners opt out.
    fn early_build_root(&self) -> Option<&Path> {
        None
    }
    /// Runs one step; true when it passed.
    ///
    /// # Errors
    ///
    /// Returns a message when the step cannot be started at all (a setup error, exit 2).
    fn run(&mut self, step: &Step) -> Result<bool, String>;
    /// Runs a serial gate step and keeps its detailed result when available.
    ///
    /// # Errors
    ///
    /// Returns the same setup errors as [`Runner::run`].
    fn run_for_gate(&mut self, step: &Step) -> Result<StepResult, String> {
        self.run(step)
            .map(|passed| StepResult::from_passed(passed, None))
    }
    /// [`Runner::run_for_gate`] with the batch invocation's step context, when there is one.
    ///
    /// # Errors
    ///
    /// Returns the same setup errors as [`Runner::run`].
    fn run_for_gate_in(
        &mut self,
        step: &Step,
        _context: Option<&StepContext>,
    ) -> Result<StepResult, String> {
        self.run_for_gate(step)
    }
    /// A handle that runs a step without borrowing the runner, for steps that run beside the
    /// serial chain. It does the same as [`Runner::run`].
    fn detached(&self) -> DetachedRun;
    /// [`Runner::detached`] with the batch invocation's step context, when there is one.
    fn detached_in(&self, _context: Option<Arc<StepContext>>) -> DetachedRun {
        self.detached()
    }
    /// Creates a step runner that owns scratch space for the dev-node prebuild and its suites.
    /// Stub runners can continue to use their ordinary step implementations.
    ///
    /// # Errors
    ///
    /// Returns an error when the scratch space cannot be created.
    fn test_dev_node_runner(&self) -> Result<Option<DetachedRun>, String> {
        Ok(None)
    }
    /// A hook the driver calls right after it sets its stop flag, from any thread. The default
    /// does nothing; tests use it to know that the flag is visible.
    fn stop_hook(&self) -> StopHook {
        Arc::new(|| {})
    }
}

/// `cargo xtask check linux [pr|batch]`: the gate inside the builder image. It is manual only
/// and never part of `check pr` or `check batch`; the plan is pure and the Docker calls happen
/// only here. See [`crate::linux_check`] for the network policy.
///
/// # Errors
///
/// Returns a message for an unsupported tier, a build input that cannot be hashed, a missing
/// Docker or a failed Docker command.
pub fn run_linux(args: &[String], root: &Path) -> Result<u8, String> {
    crate::linux_check::run(args, root).map_err(|e| e.to_string())
}

/// Usage of `cargo xtask check heavy`.
pub const HEAVY_USAGE: &str = "usage: cargo xtask check heavy";

/// `cargo xtask check heavy` (#2711): runs exactly the heavy tier that `check pr` leaves out,
/// with nextest's `heavy` profile, its ignored rows included (`--run-ignored all`), then
/// `heavy-report`, which prints each test's time and fails on an entry that matched no test, then
/// the full fuzz smoke (`fuzz-all`).
///
/// # Errors
///
/// Returns a message for an argument, an empty or unreadable heavy tier, or a missing pin file.
pub fn run_heavy(
    args: &[String],
    runner: &mut dyn BatchRunner,
    out: &mut dyn Write,
) -> Result<bool, String> {
    if !args.is_empty() {
        return Err(HEAVY_USAGE.to_owned());
    }
    let config = crate::config::active();
    let text = runner
        .read_file(&config.paths.heavy_tests)?
        .ok_or_else(|| format!("no {}", config.paths.heavy_tests))?;
    let mut heavy = test_budget::parse_heavy(&text)?;
    let graph = runner.graph()?;
    test_budget::validate_train_rows(&heavy, &graph)?;
    heavy.retain(|h| !h.train);
    let filter = test_budget::filter(&heavy).ok_or("the heavy tier is empty")?;
    let nightly = required(runner, &config.paths.nightly)?.trim().to_owned();
    let empty = std::collections::BTreeSet::new();
    let ctx = plan_pr::Ctx {
        gate: crate::config::Tier::Heavy,
        scope: &Scope::All,
        graph: &graph,
        changed: &[],
        all: false,
        merge: false,
        light: false,
        base: &config.repo.main,
        heavy: None,
        retry: false,
        no_fail_fast: false,
        clippy_only: &[],
        direct: None,
        base_red: false,
        demands: &empty,
        seeds: 0,
        inventory: None,
        reached: None,
    };
    let mut plans = Vec::new();
    for item in plan_pr::expand(&ctx, runner)? {
        plans.push(match item {
            plan_pr::Out::Plan(plan) => plan,
            plan_pr::Out::Step(step) => Plan {
                step,
                kind: Kind::Run,
            },
            plan_pr::Out::Defer(def) => match def.role {
                Some(crate::config::Role::HeavyTests) => {
                    let mut args = vec![
                        "nextest".to_owned(),
                        "run".to_owned(),
                        "--profile".to_owned(),
                        test_budget::HEAVY_PROFILE.to_owned(),
                        "--workspace".to_owned(),
                    ];
                    if let Some(features) = plan_pr::scope_features(&Scope::All) {
                        args.extend(["--features".to_owned(), features]);
                    }
                    args.extend(
                        [
                            "--locked",
                            "--no-fail-fast",
                            "--run-ignored",
                            "all",
                            "-E",
                            &filter,
                        ]
                        .map(str::to_owned),
                    );
                    let step = Step {
                        name: def.name.as_str(),
                        args,
                        target: None,
                        rustdocflags: false,
                        program: None,
                    };
                    needing(runner, step)
                }
                Some(crate::config::Role::FuzzAll) => {
                    plan_batch::fuzz_all_plan(runner, &nightly, def.name.as_str())
                }
                _ => continue,
            },
        });
    }
    // #4896: a heavy test that runs the product binary reads the one staged build.
    let readers = config
        .product
        .as_ref()
        .map_or(&[][..], |p| p.heavy_readers.as_slice());
    if heavy.iter().any(|h| {
        readers
            .iter()
            .any(|r| r.binary == h.binary && r.name == h.name)
    }) && let Some(at) = plans
        .iter()
        .position(|p| steps::is(p.step.name, crate::config::Role::HeavyTests))
        && plans.get(at).is_some_and(|p| matches!(p.kind, Kind::Run))
        && let Some(step) = plan_pr::product_build()
    {
        plans.insert(
            at,
            Plan {
                step,
                kind: Kind::Run,
            },
        );
    }
    validate_plans(&plans)?;
    drive(plans, runner, out)
}

#[cfg(test)]
mod tests {

    use std::sync::Arc;

    use super::toolchain_matches;

    #[test]
    fn both_usage_lines_advertise_no_test_cache() {
        for usage in [super::USAGE, super::BATCH_USAGE] {
            assert!(usage.contains("[--no-test-cache]"));
        }
        assert!(super::is_known_flag("--no-test-cache"));
    }

    #[test]
    fn no_test_cache_preserves_the_uncached_plan() {
        assert_eq!(
            batch_plan_lines(&[]),
            batch_plan_lines(&["--no-test-cache"])
        );
        let run = |args: &[&str]| {
            let mut runner = TableBatchFake::new(&["crates/fable/src/lib.rs"]);
            let args = args.iter().copied().map(String::from).collect::<Vec<_>>();
            assert!(super::run_check(&args, &mut runner, &mut Vec::new()).unwrap());
            let mut steps = runner.ran();
            // Detached hygiene tools share a name and can finish in either order.
            steps.sort_by_key(super::step_label);
            steps
        };
        assert_eq!(run(&["--all"]), run(&["--no-test-cache", "--all"]));
    }

    #[test]
    fn cached_batch_preserves_plan_progress_and_green_record() {
        let cache = crate::tempdir::TempDir::with_prefix("batch-cache").unwrap();
        let mut runner = TableBatchFake::new(&["crates/fable/src/lib.rs"]);
        runner.local = Some(cache.path().to_owned());
        runner
            .env
            .insert("BURST_INSTANCE_ID".to_owned(), "i-0bbb2222".to_owned());
        let mut run = |flags: &[&str], fail_write| {
            runner.fail_write = fail_write;
            runner.marks.lock().unwrap().clear();
            let mut out = Vec::new();
            let args = ["--base", "HEAD"]
                .into_iter()
                .chain(flags.iter().copied())
                .map(String::from)
                .collect::<Vec<_>>();
            assert!(super::run_batch(&args, &mut runner, &mut out).unwrap());
            let log = String::from_utf8(out).unwrap();
            let plan = log
                .lines()
                .filter(|l| l.starts_with("batch-"))
                .map(String::from)
                .collect::<Vec<_>>();
            let mut marks = runner.marks.lock().unwrap().clone();
            marks.sort();
            let recorded = runner.records.load(std::sync::atomic::Ordering::SeqCst);
            (plan, marks, log, recorded)
        };
        let cold = run(&[], false);
        let warm = run(&[], false);
        assert_eq!(cold.0, warm.0);
        assert_eq!(cold.1, warm.1);
        assert!(!cold.2.contains("cached (green at"));
        assert!(
            warm.2
                .contains(&format!("fable test: cached (green at {})", "1".repeat(40)))
        );
        assert!(warm.2.lines().last().unwrap().starts_with("batch-green:"));
        assert_eq!(warm.3, 2);
        let partial = run(&["--only", "test"], false);
        assert!(!partial.2.contains("cached (green at"));
        assert_eq!(partial.3, 2);
        let shard = run(&["--shard", "1/2", "--only", "test"], false);
        assert!(!shard.2.contains("cached (green at"));
        assert!(!shard.2.contains("batch-green:"));
        assert_eq!(shard.3, 2);
        let resumed = run(&["--from", "test"], false);
        assert!(!resumed.2.contains("cached (green at"));
        assert_eq!(resumed.3, 2);
        let failed = run(&[], true);
        assert!(!failed.2.contains("batch-green:"));
    }

    /// The args of the `test` step of a `check pr` plan over the whole workspace.
    fn pr_test_args(retry: bool) -> Vec<String> {
        let graph = super::WorkspaceGraph { crates: Vec::new() };
        let plan = super::steps(&super::Scope::All, &graph, Some(&[]), retry, false, true);
        let step = plan.iter().find(|s| s.name == "test").unwrap();
        step.args.clone()
    }

    /// #3101: a scope that holds only train packages has no per-PR test step, and one that holds
    /// others keeps them; `--workspace` carries explicit exclusions.
    #[test]
    fn selector_without_drops_train_packages_and_reports_an_empty_scope() {
        let crates =
            |names: &[&str]| super::Scope::Crates(names.iter().map(|n| (*n).to_owned()).collect());
        assert_eq!(
            super::selector_without(&crates(&["ember"]), &["ember"]),
            None
        );
        assert_eq!(
            super::selector_without(&crates(&["wisp", "ember"]), &["ember"]),
            Some(vec!["-p".to_owned(), "wisp".to_owned()])
        );
        assert_eq!(
            super::selector_without(&crates(&["wisp"]), &["ember"]),
            Some(vec!["-p".to_owned(), "wisp".to_owned()])
        );
        assert_eq!(
            super::selector_without(&super::Scope::All, &["ember"]),
            Some(vec![
                "--workspace".to_owned(),
                "--exclude".to_owned(),
                "ember".to_owned()
            ])
        );
    }

    /// A whole-workspace batch plan (`include_train`) keeps a train-only package in the workspace
    /// selector; a plan without it excludes it.
    #[test]
    fn steps_exclude_train_only_packages_only_without_include_train() {
        let graph = super::WorkspaceGraph {
            crates: vec![super::CrateNode {
                name: "ember".to_owned(),
                dir: "crates/ember".to_owned(),
                deps: Vec::new(),
                testing: false,
                train_only: true,
            }],
        };
        let test_args = |include_train| {
            let plan = super::steps(
                &super::Scope::All,
                &graph,
                Some(&[]),
                false,
                false,
                include_train,
            );
            let step = plan.iter().find(|s| s.name == "test").unwrap();
            step.args.clone()
        };
        let included = test_args(true);
        assert!(!included.iter().any(|a| a == "--exclude"), "{included:?}");
        let excluded = test_args(false);
        assert!(
            excluded.windows(2).any(|w| w == ["--exclude", "ember"]),
            "{excluded:?}"
        );
    }

    #[test]
    fn pr_profile_has_no_retries() {
        let args = pr_test_args(false);
        assert!(args.iter().any(|a| a == "--profile"), "{args:?}");
        assert!(!args.iter().any(|a| a.contains("retries")), "{args:?}");
        let config = include_str!("../../testdata/fixture/.config/nextest.toml");
        assert!(
            !config
                .lines()
                .any(|line| line.trim_start().starts_with("retries")),
            "the pr profile stays at retries = 0"
        );
    }

    #[test]
    fn the_train_gate_retries_a_failed_test_once() {
        let args = pr_test_args(true);
        let at = args.iter().position(|a| a == "--retries").unwrap();
        assert_eq!(args.get(at + 1).map(String::as_str), Some("1"), "{args:?}");
    }

    /// A runner with no pin file and no tools.
    struct NoPins;

    impl super::Runner for NoPins {
        fn changed(&mut self, _base: &str) -> Result<Vec<std::path::PathBuf>, String> {
            Ok(Vec::new())
        }
        fn graph(&mut self) -> Result<super::WorkspaceGraph, String> {
            Ok(super::WorkspaceGraph { crates: Vec::new() })
        }
        fn read_file(&mut self, _relative: &str) -> Result<Option<String>, String> {
            Ok(None)
        }
        fn tool_version(&mut self, _tool: &str) -> Option<String> {
            None
        }
        fn run(&mut self, _step: &super::Step) -> Result<bool, String> {
            Ok(true)
        }
        fn detached(&self) -> super::DetachedRun {
            Arc::new(|_| Ok(true))
        }
    }

    /// A runner that does not override `base_file` refuses, so a root Cargo input change widens
    /// to all instead of reading a missing base as an absent file (#4947 review, finding 3).
    #[test]
    fn the_default_base_file_refuses() {
        use super::Runner as _;
        assert_eq!(
            NoPins.base_file("origin/main", "Cargo.lock"),
            Err("this runner cannot read Cargo.lock at the merge base".to_owned())
        );
    }

    /// A runner over one fixed changed-file list that records every step and fails one label
    /// (#3314).
    struct Fake {
        changed: Vec<std::path::PathBuf>,
        failing: Option<&'static str>,
        ran: Arc<std::sync::Mutex<Vec<super::Step>>>,
    }

    impl Fake {
        fn new(changed: &[&str]) -> Self {
            Self {
                changed: changed.iter().map(std::path::PathBuf::from).collect(),
                failing: None,
                ran: Arc::new(std::sync::Mutex::new(Vec::new())),
            }
        }

        fn failing(mut self, label: &'static str) -> Self {
            self.failing = Some(label);
            self
        }

        fn ran(&self) -> Vec<super::Step> {
            self.ran.lock().map_or_default(|r| r.clone())
        }
    }

    impl super::Runner for Fake {
        fn changed(&mut self, _base: &str) -> Result<Vec<std::path::PathBuf>, String> {
            Ok(self.changed.clone())
        }
        fn graph(&mut self) -> Result<super::WorkspaceGraph, String> {
            Ok(super::WorkspaceGraph {
                crates: vec![
                    super::CrateNode {
                        name: "nimbus".to_owned(),
                        dir: "crates/nimbus".to_owned(),
                        deps: Vec::new(),
                        testing: false,
                        train_only: false,
                    },
                    super::CrateNode {
                        name: "xtask".to_owned(),
                        dir: "crates/xtask".to_owned(),
                        deps: Vec::new(),
                        testing: false,
                        train_only: false,
                    },
                ],
            })
        }
        fn read_file(&mut self, _relative: &str) -> Result<Option<String>, String> {
            Ok(None)
        }
        fn tool_version(&mut self, _tool: &str) -> Option<String> {
            Some("9.9.9".to_owned())
        }
        fn run(&mut self, step: &super::Step) -> Result<bool, String> {
            self.ran
                .lock()
                .map_err(|e| e.to_string())?
                .push(step.clone());
            Ok(self.failing != Some(step.name))
        }
        fn exists(&mut self, relative: &str) -> Result<bool, String> {
            Ok(relative == "scripts/kit/check-text.py"
                || self
                    .changed
                    .iter()
                    .any(|p| p == std::path::Path::new(relative)))
        }
        fn detached(&self) -> super::DetachedRun {
            let ran = Arc::clone(&self.ran);
            let failing = self.failing;
            Arc::new(move |step| {
                ran.lock().map_err(|e| e.to_string())?.push(step.clone());
                Ok(failing != Some(step.name))
            })
        }
    }

    #[test]
    fn rules_select_static_steps_on_the_same_diff_without_test_setup() {
        let mut runner = Fake::new(&[
            "crates/xtask/src/lib.rs",
            "api/spec.yaml",
            "docker/README.md",
            "about.toml",
            "deploy/terraform/aws/fleet/main.tf",
            "scripts/kit/work.py",
            "scripts/cloud.sh",
        ]);
        let args = ["--rules", "--base", "topic"].map(str::to_owned);
        let mut out = Vec::new();
        assert_eq!(super::run_check(&args, &mut runner, &mut out), Ok(true));
        let text = String::from_utf8(out).unwrap();
        let names: Vec<&str> = text
            .lines()
            .filter_map(|line| {
                let step = line.strip_prefix("step ")?;
                step.split_once(": ").map(|(name, _)| name)
            })
            .collect();
        assert_eq!(
            names,
            [
                "fmt",
                "hygiene taplo",
                "hygiene typos",
                "command-table",
                "doc-links",
                "notices",
                "script-syntax",
                "shell-syntax",
                "check-text",
                "diff-check",
                "branch-scope",
            ]
        );
        let ran = runner.ran();
        assert_eq!(ran.len(), names.len(), "{ran:?}");
        let step = ran.iter().find(|step| step.name == "notices").unwrap();
        assert!(step.args.is_empty() && step.program.is_none(), "{step:?}");
        assert_eq!(
            ran.iter().find(|s| s.name == "diff-check").unwrap().args,
            ["topic"]
        );
        assert!(text.contains("scope: "), "{text}");
        assert!(
            text.contains("check-result: selected=11 ok=11 failed=0 not_run=0 held=0"),
            "{text}"
        );
        assert!(
            text.lines()
                .last()
                .unwrap()
                .ends_with("(--rules); not a full gate"),
            "{text}"
        );
        assert!(!crate::merge::is_green(0, &text));
    }

    #[test]
    fn branch_scope_runs_only_for_rules() {
        for flags in [&[][..], &["--rules"], &["--rules", "--all"]] {
            let mut runner = Fake::new(&["docs/guide.md"]);
            let args = flags.iter().copied().map(str::to_owned).collect::<Vec<_>>();
            let mut out = Vec::new();
            assert_eq!(super::run_check(&args, &mut runner, &mut out), Ok(true));
            let ran = runner.ran();
            let mut checks = ran.iter().filter(|s| s.name == "branch-scope");
            if flags.contains(&"--rules") {
                let step = checks.next().unwrap();
                assert_eq!(step.program, Some("uv"));
                assert_eq!(
                    step.args,
                    [
                        "run",
                        "--offline",
                        "--no-project",
                        "python",
                        "-I",
                        "scripts/kit/pr_rules.py",
                        "check"
                    ]
                );
                assert!(!crate::merge::is_green(0, &String::from_utf8(out).unwrap()));
            }
            assert!(checks.next().is_none(), "{flags:?}");
        }
    }

    #[test]
    fn rules_reports_branch_scope_failure_as_partial() {
        let mut runner = Fake::new(&["crates/sprout/src/stamp.rs"]).failing("branch-scope");
        let mut out = Vec::new();
        assert_eq!(
            super::run_check(&["--rules".to_owned()], &mut runner, &mut out),
            Ok(false)
        );
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("step branch-scope: FAIL"), "{text}");
        assert!(text.contains("failed=1"), "{text}");
        assert!(
            text.lines().last().unwrap().starts_with("partial: "),
            "{text}"
        );
        assert!(!crate::merge::is_green(0, &text));
    }

    #[test]
    fn rules_report_a_docs_only_failure_as_partial() {
        let mut runner = Fake::new(&["docs/guide.md"]).failing("diff-check");
        let mut out = Vec::new();
        assert_eq!(
            super::run_check(&["--rules".to_owned()], &mut runner, &mut out),
            Ok(false)
        );
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("scope: none"), "{text}");
        assert!(text.contains("step diff-check: FAIL"), "{text}");
        assert!(text.contains("check-result: selected="), "{text}");
        assert!(
            text.lines().last().unwrap().starts_with("partial: "),
            "{text}"
        );
    }

    #[test]
    fn rules_refuse_other_selectors_and_base_red_in_either_order() {
        for other in [
            &["--only", "fmt"][..],
            &["--except", "test"],
            &["--from", "fmt"],
            &["--base-red"],
        ] {
            for args in [
                other.iter().copied().chain(["--rules"]).collect::<Vec<_>>(),
                ["--rules"]
                    .into_iter()
                    .chain(other.iter().copied())
                    .collect(),
            ] {
                let mut runner = NoPins;
                let mut out = Vec::new();
                let args: Vec<String> = args.into_iter().map(str::to_owned).collect();
                let error = super::run_check(&args, &mut runner, &mut out).unwrap_err();
                assert!(
                    error.starts_with("--rules cannot be combined with"),
                    "{error}"
                );
                assert!(out.is_empty(), "{out:?}");
            }
        }
    }

    fn write_rules_fixture(path: &std::path::Path, text: &str) {
        std::io::Write::write_all(&mut std::fs::File::create(path).unwrap(), text.as_bytes())
            .unwrap();
    }

    #[test]
    fn rules_diff_check_refuses_whitespace_in_the_tracked_diff() {
        let tree = crate::tempdir::TempDir::with_prefix("xtask-rules-diff").unwrap();
        let root = tree.path();
        let git = |args: &[&str]| crate::git::run(root, args).unwrap();
        let commit = |message: &str| {
            git(&[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-qm",
                message,
            ])
        };
        git(&["init", "-q"]);
        write_rules_fixture(&root.join("tracked.md"), "clean\n");
        git(&["add", "tracked.md"]);
        commit("base");
        let base = git(&["rev-parse", "HEAD"]);
        let step = super::cargo_step("diff-check", &[base.trim()], None);
        let mut diagnostics = Vec::new();
        assert!(super::run_step(root, &step, &mut diagnostics).unwrap());

        write_rules_fixture(&root.join("tracked.md"), "clean\ntrailing \n");
        assert!(!super::run_step(root, &step, &mut diagnostics).unwrap());
        let text = String::from_utf8(std::mem::take(&mut diagnostics)).unwrap();
        assert!(text.contains("tracked.md:2: trailing whitespace"), "{text}");

        git(&["add", "tracked.md"]);
        commit("head");
        assert!(!super::run_step(root, &step, &mut diagnostics).unwrap());
        let invalid = super::cargo_step("diff-check", &["missing-base"], None);
        let error = super::run_step(root, &invalid, &mut diagnostics).unwrap_err();
        assert!(
            error.starts_with("git merge-base HEAD missing-base:"),
            "{error}"
        );
    }

    /// `precheck` over `changed`, returning the run steps and the printed output.
    fn fake_precheck(changed: &[&str]) -> (Vec<super::Step>, String) {
        let mut runner = Fake::new(changed);
        let mut out = Vec::new();
        assert!(
            super::run_precheck(&[], &mut runner, &mut out).is_ok(),
            "precheck returned a setup error"
        );
        (
            runner.ran(),
            String::from_utf8(out).expect("precheck output is UTF-8"),
        )
    }

    /// #3314: an `about.toml` change adds `notices` to precheck, after fmt and hygiene
    /// and before clippy.
    #[test]
    fn precheck_adds_api_check_for_openapi_change() {
        let (ran, out) = fake_precheck(&["about.toml"]);
        let names: Vec<&str> = ran.iter().map(|s| s.name).collect();
        let at = names
            .iter()
            .position(|n| *n == "notices")
            .expect("notices ran");
        assert!(names.contains(&"fmt"), "{names:?}");
        assert!(names.contains(&"hygiene"), "{names:?}");
        assert!(at > names.iter().position(|n| *n == "hygiene").unwrap_or(0));
        if let Some(clippy) = names.iter().position(|n| *n == "clippy") {
            assert!(at < clippy, "notices ran after clippy: {names:?}");
        }
        assert!(out.contains("step notices: ok"), "{out}");
    }

    /// #3314: a source-only change under a crate's `src` adds no `notices`.
    #[test]
    fn precheck_omits_api_check_otherwise() {
        let (ran, _) = fake_precheck(&["crates/nimbus/src/lib.rs"]);
        assert!(
            ran.iter().all(|s| s.name != "notices"),
            "{:?}",
            ran.iter().map(|s| s.name).collect::<Vec<_>>()
        );
    }

    /// #3314: each fast path-triggered step runs for its input path, and the terraform suite
    /// stays out of precheck even for its own input.
    #[test]
    fn precheck_adds_each_fast_triggered_step() {
        for (path, name) in [("Cargo.lock", "notices"), ("about.toml", "notices")] {
            let (ran, _) = fake_precheck(&[path]);
            assert!(
                ran.iter().any(|s| s.name == name),
                "{path} did not add {name}: {:?}",
                ran.iter().map(|s| s.name).collect::<Vec<_>>()
            );
        }
        let (ran, _) = fake_precheck(&["deploy/terraform/main.tf"]);
        assert!(
            ran.iter().all(|s| !s.name.starts_with("terraform")),
            "{:?}",
            ran.iter().map(|s| s.name).collect::<Vec<_>>()
        );
    }

    /// #3314: the generated pages run in precheck for any scope, in the same order `check pr`
    /// places them.
    #[test]
    fn precheck_runs_the_generated_pages() {
        let (ran, _) = fake_precheck(&["crates/nimbus/src/lib.rs"]);
        let names: Vec<&str> = ran.iter().map(|s| s.name).collect();
        for name in ["command-table", "doc-links"] {
            assert!(names.contains(&name), "{name} missing: {names:?}");
        }
    }

    /// #3314: a failing `notices` names that step and stops the chain.
    #[test]
    fn precheck_api_check_failure_is_named() {
        let mut runner = Fake::new(&["about.toml"]).failing("notices");
        let mut out = Vec::new();
        let ok = super::run_precheck(&[], &mut runner, &mut out).expect("precheck setup");
        let text = String::from_utf8(out).expect("precheck output is UTF-8");
        assert!(!ok, "{text}");
        assert!(text.contains("precheck failed: notices"), "{text}");
        assert!(
            runner.ran().iter().all(|s| s.name != "clippy"),
            "clippy ran after the failure: {text}"
        );
    }

    /// A plan shaped like `check pr` over node and xtask, in plan order.
    fn sample_plans() -> Vec<super::Plan> {
        [
            ("fmt", None),
            ("clippy", None),
            ("clippy-sprout-s3-only", None),
            ("build-compile", Some("nimbus")),
            ("build-compile", Some("xtask")),
            ("test", None),
            ("test-budget", None),
            ("simd-x86", None),
        ]
        .into_iter()
        .map(|(name, target)| super::Plan {
            step: super::cargo_step(name, &[], target.map(str::to_owned)),
            kind: super::Kind::Run,
        })
        .collect()
    }

    /// The labels `selection` keeps from [`sample_plans`], or its usage error.
    fn kept(selection: &super::Selection) -> Result<Vec<String>, String> {
        let (plans, partial) = selection.apply(sample_plans())?;
        let total = partial.map(|p| p.total);
        Ok(if total == Some(8) {
            plans.iter().map(|p| super::step_label(&p.step)).collect()
        } else {
            vec![format!("full plan size {total:?}, not Some(8)")]
        })
    }

    fn only(list: &str) -> super::Selection {
        let mut selection = super::Selection::Every;
        selection.add_only(list).unwrap();
        selection
    }

    fn from(name: &str) -> super::Selection {
        let mut selection = super::Selection::Every;
        selection.set_from(name).unwrap();
        selection
    }

    #[test]
    fn only_matches_a_step_exactly_or_every_step_its_name_prefixes() {
        assert_eq!(
            kept(&only("build-compile")).unwrap(),
            ["build-compile nimbus", "build-compile xtask"]
        );
        assert_eq!(
            kept(&only("build-compile nimbus")).unwrap(),
            ["build-compile nimbus"]
        );
        // `clippy` is not a word prefix of `clippy-store-s3-only`.
        assert_eq!(kept(&only("fmt, clippy")).unwrap(), ["fmt", "clippy"]);
        let mut repeated = only("simd-x86");
        repeated.add_only("fmt").unwrap();
        assert_eq!(
            kept(&repeated).unwrap(),
            ["fmt", "simd-x86"],
            "plan order wins"
        );
        let (all, partial) = super::Selection::Every.apply(sample_plans()).unwrap();
        assert_eq!((all.len(), partial), (8, None));
    }

    #[test]
    fn an_unknown_step_is_a_usage_error_listing_the_plan() {
        for selection in [only("fmt,build"), only("build-compile ember"), from("nope")] {
            let error = kept(&selection).unwrap_err();
            assert!(error.contains("unknown step `"), "{error}");
            assert!(
                error.contains("build-compile, build-compile nimbus, build-compile xtask"),
                "{error}"
            );
            assert!(error.ends_with(super::USAGE), "{error}");
        }
    }

    #[test]
    fn from_runs_the_named_step_and_every_later_one_in_plan_order() {
        assert_eq!(
            kept(&from("build-compile")).unwrap(),
            [
                "build-compile nimbus",
                "build-compile xtask",
                "test",
                "test-budget",
                "simd-x86"
            ]
        );
        assert_eq!(kept(&from("simd-x86")).unwrap(), ["simd-x86"]);
    }

    /// `test-budget` reads the report `test` writes, so selecting it alone still runs `test`.
    #[test]
    fn a_selected_test_budget_keeps_its_test_step() {
        assert_eq!(kept(&only("test-budget")).unwrap(), ["test", "test-budget"]);
        assert_eq!(kept(&only("test")).unwrap(), ["test"]);
    }

    #[test]
    fn selection_flags_refuse_empty_names_and_mixing() {
        for list in ["", "fmt,", ",fmt", "fmt,,clippy", " "] {
            let error = super::Selection::Every.add_only(list).unwrap_err();
            assert!(
                error.contains("empty step name"),
                "--only `{list}`: {error}"
            );
        }
        let error = only("fmt").set_from("clippy").unwrap_err();
        assert!(error.starts_with("--only and --from"), "{error}");
        let error = super::Selection::Every.set_from(" ").unwrap_err();
        assert!(error.contains("empty step name"), "{error}");
        let error = from("clippy").set_from("test").unwrap_err();
        assert!(error.starts_with("--from given twice"), "{error}");
        let error = from("clippy").add_only("fmt").unwrap_err();
        assert!(error.starts_with("--only and --from"), "{error}");
    }

    fn except(list: &str) -> super::Selection {
        let mut selection = super::Selection::Every;
        selection.add_except(list).unwrap();
        selection
    }

    /// The kept labels and the notes of `selection` over `plans`.
    fn split(
        selection: &super::Selection,
        plans: Vec<super::Plan>,
    ) -> (Vec<String>, Vec<String>, usize) {
        let (kept, partial) = selection.apply(plans).unwrap();
        let partial = partial.unwrap();
        assert_eq!(partial.flags, "--except");
        let labels = kept.iter().map(|p| super::step_label(&p.step)).collect();
        (labels, partial.notes, partial.total)
    }

    #[test]
    fn except_keeps_every_step_but_the_named_ones() {
        assert_eq!(
            kept(&except("clippy,build-compile nimbus")).unwrap(),
            [
                "fmt",
                "clippy-sprout-s3-only",
                "build-compile xtask",
                "test",
                "test-budget",
                "simd-x86"
            ]
        );
        let mut repeated = except("simd-x86");
        repeated.add_except("fmt, build-compile").unwrap();
        assert_eq!(
            kept(&repeated).unwrap(),
            ["clippy", "clippy-sprout-s3-only", "test", "test-budget"]
        );
    }

    /// The split train gate runs its first half with `--only` and its second with `--except` on
    /// the same four names: together they run every planned step once, whatever the plan holds.
    #[test]
    fn except_and_only_cover_the_plan_exactly() {
        const NAMES: &str = "test,test-budget,simd-x86,simd-x86";
        let plan = |names: &[&'static str]| -> Vec<super::Plan> {
            names
                .iter()
                .map(|name| super::Plan {
                    step: super::cargo_step(name, &[], None),
                    kind: super::Kind::Run,
                })
                .collect()
        };
        let lean = ["fmt", "clippy", "doc", "test", "test-budget", "simd-x86"];
        let wide = [
            "fmt",
            "clippy",
            "clippy-sprout-s3-only",
            "clippy-sprout-gcs-testing",
            "notices",
            "doc",
            "test-doc",
            "test",
            "test-budget",
            "simd-x86",
            "simd-x86",
        ];
        for names in [&lean[..], &wide[..]] {
            let only_names: Vec<&str> = NAMES.split(',').filter(|n| names.contains(n)).collect();
            let (a, _) = only(&only_names.join(",")).apply(plan(names)).unwrap();
            let a: Vec<String> = a.iter().map(|p| super::step_label(&p.step)).collect();
            let (b, _, total) = split(&except(NAMES), plan(names));
            assert!(a.iter().all(|l| !b.contains(l)), "{a:?} {b:?}");
            let mut union: Vec<&str> = a.iter().chain(&b).map(String::as_str).collect();
            union.sort_unstable();
            let mut whole = names.to_vec();
            whole.sort_unstable();
            assert_eq!((union, total), (whole, names.len()));
        }
    }

    #[test]
    fn except_ignores_a_name_the_plan_lacks() {
        let (kept, notes, total) = split(&except("deny,fmt,clippy-sprout"), sample_plans());
        assert_eq!(
            kept,
            [
                "clippy",
                "clippy-sprout-s3-only",
                "build-compile nimbus",
                "build-compile xtask",
                "test",
                "test-budget",
                "simd-x86"
            ]
        );
        assert_eq!(
            notes,
            [
                "note: --except deny matches no planned step",
                "note: --except clippy-sprout matches no planned step"
            ]
        );
        assert_eq!(total, 8);
    }

    /// `test-budget` reads the report `test` writes: excluding `test` excludes it too, and it
    /// does not pull `test` back in.
    #[test]
    fn except_test_drops_test_budget() {
        let (kept, notes, _) = split(&except("test"), sample_plans());
        assert!(!kept.iter().any(|l| l.starts_with("test")), "{kept:?}");
        assert_eq!(kept.len(), 6, "{kept:?}");
        assert_eq!(
            notes,
            ["note: --except test also excludes test-budget, which reads its report"]
        );
        let (kept, notes, _) = split(&except("test,test-budget"), sample_plans());
        assert_eq!(kept.len(), 6, "{kept:?}");
        assert!(notes.is_empty(), "{notes:?}");
        let (kept, notes, _) = split(&except("test-budget"), sample_plans());
        assert!(kept.iter().any(|l| l == "test"), "{kept:?}");
        assert!(!kept.iter().any(|l| l == "test-budget"), "{kept:?}");
        assert!(notes.is_empty(), "{notes:?}");
    }

    #[test]
    fn except_with_only_or_from_is_a_usage_error() {
        for list in ["", "fmt,", ",fmt", "fmt,,clippy", " "] {
            let error = super::Selection::Every.add_except(list).unwrap_err();
            assert!(
                error.starts_with("--except: empty step name"),
                "--except `{list}`: {error}"
            );
            assert!(error.ends_with(super::USAGE), "{error}");
        }
        let mixed = [
            only("fmt").add_except("clippy"),
            from("fmt").add_except("clippy"),
            except("fmt").add_only("clippy"),
            except("fmt").set_from("clippy"),
        ];
        for result in mixed {
            let error = result.unwrap_err();
            assert!(
                error.starts_with("--except cannot be combined with --only or --from\n"),
                "{error}"
            );
            assert!(error.ends_with(super::USAGE), "{error}");
        }
    }

    #[test]
    fn except_run_is_partial() {
        let (plans, partial) = except("test").apply(sample_plans()).unwrap();
        let mut out = Vec::new();
        assert!(
            super::drive_selected(
                plans,
                partial.as_ref(),
                super::Progress::Quiet,
                &mut NoPins,
                &mut out
            )
            .unwrap()
        );
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.ends_with(
                "check-result: selected=6 ok=6 failed=0 not_run=0 held=0\n\
                 partial: 6 of 8 planned steps ran (--except); not a full gate\n"
            ),
            "{text}"
        );
        assert!(!crate::merge::is_green(0, &text), "{text}");
    }

    /// The batch's sink, recorded so a test sees each line (#4955).
    static PROGRESS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

    fn record_progress(line: &str) {
        PROGRESS.lock().unwrap().push(line.to_owned());
    }

    /// The head the progress tests pass.
    const PROGRESS_HEAD: &str = "89abcdef0123456789abcdef0123456789abcdef";

    /// A runner whose chain steps record how many [`PROGRESS`] lines the sink held as each
    /// started.
    struct SeesProgress {
        seen: Vec<usize>,
    }

    impl super::Runner for SeesProgress {
        fn changed(&mut self, _base: &str) -> Result<Vec<std::path::PathBuf>, String> {
            Ok(Vec::new())
        }
        fn graph(&mut self) -> Result<super::WorkspaceGraph, String> {
            Ok(super::WorkspaceGraph { crates: Vec::new() })
        }
        fn read_file(&mut self, _relative: &str) -> Result<Option<String>, String> {
            Ok(None)
        }
        fn tool_version(&mut self, _tool: &str) -> Option<String> {
            None
        }
        fn run(&mut self, _step: &super::Step) -> Result<bool, String> {
            self.seen
                .push(PROGRESS.lock().map_err(|e| e.to_string())?.len());
            Ok(true)
        }
        fn detached(&self) -> super::DetachedRun {
            Arc::new(|_| Ok(true))
        }
    }

    #[test]
    fn progress_lines_reach_the_sink_as_each_step_ends() {
        PROGRESS.lock().unwrap().clear();
        let mut runner = SeesProgress { seen: Vec::new() };
        let mut out = Vec::new();
        assert!(
            super::drive_selected(
                sample_plans(),
                None,
                super::Progress::Lines(record_progress, PROGRESS_HEAD, None),
                &mut runner,
                &mut out
            )
            .unwrap()
        );
        let lines = PROGRESS.lock().unwrap().clone();
        let text = String::from_utf8(out).unwrap();
        // Each chain step starts with the line of every step before it already in the sink, so
        // the lines leave as steps end, not once the run is over (#4991 round 1).
        assert_eq!(
            runner.seen,
            (0..sample_plans().len()).collect::<Vec<_>>(),
            "{lines:?}"
        );
        let ran = text.lines().filter(|l| l.contains(": ok (")).count();
        assert!(ran > 0, "{text}");
        assert_eq!(lines.len(), ran, "{lines:?}\n{text}");
        for line in &lines {
            assert!(line.starts_with("progress: step "), "{line}");
            assert!(line.contains(": ok ("), "{line}");
            assert!(line.ends_with(&format!(" head={PROGRESS_HEAD}")), "{line}");
            let label = line
                .strip_prefix("progress: step ")
                .and_then(|rest| rest.split(": ok (").next())
                .unwrap();
            assert!(
                text.contains(&format!("step {label}: ok (")),
                "{label}\n{text}"
            );
        }
    }

    /// A filtered batch that keeps a step with a release build of its own keeps that build, so
    /// `--from test-mid-size-pins` on a fresh host never compiles cold inside the step (#4955).
    #[test]
    fn a_kept_step_keeps_its_release_build() {
        let builds = super::plan_batch::release_builds();
        let kept = |selection: &super::Selection| -> (Vec<&'static str>, Vec<String>) {
            let plans = [
                "clippy",
                "build-instr-stage",
                "test",
                "build-mid-size-pins",
                "test-mid-size-pins",
                "deny",
                "instr",
                "demo-m2",
            ]
            .into_iter()
            .map(|name| super::Plan {
                step: super::cargo_step(name, &[], None),
                kind: super::Kind::Run,
            })
            .collect();
            let (plans, partial) = selection.apply_keeping(plans, &builds).unwrap();
            (
                plans.iter().map(|p| p.step.name).collect(),
                partial.map_or_default(|p| p.notes),
            )
        };
        let note =
            |step: &str, build: &str| format!("note: {step} also runs {build}, the build it reads");
        assert_eq!(
            kept(&from("test-mid-size-pins")),
            (
                vec![
                    "build-instr-stage",
                    "build-mid-size-pins",
                    "test-mid-size-pins",
                    "deny",
                    "instr",
                    "demo-m2"
                ],
                vec![
                    note("test-mid-size-pins", "build-mid-size-pins"),
                    note("instr", "build-instr-stage")
                ]
            )
        );
        assert_eq!(
            kept(&only("instr")),
            (
                vec!["build-instr-stage", "instr"],
                vec![note("instr", "build-instr-stage")]
            )
        );
        // A build the selection already keeps gets no note, and a kept step without a release
        // build keeps nothing more.
        assert_eq!(
            kept(&only("build-instr-stage,instr,deny")),
            (vec!["build-instr-stage", "deny", "instr"], vec![])
        );
        // The step cannot run without its build, so an `--except` naming the build is overridden.
        let mut except = super::Selection::Every;
        except.add_except("build-mid-size-pins").unwrap();
        let (names, notes) = kept(&except);
        assert!(names.contains(&"build-mid-size-pins"), "{names:?}");
        assert!(
            notes.contains(&note("test-mid-size-pins", "build-mid-size-pins")),
            "{notes:?}"
        );
    }

    #[test]
    fn an_unregistered_step_is_refused_at_plan_time() {
        let mut runner = TableBatchFake::new(&[]);
        for scope in [super::Scope::None, super::Scope::All] {
            let err = super::classify_pr_steps(
                vec![super::plan_pr::Out::Step(super::cargo_step(
                    "unregistered-gate-step",
                    &[],
                    None,
                ))],
                &scope,
                &mut runner,
            )
            .err()
            .expect("an unknown step name must fail at plan time");
            assert!(err.contains("unregistered-gate-step"), "{err}");
            assert!(err.contains(crate::config::FILE), "{err}");
        }
    }

    /// A runner whose detached steps log `start <name>` and `end <name>` and whose chain steps
    /// log `run <name>`; a `build-*` step takes 300 ms and returns `build_passes`.
    struct Ordered {
        log: Arc<std::sync::Mutex<Vec<String>>>,
        build_passes: bool,
    }

    impl super::Runner for Ordered {
        fn changed(&mut self, _base: &str) -> Result<Vec<std::path::PathBuf>, String> {
            Ok(Vec::new())
        }
        fn graph(&mut self) -> Result<super::WorkspaceGraph, String> {
            Ok(super::WorkspaceGraph { crates: Vec::new() })
        }
        fn read_file(&mut self, _relative: &str) -> Result<Option<String>, String> {
            Ok(None)
        }
        fn tool_version(&mut self, _tool: &str) -> Option<String> {
            None
        }
        fn run(&mut self, step: &super::Step) -> Result<bool, String> {
            self.log
                .lock()
                .map_err(|e| e.to_string())?
                .push(format!("run {}", step.name));
            Ok(true)
        }
        fn detached(&self) -> super::DetachedRun {
            let log = Arc::clone(&self.log);
            let build_passes = self.build_passes;
            Arc::new(move |step| {
                let push = |line: String| {
                    log.lock()
                        .map_err(|e| e.to_string())
                        .map(|mut l| l.push(line))
                };
                push(format!("start {}", step.name))?;
                let build = step.name.starts_with("build-");
                if build {
                    // A 300 ms build: nothing sends, so the receive times out.
                    let (send, receive) = std::sync::mpsc::channel::<()>();
                    if receive
                        .recv_timeout(std::time::Duration::from_millis(300))
                        .is_ok()
                    {
                        return Err("nothing sends on this channel".to_owned());
                    }
                    drop(send);
                }
                push(format!("end {}", step.name))?;
                Ok(!build || build_passes)
            })
        }
    }

    /// The pins step starts only once its detached release build has ended, pass or fail, so its
    /// test deadline never covers the cold build (#4955: the December 2 tail killed it at 3600 s
    /// while `build-mid-size-pins` still compiled).
    #[test]
    fn a_step_starts_after_the_detached_build_it_reads() {
        assert_eq!(
            super::steps::require("test-mid-size-pins").unwrap().after,
            Some("build-mid-size-pins")
        );
        for (name, build) in super::plan_batch::release_builds() {
            assert_eq!(super::steps::require(name).unwrap().after, Some(build));
        }
        for build_passes in [true, false] {
            let mut runner = Ordered {
                log: Arc::new(std::sync::Mutex::new(Vec::new())),
                build_passes,
            };
            let plans = vec![
                super::Plan {
                    step: super::cargo_step("build-mid-size-pins", &[], None),
                    kind: super::Kind::Detached,
                },
                super::Plan {
                    step: super::cargo_step("test-mid-size-pins", &[], None),
                    kind: super::Kind::Beside,
                },
            ];
            let mut out = Vec::new();
            let green = super::drive::drive(plans, &mut runner, &mut out).unwrap();
            assert_eq!(green, build_passes);
            let log = runner.log.lock().map_or_default(|l| l.clone());
            let ended = log.iter().position(|l| l == "end build-mid-size-pins");
            let started = log.iter().position(|l| l == "start test-mid-size-pins");
            // A failed build stops the chain, so the pins step may never start; when it does,
            // it starts after the build, and the run ends either way.
            assert!(ended.is_some(), "{log:?}");
            assert!(
                started > ended || (!build_passes && started.is_none()),
                "build passes {build_passes}: {log:?}"
            );
        }
    }

    /// `instr` runs in the chain and reads `build-instr-stage`, which starts beside the chain: the
    /// chain waits for that build before `instr` runs, and a failed build leaves `instr` not run
    /// (#4991 round 1: the chain ran `instr` while the cold build still held the Cargo lock).
    #[test]
    fn a_chain_step_waits_for_the_beside_build_it_reads() {
        for build_passes in [true, false] {
            let mut runner = Ordered {
                log: Arc::new(std::sync::Mutex::new(Vec::new())),
                build_passes,
            };
            let plans = vec![
                super::Plan {
                    step: super::cargo_step("build-instr-stage", &[], None),
                    kind: super::Kind::Beside,
                },
                super::Plan {
                    step: super::cargo_step("instr", &[], None),
                    kind: super::Kind::Run,
                },
            ];
            let mut out = Vec::new();
            let green = super::drive::drive(plans, &mut runner, &mut out).unwrap();
            assert_eq!(green, build_passes);
            let log = runner.log.lock().map_or_default(|l| l.clone());
            let ended = log.iter().position(|l| l == "end build-instr-stage");
            let ran = log.iter().position(|l| l == "run instr");
            assert!(ended.is_some(), "{log:?}");
            if build_passes {
                assert!(ran > ended, "{log:?}");
            } else {
                assert_eq!(ran, None, "{log:?}");
                let text = String::from_utf8(out).unwrap();
                assert!(text.contains("step instr: not run"), "{text}");
            }
        }
    }

    #[derive(Clone)]
    struct ReadingOrder {
        state: Arc<std::sync::Mutex<ReadingState>>,
        changed: Arc<std::sync::Condvar>,
        failing: Option<&'static str>,
    }

    struct ReadingState {
        log: Vec<String>,
        open: bool,
    }

    impl ReadingOrder {
        fn new(failing: Option<&'static str>) -> Self {
            Self {
                state: Arc::new(std::sync::Mutex::new(ReadingState {
                    log: Vec::new(),
                    open: false,
                })),
                changed: Arc::new(std::sync::Condvar::new()),
                failing,
            }
        }

        fn push(&self, line: String) -> Result<(), String> {
            let mut state = self.state.lock().map_err(|e| e.to_string())?;
            state.log.push(line);
            drop(state);
            self.changed.notify_all();
            Ok(())
        }

        #[expect(
            clippy::significant_drop_tightening,
            reason = "the guard is handed to the condvar and released there"
        )]
        fn wait_open(&self) -> Result<(), String> {
            let state = self.state.lock().map_err(|e| e.to_string())?;
            let (state, timeout) = self
                .changed
                .wait_timeout_while(state, std::time::Duration::from_secs(10), |state| {
                    !state.open
                })
                .map_err(|e| e.to_string())?;
            drop(state);
            if timeout.timed_out() {
                return Err("the beside step was not released".to_owned());
            }
            Ok(())
        }

        #[expect(
            clippy::significant_drop_tightening,
            reason = "the guard is handed to the condvar and released there"
        )]
        fn wait_started(&self, names: &[&str]) -> Result<Vec<String>, String> {
            let state = self.state.lock().map_err(|e| e.to_string())?;
            let (state, timeout) = self
                .changed
                .wait_timeout_while(state, std::time::Duration::from_secs(10), |state| {
                    names.iter().any(|name| {
                        !state
                            .log
                            .iter()
                            .any(|line| line == &format!("start {name}"))
                    })
                })
                .map_err(|e| e.to_string())?;
            let log = state.log.clone();
            drop(state);
            if timeout.timed_out() {
                return Err(format!("the beside steps did not start: {log:?}"));
            }
            Ok(log)
        }

        fn release(&self) -> Result<(), String> {
            let mut state = self.state.lock().map_err(|e| e.to_string())?;
            state.open = true;
            drop(state);
            self.changed.notify_all();
            Ok(())
        }
    }

    impl super::Runner for ReadingOrder {
        fn changed(&mut self, _base: &str) -> Result<Vec<std::path::PathBuf>, String> {
            Ok(Vec::new())
        }
        fn graph(&mut self) -> Result<super::WorkspaceGraph, String> {
            Ok(super::WorkspaceGraph { crates: Vec::new() })
        }
        fn read_file(&mut self, _relative: &str) -> Result<Option<String>, String> {
            Ok(None)
        }
        fn tool_version(&mut self, _tool: &str) -> Option<String> {
            None
        }
        fn run(&mut self, step: &super::Step) -> Result<bool, String> {
            self.push(format!("run {}", step.name))?;
            Ok(self.failing != Some(step.name))
        }
        fn detached(&self) -> super::DetachedRun {
            let runner = self.clone();
            Arc::new(move |step| {
                runner.push(format!("start {}", step.name))?;
                runner.wait_open()?;
                runner.push(format!("end {}", step.name))?;
                Ok(runner.failing != Some(step.name))
            })
        }
    }

    /// `demo-m5` reads the two beside evidence steps: it waits for both started ones to end before
    /// its clock starts, so neither can still be running when it reads their artifacts, and a
    /// failed one leaves it not run (#5757).
    #[test]
    fn a_chain_step_waits_for_every_beside_step_it_reads() -> Result<(), String> {
        for failing in [None, Some("test-two-process"), Some("test-text-latency")] {
            let runner = ReadingOrder::new(failing);
            let plans = vec![
                super::Plan {
                    step: super::cargo_step("test-two-process", &[], None),
                    kind: super::Kind::Beside,
                },
                super::Plan {
                    step: super::cargo_step("test-text-latency", &[], None),
                    kind: super::Kind::Beside,
                },
                super::Plan {
                    step: super::cargo_step("demo-m5", &[], None),
                    kind: super::Kind::Run,
                },
            ];
            let (send, receive) = std::sync::mpsc::channel();
            let mut worker = runner.clone();
            std::thread::spawn(move || {
                let mut out = Vec::new();
                let green = super::drive::drive(plans, &mut worker, &mut out);
                drop(send.send((
                    green,
                    worker.state.lock().map_or_default(|s| s.log.clone()),
                    out,
                )));
            });
            let started = runner.wait_started(&["test-two-process", "test-text-latency"]);
            drop(runner.release());
            let started = started?;
            let (green, log, out) = receive
                .recv_timeout(std::time::Duration::from_secs(20))
                .map_err(|e| format!("the driver did not finish: {e}"))?;
            if started.iter().any(|line| line == "run demo-m5") {
                return Err(format!("{failing:?}: {started:?}"));
            }
            let run = log.iter().position(|line| line == "run demo-m5");
            if run.is_some() != failing.is_none() {
                return Err(format!("{failing:?}: {log:?}"));
            }
            for name in ["test-two-process", "test-text-latency"] {
                let ended = log
                    .iter()
                    .position(|line| *line == format!("end {name}"))
                    .ok_or_else(|| format!("{failing:?}: no end {name}: {log:?}"))?;
                if run.is_some_and(|run| ended >= run) {
                    return Err(format!("{failing:?}: {log:?}"));
                }
            }
            if green != Ok(failing.is_none()) {
                return Err(format!("{failing:?}: {log:?}"));
            }
            if failing.is_some() {
                let text = String::from_utf8(out).map_err(|e| e.to_string())?;
                if !text.contains("step demo-m5: not run") {
                    return Err(text);
                }
            }
        }
        Ok(())
    }

    /// #4991 round 5: a step waits for its own build, never for another detached step planned
    /// before it. With `deny` detached ahead of `build-mid-size-pins`, the pins step starts only
    /// once its build has ended, on its own thread and in the chain alike (the lookup must match
    /// both the build's kind and its name).
    #[test]
    fn a_step_waits_for_its_own_build_not_an_earlier_detached_step() {
        for kind in [super::Kind::Beside, super::Kind::Run] {
            let shown = if matches!(kind, super::Kind::Run) {
                "run"
            } else {
                "start"
            };
            let mut runner = Ordered {
                log: Arc::new(std::sync::Mutex::new(Vec::new())),
                build_passes: true,
            };
            let plans = vec![
                super::Plan {
                    step: super::cargo_step("deny", &[], None),
                    kind: super::Kind::Detached,
                },
                super::Plan {
                    step: super::cargo_step("build-mid-size-pins", &[], None),
                    kind: super::Kind::Detached,
                },
                super::Plan {
                    step: super::cargo_step("test-mid-size-pins", &[], None),
                    kind,
                },
            ];
            let mut out = Vec::new();
            let green = super::drive::drive(plans, &mut runner, &mut out).unwrap();
            assert!(green, "{shown}");
            let log = runner.log.lock().map_or_default(|l| l.clone());
            let ended = log.iter().position(|l| l == "end build-mid-size-pins");
            let started = log
                .iter()
                .position(|l| *l == format!("{shown} test-mid-size-pins"));
            assert!(ended.is_some() && started > ended, "{shown}: {log:?}");
        }
    }

    /// A chain step whose build comes later in the plan, so it has not started when the chain
    /// reaches the step, runs without waiting: the wait is only for a build already started, so
    /// the driver never waits on a flag no thread will set.
    #[test]
    fn a_step_never_waits_for_a_build_that_has_not_started() {
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut runner = Ordered {
                log: Arc::new(std::sync::Mutex::new(Vec::new())),
                build_passes: true,
            };
            let plans = vec![
                super::Plan {
                    step: super::cargo_step("instr", &[], None),
                    kind: super::Kind::Run,
                },
                super::Plan {
                    step: super::cargo_step("build-instr-stage", &[], None),
                    kind: super::Kind::Beside,
                },
            ];
            let mut out = Vec::new();
            let green = super::drive::drive(plans, &mut runner, &mut out);
            drop(send.send((green, runner.log.lock().map_or_default(|l| l.clone()))));
        });
        let (green, log) = receive
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("the driver waited on a build that never started");
        assert_eq!(green, Ok(true));
        assert_eq!(
            log.first().map(String::as_str),
            Some("run instr"),
            "{log:?}"
        );
    }

    /// The ignored batch steps take the `test` step's selection; a plan whose `test` step is not
    /// `nextest run` has none to share and is refused.
    #[test]
    fn shared_selection_is_the_nextest_run_selection() {
        let step = |args: &[&str]| super::cargo_step("test", args, None);
        assert_eq!(
            super::plan_batch::shared_selection(&[step(&["nextest", "run", "--workspace"])]),
            Ok(vec!["--workspace".to_owned()])
        );
        // The batch runs nextest under the `pr` profile with one retry (#5615); the ignored steps
        // pass the selection to `cargo test`, which has neither option.
        let batch = [
            "nextest",
            "run",
            "--workspace",
            "--locked",
            "--profile",
            "pr",
            "--no-fail-fast",
            "--retries",
            "1",
        ];
        assert_eq!(
            super::plan_batch::shared_selection(&[step(&batch)]),
            Ok(vec!["--workspace".to_owned(), "--locked".to_owned()])
        );
        for args in [
            &["nextest", "list", "--workspace"][..],
            &["cargo", "run", "--workspace"][..],
            &["nextest"][..],
        ] {
            let refused = super::plan_batch::shared_selection(&[step(args)]);
            assert!(
                matches!(refused, Err(ref e) if e.contains("no `nextest run` test step")),
                "{args:?}: {refused:?}"
            );
        }
        let none = super::plan_batch::shared_selection(&[]);
        assert!(
            matches!(none, Err(ref e) if e.contains("no `nextest run` test step")),
            "{none:?}"
        );
    }

    /// A partial run prints `selected=` and ends past its `check-result:` line, so neither the
    /// `check-result: ok=` readers nor `merge::is_green` take it for a full green gate.
    #[test]
    fn a_partial_run_never_reads_as_a_full_green_gate() {
        let (plans, partial) = only("fmt").apply(sample_plans()).unwrap();
        let mut out = Vec::new();
        assert!(
            super::drive_selected(
                plans,
                partial.as_ref(),
                super::Progress::Quiet,
                &mut NoPins,
                &mut out
            )
            .unwrap()
        );
        let partial = String::from_utf8(out).unwrap();
        assert!(
            partial.contains(
                "check-result: selected=1 ok=1 failed=0 not_run=0 held=0\n\
                 partial: 1 of 8 planned steps ran"
            ),
            "{partial}"
        );
        assert!(!partial.contains("check-result: ok="), "{partial}");
        assert!(!crate::merge::is_green(0, &partial), "{partial}");
        let mut out = Vec::new();
        assert!(super::drive(sample_plans(), &mut NoPins, &mut out).unwrap());
        let full = String::from_utf8(out).unwrap();
        assert!(crate::merge::is_green(0, &full), "{full}");
    }

    #[test]
    fn a_skip_line_never_counts_as_not_run() {
        let plans = vec![
            super::skipped("x", "needs : not run : FAIL : ERROR in its reason"),
            super::Plan {
                step: super::cargo_step("test", &[], None),
                kind: super::Kind::Run,
            },
        ];
        let mut out = Vec::new();
        assert!(super::drive(plans, &mut NoPins, &mut out).unwrap());
        let output = String::from_utf8(out).unwrap();
        assert!(
            output.contains("check-result: ok=2 failed=0 not_run=0"),
            "{output}"
        );
    }

    #[test]
    fn classify_counts_skipped_as_ok() {
        assert_eq!(
            super::classify("step instr: skipped: needs Linux"),
            super::LineKind::Ok
        );
        assert_eq!(
            super::classify("step test: not run"),
            super::LineKind::NotRun
        );
        // The native SIMD step's timed not-run line carries a reason, not the bare marker.
        assert_eq!(
            super::classify("step simd-x86 native: not run (remote unavailable; 0.1s)"),
            super::LineKind::NotRun
        );
        assert_eq!(
            super::classify("step test: FAIL tool missing"),
            super::LineKind::Failed
        );
        assert_eq!(
            super::classify("step test: ERROR step panicked"),
            super::LineKind::Failed
        );
    }

    #[test]
    fn full_fuzz_dispatch_refuses_missing_inventory() {
        let root = crate::tempdir::TempDir::with_prefix("xtask-fuzz").unwrap();
        // A command reporting success cannot stand in for actual smoke dispatch.
        let step = super::Step {
            name: "fuzz-all",
            args: vec!["-c".to_owned(), "exit 0".to_owned()],
            target: None,
            rustdocflags: false,
            program: Some("/bin/sh"),
        };
        assert!(
            super::run_step(root.path(), &step, &mut Vec::new())
                .unwrap_err()
                .contains("fuzz/inventory")
        );
    }

    #[cfg(unix)]
    fn sh_step(script: &str) -> super::Step {
        super::Step {
            name: "notices",
            args: vec!["-c".to_owned(), script.to_owned()],
            target: None,
            rustdocflags: false,
            program: Some("/bin/sh"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn step_failures_print_status_and_forward_stderr() {
        let cases = [
            ("exit 23", "exit status: 23", "stderr tail: <empty>"),
            (
                "printf 'cannot acquire build lock' >&2; exit 73",
                "exit status: 73",
                "stderr tail:\ncannot acquire build lock",
            ),
            ("kill -TERM $$", "signal: 15", "stderr tail: <empty>"),
        ];
        for (script, status, stderr) in cases {
            let step = sh_step(script);
            let mut output = Vec::new();
            assert!(!super::run_step(std::path::Path::new("."), &step, &mut output).unwrap());
            let text = String::from_utf8_lossy(&output);
            assert!(text.contains("step notices:"), "{text}");
            assert!(text.contains(status), "{text}");
            assert!(text.contains(stderr), "{text}");
            if script.starts_with("printf") {
                assert!(
                    text.starts_with("cannot acquire build lock\nstep notices:"),
                    "{text}"
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn step_failure_tail_is_bounded() {
        let step = sh_step(&format!(
            "printf '%s' '{}lock failure' >&2; exit 1",
            "x".repeat(9000)
        ));
        let mut output = Vec::new();
        assert!(!super::run_step(std::path::Path::new("."), &step, &mut output).unwrap());
        let text = String::from_utf8_lossy(&output);
        let (_, tail) = text.split_once("stderr tail:\n").unwrap();
        assert_eq!(tail.len(), 2049); // 2 KiB plus the diagnostic's final newline.
        assert!(tail.ends_with("lock failure\n"));
    }

    #[cfg(unix)]
    #[test]
    fn step_spawn_error_leaves_the_label_to_the_summary() {
        let mut step = sh_step("");
        step.program = Some("./missing-step-program");
        let error = super::run_step(std::path::Path::new("."), &step, &mut Vec::new()).unwrap_err();
        assert!(
            error.starts_with("./missing-step-program: cannot spawn:"),
            "{error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn step_success_forwards_stderr_without_diagnostics() {
        let step = sh_step("printf 'success warning' >&2");
        let mut output = Vec::new();
        assert!(super::run_step(std::path::Path::new("."), &step, &mut output).unwrap());
        assert_eq!(output, b"success warning");
    }

    /// A scratch root holding `experiments/<name>` with a dependency-free crate and `lock`.
    fn experiment_root(name: &str, lock: &str) -> Result<crate::tempdir::TempDir, String> {
        let root =
            crate::tempdir::TempDir::with_prefix("xtask-experiments").map_err(|e| e.to_string())?;
        let dir = root.path().join("experiments").join(name);
        std::fs::create_dir_all(dir.join("src")).map_err(|e| e.to_string())?;
        for (file, body) in [
            (
                "Cargo.toml",
                "[package]\nname = \"stale\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
            ),
            ("src/main.rs", "fn main() {}\n"),
            ("Cargo.lock", lock),
        ] {
            std::io::Write::write_all(
                &mut std::fs::File::create(dir.join(file)).map_err(|e| e.to_string())?,
                body.as_bytes(),
            )
            .map_err(|e| e.to_string())?;
        }
        Ok(root)
    }

    fn run_experiment(root: &std::path::Path, name: &str) -> Result<(bool, String), String> {
        // Fixtures with the same package identity must not share Cargo fingerprints.
        let scratch = std::path::absolute(root).map_err(|e| e.to_string())?;
        let step = super::plan_pr::bind_experiment_target(
            &super::experiment_step(name).ok_or("no experiments step")?,
            &scratch,
        )?;
        let mut diagnostics = Vec::new();
        let passed = super::run_step(root, &step, &mut diagnostics)?;
        Ok((
            passed,
            String::from_utf8(diagnostics).map_err(|e| e.to_string())?,
        ))
    }

    #[test]
    fn a_stale_experiment_lock_fails_the_step_instead_of_being_rewritten() -> Result<(), String> {
        let fresh = "version = 4\n\n[[package]]\nname = \"stale\"\nversion = \"0.1.0\"\n";
        // Control: a current lock builds.
        let root = experiment_root("stale", fresh)?;
        let (passed, output) = run_experiment(root.path(), "stale")?;
        if !passed {
            return Err(format!("current lock failed: {output}"));
        }
        // A lock that no longer matches the manifest fails, names the crate and is left alone.
        let stale = "version = 4\n";
        let root = experiment_root("stale", stale)?;
        let (passed, output) = run_experiment(root.path(), "stale")?;
        if passed || !output.contains("step experiments stale:") {
            return Err(format!(
                "stale lock passed or is unnamed: {passed} {output}"
            ));
        }
        let after = std::fs::read_to_string(root.path().join("experiments/stale/Cargo.lock"))
            .map_err(|e| e.to_string())?;
        if after != stale {
            return Err(format!("lock was rewritten: {after}"));
        }
        Ok(())
    }

    #[test]
    fn a_broken_test_module_fails_the_experiment_step() -> Result<(), String> {
        let fresh = "version = 4\n\n[[package]]\nname = \"stale\"\nversion = \"0.1.0\"\n";
        let root = experiment_root("stale", fresh)?;
        std::io::Write::write_all(
            &mut std::fs::File::create(root.path().join("experiments/stale/src/main.rs"))
                .map_err(|e| e.to_string())?,
            b"fn main() {}\n#[cfg(test)]\nmod tests {\n    fn broken() -> u8 { \"no\" }\n}\n",
        )
        .map_err(|e| e.to_string())?;
        let (passed, output) = run_experiment(root.path(), "stale")?;
        if passed {
            return Err(format!("broken test module passed: {output}"));
        }
        Ok(())
    }

    #[test]
    fn broken_live_experiment_manifest_fails_the_step_by_name() -> Result<(), String> {
        let root =
            crate::tempdir::TempDir::with_prefix("xtask-experiments").map_err(|e| e.to_string())?;
        let dir = root.path().join("experiments/broken");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        std::io::Write::write_all(
            &mut std::fs::File::create(dir.join("Cargo.toml")).map_err(|e| e.to_string())?,
            b"[package]\nname = \n",
        )
        .map_err(|e| e.to_string())?;
        let mut diagnostics = Vec::new();
        let passed = super::run_step(
            root.path(),
            &super::experiment_step("broken").ok_or("no experiments step")?,
            &mut diagnostics,
        )?;
        let output = String::from_utf8(diagnostics).map_err(|e| e.to_string())?;
        if passed {
            return Err(format!("broken manifest passed: {output}"));
        }
        // The failing crate names itself, so a batch log points at the folder to fix.
        if !output.contains("step experiments broken:") {
            return Err(format!("no named failure: {output}"));
        }
        Ok(())
    }

    #[test]
    fn toolchain_name_matches_with_or_without_the_host_triple() {
        assert!(toolchain_matches(
            "nightly-2026-10-13",
            "nightly-2026-10-13"
        ));
        assert!(toolchain_matches(
            "nightly-2026-10-13-x86_64-unknown-linux-gnu",
            "nightly-2026-10-13"
        ));
        // A longer date is another toolchain, not a triple.
        assert!(!toolchain_matches(
            "nightly-2026-10-130-x86_64-unknown-linux-gnu",
            "nightly-2026-10-13"
        ));
        assert!(!toolchain_matches("stable-x86_64", "nightly-2026-10-13"));
        assert!(!toolchain_matches("nightly", "nightly-2026-10-13"));
    }

    /// Minimal `BatchRunner` recording serial and detached steps for table-walk and refusal tests.
    /// The split tests (`check/split.rs`) plan and run shards with it too.
    pub(super) struct TableBatchFake {
        local: Option<std::path::PathBuf>,
        pub(super) state: Option<Arc<std::sync::Mutex<Option<String>>>>,
        marks: Arc<std::sync::Mutex<Vec<String>>>,
        records: std::sync::atomic::AtomicUsize,
        fail_write: bool,
        changed: Vec<std::path::PathBuf>,
        pub(super) has_unsafe: bool,
        pub(super) dirty: bool,
        ran: Arc<std::sync::Mutex<Vec<super::Step>>>,
        detached: Arc<std::sync::Mutex<Vec<super::Step>>>,
        fuzz_override: Option<Vec<super::Step>>,
        /// Files `read_file` returns before its built-in ones, by path.
        pub(super) files: std::collections::BTreeMap<String, String>,
        /// The environment `env_var` reads; never the process's own.
        pub(super) env: std::collections::BTreeMap<String, String>,
        /// The checkout root `root_dir` gives.
        pub(super) root: Option<std::path::PathBuf>,
        /// The experiment inventory.
        pub(super) experiments: Vec<crate::experiments::Experiment>,
        /// The graph `graph` gives instead of the one-crate default.
        pub(super) graph: Option<super::WorkspaceGraph>,
        /// The live experiment inventory the `check pr` planner reads.
        pub(super) inventory: Vec<crate::experiments::Experiment>,
    }

    pub(super) fn cache_runner(local: Option<&std::path::Path>) -> impl super::Runner {
        let mut runner = TableBatchFake::new(&[]);
        runner.local = local.map(std::path::Path::to_owned);
        runner
    }

    impl TableBatchFake {
        pub(super) fn new(changed: &[&str]) -> Self {
            Self {
                local: None,
                state: Some(Arc::default()),
                marks: Arc::default(),
                records: std::sync::atomic::AtomicUsize::new(0),
                fail_write: false,
                changed: changed.iter().map(std::path::PathBuf::from).collect(),
                has_unsafe: false,
                dirty: false,
                ran: Arc::new(std::sync::Mutex::new(Vec::new())),
                detached: Arc::new(std::sync::Mutex::new(Vec::new())),
                fuzz_override: None,
                files: std::collections::BTreeMap::new(),
                env: std::collections::BTreeMap::new(),
                root: None,
                experiments: Vec::new(),
                graph: None,
                inventory: Vec::new(),
            }
        }

        pub(super) fn ran(&self) -> Vec<super::Step> {
            self.ran.lock().map_or_default(|r| r.clone())
        }

        fn detached_names(&self) -> Vec<&'static str> {
            self.detached
                .lock()
                .map_or_default(|d| d.iter().map(|s| s.name).collect())
        }
    }

    impl super::Runner for TableBatchFake {
        fn fixture_cache(&self) -> Option<&std::path::Path> {
            self.local.as_deref()
        }

        fn changed(&mut self, _base: &str) -> Result<Vec<std::path::PathBuf>, String> {
            Ok(self.changed.clone())
        }
        fn experiment_inventory(&mut self) -> Result<Vec<crate::experiments::Experiment>, String> {
            Ok(self.inventory.clone())
        }
        fn graph(&mut self) -> Result<super::WorkspaceGraph, String> {
            if let Some(graph) = &self.graph {
                return Ok(graph.clone());
            }
            Ok(super::WorkspaceGraph {
                crates: vec![super::CrateNode {
                    name: "fable".to_owned(),
                    dir: "crates/fable".to_owned(),
                    deps: Vec::new(),
                    testing: false,
                    train_only: false,
                }],
            })
        }
        fn read_file(&mut self, relative: &str) -> Result<Option<String>, String> {
            if let Some(text) = self.files.get(relative) {
                return Ok(Some(text.clone()));
            }
            Ok(match relative {
                super::BATCH_STATE => match &self.state {
                    Some(state) => state.lock().map_err(|e| e.to_string())?.clone(),
                    None => None,
                },
                ".config/tools.toml" => Some(
                    "[pr]\ncargo-vet = \"0.10.3\"\ncargo-nextest = \"0.9.150\"\n\
                     [batch]\ncargo-deny = \"0.20.2\"\n\
                     [on-demand]\ncargo-mutants = \"27.1.0\"\ncargo-fuzz = \"0.13.2\"\n"
                        .to_owned(),
                ),
                ".config/nightly-toolchain" => Some("nightly-2026-10-13\n".to_owned()),
                "fuzz/Cargo.toml" if self.fuzz_override.is_some() => Some(
                    "[package]\nname = \"fable-fuzz\"\n\
                     [dependencies]\nfable = { path = \"../crates/fable\" }\n\
                     [[bin]]\nname = \"container\"\n"
                        .to_owned(),
                ),
                other
                    if std::path::Path::new(other)
                        .extension()
                        .is_some_and(|e| e == "rs")
                        && self.changed.contains(&std::path::PathBuf::from(other)) =>
                {
                    Some(String::new())
                }
                _ => None,
            })
        }
        fn tool_version(&mut self, _tool: &str) -> Option<String> {
            Some("9.9.9".to_owned())
        }
        fn run(&mut self, step: &super::Step) -> Result<bool, String> {
            self.ran
                .lock()
                .map_err(|e| e.to_string())?
                .push(step.clone());
            Ok(true)
        }
        fn detached(&self) -> super::DetachedRun {
            let ran = Arc::clone(&self.ran);
            let detached = Arc::clone(&self.detached);
            Arc::new(move |step| {
                detached
                    .lock()
                    .map_err(|e| e.to_string())?
                    .push(step.clone());
                ran.lock().map_err(|e| e.to_string())?.push(step.clone());
                Ok(true)
            })
        }
    }

    impl super::BatchRunner for TableBatchFake {
        fn has_toolchain(&mut self, _nightly: &str) -> bool {
            true
        }
        fn has_miri(&mut self, _nightly: &str) -> bool {
            true
        }
        fn has_unsafe(&mut self, _dir: &str) -> Result<bool, String> {
            Ok(self.has_unsafe)
        }
        fn dirty(&mut self) -> Result<bool, String> {
            Ok(self.dirty)
        }
        fn fuzz_steps(&mut self) -> Result<Vec<super::Step>, String> {
            Ok(self.fuzz_override.clone().unwrap_or_default())
        }
        fn record_batch(&mut self) -> Result<(), String> {
            self.records
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
        fn experiments(&mut self) -> Result<Vec<crate::experiments::Experiment>, String> {
            Ok(self.experiments.clone())
        }
        fn github_base(&mut self) -> Result<(String, String), String> {
            Err("no GitHub access in this fake".to_owned())
        }
        fn env_var(&self, name: &str) -> Option<String> {
            self.env.get(name).cloned()
        }
        fn root_dir(&self) -> Option<std::path::PathBuf> {
            self.root.clone()
        }
        fn head(&mut self) -> Result<String, String> {
            Ok("1".repeat(40))
        }
        fn batch_changes(&mut self, _base: &str) -> Result<super::BatchDiff, String> {
            Ok(super::BatchDiff {
                from: "2".repeat(40),
                changed: self.changed.clone(),
                note: None,
            })
        }
        fn state_writer(&self) -> super::StateWrite {
            let Some(state) = self.state.clone() else {
                return Arc::new(|_| Ok(()));
            };
            let marks = Arc::clone(&self.marks);
            let fail = self.fail_write;
            Arc::new(move |text| {
                let mut previous = state.lock().unwrap();
                let rows = text
                    .lines()
                    .skip(1)
                    .filter(|line| {
                        !previous
                            .as_deref()
                            .unwrap_or_default()
                            .lines()
                            .any(|l| l == *line)
                    })
                    .map(String::from)
                    .collect::<Vec<_>>();
                marks.lock().unwrap().extend(rows);
                if fail && !text.lines().any(|l| l.starts_with("start ")) {
                    return Err("injected".into());
                }
                *previous = Some(text.to_owned());
                drop(previous);
                Ok(())
            })
        }
        fn lock_state(&mut self) -> Result<super::StateLock, String> {
            Ok(Box::new(()))
        }
    }

    /// One line per executed step, for comparing what runs ran as multisets.
    fn executed(steps: &[super::Step]) -> Vec<String> {
        let mut lines: Vec<String> = steps
            .iter()
            .map(|s| {
                format!(
                    "{} | {} | {} | {:?}",
                    s.name,
                    s.target.as_deref().unwrap_or("-"),
                    s.args.join(" "),
                    s.program
                )
            })
            .collect();
        lines.sort();
        lines
    }

    /// The `step <label>: ...` labels of a run's result lines that name a step of `labels`.
    fn result_labels(text: &str, labels: &[String]) -> Vec<String> {
        text.lines()
            .filter_map(|line| line.strip_prefix("step ")?.split_once(": "))
            .map(|(label, _)| label.to_owned())
            .filter(|label| labels.contains(label))
            .collect()
    }

    /// The `batch-step:` rows a run printed.
    fn plan_rows(text: &str) -> Vec<String> {
        text.lines()
            .filter(|line| line.starts_with("batch-step: "))
            .map(str::to_owned)
            .collect()
    }

    /// #5677 C1: for 2 and 3 hosts, with and without an unsafe crate in the diff, `--sustained`
    /// and an extra remainder step no unit names, the shards' effective selections run every step
    /// of the full plan exactly once (planned skips included), and together they execute exactly
    /// the steps a single-host batch executes: no step dropped, no release build run twice.
    #[test]
    fn split_shards_run_every_batch_step_exactly_once() {
        let archived = crate::experiments::Experiment {
            name: "synthetic-remainder".to_owned(),
            live: false,
            python: false,
            sha: Some("a".repeat(40)),
            note: None,
        };
        for hosts in [2, 3] {
            for has_unsafe in [false, true] {
                for sustained in [false, true] {
                    for extra in [false, true] {
                        let case = format!(
                            "hosts={hosts} unsafe={has_unsafe} sustained={sustained} extra={extra}"
                        );
                        let fake = || {
                            let mut fake = TableBatchFake::new(&["crates/fable/src/lib.rs"]);
                            fake.has_unsafe = has_unsafe;
                            if extra {
                                fake.experiments = vec![archived.clone()];
                            }
                            fake.env
                                .insert("BURST_INSTANCE_ID".to_owned(), "i-0test".to_owned());
                            fake
                        };
                        let flag: &[&str] = if sustained { &["--sustained"] } else { &[] };
                        let with = |args: &[&str]| -> Vec<String> {
                            args.iter().chain(flag).map(|a| (*a).to_owned()).collect()
                        };

                        let mut single = fake();
                        let mut out = Vec::new();
                        assert!(
                            super::run_batch(&with(&["--base", "HEAD"]), &mut single, &mut out)
                                .unwrap(),
                            "{case}"
                        );
                        let single_text = String::from_utf8(out).unwrap();
                        let rows = plan_rows(&single_text);
                        let mut labels: Vec<String> = rows
                            .iter()
                            .filter_map(|row| row.strip_prefix("batch-step: ")?.split_once(' '))
                            .map(|(_, label)| label.to_owned())
                            .collect();
                        if extra {
                            assert!(
                                labels.contains(
                                    &"experiments-archive synthetic-remainder".to_owned()
                                ),
                                "{case}"
                            );
                        }

                        let selections = super::split::selections_for(
                            &mut fake(),
                            hosts,
                            &super::plan_batch::BatchFlags {
                                demands: if sustained {
                                    ["sustained".to_owned()].into()
                                } else {
                                    std::collections::BTreeSet::new()
                                },
                            },
                        )
                        .unwrap();
                        assert!(selections.len() >= 2, "{case}: {selections:?}");
                        assert!(selections.len() <= hosts, "{case}: {selections:?}");
                        assert_eq!(selections.first().map(|s| s.0.as_str()), Some("--except"));

                        let (mut seen, mut ran) = (Vec::new(), Vec::new());
                        let shards = selections.len();
                        for (at, (filter, names)) in selections.iter().enumerate() {
                            let mut shard = fake();
                            let k = format!("{}/{shards}", at + 1);
                            let args = with(&[
                                "--base",
                                "HEAD",
                                "--shard",
                                k.as_str(),
                                filter.as_str(),
                                names.as_str(),
                            ]);
                            let mut out = Vec::new();
                            assert!(
                                super::run_batch(&args, &mut shard, &mut out).unwrap(),
                                "{case} {k}"
                            );
                            let text = String::from_utf8(out).unwrap();
                            assert_eq!(
                                plan_rows(&text),
                                rows,
                                "{case} {k}: one plan on every shard"
                            );
                            let mine = result_labels(&text, &labels);
                            for name in ["test", "test-budget", "test-lane-mock"] {
                                if labels.iter().any(|label| label == name) {
                                    assert_eq!(
                                        mine.iter().any(|label| label == name),
                                        at == 0,
                                        "{case}: {name}"
                                    );
                                }
                            }
                            assert_eq!(
                                mine.iter().any(|label| label == "build-mid-size-pins"),
                                mine.iter().any(|label| label == "test-mid-size-pins"),
                                "{case}: pins build and test must stay together"
                            );
                            if extra && at == 0 {
                                assert!(
                                    mine.contains(
                                        &"experiments-archive synthetic-remainder".to_owned()
                                    ),
                                    "{case}: a step no unit names stays on shard 1: {mine:?}"
                                );
                            }
                            seen.extend(mine);
                            ran.extend(shard.ran());
                        }
                        seen.sort();
                        labels.sort();
                        assert_eq!(seen, labels, "{case}: every step once across the shards");
                        assert_eq!(
                            executed(&ran),
                            executed(&single.ran()),
                            "{case}: the shards execute what one host executes"
                        );
                    }
                }
            }
        }
    }

    /// #5677 C3: a `--shard` run on a reused warm checkout starts a state from another commit
    /// over at its own key, names its host before the plan, and never records `last-batch` or
    /// prints `batch-green:`. Without `--shard` the same partial run still refuses that state.
    #[test]
    fn shard_run_resets_stale_state_and_prints_no_green_record() {
        let stale = format!(
            "batch-state v2 head={} base={} plan={}\nok demo-m5\nok fmt\n",
            "3".repeat(40),
            "2".repeat(40),
            "f".repeat(64)
        );
        let seeded = |host: Option<&str>| {
            let mut fake = TableBatchFake::new(&["crates/fable/src/lib.rs"]);
            if let Some(host) = host {
                fake.env
                    .insert("BURST_INSTANCE_ID".to_owned(), host.to_owned());
            }
            let state = Arc::new(std::sync::Mutex::new(Some(stale.clone())));
            fake.state = Some(Arc::clone(&state));
            (fake, state)
        };

        let (mut fake, state) = seeded(Some("i-0bbb2222"));
        let args = ["--base", "HEAD", "--shard", "2/3", "--only", "demo-m5"].map(str::to_owned);
        let mut out = Vec::new();
        assert!(super::run_batch(&args, &mut fake, &mut out).unwrap());
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        let shard_at = lines
            .iter()
            .position(|l| *l == "batch-shard: 2/3 host=i-0bbb2222")
            .unwrap_or_else(|| panic!("no batch-shard line: {text}"));
        let plan_at = lines
            .iter()
            .position(|l| l.starts_with("batch-plan: "))
            .unwrap();
        assert!(shard_at < plan_at, "{text}");
        let fields = lines
            .get(plan_at)
            .and_then(|l| l.strip_prefix("batch-plan: "))
            .and_then(|l| l.rsplit_once(" steps="))
            .map(|(fields, _)| fields.to_owned())
            .unwrap();
        assert!(
            fields.starts_with(&format!("head={} ", "1".repeat(40))),
            "{fields}"
        );
        let kept = state.lock().unwrap().clone().unwrap();
        assert_eq!(
            kept,
            format!("batch-state v2 {fields}\nok demo-m5\n"),
            "the stale state starts over at this run's key"
        );
        assert_eq!(
            fake.records.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a shard never records last-batch"
        );
        assert!(!text.contains("batch-green:"), "{text}");
        assert_eq!(
            fake.ran().iter().map(|s| s.name).collect::<Vec<_>>(),
            ["demo-m5"]
        );

        // An --only run starts the stale state over too; only a --from resume refuses it.
        let (mut plain, state) = seeded(None);
        let args = ["--base", "HEAD", "--only", "demo-m5"].map(str::to_owned);
        super::run_batch(&args, &mut plain, &mut Vec::new()).unwrap();
        assert!(
            !plain.ran().is_empty(),
            "the single step runs on a fresh state"
        );
        assert_ne!(state.lock().unwrap().clone(), Some(stale.clone()));
        let (mut resume, state) = seeded(None);
        let args = ["--base", "HEAD", "--from", "demo-m5"].map(str::to_owned);
        let error = super::run_batch(&args, &mut resume, &mut Vec::new()).unwrap_err();
        assert!(
            error.contains("adds only to the state of the same head, base and plan"),
            "{error}"
        );
        assert!(resume.ran().is_empty(), "a stale plan resumes nothing");
        assert_eq!(state.lock().unwrap().clone(), Some(stale.clone()));
    }

    #[test]
    fn batch_miri_command_disables_the_workspace_wrapper() {
        let mut batch = TableBatchFake::new(&["crates/fable/src/lib.rs"]);
        batch.has_unsafe = true;
        let args = ["--base", "HEAD", "--only", "miri fable"].map(str::to_owned);
        assert!(super::run_batch(&args, &mut batch, &mut Vec::new()).unwrap());
        let steps = batch.ran();
        let [step] = steps.as_slice() else {
            panic!("expected one step, got {steps:?}");
        };
        let command = super::step_command(std::path::Path::new("."), step, false);
        assert!(
            command.get_envs().any(|(key, value)| {
                key == "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER"
                    && value == Some(std::ffi::OsStr::new(""))
            }),
            "{command:?}"
        );
    }

    #[test]
    fn step_spec_table_walk_checks_triggered_lanes_and_ignored_batch_counts() {
        // Every row label in the catalog is unique.
        let mut seen = std::collections::BTreeSet::new();
        for spec in super::steps::specs() {
            assert!(
                seen.insert((spec.name, spec.def.target.as_deref())),
                "duplicate harbor row: {}",
                spec.name
            );
        }

        // Every detached path-triggered PR row runs detached on a scope-none diff (never held).
        let mut triggered_count = 0_usize;
        for spec in super::steps::specs() {
            if spec.def.when.is_empty()
                || spec.lane != super::steps::Lane::Detached
                || !spec.def.in_tier(crate::config::Tier::Pr)
            {
                continue;
            }
            triggered_count += 1;
            // A sample path for one of its globs that selects no crate.
            let paths = &crate::config::active().paths;
            let Some(sample) = spec
                .def
                .when
                .iter()
                .map(|glob| {
                    glob.replace("/**", "/x/main.sh")
                        .replace("**/", "")
                        .replace('*', "x")
                })
                .find(|sample| {
                    let path = std::path::Path::new(sample);
                    crate::config::any_match(&paths.unscoped, path)
                        || crate::config::any_match(&paths.scripts, path)
                })
            else {
                continue;
            };
            let mut runner = TableBatchFake::new(&[sample.as_str()]);
            let mut out = Vec::new();
            let ok = super::run_check(&[], &mut runner, &mut out).unwrap();
            let text = String::from_utf8(out).unwrap();
            assert!(ok, "{}: {text}", spec.name);
            assert!(
                text.lines().any(|l| l == "scope: none"),
                "{}: expected scope: none in {text}",
                spec.name
            );
            assert!(
                runner.detached_names().contains(&spec.name),
                "{} was not run detached on scope-none diff ({sample}): {text}",
                spec.name
            );
        }
        assert!(triggered_count > 0);

        // Derive every `-- --ignored` batch step directly from the batch plan, not a hand list.
        let mut batch = TableBatchFake::new(&["crates/fable/src/lib.rs"]);
        let mut out = Vec::new();
        let ok = super::run_batch(
            &[
                "--sustained".to_owned(),
                "--base".to_owned(),
                "HEAD".to_owned(),
            ],
            &mut batch,
            &mut out,
        )
        .unwrap();
        assert!(ok, "{}", String::from_utf8_lossy(&out));
        let ignored_steps: Vec<super::Step> = batch
            .ran()
            .into_iter()
            .filter(|step| step.args.iter().any(|a| a == "--ignored"))
            .collect();
        assert!(
            !ignored_steps.is_empty(),
            "batch plan produced no --ignored steps"
        );
        for step in &ignored_steps {
            let spec = super::steps::require(step.name).unwrap();
            assert!(
                spec.expected_passes.is_some(),
                "batch --ignored step {} has no expected_passes in StepSpec",
                step.name
            );
            assert!(
                super::counted()
                    .iter()
                    .any(|(name, count)| *name == step.name && Some(*count) == spec.expected_passes),
                "the counted table disagrees with the harbor for {}",
                step.name
            );
        }
        assert_eq!(super::counted().len(), ignored_steps.len());
    }

    #[test]
    fn progress_lines_name_the_step_its_result_when_it_ended_and_the_head() {
        let head = "0123456789abcdef0123456789abcdef01234567";
        let line =
            |outcome| super::drive::progress_line("test-two-process", &outcome, 2105.4, head);
        for note in [None, Some("remote unavailable")] {
            assert_eq!(
                line(Ok((super::StepResult::Ok(note), 285.77))),
                format!("progress: step test-two-process: ok (285.8s) at 2105s head={head}")
            );
        }
        assert_eq!(
            line(Ok((
                super::StepResult::NotRun("remote unavailable"),
                285.77
            ))),
            format!(
                "progress: step test-two-process: not run (remote unavailable; 285.8s) at 2105s \
                 head={head}"
            )
        );
        assert_eq!(
            line(Ok((super::StepResult::Failed, 1.0))),
            format!("progress: step test-two-process: FAIL (1.0s) at 2105s head={head}")
        );
        // A multi-line message stays on one line, so a reader of whole lines sees the failure.
        assert_eq!(
            line(Err("cannot spawn\nsecond\r\nthird".to_owned())),
            format!(
                "progress: step test-two-process: ERROR cannot spawn second  third at 2105s \
                 head={head}"
            )
        );
    }

    /// A native step that could not run keeps the chain going but makes the run red: the later
    /// step still runs, the summary counts it under `not_run`, and `merge::is_green` refuses both
    /// the zero exit and the `not_run=1` summary.
    #[test]
    fn a_not_run_step_continues_and_keeps_the_gate_red() {
        struct NotRunThenOk {
            ran: Arc<std::sync::Mutex<Vec<super::Step>>>,
            later_is_setup_error: bool,
        }
        impl super::Runner for NotRunThenOk {
            fn changed(&mut self, _base: &str) -> Result<Vec<std::path::PathBuf>, String> {
                Ok(Vec::new())
            }
            fn graph(&mut self) -> Result<super::WorkspaceGraph, String> {
                Ok(super::WorkspaceGraph { crates: Vec::new() })
            }
            fn read_file(&mut self, _relative: &str) -> Result<Option<String>, String> {
                Ok(None)
            }
            fn tool_version(&mut self, _tool: &str) -> Option<String> {
                None
            }
            fn run(&mut self, step: &super::Step) -> Result<bool, String> {
                self.ran
                    .lock()
                    .map_err(|e| e.to_string())?
                    .push(step.clone());
                Ok(true)
            }
            fn run_for_gate(&mut self, step: &super::Step) -> Result<super::StepResult, String> {
                self.ran
                    .lock()
                    .map_err(|e| e.to_string())?
                    .push(step.clone());
                match step.name {
                    "simd-x86" => Ok(super::StepResult::NotRun("remote unavailable")),
                    "later" if self.later_is_setup_error => {
                        Err("later: cannot spawn: no such tool".to_owned())
                    }
                    _ => Ok(super::StepResult::Ok(None)),
                }
            }
            fn detached(&self) -> super::DetachedRun {
                Arc::new(|_| Ok(true))
            }
        }
        let plans = || {
            let mut native = super::cargo_step("simd-x86", &[], Some("native".to_owned()));
            native.name = "simd-x86";
            vec![
                super::Plan {
                    step: native,
                    kind: super::Kind::Run,
                },
                super::Plan {
                    step: super::cargo_step("later", &[], None),
                    kind: super::Kind::Run,
                },
            ]
        };
        let mut runner = NotRunThenOk {
            ran: Arc::new(std::sync::Mutex::new(Vec::new())),
            later_is_setup_error: false,
        };
        let mut out = Vec::new();
        let ok = super::drive(plans(), &mut runner, &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(!ok, "{text}");
        assert!(
            text.contains("step simd-x86 native: not run (remote unavailable; "),
            "{text}"
        );
        assert!(
            text.ends_with("check-result: ok=1 failed=0 not_run=1 held=0\n"),
            "{text}"
        );
        assert!(
            runner
                .ran
                .lock()
                .unwrap()
                .iter()
                .any(|step| step.name == "later"),
            "later did not run: {text}"
        );
        assert!(!crate::merge::is_green(1, &text), "{text}");
        assert!(!crate::merge::is_green(0, &text), "{text}");

        let mut failing = NotRunThenOk {
            ran: Arc::new(std::sync::Mutex::new(Vec::new())),
            later_is_setup_error: true,
        };
        let mut out = Vec::new();
        let error = super::drive(plans(), &mut failing, &mut out).unwrap_err();
        assert!(error.contains("cannot spawn"), "{error}");
    }

    /// Lets two stub steps prove they run at the same time: each waits until `need` have arrived.
    struct StoreRendezvous {
        need: usize,
        arrived: std::sync::Mutex<usize>,
        all_here: std::sync::Condvar,
    }

    impl StoreRendezvous {
        fn new(need: usize) -> Arc<Self> {
            Arc::new(Self {
                need,
                arrived: std::sync::Mutex::new(0),
                all_here: std::sync::Condvar::new(),
            })
        }

        #[expect(
            clippy::significant_drop_tightening,
            reason = "the guard is handed to the condvar and released there"
        )]
        fn meet(&self) -> Result<(), String> {
            let mut arrived = self.arrived.lock().map_err(|e| e.to_string())?;
            *arrived += 1;
            self.all_here.notify_all();
            let (arrived, result) = self
                .all_here
                .wait_timeout_while(arrived, std::time::Duration::from_secs(5), |n| {
                    *n < self.need
                })
                .map_err(|e| e.to_string())?;
            drop(arrived);
            if result.timed_out() {
                return Err("steps did not run at the same time".to_owned());
            }
            Ok(())
        }
    }

    /// A one-shot signal between stub steps, with the same 5 s hang guard as [`StoreRendezvous`].
    struct StoreSignal {
        raised: std::sync::Mutex<bool>,
        changed: std::sync::Condvar,
    }

    impl StoreSignal {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                raised: std::sync::Mutex::new(false),
                changed: std::sync::Condvar::new(),
            })
        }

        fn raise(&self) {
            if let Ok(mut raised) = self.raised.lock() {
                *raised = true;
            }
            self.changed.notify_all();
        }

        #[expect(
            clippy::significant_drop_tightening,
            reason = "the guard is handed to the condvar and released there"
        )]
        fn wait(&self) -> Result<(), String> {
            let raised = self.raised.lock().map_err(|e| e.to_string())?;
            let (raised, result) = self
                .changed
                .wait_timeout_while(raised, std::time::Duration::from_secs(5), |r| !*r)
                .map_err(|e| e.to_string())?;
            drop(raised);
            if result.timed_out() {
                return Err("signal never raised".to_owned());
            }
            Ok(())
        }
    }

    /// A runner for the store clippy group tests: it records steps, can meet a release-check
    /// rendezvous in `clippy-store-no-features`, count store clippy steps in flight, and fail a
    /// chosen step after an optional one-shot signal and sleep.
    #[derive(Clone)]
    struct StoreClippyFake {
        failing: Option<&'static str>,
        rendezvous: Option<Arc<StoreRendezvous>>,
        release_signal: Option<Arc<StoreSignal>>,
        conformance_signal: Option<Arc<StoreSignal>>,
        sleep_ms: u64,
        active: Arc<std::sync::atomic::AtomicUsize>,
        max_active: Arc<std::sync::atomic::AtomicUsize>,
        ran: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl StoreClippyFake {
        fn new(
            failing: Option<&'static str>,
            sleep_ms: u64,
            rendezvous: Option<Arc<StoreRendezvous>>,
            release_signal: Option<Arc<StoreSignal>>,
            conformance_signal: Option<Arc<StoreSignal>>,
        ) -> Self {
            Self {
                failing,
                rendezvous,
                release_signal,
                conformance_signal,
                sleep_ms,
                active: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                max_active: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                ran: Arc::new(std::sync::Mutex::new(Vec::new())),
            }
        }

        fn ran(&self) -> Vec<String> {
            self.ran.lock().map_or_default(|ran| ran.clone())
        }

        #[expect(
            clippy::disallowed_methods,
            reason = "a fake step stays in flight before the concurrency check reads the counter"
        )]
        fn pause(&self) {
            std::thread::sleep(std::time::Duration::from_millis(self.sleep_ms));
        }
    }

    impl super::Runner for StoreClippyFake {
        fn changed(&mut self, _base: &str) -> Result<Vec<std::path::PathBuf>, String> {
            Ok(Vec::new())
        }
        fn graph(&mut self) -> Result<super::WorkspaceGraph, String> {
            Ok(super::WorkspaceGraph { crates: Vec::new() })
        }
        fn read_file(&mut self, _relative: &str) -> Result<Option<String>, String> {
            Ok(None)
        }
        fn tool_version(&mut self, _tool: &str) -> Option<String> {
            None
        }
        fn run(&mut self, step: &super::Step) -> Result<bool, String> {
            self.ran
                .lock()
                .map_err(|e| e.to_string())?
                .push(step.name.to_owned());
            if step.name == "release-check" {
                if let Some(rendezvous) = &self.rendezvous {
                    rendezvous.meet()?;
                }
                if let Some(signal) = &self.release_signal {
                    signal.raise();
                }
            }
            Ok(self.failing != Some(step.name))
        }
        fn detached(&self) -> super::DetachedRun {
            let fake = self.clone();
            Arc::new(move |step| {
                let name = step.name;
                fake.ran
                    .lock()
                    .map_err(|e| e.to_string())?
                    .push(name.to_owned());
                let store = super::steps::is_matrix(name);
                if store {
                    let active = fake
                        .active
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                        + 1;
                    fake.max_active
                        .fetch_max(active, std::sync::atomic::Ordering::SeqCst);
                }
                if name == "clippy-sprout-no-features"
                    && let Some(rendezvous) = &fake.rendezvous
                {
                    rendezvous.meet()?;
                }
                if name == "clippy-sprout-conformance"
                    && let Some(signal) = &fake.conformance_signal
                {
                    signal.wait()?;
                }
                if fake.sleep_ms > 0 {
                    fake.pause();
                }
                if store {
                    fake.active
                        .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                }
                Ok(fake.failing != Some(name))
            })
        }
    }

    fn store_clippy_group_plans() -> Vec<super::Plan> {
        let mut plans = vec![super::Plan {
            step: super::cargo_step("clippy", &["clippy", "--workspace"], None),
            kind: super::Kind::Run,
        }];
        for step in super::plan_pr::matrix_steps_all() {
            plans.push(super::Plan {
                step,
                kind: super::Kind::Beside,
            });
        }
        plans.push(super::Plan {
            step: super::cargo_step("release-check", &["check", "--release"], None),
            kind: super::Kind::Run,
        });
        plans.push(super::Plan {
            step: super::cargo_step("test", &["nextest", "run"], None),
            kind: super::Kind::Run,
        });
        plans
    }

    #[test]
    fn store_clippy_matrix_runs_as_one_bounded_sequence_beside_release_check() {
        let names: Vec<String> = super::plan_pr::matrix_steps_all()
            .into_iter()
            .map(|step| step.name.to_owned())
            .collect();
        assert_eq!(names.len(), 9, "{names:?}");

        let rendezvous = StoreRendezvous::new(2);
        let mut runner = StoreClippyFake::new(None, 5, Some(rendezvous), None, None);
        let mut out = Vec::new();
        let green = super::drive_selected(
            store_clippy_group_plans(),
            None,
            super::Progress::Quiet,
            &mut runner,
            &mut out,
        )
        .unwrap();
        assert!(green, "{}", String::from_utf8_lossy(&out));
        assert_eq!(
            runner.max_active.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "sprout clippy steps overlapped"
        );
        let ran = runner.ran();
        let store_ran: Vec<&str> = ran
            .iter()
            .filter(|name| super::steps::is_matrix(name))
            .map(String::as_str)
            .collect();
        assert_eq!(
            store_ran,
            names.iter().map(String::as_str).collect::<Vec<_>>()
        );

        let signal = StoreSignal::new();
        let mut runner = StoreClippyFake::new(
            Some("clippy-sprout-conformance"),
            15,
            None,
            Some(Arc::clone(&signal)),
            Some(signal),
        );
        let mut out = Vec::new();
        let green = super::drive_selected(
            store_clippy_group_plans(),
            None,
            super::Progress::Quiet,
            &mut runner,
            &mut out,
        )
        .unwrap();
        assert!(!green);
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("step clippy-sprout-conformance: FAIL"),
            "{text}"
        );
        assert!(text.contains("step test: not run"), "{text}");
        assert!(!runner.ran().iter().any(|name| name == "test"));
    }

    #[test]
    fn store_clippy_target_dir_and_early_builds_selection() {
        let scratch = std::path::Path::new("/tmp/xtask-sprout-clippy-test");
        let lint = super::runner::CargoPhase::Lint(scratch)
            .scratch_dirs()
            .expect("lint scratch dirs");
        let store = super::runner::CargoPhase::StoreClippy(scratch)
            .scratch_dirs()
            .expect("sprout clippy scratch dirs");
        assert_eq!(store.0, scratch.join("matrix-target"));
        assert_eq!(store.1, scratch.join("matrix-build"));
        assert_eq!(store.2, "4");
        assert_ne!(store.0, lint.0);
        assert_ne!(store.1, lint.1);

        let store_steps = super::plan_pr::matrix_steps_all();
        assert_eq!(store_steps.len(), 9);
        for step in &store_steps {
            assert!(super::steps::is_matrix(step.name), "{}", step.name);
            let command = super::step_command(std::path::Path::new("."), step, false);
            let env = |name: &str| {
                let (_, value) = command.get_envs().find(|(key, _)| *key == name)?;
                value
            };
            let target = env("CARGO_TARGET_DIR").expect("clippy-sprout target dir");
            assert_eq!(
                std::path::Path::new(target).file_name(),
                Some(std::ffi::OsStr::new("clippy-sprout")),
                "{}: {target:?}",
                step.name
            );
            if std::env::var_os("CARGO_BUILD_JOBS").is_none() {
                assert_eq!(
                    env("CARGO_BUILD_JOBS"),
                    Some(std::ffi::OsStr::new("4")),
                    "{}",
                    step.name
                );
            }
        }

        let mut plans = vec![super::Plan {
            step: super::cargo_step("clippy", &["clippy"], None),
            kind: super::Kind::Run,
        }];
        for step in store_steps {
            plans.push(super::Plan {
                step,
                kind: super::Kind::Beside,
            });
        }
        plans.push(super::Plan {
            step: super::cargo_step("release-check", &["check", "--release"], None),
            kind: super::Kind::Run,
        });
        plans.push(super::Plan {
            step: super::cargo_step(
                super::steps::name_of(crate::config::Role::CompanionTests).unwrap(),
                &["nextest", "run"],
                None,
            ),
            kind: super::Kind::Beside,
        });
        plans.push(super::Plan {
            step: super::cargo_step("test", &["nextest", "run", "--retries", "1"], None),
            kind: super::Kind::Run,
        });
        assert_eq!(
            super::drive::EarlyBuilds::plan_shape(&plans),
            Some((0, 10, 12, 11))
        );
        plans[1].step = super::cargo_step("doc", &["doc"], None);
        assert_eq!(super::drive::EarlyBuilds::plan_shape(&plans), None);
    }

    /// #5687: in a full batch only the two pins steps, whose manifest entries set it, build with
    /// the fixed stamp commit.
    #[test]
    fn only_the_pins_steps_build_with_a_fixed_stamp_commit() {
        let mut batch = TableBatchFake::new(&["crates/fable/src/lib.rs"]);
        let mut out = Vec::new();
        let args = vec!["--base".to_owned(), "HEAD".to_owned()];
        let ok = super::run_batch(&args, &mut batch, &mut out).unwrap();
        assert!(ok, "{}", String::from_utf8_lossy(&out));
        let mut assigned = Vec::new();
        for step in &batch.ran() {
            let command = super::step_command(std::path::Path::new("."), step, false);
            for (key, value) in command.get_envs() {
                if key == "NIMBUS_BUILD_GIT" {
                    let value = value.map(|v| v.to_string_lossy().into_owned());
                    assigned.push((step.name.to_owned(), value));
                }
            }
        }
        assigned.sort();
        let stamp = Some("0000000000004600".to_owned());
        assert_eq!(
            assigned,
            [
                ("build-mid-size-pins".to_owned(), stamp.clone()),
                ("test-mid-size-pins".to_owned(), stamp),
            ]
        );
    }

    /// One line per step the batch runs, in order: `name | target | args`. Pins the batch plan so
    /// the table loop in `run_batch` changes no step, argument, target or order (#3739-F).
    fn batch_plan_lines(extra: &[&str]) -> Vec<String> {
        let mut batch = TableBatchFake::new(&["crates/fable/src/lib.rs"]);
        let mut out = Vec::new();
        let mut args: Vec<String> = extra.iter().map(|a| (*a).to_owned()).collect();
        args.extend(["--base".to_owned(), "HEAD".to_owned()]);
        let ok = super::run_batch(&args, &mut batch, &mut out).unwrap();
        assert!(ok, "{}", String::from_utf8_lossy(&out));
        // Detached steps run on their own threads and reach `ran` in any order: pin them sorted,
        // after the serial steps, which keep their plan order.
        let detached = batch.detached_names();
        let line = |s: &super::Step| {
            format!(
                "{} | {} | {} | {} | {:?}",
                s.name,
                s.target.as_deref().unwrap_or("-"),
                s.rustdocflags,
                s.args.join(" "),
                s.program
            )
        };
        let ran = batch.ran();
        let mut parallel: Vec<String> = ran
            .iter()
            .filter(|s| detached.contains(&s.name))
            .map(line)
            .collect();
        parallel.sort();
        let mut lines: Vec<String> = ran
            .iter()
            .filter(|s| !detached.contains(&s.name))
            .map(line)
            .collect();
        lines.push("-- detached, sorted --".to_owned());
        lines.extend(parallel);
        lines
    }

    #[test]
    fn batch_plan_equals_the_pinned_plan() {
        let default = batch_plan_lines(&[]).join("\n");
        let sustained = batch_plan_lines(&["--sustained"]).join("\n");
        assert_eq!(default, BATCH_PLAN_DEFAULT);
        // #4896: every selection that keeps a reader of the product build keeps that one build,
        // ahead of its readers; one that keeps no reader drops it.
        for flags in [
            ["--only", "test,demo-m2"],
            ["--only", "test"],
            ["--from", "demo-m2"],
            ["--except", "build-test-dev-node"],
        ] {
            let lines = batch_plan_lines(&flags);
            let mut names = lines
                .iter()
                .filter_map(|line| line.split_once(" | ").map(|(name, _)| name))
                .filter(|name| matches!(*name, "build-test-dev-node" | "demo-m2" | "test"));
            assert_eq!(names.next(), Some("build-test-dev-node"), "{flags:?}");
            let consumers = names.collect::<Vec<_>>();
            assert_eq!(consumers.contains(&"test"), flags[0] != "--from");
            assert_eq!(consumers.contains(&"demo-m2"), flags[1] != "test");
            assert!(!consumers.contains(&"build-test-dev-node"));
        }
        for flags in [["--only", "clippy"], ["--except", "test,demo-m2"]] {
            assert!(
                !batch_plan_lines(&flags)
                    .iter()
                    .any(|line| line.starts_with("build-test-dev-node |"))
            );
        }
        // `--sustained` adds the one `test-steady-intake-full` line, the first serial step
        // after the beside ignored-test steps, so right after `test-doctests`; every other line
        // is the default plan.
        let anchor = "test-doctests | - | ";
        let mut expected: Vec<&str> = Vec::new();
        let mut spliced = 0;
        for line in BATCH_PLAN_DEFAULT.split('\n') {
            expected.push(line);
            if line.starts_with(anchor) {
                expected.push(SUSTAINED_FULL_LINE);
                spliced += 1;
            }
        }
        assert_eq!(spliced, 1, "anchor line must appear exactly once");
        assert_eq!(sustained, expected.join("\n"));
    }

    const BATCH_PLAN_DEFAULT: &str = "\
fmt | - | false | fmt --all --check | None\n\
hygiene | taplo | false | fmt --check | Some(\"taplo\")\n\
hygiene | typos | false |  | Some(\"typos\")\n\
command-table | - | false |  | None\n\
doc-links | - | false |  | None\n\
clippy | - | false | clippy --workspace --features sprout/gcs,sprout/s3 --all-targets --locked -- -D warnings | None\n\
clippy-fuzz-libfuzzer | - | false | clippy --locked -p fable-fuzz --features libfuzzer --all-targets -- -D warnings | None\n\
release-check | - | false | check --release --workspace --features sprout/gcs,sprout/s3 --lib --bins --tests --locked | None\n\
build-test-dev-node | - | false | build --locked -p nimbus --bin serverd --message-format=json-render-diagnostics | None\n\
build-compile | - | false | clippy --workspace --locked -- -D warnings | None\n\
test-compile | fable | false | check --tests --locked -p fable | None\n\
doc | - | true | doc --workspace --features sprout/gcs,sprout/s3 --no-deps --document-private-items --locked | None\n\
test | - | false | nextest run --workspace --features sprout/gcs,sprout/s3 --locked --profile pr --no-fail-fast --retries 1 | None\n\
hosted-probe-build | - | false | check --locked --all-targets -p hearth --features hosted-probe | None\n\
clippy | train-0de638a0d27c6723 | false | clippy -p fable --all-targets --locked -- -D warnings | None\n\
release-check | train-1a12f50bc7df0f49 | false | check --release -p fable --lib --bins --tests --locked | None\n\
build-compile | fable | false | clippy --locked -p fable -- -D warnings | None\n\
doc | train-62c6e710a2ae8e4c | true | doc -p fable --no-deps --document-private-items --locked | None\n\
test | train-60d5d7ae9e4e472e | false | nextest run --profile pr -p fable --locked --retries 1 | None\n\
test-budget | - | false |  | None\n\
test-doctests | train-d6850b7815063c41 | false | test --doc -p fable --locked | None\n\
test-doctests | - | false | test --doc --workspace --features sprout/gcs,sprout/s3 --locked | None\n\
vet | - | false | vet --locked | None\n\
instr | - | false | run --locked -p ember -- instr | None\n\
demo-m2 | - | false | run --locked -p ember -- demo m2 --docs 10000 | None\n\
demo-m5 | - | false | run --locked -p ember -- demo m5 --hours 1 --seeds 200 --evidence target/xtask/batch-evidence | None\n\
fault-scan | - | false | run --locked -p ember -- fault-scan --op all --scenario all --window both --seeds 2 | None\n\
-- detached, sorted --\n\
build-instr-stage | - | false | build --release --locked -p ember --no-default-features --features instr --bin naki_dila | None\n\
build-mid-size-pins | - | false | test --profile release-test -p ivy --locked --target-dir target/mid-size-pins --test it --no-run | None\n\
clippy-sprout-conformance | - | false | clippy --locked -p sprout --lib --no-default-features --features conformance -- -D warnings | None\n\
clippy-sprout-gcs-only | - | false | clippy --locked -p sprout --lib --no-default-features --features gcs -- -D warnings | None\n\
clippy-sprout-gcs-testing | - | false | clippy --locked -p sprout --lib --no-default-features --features gcs,testing -- -D warnings | None\n\
clippy-sprout-no-features | - | false | clippy --locked -p sprout --lib --no-default-features -- -D warnings | None\n\
clippy-sprout-s3-gcs | - | false | clippy --locked -p sprout --lib --no-default-features --features s3,gcs -- -D warnings | None\n\
clippy-sprout-s3-gcs-testing | - | false | clippy --locked -p sprout --lib --no-default-features --features s3,gcs,testing -- -D warnings | None\n\
clippy-sprout-s3-only | - | false | clippy --locked -p sprout --lib --no-default-features --features s3 -- -D warnings | None\n\
clippy-sprout-s3-testing | - | false | clippy --locked -p sprout --lib --no-default-features --features s3,testing -- -D warnings | None\n\
clippy-sprout-testing-only | - | false | clippy --locked -p sprout --lib --no-default-features --features testing -- -D warnings | None\n\
deny | - | false | deny check | None\n\
test-fable-max-row | - | false | test --workspace --features sprout/gcs,sprout/s3 --locked --test it -- --ignored parcel::max_row row::max_row --test-threads=1 | None\n\
test-filter-latency | - | false | test --workspace --features sprout/gcs,sprout/s3 --locked --test it -- --ignored liseli_zorefa::batch_ --nocapture | None\n\
test-get-latency | - | false | test --workspace --features sprout/gcs,sprout/s3 --locked --test it -- --ignored get_zorefa::batch_ --nocapture | None\n\
test-lane-mock | - | false | nextest run --locked -p ember --lib --profile default --no-tests fail -E binary_id(=ember) & test(=demo::m6_spline::fera_vami::mock_zorefa_row_godi_for_kureke_before_its_fepafu) | None\n\
test-lemma-aggregate | - | false | test --workspace --features sprout/gcs,sprout/s3 --locked --test it -- --ignored lemma::journal_malola_kuzavo_full_vose v1_journal_vato::journal_vato_zezuve_dulisi --exact | None\n\
test-mid-size-pins | - | false | test --profile release-test -p ivy --locked --target-dir target/mid-size-pins --test it -- --ignored quarry::latency::mid_vigi_letobi_bavu quarry::latency::mid_vigi_sepema_lafe_fosege_full quarry::latency::fatu_letobi_lugigo --exact --nocapture | None\n\
test-nimbus-max-write | - | false | test --workspace --features sprout/gcs,sprout/s3 --locked --test it -- --ignored documents::memito_domu_tikefo_has_full_bazimu documents::max_record_mobe_vada_mize_by_get_and_probe --exact --test-threads=1 | None\n\
test-quarry-default-tail | - | false | test --workspace --features sprout/gcs,sprout/s3 --locked --test it -- --ignored quarry::gubumu_zera::fegura_letobi_rarapa_512_mib_mori --exact | None\n\
test-steady-intake | - | false | test --workspace --features sprout/gcs,sprout/s3 --locked --test it -- --ignored zitose_intake::memory zitose_intake::mock --exact --test-threads=1 | None\n\
test-text-latency | - | false | test --workspace --features sprout/gcs,sprout/s3 --locked --test it -- --ignored pomu_zorefa::batch_ --nocapture | None\n\
test-two-process | - | false | test --workspace --features sprout/gcs,sprout/s3 --locked --test it -- --ignored model_two_felulo::kupa_tenu --exact --nocapture | None";
    const SUSTAINED_FULL_LINE: &str = "test-steady-intake-full | - | false | test --workspace --features sprout/gcs,sprout/s3 --locked --test it -- --ignored zitose_intake::file zitose_intake::large:: zitose_intake_gefu:: --test-threads=1 | None";

    /// #6063: on the fixture workspace graph, for each changed-path case, the actual batch plan's
    /// `run` steps and the train plan's remainder together hold every train step, the remainder
    /// is exactly the uncovered work (with the product prebuild it reads), and it repeats no step
    /// the batch ran with the same arguments. A covered step outside the whole-workspace roles has
    /// the same arguments in the actual batch plan. The test budget is covered by the batch's
    /// workspace test step.
    #[test]
    fn train_steps_outside_the_batch_plan_are_all_named() {
        use super::{Kind, plan_batch, plan_pr, step_label};
        use crate::config::Role;
        use std::collections::BTreeSet;
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/fixture");
        let graph = super::Runner::graph(&mut super::SystemRunner { root }).unwrap();
        let base = "2".repeat(40);
        let name = |role| super::steps::name_of(role).unwrap().to_owned();
        let live = crate::experiments::Experiment {
            name: "live-probe".to_owned(),
            live: true,
            python: false,
            sha: None,
            note: None,
        };
        let cases = [
            ("crates/fable/src/lib.rs", Vec::new()),
            // The batch plan holds the train's own steps (#5765), so only a step the union
            // qualifies with other arguments, or one the batch's inventory lacks, is left over.
            ("scripts/cloud.sh", Vec::new()),
            ("THIRD_PARTY_NOTICES.md", Vec::new()),
            ("scripts/kit/check-text.py", Vec::new()),
            ("crates/ember/src/demo/m6.rs", Vec::new()),
            (
                "experiments/live-probe/src/main.rs",
                vec![
                    format!("{} live-probe", name(Role::Experiments)),
                    format!("{} live-probe", name(Role::ExperimentsTest)),
                    format!("{} live-probe", name(Role::ExperimentsTestBudget)),
                ],
            ),
        ];
        let label = |step: &super::Step| step_label(step);
        let role = |step: &super::Step| {
            let spec = super::steps::require(step.name).ok()?;
            spec.def.role
        };
        let unifiers = &crate::config::active().packages.testing_unifiers;
        for (path, want) in cases {
            let fake = || {
                let mut fake = TableBatchFake::new(&[path]);
                fake.graph = Some(graph.clone());
                fake.inventory = vec![live.clone()];
                fake.files
                    .insert("scripts/cloud.sh".to_owned(), "#!/bin/sh\n".to_owned());
                if path == "scripts/kit/check-text.py" {
                    fake.files.insert(path.to_owned(), String::new());
                }
                fake
            };
            let mut batch_runner = fake();
            let batch = plan_batch::plan_full(
                &mut batch_runner,
                Some(base.clone()),
                &plan_batch::BatchFlags::default(),
            )
            .unwrap()
            .plans;
            let rows = plan_batch::plan_steps(&batch);
            let covered: BTreeSet<String> = rows
                .iter()
                .filter(|(state, _)| *state == "run")
                .map(|(_, label)| label.clone())
                .collect();
            let mut train_runner = fake();
            let planned =
                plan_pr::train_plan(&base, &mut train_runner, &mut Vec::<u8>::new()).unwrap();
            let workspace_steps =
                plan_pr::batch_workspace_steps(&planned, &mut train_runner).unwrap();
            let mut remainder = plan_pr::steps_outside_batch(&planned, &covered, &workspace_steps);
            let train = &planned.plans;
            let kept: Vec<(String, Vec<String>)> = remainder
                .iter()
                .map(|plan| (label(&plan.step), plan.step.args.clone()))
                .collect();
            plan_pr::insert_product_build(&mut remainder);
            let mut work: Vec<String> = remainder
                .iter()
                .filter(|plan| !matches!(plan.kind, Kind::Skip(_)))
                .map(|plan| label(&plan.step))
                .collect();
            // #12: every merge gate checks advisories, so no batch covers that step.
            let advisories = name(Role::Advisories);
            assert_eq!(
                work.iter().filter(|w| **w == advisories).count(),
                1,
                "{path}: {work:?}"
            );
            work.retain(|w| *w != advisories);
            assert_eq!(work, want, "{path}");
            let ran_same = |step: &super::Step| {
                batch.iter().any(|plan| {
                    matches!(plan.kind, Kind::Run | Kind::Beside | Kind::Detached)
                        && label(&plan.step) == label(step)
                        && plan.step.args == step.args
                })
            };
            for plan in train {
                let step = &plan.step;
                let in_remainder = kept
                    .iter()
                    .any(|(l, args)| *l == label(step) && *args == step.args);
                if in_remainder {
                    // No repeat: a kept running step is not one the batch ran as it is.
                    assert!(
                        matches!(plan.kind, Kind::Skip(_)) || !ran_same(step),
                        "{path}: {} repeats a batch step",
                        label(step)
                    );
                    continue;
                }
                let covering = match role(step) {
                    Some(Role::TestBudget) => name(Role::Tests),
                    Some(Role::BuildCompile)
                        if step
                            .target
                            .as_deref()
                            .is_some_and(|t| !unifiers.iter().any(|u| u == t)) =>
                    {
                        step.name.to_owned()
                    }
                    _ => label(step),
                };
                assert!(
                    covered.contains(&covering),
                    "{path}: {} dropped without a batch run of {covering}",
                    label(step)
                );
                let workspace = matches!(
                    role(step),
                    Some(
                        Role::Lint
                            | Role::ReleaseCheck
                            | Role::Doc
                            | Role::Tests
                            | Role::Doctests
                            | Role::Simd
                            | Role::TestBudget
                            | Role::BuildCompile
                    )
                );
                if !workspace {
                    assert!(
                        ran_same(step),
                        "{path}: {} dropped with other arguments than the batch's",
                        label(step)
                    );
                }
            }
            if path == "crates/fable/src/lib.rs" {
                let mut out = Vec::new();
                assert!(
                    super::run_batch_remainder(&base, &covered, &mut train_runner, &mut out)
                        .unwrap()
                );
                // #12: the advisory check is all that is left; every merge route runs it.
                let ran: Vec<String> = train_runner.ran().iter().map(label).collect();
                assert_eq!(ran, [name(Role::Advisories)], "{ran:?}");
                let log = String::from_utf8(out).unwrap();
                assert!(!crate::merge::remainder_ran_nothing(0, &log), "{log}");
                let tests = name(Role::Tests);
                let test = &batch.iter().find(|p| p.step.name == tests).unwrap().step;
                assert!(test.args.iter().any(|a| a == "--workspace"));
                assert!(
                    test.args
                        .windows(2)
                        .any(|pair| pair == ["--profile", crate::test_budget::PROFILE])
                );
                assert!(!test.args.iter().any(|a| a == "-E" || a == "--exclude"));
                let budget = name(Role::TestBudget);
                assert!(
                    train.iter().any(|plan| plan.step.name == budget),
                    "{path}: the train plans {budget}"
                );
                assert!(
                    !kept.iter().any(|(l, _)| *l == budget),
                    "{path}: {budget} is covered"
                );
                let mut without_test = covered.clone();
                without_test.remove(&tests);
                let uncovered =
                    plan_pr::steps_outside_batch(&planned, &without_test, &workspace_steps);
                for name in [&tests, &budget] {
                    assert!(uncovered.iter().any(|p| p.step.name == name), "{name}");
                }
            }
        }
    }

    #[test]
    fn a_batch_remainder_cannot_filter_away_the_held_code_refusal() {
        let mut runner = TableBatchFake::new(&["crates/fable/README.md"]);
        let base = "2".repeat(40);
        let batch = super::plan_batch::plan_full(
            &mut runner,
            Some(base.clone()),
            &super::plan_batch::BatchFlags::default(),
        )
        .unwrap();
        let covered = super::plan_batch::plan_steps(&batch.plans)
            .into_iter()
            .filter(|(state, _)| *state == "run")
            .map(|(_, label)| label)
            .collect();
        let mut out = Vec::new();
        let green = super::run_batch_remainder(&base, &covered, &mut runner, &mut out).unwrap();
        let log = String::from_utf8(out).unwrap();
        assert!(!green, "{log}");
        assert!(
            log.contains("refused: held steps hide a code change"),
            "{log}"
        );
        let ran = runner.ran();
        assert!(ran.is_empty(), "{ran:?}");
    }
}
