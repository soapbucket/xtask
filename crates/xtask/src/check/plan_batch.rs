//! Plan builders for `check batch` and the batch runner trait.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::sync::{Arc, Mutex, PoisonError};

use std::path::PathBuf;

use super::graph::{CrateNode, WorkspaceGraph};

use super::scope::Scope;

use super::steps as spec;
use super::{Runner, Step};

use super::batch_state::{self, BATCH_STATE, Found, Key, Mark};
use super::drive::{
    Kind, Plan, Progress, cargo_step, drive_selected_with, needing, nightly_absent, required,
    skipped, stderr_line,
};
use super::plan_pr::{
    Ctx, Out, batch_train_plan, expand, insert_product_build, qualified_by_union, validate_plans,
};
use super::runner::{BATCH_EVIDENCE_DIR, Evidence, EvidenceRun, StepContext};
use super::select::{Partial, Selection, step_label};
use crate::config::{Ignored, IgnoredBuild, Role, StepDef, Tier as Gate};

/// Batch steps that must report exactly this many passed tests: the manifest's `passes`. Without
/// it a renamed test, or one that lost its `#[ignore]`, runs `0 passed` and exits 0.
#[must_use]
pub fn counted() -> Vec<(&'static str, u64)> {
    spec::counted()
}

/// What a batch diffs ([`BatchRunner::batch_changes`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatchDiff {
    /// The commit the diff is from: the merge base of the base and `HEAD`, or, in a shallow clone
    /// with no history joining them, the base commit itself. It is the `base=` of the batch state
    /// and of the `batch-green:` record, and `work.py done --to green` records green only when it
    /// is exactly the batch base, an ancestor of the head on GitHub (#4955, #4991).
    pub from: String,
    /// The paths that differ between `from` and the working tree, plus the untracked ones.
    pub changed: Vec<PathBuf>,
    /// The note printed after the `base:` line when `from` is not a proven merge base.
    pub note: Option<String>,
}

/// Replaces the whole batch state ([`BATCH_STATE`]) with the given text, from any step thread.
/// See [`BatchRunner::state_writer`].
pub type StateWrite = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

/// The exclusive lock a run holds on [`super::BATCH_LOCK`] for its whole length
/// ([`BatchRunner::lock_state`]); dropping it, as a return or a panic does, releases the lock.
pub type StateLock = Box<dyn Send>;

/// Usage text printed with every `check batch` argument error.
pub const BATCH_USAGE: &str = "usage: cargo xtask check batch [--base <rev>] [--no-test-cache] [--plan-only] [--<on-demand flag>...] [--only <step>[,<step>...] | --except <step>[,<step>...] | --from <step> [--resume <log>]] [--hosts <2|3> [--times <log>]] [--shard <k>/<n>]";

/// Where a green batch records the commit it covered, relative to the root.
pub(super) const LAST_BATCH: &str = "target/xtask/last-batch";

/// Whether `flag` (`--<word>`) is a `check batch` on-demand flag a manifest step declares.
#[must_use]
pub(super) fn demand_flag(flag: &str) -> bool {
    flag.strip_prefix("--").is_some_and(|word| {
        crate::config::active()
            .steps
            .iter()
            .any(|step| step.demand.as_deref() == Some(word))
    })
}

/// One `cargo test <selection> --locked --test it -- --ignored <filters> <tail>` batch step,
/// from its manifest `ignored` table. `shared` is the nextest step's selection
/// ([`shared_selection`]). The lane comes from the step's catalog row.
fn ignored_plan(def: &'static StepDef, shared: &[String]) -> Result<Plan, String> {
    let ignored = def.ignored.as_ref().ok_or("not an ignored-test step")?;
    let mut args: Vec<String> = vec!["test".to_owned()];
    match &ignored.build {
        IgnoredBuild::Shared(_) => args.extend(shared.iter().cloned()),
        IgnoredBuild::Release {
            package,
            profile,
            target_dir,
            ..
        } => args.extend(
            [
                "--profile",
                profile,
                "-p",
                package,
                "--locked",
                "--target-dir",
                target_dir,
            ]
            .map(str::to_owned),
        ),
    }
    args.extend(["--test", "it", "--", "--ignored"].map(str::to_owned));
    args.extend(ignored.filters.iter().cloned());
    args.extend(ignored.tail.iter().cloned());
    Ok(Plan {
        step: Step {
            name: def.name.as_str(),
            args,
            target: None,
            rustdocflags: false,
            program: None,
        },
        kind: lane_kind(&def.name)?,
    })
}

/// The `--no-run` build of the ignored step whose release build `prebuild` names: the same units,
/// so the step that follows builds nothing.
fn ignored_prebuild(prebuild: &'static StepDef) -> Result<Option<Plan>, String> {
    let config = crate::config::active();
    let Some(IgnoredBuild::Release {
        package,
        profile,
        target_dir,
        ..
    }) = config
        .steps
        .iter()
        .filter_map(|s| s.ignored.as_ref())
        .map(|i| &i.build)
        .find(|b| matches!(b, IgnoredBuild::Release { prebuild: p, .. } if *p == prebuild.name))
    else {
        return Ok(None);
    };
    let args = [
        "test",
        "--profile",
        profile,
        "-p",
        package,
        "--locked",
        "--target-dir",
        target_dir,
        "--test",
        "it",
        "--no-run",
    ]
    .map(str::to_owned)
    .to_vec();
    Ok(Some(Plan {
        step: Step {
            name: prebuild.name.as_str(),
            args,
            target: None,
            rustdocflags: false,
            program: None,
        },
        kind: lane_kind(&prebuild.name)?,
    }))
}

/// The package and feature selection of the batch nextest step: its arguments after
/// `nextest run`, so an ignored-test step that passes the same ones to `cargo test` reuses that
/// build. The run options the batch adds (`--profile` and `--retries` with their values, and
/// `--no-fail-fast`) are left out: `cargo test` reads `--profile` as a Cargo profile and has no
/// `--retries`, and each ignored step runs one test binary.
///
/// # Errors
///
/// Returns a message when the plan has no nextest step of that shape.
pub(super) fn shared_selection(steps: &[Step]) -> Result<Vec<String>, String> {
    steps
        .iter()
        .find(|s| spec::is(s.name, Role::Tests))
        .and_then(|s| match s.args.as_slice() {
            [nextest, run, rest @ ..] if nextest == "nextest" && run == "run" => {
                let mut shared = Vec::with_capacity(rest.len());
                let mut args = rest.iter();
                while let Some(arg) = args.next() {
                    if arg == "--profile" || arg == "--retries" {
                        let _value = args.next();
                    } else if arg != "--no-fail-fast" {
                        shared.push(arg.clone());
                    }
                }
                Some(shared)
            }
            _ => None,
        })
        .ok_or_else(|| "check batch: the plan has no `nextest run` test step to share".to_owned())
}

/// The driver kind for a step that runs: from its catalog lane.
fn lane_kind(name: &str) -> Result<Kind, String> {
    Ok(match spec::require(name)?.lane {
        spec::Lane::Chain => Kind::Run,
        spec::Lane::Detached => Kind::Detached,
        spec::Lane::Beside => Kind::Beside,
    })
}

/// The `fuzz-all` smoke step with its readiness rule: any `cargo-fuzz` and the nightly toolchain
/// installed, or the step is skipped with the install command (#6163). `check batch --fuzz-all`
/// and `check heavy` both call it, so the two cannot drift.
pub(super) fn fuzz_all_plan(
    runner: &mut dyn BatchRunner,
    nightly: &str,
    name: &'static str,
) -> Plan {
    let mut plan = needing(runner, cargo_step(name, &[], None));
    if matches!(plan.kind, Kind::Run) && !runner.has_toolchain(nightly) {
        plan.kind = nightly_absent(nightly, false);
    }
    plan
}

/// What the batch tier needs beyond a [`Runner`]: toolchains, unsafe crates and the diff.
pub trait BatchRunner: Runner {
    /// Whether the toolchain `nightly` is installed.
    fn has_toolchain(&mut self, nightly: &str) -> bool;
    /// Whether the miri component is installed for the toolchain `nightly`.
    fn has_miri(&mut self, nightly: &str) -> bool;
    /// Whether the crate directory `dir` can hold unsafe code: its `src/` opts into it, or its
    /// manifest does not inherit the workspace lints.
    ///
    /// # Errors
    ///
    /// Returns a message when a source file cannot be read.
    fn has_unsafe(&mut self, dir: &str) -> Result<bool, String>;
    /// Whether the working tree has uncommitted or untracked changes outside `target/`.
    ///
    /// # Errors
    ///
    /// Returns a message when git fails.
    fn dirty(&mut self) -> Result<bool, String>;
    /// The validated fuzz steps of the whole inventory, one per registered target, each with
    /// the full smoke's libFuzzer limits.
    ///
    /// # Errors
    ///
    /// Returns the inventory problem, including a registered target with no seed corpus.
    fn fuzz_steps(&mut self) -> Result<Vec<Step>, String>;
    /// Records `HEAD` as the commit the last green batch covered.
    ///
    /// # Errors
    ///
    /// Returns a message when git or the write fails.
    fn record_batch(&mut self) -> Result<(), String>;
    /// The batch base recorded upstream, read by the manifest's `repo.batch_base_cmd`:
    /// the commit and the line naming where it came from. Without a GitHub API login (a burst host
    /// has none) it fails, and `run_batch` falls back to `target/xtask/last-batch`.
    ///
    /// # Errors
    ///
    /// Returns why the base could not be read.
    fn github_base(&mut self) -> Result<(String, String), String>;
    /// The commit `HEAD` names: the one the batch tests, printed on its `batch-plan:` line.
    ///
    /// # Errors
    ///
    /// Returns a message when git fails.
    fn head(&mut self) -> Result<String, String>;
    /// What the batch diffs from `base`: the commit it diffs from, the changed paths and, when
    /// that commit is not a proven merge base, the note that says so.
    ///
    /// # Errors
    ///
    /// Returns a message when git fails.
    fn batch_changes(&mut self, base: &str) -> Result<BatchDiff, String>;
    /// Every experiment under `experiments/`, read from its README (#3103).
    ///
    /// # Errors
    ///
    /// Returns the first README the gate cannot read.
    fn experiments(&mut self) -> Result<Vec<crate::experiments::Experiment>, String>;
    /// The writer of the batch state ([`BATCH_STATE`], read back with [`Runner::read_file`]): it
    /// replaces the whole file with its text, so a reader sees the old state or the new one and
    /// never a part (#4991), and the new state is on disk before it returns. The run calls it
    /// under its lock and one call at a time, before each step runs and as it ends, from that
    /// step's thread, so a run killed at the cap keeps the results of the steps that ended.
    fn state_writer(&self) -> StateWrite;
    /// Takes the exclusive lock on [`super::BATCH_LOCK`] for the rest of the run, before it plans
    /// or writes anything, so no other run changes the state or anything else under
    /// `target/xtask` while this one runs
    /// (#4991). It never waits: while another run holds the lock it refuses at once. The lock is
    /// released when the guard drops, on return or panic, and by the system when the process ends.
    ///
    /// # Errors
    ///
    /// Returns the refusal when another run holds the lock, or a message when the lock file cannot
    /// be opened.
    fn lock_state(&mut self) -> Result<StateLock, String>;

    /// The value of the environment variable `name` when it is set and Unicode: the `--shard`
    /// host identity (`BURST_INSTANCE_ID`) and the `--hosts` burst launcher
    /// (`<PREFIX>_TRAIN_BURST`, #5677). A test runner gives its own.
    fn env_var(&self, name: &str) -> Option<String> {
        std::env::var(name).ok()
    }

    /// The checkout root, where the `--hosts` driver runs the burst launcher and writes its shard
    /// logs (#5677). `None` for a runner with no checkout, which the driver refuses.
    fn root_dir(&self) -> Option<PathBuf> {
        None
    }
}

/// The name of the lint the workspace denies. Built at run time so this file does not hold the
/// text its own scan looks for.
fn unsafe_lint() -> String {
    ["unsafe", "code"].join("_")
}

/// True when `source` opts a crate into unsafe code: an `allow` or `expect` attribute that names
/// the workspace's unsafe lint before the closing `]`. The workspace denies that lint, so the
/// compiler rejects every other use of unsafe; this is a compiler-backed rule, not a lexer. A
/// match in a comment or string is a false trigger and only runs miri needlessly.
#[must_use]
pub fn opts_into_unsafe(source: &str) -> bool {
    let lint = unsafe_lint();
    ["allow", "expect"].iter().any(|word| {
        source.match_indices(word).any(|(at, found)| {
            let rest = source.get(at + found.len()..).unwrap_or_default();
            rest.trim_start().starts_with('(')
                && rest
                    .split(']')
                    .next()
                    .is_some_and(|attribute| attribute.contains(lint.as_str()))
        })
    })
}

/// True when a crate manifest does not inherit the workspace lints, or sets the unsafe lint
/// itself, so the workspace denial may not apply.
#[must_use]
pub fn manifest_leaves_unsafe_lint(manifest: &str) -> bool {
    let Ok(table) = crate::parse_table("Cargo.toml", manifest) else {
        return true;
    };
    let lints = table.get("lints").and_then(toml::Value::as_table);
    let inherits = lints
        .and_then(|lints| lints.get("workspace"))
        .and_then(toml::Value::as_bool)
        == Some(true);
    let lint = unsafe_lint();
    !inherits || lints.is_some_and(|lints| names_lint(lints, &lint))
}

/// True when any key in the `lints` table names `lint`, at any depth.
fn names_lint(table: &toml::Table, lint: &str) -> bool {
    table.iter().any(|(key, value)| {
        key.contains(lint)
            || value
                .as_table()
                .is_some_and(|table| names_lint(table, lint))
    })
}

/// Each batch step with a release build of its own and that build's step, so a filtered batch
/// that keeps the step keeps its build ([`Selection::apply_keeping`], #4955): an ignored step and
/// its prebuild, and a run and the run prebuild it starts after.
pub(super) fn release_builds() -> Vec<(&'static str, &'static str)> {
    let config = crate::config::active();
    let mut pairs = Vec::new();
    for def in &config.steps {
        if let Some(Ignored {
            build: IgnoredBuild::Release { prebuild, .. },
            ..
        }) = &def.ignored
        {
            pairs.push((def.name.as_str(), prebuild.as_str()));
        }
        if def.role == Some(Role::Run)
            && let Some(after) = &def.after
            && spec::is(after, Role::RunPrebuild)
        {
            pairs.push((def.name.as_str(), after.as_str()));
        }
    }
    pairs
}

/// The batch steps that run from the nextest step's build (a shared ignored build). On a
/// `--hosts` shard without that step, the first of them compiles that build (#5677).
pub(super) fn shared_build_steps() -> Vec<&'static str> {
    crate::config::active()
        .steps
        .iter()
        .filter(|def| {
            def.ignored
                .as_ref()
                .is_some_and(|i| matches!(i.build, IgnoredBuild::Shared(_)))
        })
        .map(|def| def.name.as_str())
        .collect()
}

/// The fuzz step plans for the targets the batch affects (#1644). The steps come from
/// [`crate::fuzz_inventory::plan`], so the inventory is validated and a target without a seed
/// corpus fails instead of being skipped. [`crate::fuzz_inventory::select`] picks the targets
/// from the changed files: a fuzz target file selects that target, a source file named in the
/// inventory selects its targets, and an unnamed source file of a crate the fuzz manifest
/// depends on (directly or through other workspace crates) selects all of them. Each run reads
/// the committed seeds in `fuzz/corpus/<target>` and writes new inputs only to a scratch corpus.
fn fuzz_plans(
    step_name: &'static str,
    runner: &mut dyn BatchRunner,
    nightly: &str,
    changed: &[PathBuf],
    graph: &WorkspaceGraph,
) -> Result<Vec<Plan>, String> {
    let Some(manifest) = runner.read_file("fuzz/Cargo.toml")? else {
        return Ok(vec![skipped(step_name, "no fuzz targets")]);
    };
    let table: toml::Table = toml::from_str(&manifest)
        .map_err(|e| format!("fuzz/Cargo.toml: cannot read manifest: {e}"))?;
    let targets = crate::fuzz_inventory::bin_names_from_table(&table)?;
    if targets.is_empty() {
        return Ok(vec![skipped(step_name, "no fuzz targets")]);
    }
    let mut reach: Vec<String> = crate::manifest::dep_tables(&table)
        .map_err(|e| format!("fuzz/Cargo.toml: {e}"))?
        .into_iter()
        .map(|entry| entry.package.unwrap_or(entry.local))
        .filter(|name| graph.crates.iter().any(|c| &c.name == name))
        .collect();
    let mut at = 0;
    while let Some(name) = reach.get(at).cloned() {
        at += 1;
        for dep in graph
            .crates
            .iter()
            .filter(|c| c.name == name)
            .flat_map(|c| &c.deps)
        {
            if !reach.contains(dep) {
                reach.push(dep.clone());
            }
        }
    }
    let dirs: Vec<String> = graph
        .crates
        .iter()
        .filter(|c| reach.contains(&c.name))
        .map(|c| c.dir.clone())
        .collect();
    // One file per target plus `na.toml`; a file that does not exist adds no rows.
    let mut inventory = crate::fuzz_inventory::Inventory::default();
    for name in targets.iter().map(String::as_str).chain(["na"]) {
        let file = format!("fuzz/inventory/{name}.toml");
        if let Some(text) = runner.read_file(&file)? {
            inventory.absorb(crate::fuzz_inventory::parse_inventory(&file, &text)?);
        }
    }
    let chosen = crate::fuzz_inventory::select(&inventory, &targets, changed, &dirs);
    if chosen.is_empty() {
        return Ok(vec![skipped(step_name, "no fuzz target changed")]);
    }
    // A missing cargo-fuzz or nightly skips the selected targets as one step (#6163).
    let gate = needing(runner, cargo_step(step_name, &[], None));
    if !matches!(gate.kind, Kind::Run) {
        return Ok(vec![gate]);
    }
    if !runner.has_toolchain(nightly) {
        return Ok(vec![Plan {
            step: cargo_step(step_name, &[], None),
            kind: nightly_absent(nightly, false),
        }]);
    }
    // A missing seed corpus is an inventory error, the same one the full smoke reports.
    match runner.fuzz_steps() {
        Ok(steps) => Ok(steps
            .into_iter()
            .filter(|step| step.target.as_ref().is_some_and(|t| chosen.contains(t)))
            .map(|step| Plan {
                step: Step {
                    name: step_name,
                    ..step
                },
                kind: Kind::Run,
            })
            .collect()),
        Err(message) => Ok(vec![Plan {
            step: cargo_step(step_name, &[], None),
            kind: Kind::Missing(message),
        }]),
    }
}

/// Refuse only a known shortfall below the manifest's `repo.batch_memory_gib` floor. A missing
/// or unreadable `MemTotal`, or no floor, lets the batch run.
fn batch_memory_refusal(meminfo: Result<Option<String>, String>) -> Option<String> {
    let floor = crate::config::active().repo.batch_memory_gib?;
    let text = meminfo.ok()??;
    let total = text
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))?;
    let kib = total.split_whitespace().next()?.parse::<u64>().ok()?;
    let gib = kib / (1024 * 1024);
    (gib < floor).then(|| {
        format!(
            "check batch: this host has {gib} GiB of memory and the batch needs at least \
             {floor} GiB (repo.batch_memory_gib in {})",
            crate::config::FILE
        )
    })
}

/// The one seed count of a batch run: the manifest's `repo.seeds` variable, else its default.
fn parse_seeds(raw: Option<&str>) -> Result<u64, String> {
    let seeds = crate::config::active().repo.seeds.as_ref();
    let Some(raw) = raw else {
        return Ok(seeds.map_or(0, |s| s.default));
    };
    let env = seeds.map_or("seeds", |s| s.env.as_str());
    let count = raw
        .trim()
        .parse::<u64>()
        .ok()
        .filter(|count| *count > 0)
        .ok_or_else(|| format!("check batch: {env}={raw:?} is not a count"))?;
    Ok(count)
}

/// The run id of one batch invocation: its process id and start time, made once.
fn evidence_run_id() -> String {
    let start = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    format!("{}-{start}", std::process::id())
}

/// The compile boundary the runs and docs start at: the forwarded package's own lint step.
fn run_package_build(plan: &Plan) -> bool {
    let package = crate::config::active()
        .forward
        .as_ref()
        .map(|f| f.package.as_str());
    spec::is(plan.step.name, Role::BuildCompile)
        && package.is_some()
        && plan.step.target.as_deref() == package
}

/// The run that reads evidence, when the manifest declares one.
fn evidence_reader() -> Option<&'static spec::StepSpec> {
    spec::specs()
        .iter()
        .find(|s| s.role == Some(Role::Run) && !s.reads.is_empty())
}

/// Whether `name` is the evidence reader or a run that starts after it.
fn late_run(name: &str) -> bool {
    let Some(reader) = evidence_reader() else {
        return false;
    };
    let mut at = Some(name);
    while let Some(step) = at {
        if step == reader.name {
            return true;
        }
        at = spec::lookup(step).and_then(|s| s.after);
    }
    false
}

/// Start docs and the first e2e runs at the compile boundary. Keep selection, state keys and the
/// printed results in the original plan order, including on a failed run.
fn drive_batch(
    mut plans: Vec<Plan>,
    partial: Option<&Partial>,
    progress: Progress<'_>,
    runner: &mut dyn Runner,
    out: &mut dyn Write,
    cache: Option<&super::test_cache::Session>,
    context: &Arc<StepContext>,
) -> Result<bool, String> {
    let Some(build) = plans.iter().position(run_package_build) else {
        return drive_selected_with(plans, partial, progress, runner, out, cache, Some(context));
    };
    let order: BTreeMap<_, _> = plans
        .iter()
        .enumerate()
        .map(|(i, p)| (step_label(&p.step), i))
        .collect();
    order_batch(&mut plans, build)?;
    let mut report = Vec::new();
    let result = drive_selected_with(
        plans,
        partial,
        progress,
        runner,
        &mut report,
        cache,
        Some(context),
    );
    let report = String::from_utf8(report).map_err(|e| e.to_string())?;
    let mut lines: Vec<_> = report.split_inclusive('\n').collect();
    lines.sort_by_key(|line| {
        line.strip_prefix("step ")
            .and_then(|rest| rest.split_once(": "))
            .and_then(|(label, _)| order.get(label).copied())
            .unwrap_or(usize::MAX)
    });
    for line in lines {
        out.write_all(line.as_bytes()).map_err(|e| e.to_string())?;
    }
    result
}

fn order_batch(plans: &mut [Plan], build: usize) -> Result<(), String> {
    // A filter can cut a link in the run chain. Keep a broken sequence serial so two
    // remaining runs can never rebuild their shared binary concurrently.
    let runs: Vec<_> = plans
        .iter()
        .filter(|p| spec::is_run(p.step.name) && matches!(p.kind, Kind::Run))
        .map(|p| p.step.name)
        .collect();
    let contiguous = runs
        .iter()
        .zip(runs.iter().skip(1))
        .all(|(prev, next)| spec::lookup(next).and_then(|s| s.after) == Some(*prev));
    let (_, tail) = plans.split_at_mut(build + 1);
    // Never move a runnable step ahead of a missing tool that blocks it.
    let blocked = tail
        .iter()
        .position(|p| matches!(p.kind, Kind::Missing(_)))
        .unwrap_or(tail.len());
    let (ready, _) = tail.split_at_mut(blocked);
    if contiguous {
        for plan in ready.iter_mut().filter(|p| runs.contains(&p.step.name)) {
            plan.kind = lane_kind(plan.step.name)?;
        }
    }
    // Queue the evidence reader and its followers after nextest returns and the selected
    // evidence producers have started. The reader waits for their results and for the run
    // before it.
    let reads: &[&str] = evidence_reader().map_or(&[], |r| r.reads.as_slice());
    let before_reader = |p: &Plan| {
        spec::is(p.step.name, Role::Tests)
            || spec::is(p.step.name, Role::TestBudget)
            || reads.contains(&p.step.name)
    };
    let late = |p: &Plan| late_run(p.step.name);
    let has_inputs = ready.iter().any(before_reader);
    ready.sort_by_key(|p| {
        !matches!(p.kind, Kind::Beside)
            || !(spec::is_doc(p.step.name) || spec::is_run(p.step.name))
            || (has_inputs && late(p))
    });
    if let Some(last) = ready.iter().rposition(before_reader) {
        let (_, after_inputs) = ready.split_at_mut(last + 1);
        after_inputs.sort_by_key(|p| !(matches!(p.kind, Kind::Beside) && late(p)));
    }

    Ok(())
}

#[cfg(test)]
fn batch_build_plan() -> Vec<Plan> {
    let config = crate::config::active();
    let package = config
        .forward
        .as_ref()
        .map_or_else(String::new, |f| f.package.clone());
    let graph = WorkspaceGraph {
        crates: vec![CrateNode {
            dir: format!("crates/{package}"),
            name: package,
            deps: Vec::new(),
            testing: false,
            train_only: false,
        }],
    };
    // The shape the early-build tests pin: the shared steps without the companion suite.
    let mut plans: Vec<_> = super::plan_pr::steps(&Scope::All, &graph, None, false, false, true)
        .into_iter()
        .filter(|step| !spec::is(step.name, Role::CompanionTests))
        .map(|step| Plan {
            kind: if spec::is_doc(step.name) || spec::is_matrix(step.name) {
                Kind::Beside
            } else {
                Kind::Run
            },
            step,
        })
        .collect();
    let seeds = parse_seeds(None).unwrap_or_default();
    for def in &config.steps {
        match def.role {
            Some(Role::IgnoredPrebuild) => plans.extend(ignored_prebuild(def).ok().flatten()),
            Some(Role::RunPrebuild) => {
                let at = plans
                    .iter()
                    .position(|p| spec::is(p.step.name, Role::ReleaseCheck))
                    .map_or(plans.len(), |at| at + 1);
                plans.insert(
                    at,
                    Plan {
                        step: super::plan_pr::plain_step(def, seeds),
                        kind: Kind::Beside,
                    },
                );
            }
            Some(Role::Run) => plans.push(Plan {
                step: super::plan_pr::plain_step(def, seeds),
                kind: Kind::Run,
            }),
            _ => {}
        }
    }
    plans
}

#[cfg(test)]
pub(super) fn ordered_build_plan() -> Vec<Plan> {
    let mut plans = batch_build_plan();
    let build = plans.iter().position(run_package_build).unwrap();
    order_batch(&mut plans, build).unwrap();
    plans
}

/// Runs the per-merge-batch gate for the arguments after `check batch`: the train plan for the
/// diff plus the whole workspace, deny, vet and miri, printing one line per step; `--fuzz` adds the fuzz
/// steps; `--sustained` adds the slow local long-running cases. Each prints
/// `skipped: on demand` without its flag. Miri and deny start with the batch. Docs and e2e
/// can overlap ordinary test compilation. With early compilation they start after the main
/// compile finishes. Records `HEAD` in `target/xtask/last-batch` after a fully green run
/// from a proven merge base.
/// Returns true when every step passed or was skipped.
///
/// Without `--base` the base is the one on GitHub (`work.py batch-base`), else
/// `target/xtask/last-batch`; the `base:` line names which. `--only`, `--except` and `--from`
/// run part of the plan as in `check pr`, so a run cut off at the burst cap is finished at the same
/// head with `--from <step>`; a partial run never records `last-batch`. Before the steps run it
/// prints the full plan (`batch-plan:`, `batch-step:` and `batch-identity:` lines), and each step writes a
/// `progress:` line naming the head to stderr as it ends (#4955).
///
/// Before taking the batch lock, the run refuses hosts where `/proc/meminfo` reports less than
/// 96 GiB in `MemTotal`. If the total is unknown, the run proceeds. The lock keeps a second
/// run from writing anything.
///
/// Each step's status goes to [`BATCH_STATE`] as it starts and as it ends, under the
/// key of the head, the commit the diff is from and the digest of the full plan (#4991), each time
/// replacing the whole file. A run at the same key adds to that state; a full run starts any other
/// or damaged state over, and a filtered run refuses it. A green run without `--only` or
/// `--except` whose state then holds an `ok` status for every step of the full plan that runs
/// prints the one `batch-green:` record `work.py done --to green` reads, as its last line; any
/// other green run names the steps still to pass on stderr.
///
/// `--hosts <2|3>` runs the batch split across that many burst hosts and prints the one record
/// from their joined logs (`check/split.rs`, #5677). Each host runs `--shard <k>/<n>` with
/// `--only` or `--except`: it prints `batch-shard: <k>/<n> host=<id>` before `batch-plan:`,
/// starts a state at another key over, and never prints the record or writes `last-batch`.
///
/// # Errors
///
/// Returns the usage text for a bad argument, or a message when the host is below the batch
/// memory floor or a pin file, the graph, git or the output fails.
pub fn run_batch(
    args: &[String],
    runner: &mut dyn BatchRunner,
    out: &mut dyn Write,
) -> Result<bool, String> {
    let BatchArgs {
        base,
        flags,
        selection,
        resume_log,
        hosts,
        times,
        shard,
        plan_only,
    } = BatchArgs::parse(args)?;
    // The `--hosts` driver runs no step itself, so it branches before the memory floor; each
    // shard host meets the floor on its own (#5677).
    if let Some(hosts) = hosts {
        let base = base.ok_or_else(|| BATCH_USAGE.to_owned())?;
        let request = super::split::Request {
            hosts,
            base,
            flags,
            times,
        };
        return super::split::drive(&request, runner, out);
    }
    let shard_host = match shard {
        Some(shard) => Some((shard, super::split::shard_host(runner)?)),
        None => None,
    };
    // A `--plan-only` run starts nothing and writes nothing: it needs no memory, lock or clean tree.
    // SystemRunner uses root.join(relative), so this absolute path replaces the checkout root.
    if !plan_only && let Some(reason) = batch_memory_refusal(runner.read_file("/proc/meminfo")) {
        return Err(reason);
    }
    // The lock comes before anything the run writes, so a refused run changes nothing (#4991).
    let _state_lock = if plan_only {
        None
    } else {
        Some(runner.lock_state()?)
    };
    if !plan_only && runner.dirty()? {
        return Err("working tree has changes outside target/; commit or stash first".to_owned());
    }
    let seeds = parse_seeds(runner.seeds()?.as_deref())?;
    let (
        Planned {
            base,
            source,
            head,
            from,
            note: diff_note,
            plans,
        },
        originals,
    ) = build_batch(runner, base, &flags, seeds)?;
    let shallow = diff_note.is_some();
    let full = plan_steps(&plans);
    batch_state::unique_labels(&full)?;
    let key = Key::new(&head, &from, &full);
    let evidence_run = EvidenceRun {
        head: head.clone(),
        base: from,
        plan: key.plan().to_owned(),
        steps: full.len(),
        run: evidence_run_id(),
    };
    let identities = identity_lines("batch-identity", &plans, &full, &originals)?;
    let (mut plans, partial) = select_batch(&selection, plans, &originals)?;
    // An `--except` that drops every reader of the product build drops the build too.
    if matches!(selection, Selection::Except(_))
        && !plans
            .iter()
            .any(|p| super::runner::reads_test_dev_node(&p.step))
    {
        plans.retain(|p| !spec::is(p.step.name, Role::ProductBuild));
    }
    let reader = evidence_reader();
    let missing_evidence: Vec<&str> = reader
        .map_or(&[][..], |reader| reader.reads.as_slice())
        .iter()
        .copied()
        .filter(|name| {
            !plans.iter().any(|plan| {
                plan.step.name == *name
                    && matches!(plan.kind, Kind::Run | Kind::Detached | Kind::Beside)
            })
        })
        .collect();
    let reader_selected = reader.is_some_and(|reader| {
        plans
            .iter()
            .any(|plan| plan.step.name == reader.name && matches!(plan.kind, Kind::Run))
    });
    let evidence_notes: Vec<String> = match reader {
        Some(reader) if reader_selected => missing_evidence
            .iter()
            .map(|step| {
                format!(
                    "note: {} produces its own evidence: {step} not in this run",
                    reader.name
                )
            })
            .collect(),
        _ => Vec::new(),
    };
    // The plan carries the evidence arguments, so its identity names the full command; a
    // selection without both producers runs the reader on its own evidence.
    if let Some(reader) = reader.filter(|_| !missing_evidence.is_empty())
        && let Some(plan) = plans.iter_mut().find(|p| p.step.name == reader.name)
    {
        let suffix = evidence_args(reader);
        let args = &mut plan.step.args;
        let len = args
            .strip_suffix(suffix.as_slice())
            .ok_or_else(|| format!("check batch: missing {} evidence arguments", reader.name))?
            .len();
        args.truncate(len);
    }
    if plan_only {
        super::plan_only::write(&plans, &[], "batch", out)?;
        // The full plan's step and identity lines, as a run prints them before its first step.
        for line in batch_state::step_lines(&full).into_iter().chain(identities) {
            writeln!(out, "{line}").map_err(|e| e.to_string())?;
        }
        return Ok(true);
    }
    let resume_notes = match &resume_log {
        Some(path) => seed_from_log(runner, path, &key, &full)?,
        None => Vec::new(),
    };
    // A `--shard` run starts a stale state over, as a full run does: a reused warm checkout keeps
    // the state of its last batch, and the driver joins only this run's log (#5677). So does an
    // `--only` or `--except` run: it never prints a green record, so a fresh state at its own key
    // cannot certify anything, and a single-step check on a warm checkout always finds the last
    // batch's state. Only `--from`, which resumes a cut-off run, refuses another key's state.
    let refuse_other =
        partial.is_some() && shard_host.is_none() && matches!(selection, Selection::From(_));
    let state = Mutex::new(open_state(runner, &key, refuse_other)?);
    writeln!(out, "scope: all").map_err(|e| e.to_string())?;
    writeln!(out, "base: {base} ({source})").map_err(|e| e.to_string())?;
    for note in diff_note
        .iter()
        .chain(&resume_notes)
        .chain(partial.iter().flat_map(|p| &p.notes))
        .chain(&evidence_notes)
    {
        writeln!(out, "{note}").map_err(|e| e.to_string())?;
    }
    if let Some((shard, host)) = &shard_host {
        writeln!(out, "{}", super::split::shard_line(*shard, host)).map_err(|e| e.to_string())?;
    }
    for line in std::iter::once(batch_state::plan_line(&key, full.len()))
        .chain(batch_state::step_lines(&full))
        .chain(identities)
    {
        writeln!(out, "{line}").map_err(|e| e.to_string())?;
    }
    let cache = if partial.is_none() && !shallow && resume_log.is_none() && flags.demands.is_empty()
    {
        workspace_cache(runner, args, &plans, &head)
    } else {
        None
    };
    let write = runner.state_writer();
    // Each mark changes this run's copy of the state, read under the lock, and writes it whole;
    // the mutex keeps the step threads' writes in the order their marks were made.
    let record_result = |label: &str, mark: Mark| {
        let mut found = state.lock().unwrap_or_else(PoisonError::into_inner);
        found.insert(label.to_owned(), mark);
        let written = write(&batch_state::render(&key, &found));
        drop(found);
        written.map_err(|why| {
            if let Some(session) = &cache {
                session.reject_with_reason("batch state write failed");
            }
            format!(
                "{BATCH_STATE}: cannot record {} {label}: {why}",
                mark.word()
            )
        })
    };
    let context = Arc::new(StepContext {
        seeds,
        evidence: Some(Arc::new(Evidence::new(evidence_run))),
    });
    let green = drive_batch(
        plans,
        partial.as_ref(),
        Progress::Lines(stderr_line, &head, Some(&record_result)),
        runner,
        out,
        cache.as_ref(),
        &context,
    )?;
    // A partial run is never a full gate, so it never moves the recorded base. Nor does a run
    // whose diff is from a base this clone cannot prove an ancestor of `HEAD` (the shallow
    // fallback's note, #4991): only `work.py done --to green`, which checks that base on GitHub,
    // records it, so a later run here never diffs from an unproven head.
    if green && partial.is_none() && !shallow {
        runner.record_batch()?;
    }
    // A shard is one part of a split batch: only the `--hosts` driver's join prints its record.
    let recorded =
        green && shard_host.is_none() && print_record(runner, &key, &full, &selection, out)?;
    if let Some(session) = cache {
        session.finish(green, recorded);
    }
    Ok(green)
}

/// The optional plan flags of a batch run: the on-demand steps it plans. The `--hosts` driver
/// passes them to every shard.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct BatchFlags {
    pub(super) demands: BTreeSet<String>,
}

impl BatchFlags {
    /// The flags that are set, as `check batch` arguments in usage order.
    pub(super) fn args(&self) -> Vec<String> {
        self.demands
            .iter()
            .map(|word| format!("--{word}"))
            .collect()
    }
}

/// A `--shard <k>/<n>` run: part `k` of a batch the `--hosts` driver split across `n` hosts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Shard {
    pub(super) k: usize,
    pub(super) n: usize,
}

impl Shard {
    /// Reads `<k>/<n>` with `n` 2 or 3 and `k` from 1 to `n`, written with no sign or leading zero.
    ///
    /// # Errors
    ///
    /// Returns the usage error for any other text.
    pub(super) fn parse(text: &str) -> Result<Self, String> {
        let parsed = text
            .split_once('/')
            .and_then(|(k, n)| Some((k.parse::<usize>().ok()?, n.parse::<usize>().ok()?)));
        match parsed {
            Some((k, n))
                if (2..=3).contains(&n) && (1..=n).contains(&k) && text == format!("{k}/{n}") =>
            {
                Ok(Self { k, n })
            }
            _ => Err(format!(
                "--shard takes <k>/<n> with n 2 or 3 and k from 1 to n, not `{text}`\n{BATCH_USAGE}"
            )),
        }
    }
}

/// The arguments after `check batch`.
pub(super) struct BatchArgs {
    pub(super) base: Option<String>,
    pub(super) flags: BatchFlags,
    pub(super) selection: Selection,
    pub(super) resume_log: Option<String>,
    pub(super) hosts: Option<usize>,
    pub(super) times: Option<String>,
    pub(super) shard: Option<Shard>,
    /// `--plan-only`: print the plan as JSON lines and run nothing.
    pub(super) plan_only: bool,
}

impl BatchArgs {
    /// Reads the arguments and refuses the combinations a run cannot take.
    ///
    /// # Errors
    ///
    /// Returns the usage error, which `main` turns into exit 2.
    pub(super) fn parse(args: &[String]) -> Result<Self, String> {
        let mut parsed = Self {
            base: None,
            flags: BatchFlags::default(),
            selection: Selection::Every,
            resume_log: None,
            hosts: None,
            times: None,
            shard: None,
            plan_only: false,
        };
        let mut iter = args.iter();
        while let Some(arg) = iter.next() {
            match arg.as_str() {
                "--no-test-cache" => {}
                super::plan_only::FLAG => parsed.plan_only = true,
                flag if demand_flag(flag) => {
                    parsed
                        .flags
                        .demands
                        .insert(flag.trim_start_matches('-').to_owned());
                }
                "--base" => parsed.base = Some(iter.next().ok_or(BATCH_USAGE)?.clone()),
                "--only" => parsed
                    .selection
                    .add_only(iter.next().ok_or(BATCH_USAGE)?)
                    .map_err(batch_usage)?,
                "--except" => parsed
                    .selection
                    .add_except(iter.next().ok_or(BATCH_USAGE)?)
                    .map_err(batch_usage)?,
                "--from" => parsed
                    .selection
                    .set_from(iter.next().ok_or(BATCH_USAGE)?)
                    .map_err(batch_usage)?,
                "--resume" => parsed.resume_log = Some(iter.next().ok_or(BATCH_USAGE)?.clone()),
                "--hosts" => {
                    let hosts = iter.next().ok_or(BATCH_USAGE)?;
                    parsed.hosts = Some(match hosts.as_str() {
                        "2" => 2,
                        "3" => 3,
                        _ => {
                            return Err(format!(
                                "--hosts takes 2 or 3, not `{hosts}`\n{BATCH_USAGE}"
                            ));
                        }
                    });
                }
                "--times" => parsed.times = Some(iter.next().ok_or(BATCH_USAGE)?.clone()),
                "--shard" => parsed.shard = Some(Shard::parse(iter.next().ok_or(BATCH_USAGE)?)?),
                _ => return Err(BATCH_USAGE.to_owned()),
            }
        }
        if parsed.resume_log.is_some() && !matches!(parsed.selection, Selection::From(_)) {
            return Err(format!(
                "--resume needs --from <step> and cannot be combined with --only or --except\n{BATCH_USAGE}"
            ));
        }
        parsed
            .check_split()
            .map_err(|why| format!("{why}\n{BATCH_USAGE}"))?;
        Ok(parsed)
    }

    /// The `--hosts`, `--times` and `--shard` rules (#5677).
    fn check_split(&self) -> Result<(), &'static str> {
        if self.plan_only
            && (self.hosts.is_some() || self.shard.is_some() || self.resume_log.is_some())
        {
            return Err("--plan-only cannot be combined with --hosts, --shard or --resume");
        }
        if self.times.is_some() && self.hosts.is_none() {
            return Err("--times needs --hosts: it sets the step times the split is picked from");
        }
        if self.hosts.is_some() {
            if self.shard.is_some() {
                return Err(
                    "--hosts and --shard cannot be combined: the driver passes --shard to \
                            each host",
                );
            }
            if !matches!(self.selection, Selection::Every) || self.resume_log.is_some() {
                return Err(
                    "--hosts cannot be combined with --only, --except, --from or \
                            --resume: the driver picks each host's steps",
                );
            }
            if self.base.is_none() {
                return Err("--hosts needs --base <rev>, the base every host diffs from");
            }
        }
        if self.shard.is_some() {
            if matches!(self.selection, Selection::From(_)) || self.resume_log.is_some() {
                return Err("--shard cannot be combined with --from or --resume");
            }
            if matches!(self.selection, Selection::Every) {
                return Err("--shard needs --only or --except: a shard runs part of the batch");
            }
        }
        Ok(())
    }
}

/// The full batch plan and what it was planned from ([`plan_full`]).
pub(super) struct Planned {
    /// The base as given, or as read when no `--base` was given.
    pub(super) base: String,
    /// Where the base came from, printed after `base:`.
    pub(super) source: String,
    /// The commit the batch tests.
    pub(super) head: String,
    /// The commit the diff is from ([`BatchDiff::from`]).
    pub(super) from: String,
    /// The shallow-clone note, when `from` is not a proven merge base.
    pub(super) note: Option<String>,
    /// Every step of the full plan, before any selection.
    pub(super) plans: Vec<Plan>,
}

/// Plans the full batch at `HEAD` from `base` (read with [`batch_base`] when `None`) with the
/// optional `flags`: the plan `run_batch` selects from and the `--hosts` driver splits.
///
/// # Errors
///
/// Returns a message when a pin file, the graph, git or a plan check fails.
pub(super) fn plan_full(
    runner: &mut dyn BatchRunner,
    base: Option<String>,
    flags: &BatchFlags,
) -> Result<Planned, String> {
    let seeds = parse_seeds(runner.seeds()?.as_deref())?;
    build_batch(runner, base, flags, seeds).map(|(planned, _)| planned)
}

fn build_batch(
    runner: &mut dyn BatchRunner,
    base: Option<String>,
    flags: &BatchFlags,
    seeds: u64,
) -> Result<(Planned, Originals), String> {
    let config = crate::config::active();
    let (base, source) = match base {
        Some(base) => (base, "--base".to_owned()),
        None => batch_base(runner)?,
    };
    let head = runner.head()?;
    let nightly = required(runner, &config.paths.nightly)?.trim().to_owned();
    let graph = runner.graph()?;
    let BatchDiff {
        from,
        changed,
        note: diff_note,
    } = runner.batch_changes(&base)?;
    let inventory = runner.experiments()?;
    let train = batch_train_plan(&from, changed.clone(), &graph, runner, &inventory)?;
    // The SIMD plans keep their batch position, from the train's single readiness probe.
    let (mut simd, mut train): (Vec<_>, Vec<_>) = train
        .into_iter()
        .partition(|p| spec::is(p.step.name, Role::Simd));
    // Every batch runs one companion suite beside the test step (#5840); two would share its
    // target directory. When the train plans it, the train's command takes that slot, so the
    // batch still runs every train command.
    let mut companion_plan = train
        .iter()
        .position(|p| spec::is(p.step.name, Role::CompanionTests))
        .map(|at| (at, train.remove(at)));
    let ctx = Ctx {
        gate: Gate::Batch,
        scope: &Scope::All,
        graph: &graph,
        changed: &changed,
        all: false,
        merge: false,
        light: false,
        base: &base,
        heavy: None,
        retry: false,
        no_fail_fast: false,
        clippy_only: &[],
        direct: None,
        base_red: false,
        demands: &flags.demands,
        seeds,
        inventory: Some(&inventory),
        reached: None,
    };
    let expanded = expand(&ctx, runner)?;
    let so_far: Vec<Step> = expanded
        .iter()
        .filter_map(|item| match item {
            Out::Step(step) => Some(step.clone()),
            Out::Plan(_) | Out::Defer(_) => None,
        })
        .collect();
    let mut plans: Vec<Plan> = Vec::new();
    for item in expanded {
        match item {
            Out::Plan(plan) => plans.push(plan),
            Out::Step(step) => {
                let spec = spec::require(step.name)?;
                let companion = spec.role == Some(Role::CompanionTests);
                let step = match companion.then(|| companion_plan.take()).flatten() {
                    Some((_, train)) => train.step,
                    None => step,
                };
                // Every step needs its tool here as in `check pr`, so the union below combines
                // the same fail or skip for a missing one (#6163).
                let mut plan = needing(runner, step);
                if matches!(plan.kind, Kind::Run) && companion {
                    // Beside the test step, in its own target directory.
                    plan.kind = lane_kind(spec.name)?;
                } else if matches!(plan.kind, Kind::Run) && spec.role != Some(Role::Tests) {
                    plan.kind = batch_kind(spec)?;
                }
                plans.push(plan);
            }
            Out::Defer(def) if def.role == Some(Role::Simd) => {
                for mut plan in std::mem::take(&mut simd) {
                    if plan.step.target.as_deref() == Some("miri") && matches!(plan.kind, Kind::Run)
                    {
                        plan.kind = Kind::Detached;
                    }
                    plans.push(plan);
                }
            }
            Out::Defer(def) if def.role == Some(Role::ExperimentsArchive) => {
                plans.extend(experiment_plans(def.name.as_str(), &inventory));
            }
            Out::Defer(def) => {
                plans.extend(deferred(def, runner, &nightly, &changed, &graph, &so_far)?);
            }
        }
    }
    // A batch that plans no companion of its own runs the train's in the train block.
    if let Some((at, plan)) = companion_plan {
        train.insert(at, plan);
    }
    if let Some(reader) = evidence_reader()
        && let Some(plan) = plans.iter_mut().find(|p| p.step.name == reader.name)
    {
        plan.step.args.extend(evidence_args(reader));
    }
    if plans.iter().any(run_package_build) {
        for plan in plans.iter_mut().filter(|p| spec::is_doc(p.step.name)) {
            plan.kind = Kind::Beside;
        }
    }
    let originals = union(&mut plans, train)?;
    place_product_build(&mut plans);
    validate_plans(&plans)?;
    Ok((
        Planned {
            base,
            source,
            head,
            from,
            note: diff_note,
            plans,
        },
        originals,
    ))
}

/// The evidence arguments of the run that reads evidence, with the batch evidence directory.
fn evidence_args(reader: &spec::StepSpec) -> Vec<String> {
    reader
        .def
        .evidence_args
        .iter()
        .map(|arg| arg.replace("{evidence}", BATCH_EVIDENCE_DIR))
        .collect()
}

/// The original command of a step, before display qualifiers or per-run scratch paths.
#[derive(PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
struct Identity {
    name: &'static str,
    target: Option<String>,
    program: Option<&'static str>,
    args: Vec<String>,
    rustdocflags: bool,
    in_process: Option<&'static str>,
}

impl Identity {
    fn of(step: &Step) -> Result<Self, String> {
        let implementation = spec::require(step.name)?.implementation(step);
        Ok(Self {
            name: step.name,
            target: step.target.clone(),
            program: step.program,
            args: step.args.clone(),
            rustdocflags: step.rustdocflags,
            in_process: implementation.map(spec::InProcess::id),
        })
    }
}

/// Display label to original target, only for the qualified train rows.
pub(super) type Originals = BTreeMap<String, Option<String>>;

/// Adds the train plan's steps to the batch plan (#5765): a command already in the batch runs
/// once, keeping the stronger kind of the two (a missing tool wins, a skip or hold loses), and a
/// held train step is left out. A train step whose label the batch already holds with another
/// command gets a `train-<digest>` target when the union may qualify it
/// ([`qualified_by_union`]); any other such collision is refused. The train block goes right
/// before the batch's doctests, after the workspace test and the steps the manifest puts between
/// them, or at the end when the batch has no doctests step. Returns the original target of each
/// qualified label.
fn union(plans: &mut Vec<Plan>, train: Vec<Plan>) -> Result<Originals, String> {
    let mut positions: BTreeMap<Identity, usize> = BTreeMap::new();
    let mut labels = BTreeSet::new();
    let mut originals = Originals::new();
    let batch = std::mem::take(plans);
    let mut boundary = None;
    for (mut plan, added) in batch
        .into_iter()
        .map(|p| (p, false))
        .chain(train.into_iter().map(|p| (p, true)))
    {
        if added && matches!(plan.kind, Kind::Held) {
            continue;
        }
        let id = Identity::of(&plan.step)?;
        if let Some(&at) = positions.get(&id) {
            let previous = plans.get_mut(at).ok_or("invalid batch step position")?;
            if matches!(plan.kind, Kind::Missing(_))
                || matches!(previous.kind, Kind::Skip(_) | Kind::Held)
            {
                previous.kind = plan.kind;
            }
            continue;
        }
        if added {
            boundary.get_or_insert(plans.len());
            if labels.contains(&step_label(&plan.step)) {
                // Only these commands use the target solely for display. A SIMD mode or an
                // experiment name must reach the runner unchanged.
                if !qualified_by_union(id.name) {
                    return Err(format!(
                        "check batch: conflicting commands for {}",
                        step_label(&plan.step)
                    ));
                }
                let bytes = serde_json::to_vec(&id).map_err(|e| e.to_string())?;
                let digest = batch_state::sha256_hex(&bytes);
                let prefix = id
                    .target
                    .as_ref()
                    .map_or_else(String::new, |t| format!("{t} "));
                plan.step.target = Some(format!("{prefix}train-{digest:.16}"));
                originals.insert(step_label(&plan.step), id.target.clone());
            }
        }
        labels.insert(step_label(&plan.step));
        positions.insert(id, plans.len());
        plans.push(plan);
    }
    if let Some(boundary) = boundary {
        let at = plans
            .get(..boundary)
            .unwrap_or_default()
            .iter()
            .position(|p| spec::is(p.step.name, Role::Doctests))
            .unwrap_or(boundary);
        let added = plans.split_off(boundary);
        plans.splice(at..at, added);
    }
    Ok(originals)
}

/// One `<prefix>: <json>` record per step of the full plan, in plan order: its label and state,
/// then the original command ([`Identity`]). `check batch` uses the prefix `batch-identity` and
/// `check pr --plan-only` uses `pr-identity`.
pub(super) fn identity_lines(
    prefix: &str,
    plans: &[Plan],
    full: &[(&str, String)],
    originals: &Originals,
) -> Result<Vec<String>, String> {
    #[derive(serde::Serialize)]
    struct Record<'a> {
        label: &'a str,
        state: &'a str,
        #[serde(flatten)]
        command: Identity,
    }
    plans
        .iter()
        .zip(full)
        .map(|(plan, (state, label))| {
            let mut command = Identity::of(&plan.step)?;
            if let Some(target) = originals.get(label) {
                command.target.clone_from(target);
            }
            let record = Record {
                label,
                state,
                command,
            };
            serde_json::to_string(&record)
                .map(|json| format!("{prefix}: {json}"))
                .map_err(|e| e.to_string())
        })
        .collect()
}

/// Plans the product build once per batch (#4896). When a planned run reads it
/// (`product.run_readers`), it goes right after the release check and the run prebuild beside it,
/// ahead of the compile boundary, so that run can start early; otherwise it goes before the first
/// suite that reads it. A plan that already holds it is left as it is.
fn place_product_build(plans: &mut Vec<Plan>) {
    if plans
        .iter()
        .any(|p| spec::is(p.step.name, Role::ProductBuild))
    {
        return;
    }
    let run_reader = plans
        .iter()
        .any(|p| spec::is_run(p.step.name) && super::runner::reads_test_dev_node(&p.step));
    let release = plans
        .iter()
        .position(|p| spec::is(p.step.name, Role::ReleaseCheck));
    match (run_reader, release, super::plan_pr::product_build()) {
        (true, Some(release), Some(step)) => {
            let mut at = release + 1;
            while plans
                .get(at)
                .is_some_and(|p| spec::is(p.step.name, Role::RunPrebuild))
            {
                at += 1;
            }
            plans.insert(
                at,
                Plan {
                    step,
                    kind: Kind::Run,
                },
            );
        }
        _ => {
            insert_product_build(plans);
        }
    }
}

/// [`Selection::apply_keeping`] for the batch: a kept test, companion suite or reading run keeps
/// the product build it reads, and each kept test budget keeps the report producer right before it, the
/// train's qualified test step for the test budget. A request that names no workspace test step
/// keeps only the train's.
fn select_batch(
    selection: &Selection,
    plans: Vec<Plan>,
    originals: &Originals,
) -> Result<(Vec<Plan>, Option<Partial>), String> {
    let tests = spec::name_of(Role::Tests);
    let is_test = |p: &Plan| spec::is(p.step.name, Role::Tests);
    let producer = plans
        .iter()
        .find(|p| is_test(p) && originals.contains_key(&step_label(&p.step)))
        .map(|p| p.step.clone());
    let workspace_requested = match selection {
        Selection::Only(names) => names.iter().any(|name| Some(name.as_str()) == tests),
        Selection::From(name) => {
            Some(name.as_str()) == tests
                || plans
                    .iter()
                    .take_while(|p| !is_test(p))
                    .any(|p| p.step.name == name || step_label(&p.step) == *name)
        }
        Selection::Every | Selection::Except(_) => true,
    };
    let mut builds = release_builds();
    if let Some(build) = spec::name_of(Role::ProductBuild) {
        for role in [Role::Tests, Role::CompanionTests] {
            if let Some(reader) = spec::name_of(role) {
                builds.push((reader, build));
            }
        }
        for reader in crate::config::active()
            .product
            .iter()
            .flat_map(|p| &p.run_readers)
        {
            builds.push((reader.as_str(), build));
        }
    }
    let (mut plans, partial) = selection
        .apply_keeping(plans, &builds)
        .map_err(batch_usage)?;
    // The selector pairs a budget with its test by name. A budget-only request needs just the
    // train's test; an explicit test request still selects both.
    if !workspace_requested
        && plans
            .iter()
            .any(|p| spec::is(p.step.name, Role::TestBudget))
    {
        plans.retain(|p| !is_test(p) || p.step.target.is_some());
    }
    let mut previous: Option<&Step> = None;
    for plan in &plans {
        let step = &plan.step;
        let paired = match spec::lookup(step.name).and_then(|s| s.role) {
            Some(Role::TestBudget) => producer.is_some() && previous == producer.as_ref(),
            Some(Role::ExperimentsTestBudget) => previous.is_some_and(|p| {
                spec::is(p.name, Role::ExperimentsTest) && p.target == step.target
            }),
            _ => true,
        };
        if !paired {
            return Err(format!(
                "check batch: {} lost its report producer",
                step_label(step)
            ));
        }
        previous = Some(step);
    }
    Ok((plans, partial))
}

/// The test cache session for a full batch run. Cached workspace timings never feed the train's
/// live test budget, so the budget is left out; when a qualified nextest step reads the product
/// build, which a qualified step never takes from the cache, both suites run live so they share
/// the one staged build.
fn workspace_cache(
    runner: &dyn Runner,
    args: &[String],
    plans: &[Plan],
    head: &str,
) -> Option<super::test_cache::Session> {
    if plans
        .iter()
        .any(|p| p.step.target.is_some() && super::runner::reads_test_dev_node(&p.step))
    {
        return None;
    }
    let workspace: Vec<_> = plans
        .iter()
        .filter(|p| !spec::is(p.step.name, Role::TestBudget))
        .cloned()
        .collect();
    super::test_cache::Session::open(runner, args, &workspace, Some(head))
}

/// The kind of a batch step that runs: a step the PR tier shares stays on the chain (its
/// feature matrix in its group), as does a run, which the batch moves beside the chain once the
/// whole chain of runs is planned; a batch-only step takes its own lane.
fn batch_kind(spec: &spec::StepSpec) -> Result<Kind, String> {
    if spec.role == Some(Role::Run) {
        return Ok(Kind::Run);
    }
    if spec.def.in_tier(Gate::Pr) && spec.group.is_none() {
        return Ok(Kind::Run);
    }
    lane_kind(spec.name)
}

/// The plans of a step only the batch runner expands: the fuzz targets, the full fuzz smoke,
/// Miri over each changed crate that may hold unsafe code, the archived experiments, and the
/// ignored tests with their prebuilds.
fn deferred(
    def: &'static StepDef,
    runner: &mut dyn BatchRunner,
    nightly: &str,
    changed: &[PathBuf],
    graph: &WorkspaceGraph,
    so_far: &[Step],
) -> Result<Vec<Plan>, String> {
    let name = def.name.as_str();
    if def.ignored.is_some() {
        return Ok(vec![ignored_plan(def, &shared_selection(so_far)?)?]);
    }
    Ok(match def.role {
        Some(Role::IgnoredPrebuild) => ignored_prebuild(def)?.into_iter().collect(),
        Some(Role::FuzzAll) => vec![fuzz_all_plan(runner, nightly, name)],
        Some(Role::Fuzz) => fuzz_plans(name, runner, nightly, changed, graph)?,
        Some(Role::Miri) => miri_plans(name, runner, nightly, changed, graph)?,
        _ => Vec::new(),
    })
}

/// Miri over each changed crate whose sources may hold unsafe code, each in its own target.
fn miri_plans(
    name: &'static str,
    runner: &mut dyn BatchRunner,
    nightly: &str,
    changed: &[PathBuf],
    graph: &WorkspaceGraph,
) -> Result<Vec<Plan>, String> {
    let touched: Vec<&CrateNode> = graph
        .crates
        .iter()
        .filter(|c| changed.iter().any(|p| p.starts_with(&c.dir)))
        .collect();
    let toolchain = format!("+{nightly}");
    let mut plans = Vec::new();
    let mut miri_ready = None;
    for c in &touched {
        if runner.has_unsafe(&c.dir)? {
            let ready = *miri_ready
                .get_or_insert_with(|| runner.has_toolchain(nightly) && runner.has_miri(nightly));
            if !ready {
                plans.push(Plan {
                    step: cargo_step(name, &[], None),
                    kind: nightly_absent(nightly, true),
                });
                break;
            }
            // Leave cargo-miri's default target/miri to the cross-target SIMD script.
            let target = format!("target/miri-{}", c.name);
            let args = [
                toolchain.as_str(),
                "miri",
                "test",
                "-p",
                &c.name,
                "--lib",
                "--target-dir",
                &target,
            ];
            plans.push(Plan {
                step: cargo_step(name, &args, Some(c.name.clone())),
                kind: lane_kind(name)?,
            });
        }
    }
    if plans.is_empty() {
        plans.push(skipped(name, "no unsafe changed"));
    }
    Ok(plans)
}

/// Each step of the full plan, before `--only`, `--except` or `--from` select from it, as its
/// `batch-step:` state (`run`, `skip`, `held` or `missing`) and its label.
pub(super) fn plan_steps(plans: &[Plan]) -> Vec<(&'static str, String)> {
    plans
        .iter()
        .map(|plan| {
            let state = match plan.kind {
                Kind::Run | Kind::Detached | Kind::Beside => "run",
                Kind::Skip(_) => "skip",
                Kind::Held => "held",
                Kind::Missing(_) => "missing",
            };
            (state, step_label(&plan.step))
        })
        .collect()
}

/// Seeds the batch state with the steps the earlier run's captured output at `path` shows passed
/// (`--resume`, #5000), so a run cut off on a host that is gone can be finished on another. The
/// key is this run's own; the log only supplies results at that key. Returns a note for each
/// step the log leaves to run again. Nothing is written when the log is refused.
///
/// # Errors
///
/// Returns the refusal, or a message when the log or the state cannot be read or written.
fn seed_from_log(
    runner: &mut dyn BatchRunner,
    path: &str,
    key: &Key,
    full: &[(&str, String)],
) -> Result<Vec<String>, String> {
    let log = runner
        .read_file(path)?
        .ok_or_else(|| format!("check batch: cannot read the resume log {path}: not found"))?;
    let labels: Vec<&str> = full.iter().map(|(_, label)| label.as_str()).collect();
    let resumed = batch_state::resume(&log, key, &labels).map_err(|why| {
        format!("check batch: {why}; --resume reads the log of the same head, base and plan")
    })?;
    let mut found = match runner.read_file(BATCH_STATE)? {
        Some(text) => batch_state::results(&text, key).unwrap_or_default(),
        None => Found::new(),
    };
    for label in resumed.passed {
        found.insert(label, Mark::Pass);
    }
    runner.state_writer()(&batch_state::render(key, &found))?;
    Ok(resumed
        .unfinished
        .iter()
        .map(|label| {
            format!(
                "note: resume log: step {label} has no whole ok line at this head; it runs again"
            )
        })
        .collect())
}

/// Opens the batch state for a run at `key` and returns its statuses. A state at the same key
/// takes this run's results too. A full, `--only` or `--except` run starts any other state, or a
/// damaged one, over; a `--from` resume (`partial`) refuses it, so a resume never adds to the
/// results of another head, base or plan, or to a file it cannot read whole. No file is no state.
///
/// # Errors
///
/// Returns the refusal, or a message when the state cannot be read or written.
fn open_state(runner: &mut dyn BatchRunner, key: &Key, partial: bool) -> Result<Found, String> {
    let why = match runner.read_file(BATCH_STATE)? {
        None => None,
        Some(text) => match batch_state::results(&text, key) {
            Ok(found) => return Ok(found),
            Err(why) => Some(why),
        },
    };
    match why {
        Some(why) if partial => Err(format!(
            "check batch: {why}; a run with --from adds only to the state of the same head, base \
             and plan: run the full batch, which starts the state over"
        )),
        _ => {
            let found = Found::new();
            runner.state_writer()(&batch_state::render(key, &found))?;
            Ok(found)
        }
    }
}

/// After a green run: the `batch-green:` record on `out` when the run was not filtered by
/// `--only` or `--except` and the state at `key` covers the full plan `full`; otherwise a note on
/// stderr naming the steps still to pass.
///
/// # Errors
///
/// Returns a message when the state or the output fails.
fn print_record(
    runner: &mut dyn BatchRunner,
    key: &Key,
    full: &[(&str, String)],
    selection: &Selection,
    out: &mut dyn Write,
) -> Result<bool, String> {
    let text = runner.read_file(BATCH_STATE)?.unwrap_or_default();
    let why = match (batch_state::results(&text, key), selection) {
        (Err(why), _) => why,
        (Ok(_), Selection::Only(_) | Selection::Except(_)) => {
            "a run with --only or --except never prints one; finish with --from <step> or the \
             full batch"
                .to_owned()
        }
        (Ok(found), _) => match batch_state::record(key, full, &found) {
            Ok(line) => {
                return writeln!(out, "{line}")
                    .map(|()| true)
                    .map_err(|e| e.to_string());
            }
            Err(left) => format!(
                "{} of {} steps have no ok result at this head, base and plan: {}",
                left.len(),
                full.len(),
                left.join(", ")
            ),
        },
    };
    stderr_line(&format!("note: no batch-green record: {why}"));
    Ok(false)
}

/// The base of a batch run without `--base`: the one recorded on GitHub, or else
/// [`LAST_BATCH`], with the source line printed after `base:`.
///
/// # Errors
///
/// Returns a message naming both sources when neither has a base.
fn batch_base(runner: &mut dyn BatchRunner) -> Result<(String, String), String> {
    let github = match runner.github_base() {
        Ok((base, source)) => return Ok((base, format!("github: {source}"))),
        Err(why) => why,
    };
    let recorded = runner
        .read_file(LAST_BATCH)?
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    if let Some(base) = recorded {
        return Ok((base, format!("last-batch; github: {github}")));
    }
    let repo = &crate::config::active().repo;
    Err(format!(
        "no batch base: the batch base command failed ({github}) and there is no \
         target/xtask/last-batch; pass --base <rev>, the main commit before this merge \
         batch (on a burst host: --base {} after {})",
        repo.batch_base
            .as_deref()
            .unwrap_or("the batch base branch"),
        repo.batch_base_publish
            .as_deref()
            .unwrap_or("publishing it")
    ))
}

/// A selection error with the `check batch` usage line in place of the `check pr` one.
fn batch_usage(error: String) -> String {
    match error.strip_suffix(super::USAGE) {
        Some(head) => format!("{head}{BATCH_USAGE}"),
        None => error,
    }
}

/// One `git cat-file -e` step per archived experiment entry that names a commit, proving the
/// commit exists and holds its folder. The train plan the batch holds checks the live
/// experiments a diff touches (#5765).
fn experiment_plans(name: &'static str, inventory: &[crate::experiments::Experiment]) -> Vec<Plan> {
    let dir = crate::experiments::dir();
    let mut plans: Vec<Plan> = Vec::new();
    for entry in inventory {
        if let Some(sha) = &entry.sha {
            plans.push(Plan {
                step: Step {
                    name,
                    args: vec![
                        "cat-file".to_owned(),
                        "-e".to_owned(),
                        format!("{sha}:{dir}/{}", entry.name),
                    ],
                    target: Some(entry.name.clone()),
                    rustdocflags: false,
                    program: Some("git"),
                },
                kind: Kind::Run,
            });
        }
    }
    plans
}

#[cfg(test)]
mod tests {
    use super::batch_memory_refusal;

    #[test]
    fn reordered_batch_keeps_the_test_cache_session() {
        let tmp = crate::tempdir::TempDir::new().unwrap();
        let mut runner = crate::check::tests::cache_runner(Some(tmp.path()));
        let head = "1".repeat(40);
        for hits in [0, 1] {
            let plans = super::batch_build_plan();
            assert!(plans.iter().any(super::run_package_build));
            let session =
                crate::check::test_cache::Session::open(&runner, &[], &plans, Some(&head)).unwrap();
            let mut out = Vec::new();
            let green = super::drive_batch(
                plans,
                None,
                super::Progress::Lines(|_| {}, &head, None),
                &mut runner,
                &mut out,
                Some(&session),
                &super::Arc::new(super::StepContext {
                    seeds: super::parse_seeds(None).unwrap(),
                    evidence: None,
                }),
            )
            .unwrap();
            let log = String::from_utf8(out).unwrap();
            assert!(green, "{log}");
            assert!(
                log.contains(&format!("test-cache: hit_crates={hits} ")),
                "{log}"
            );
            assert_eq!(log.matches("step test: ok").count(), 1, "{log}");
            session.finish(green, true);
        }
    }

    #[test]
    fn reports_that_print_their_rows_are_never_reused() {
        for def in &crate::config::active().steps {
            let Some(ignored) = &def.ignored else {
                continue;
            };
            if ignored.tail.iter().any(|a| a == "--nocapture") && !def.evidence {
                assert_eq!(
                    super::spec::reusable_ignored(&def.name),
                    None,
                    "{}",
                    def.name
                );
            }
        }
    }

    #[test]
    fn memory_floor_passes_unknown_and_refuses_under_the_floor() {
        assert_eq!(batch_memory_refusal(Err("permission denied".into())), None);
        assert_eq!(batch_memory_refusal(Ok(None)), None);
        assert_eq!(
            batch_memory_refusal(Ok(Some("MemFree: 5 kB\n".into()))),
            None
        );

        let floor_kib = 96 * 1024 * 1024;
        let refusal = |kib| batch_memory_refusal(Ok(Some(format!("MemTotal: {kib} kB\n"))));
        assert_eq!(refusal(floor_kib), None);
        assert!(refusal(floor_kib - 1).is_some());
    }
}
