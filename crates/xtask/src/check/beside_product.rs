//! Builds the `tests` step's binaries beside the product build that precedes the tests.
//!
//! The product build has a target directory of its own, so the two builds never wait for one Cargo
//! lock. The plan, its order and its result lines stay as they are: the `tests` step reports the
//! time of its build and of its run, and its deadline covers both.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use super::{
    BlockHandle, Blocks, BuildResult, CargoPhase, CargoRun, EarlyBuild, Kind, Outcome, Plan, Role,
    Runner, Schedule, Step, StepContext, StepGroup, Timing, event, host_memory_gib,
    resolve_directory, run_train_step, spec, start_build, step_command, step_deadline, step_groups,
    stock_build_dirs, timed, within_deadline,
};
use crate::check::{DetachedRun, StepResult};

/// The smallest host the overlap was measured on: 32 CPUs and 64 GiB. The kernel keeps part of
/// the memory for itself: such a host reports 63,129 MiB, which reads as 61 whole GiB.
const MIN_CPUS: usize = 32;
const MIN_MEMORY_GIB: u64 = 61;

pub(super) struct BesideProduct {
    run: CargoRun,
    root: PathBuf,
    /// Holds the staged product binary until the plan ends.
    _scratch: crate::tempdir::TempDir,
    node: PathBuf,
    jobs: usize,
    context: Option<Arc<StepContext>>,
    pub(super) timing: Option<Timing>,
    pub(super) blocks: Option<Arc<Blocks>>,
    product: usize,
    pub(super) main: usize,
    tests: Step,
    build: EarlyBuild,
}

/// What the manifest says about the `tests` step that decides whether it may build early.
struct Needs {
    /// The steps it starts after or reads.
    inputs: Vec<&'static str>,
    /// Whether it has a deadline, which its early build has to share.
    limited: bool,
}

fn needs(step: &Step) -> Needs {
    Needs {
        inputs: spec::lookup(step.name).map_or_else(Vec::new, |spec| {
            spec.after
                .into_iter()
                .chain(spec.reads.iter().copied())
                .collect()
        }),
        limited: step_deadline(step).is_some(),
    }
}

/// The product build and the `tests` step after it, when both run on the chain and the tests may
/// build that early: they have a deadline, and every step and background group they wait for ends
/// before the product build starts. `joins` says whether the chain joins a group before a step.
fn pair(
    plans: &[Plan],
    needs: impl Fn(&Step) -> Needs,
    joins: impl Fn(&str, &str) -> bool,
) -> Option<(usize, usize)> {
    let only = |role: Role| {
        let mut found = plans
            .iter()
            .enumerate()
            .filter(|(_, plan)| spec::is(plan.step.name, role));
        let (index, plan) = found.next()?;
        (found.next().is_none() && matches!(plan.kind, Kind::Run)).then_some(index)
    };
    let (product, main) = (only(Role::ProductBuild)?, only(Role::Tests)?);
    let step = &plans.get(main)?.step;
    let builds = step.program.is_none()
        && step.args.first().is_some_and(|word| word == "nextest")
        && !step.args.iter().any(|a| {
            matches!(a.as_str(), "--no-run" | "--" | "--target-dir" | "--config")
                || a.starts_with("--target-dir=")
                || a.starts_with("--config=")
        });
    let needs = needs(step);
    // The chain has finished only its own earlier steps when it reaches the product build.
    let ready = plans.iter().enumerate().all(|(index, plan)| {
        !needs.inputs.contains(&plan.step.name)
            || (index < product && matches!(plan.kind, Kind::Run))
    });
    let joined = |group: &StepGroup, last: usize| {
        // The chain joins a group only at a step after the group's first member.
        plans.iter().enumerate().any(|(index, plan)| {
            group.members.first().is_some_and(|&first| first < index)
                && index <= last
                && matches!(plan.kind, Kind::Run | Kind::Beside)
                && joins(group.name, plan.step.name)
        })
    };
    let (groups, _) = step_groups(plans);
    let groups_ended = groups
        .iter()
        .all(|group| joined(group, product) || !joined(group, main));
    (product < main && builds && needs.limited && ready && groups_ended).then_some((product, main))
}

/// The target directory `command` builds in: its flag, its own environment, then this process's.
fn target_of(root: &Path, command: &Command) -> Option<PathBuf> {
    let args: Vec<_> = command.get_args().collect();
    let flag = args
        .iter()
        .position(|arg| *arg == "--target-dir")
        .and_then(|at| args.get(at + 1))
        .map(PathBuf::from);
    let own = || {
        let (_, value) = command
            .get_envs()
            .find(|(name, _)| *name == "CARGO_TARGET_DIR")?;
        value.map(PathBuf::from)
    };
    let target = flag
        .or_else(own)
        .or_else(|| std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("target"));
    resolve_directory(&root.join(target))
}

/// Whether the two commands build in directories of their own, so neither waits for the other's
/// Cargo lock.
fn separate_targets(root: &Path, product: &Command, tests: &Command) -> bool {
    target_of(root, product)
        .zip(target_of(root, tests))
        .is_some_and(|(product, tests)| product != tests)
}

/// The `tests` step as a build: `CargoPhase::Build` adds `--no-run`, and nextest refuses that
/// beside `--no-fail-fast`, which has no say in a build.
fn build_only(step: &Step) -> Step {
    let mut step = step.clone();
    step.args.retain(|word| word != "--no-fail-fast");
    step
}

fn big_enough(cpus: usize, memory_gib: Option<u64>) -> bool {
    cpus >= MIN_CPUS && memory_gib.is_some_and(|gib| gib >= MIN_MEMORY_GIB)
}

impl BesideProduct {
    /// The overlap for `plans`, or `None` when the host is too small, the Cargo settings are not
    /// the stock ones, the schedule is `serial` or the plan does not run both steps.
    pub(super) fn prepare(
        plans: &[Plan],
        runner: &dyn Runner,
        schedule: Option<Schedule>,
        context: Option<Arc<StepContext>>,
    ) -> Option<Self> {
        let cpus = std::thread::available_parallelism().ok()?.get();
        if schedule == Some(Schedule::Serial) || !big_enough(cpus, host_memory_gib()) {
            return None;
        }
        let root = runner.early_build_root()?.canonicalize().ok()?;
        if !stock_build_dirs(&root) {
            return None;
        }
        Self::with(plans, root, cpus, context, run_train_step)
    }

    pub(super) fn with(
        plans: &[Plan],
        root: PathBuf,
        jobs: usize,
        context: Option<Arc<StepContext>>,
        run: CargoRun,
    ) -> Option<Self> {
        let (product, main) = pair(plans, needs, spec::joins_group_before)?;
        let tests = build_only(&plans.get(main)?.step);
        let command = |step| step_command(&root, step, cfg!(target_os = "macos"));
        if !separate_targets(&root, &command(&plans.get(product)?.step), &command(&tests)) {
            return None;
        }
        let scratch = crate::tempdir::TempDir::with_prefix("xtask-dev-node").ok()?;
        Some(Self {
            run,
            root,
            node: scratch.path().join(crate::check::runner::product_bin()),
            _scratch: scratch,
            jobs,
            context,
            timing: None,
            blocks: None,
            product,
            main,
            tests,
            build: EarlyBuild::default(),
        })
    }

    pub(super) const fn starts_at(&self, index: usize) -> bool {
        self.product == index
    }

    /// Starts the test build on its own thread. A failure sets `stop`, and a failure elsewhere
    /// ends the build through it.
    pub(super) fn start<'scope, 'env: 'scope>(
        &'env self,
        scope: &'scope std::thread::Scope<'scope, 'env>,
        stop: &'env AtomicBool,
    ) {
        let step = &self.tests;
        event(
            self.timing,
            format_args!("{} builds beside the product", step.name),
        );
        let bind = self.blocks.as_ref().map(|blocks| BlockHandle {
            blocks: Arc::clone(blocks),
            index: self.main,
        });
        drop(start_build(
            scope,
            step,
            &self.build,
            stop,
            (self.timing, bind),
            move |limit, sender| {
                (self.run)(
                    &self.root,
                    step,
                    CargoPhase::Build(self.jobs),
                    Some(limit),
                    stop,
                    Some(sender),
                    (None, self.context.as_deref()),
                )
            },
        ));
    }

    /// Runs the product build and the other suites that read the staged binary.
    pub(super) fn reader(&self) -> DetachedRun {
        let (run, root, node) = (self.run, self.root.clone(), self.node.clone());
        let context = self.context.clone();
        Arc::new(move |step| {
            run(
                &root,
                step,
                CargoPhase::Stock,
                step_deadline(step),
                &AtomicBool::new(false),
                None,
                (Some(&node), context.as_deref()),
            )
            .map(|result| matches!(result, StepResult::Ok(_)))
        })
    }

    /// The `tests` step once its build has ended: the run gets what the build left of the
    /// deadline. `None` when the build failed or was canceled; [`Self::failure`] has the outcome.
    pub(super) fn run_tests(&self, step: &Step) -> Option<Outcome> {
        let mut slot = self.build.wait();
        if !matches!(*slot, Some(BuildResult::Ready { .. })) {
            return None;
        }
        let Some(BuildResult::Ready { elapsed, limit }) = slot.replace(BuildResult::Canceled)
        else {
            return None;
        };
        drop(slot);
        let left = limit.saturating_sub(elapsed);
        if left.is_zero() {
            return Some(Ok((StepResult::Failed, elapsed.as_secs_f64())));
        }
        let outcome = timed(|| {
            (self.run)(
                &self.root,
                step,
                CargoPhase::Stock,
                Some(left),
                // A failure elsewhere does not end a started suite, as without the overlap.
                &AtomicBool::new(false),
                None,
                (Some(&self.node), self.context.as_deref()),
            )
        });
        Some(within_deadline(step, outcome, elapsed, limit))
    }

    pub(super) fn failure(&self) -> Option<Outcome> {
        self.build.failure()
    }
}

#[cfg(test)]
mod tests {
    use super::{BesideProduct, Needs, big_enough, needs, pair, separate_targets};
    use crate::check::drive::{
        BuildResult, CargoPhase, Kind, Plan, PoolConfig, Role, cargo_step, run_plan, spec,
    };
    use crate::check::{DetachedRun, Runner, Step, StepResult, WorkspaceGraph, plan_pr};
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    struct Fake;
    impl Runner for Fake {
        fn changed(&mut self, _base: &str) -> Result<Vec<PathBuf>, String> {
            Ok(Vec::new())
        }
        fn graph(&mut self) -> Result<WorkspaceGraph, String> {
            Ok(WorkspaceGraph { crates: Vec::new() })
        }
        fn read_file(&mut self, _relative: &str) -> Result<Option<String>, String> {
            Ok(None)
        }
        fn tool_version(&mut self, _tool: &str) -> Option<String> {
            None
        }
        fn run(&mut self, step: &Step) -> Result<bool, String> {
            Err(format!("{} ran outside the overlap", step.name))
        }
        fn detached(&self) -> DetachedRun {
            Arc::new(|step| Err(format!("{} ran outside the overlap", step.name)))
        }
    }

    fn gate() -> Vec<Plan> {
        let product = plan_pr::product_build().unwrap();
        let run = |step| Plan {
            step,
            kind: Kind::Run,
        };
        let companion = crate::config::active()
            .steps
            .iter()
            .find(|s| s.role == Some(Role::CompanionTests))
            .unwrap();
        vec![
            run(product),
            Plan {
                step: plan_pr::plain_step(companion, 0),
                kind: Kind::Beside,
            },
            run(cargo_step(
                "test",
                &[
                    "nextest",
                    "run",
                    "--profile",
                    "pr",
                    "--workspace",
                    "--no-fail-fast",
                ],
                None,
            )),
            run(cargo_step("doctests", &["test", "--doc"], None)),
        ]
    }

    fn mark(root: &Path, name: &str) -> Result<(), String> {
        std::fs::File::create(root.join(name))
            .map(drop)
            .map_err(|e| e.to_string())
    }

    /// Waits until the other build has started, so the test passes only when they overlap.
    fn seen(root: &Path, name: &str) -> Result<(), String> {
        let end = Instant::now() + Duration::from_secs(20);
        while !root.join(name).exists() {
            if Instant::now() > end {
                return Err(format!("{name} never came"));
            }
            std::thread::park_timeout(Duration::from_millis(5));
        }
        Ok(())
    }

    fn drive(root: &Path, plans: Vec<Plan>) -> (Result<bool, String>, String) {
        let product = BesideProduct::with(
            &plans,
            root.to_owned(),
            32,
            None,
            |root, step, phase, limit, _, sender, (node, _)| {
                if matches!(phase, CargoPhase::Build(32)) {
                    assert_eq!(step.name, "test");
                    assert!(node.is_none());
                    assert!(step.args.iter().all(|word| word != "--no-fail-fast"));
                    mark(root, "tests-building")?;
                    if let Some(sender) = sender {
                        sender();
                    }
                    seen(root, "product-building")?;
                    if root.join("fail-tests").exists() {
                        return Ok(StepResult::Failed);
                    }
                    return mark(root, "tests-built").map(|()| StepResult::Ok(None));
                }
                let node = node.ok_or("no staged binary path")?;
                if step.name == "test" {
                    assert!(limit.is_some());
                    assert!(step.args.iter().any(|word| word == "--no-fail-fast"));
                    assert!(node.exists() && root.join("tests-built").exists());
                    return mark(root, "tests-ran").map(|()| StepResult::Ok(None));
                }
                if spec::is(step.name, Role::CompanionTests) {
                    assert!(node.exists());
                    return Ok(StepResult::Ok(None));
                }
                mark(root, "product-building")?;
                seen(root, "tests-building")?;
                if root.join("fail-product").exists() {
                    return Ok(StepResult::Failed);
                }
                std::fs::File::create(node).map_err(|e| e.to_string())?;
                Ok(StepResult::Ok(None))
            },
        );
        assert!(product.is_some());
        let mut out = Vec::new();
        let result = run_plan(
            plans,
            None,
            &mut Fake,
            &mut out,
            (None, None),
            None,
            (
                None,
                None,
                PoolConfig {
                    product,
                    ..PoolConfig::default()
                },
            ),
        );
        (result, String::from_utf8(out).unwrap())
    }

    fn without_doctests() -> Vec<Plan> {
        let mut plans = gate();
        plans.truncate(3);
        plans
    }

    #[test]
    fn the_test_build_overlaps_the_product_build_and_the_tests_wait_for_both() {
        let tmp = crate::tempdir::TempDir::new().unwrap();
        let (result, out) = drive(tmp.path(), without_doctests());
        assert_eq!(result, Ok(true), "{out}");
        assert!(tmp.path().join("tests-ran").exists());
        assert!(
            out.contains("check-result: ok=3 failed=0 not_run=0"),
            "{out}"
        );
    }

    #[test]
    fn a_failed_build_of_either_kind_stops_the_gate() {
        for (failing, step, other) in [
            (
                "fail-tests",
                "step test: FAIL",
                "step build-test-dev-node: ok",
            ),
            (
                "fail-product",
                "step build-test-dev-node: FAIL",
                "step test: not run",
            ),
        ] {
            let tmp = crate::tempdir::TempDir::new().unwrap();
            mark(tmp.path(), failing).unwrap();
            let (result, out) = drive(tmp.path(), gate());
            assert_eq!(result, Ok(false), "{out}");
            assert!(out.contains(step) && out.contains(other), "{out}");
            assert!(out.contains("step doctests: not run"), "{out}");
            assert!(!tmp.path().join("tests-ran").exists());
        }
    }

    #[test]
    fn only_a_plan_that_runs_both_steps_in_order_overlaps() {
        let pair = |plans: &[Plan]| pair(plans, needs, |_, _| false);
        assert_eq!(pair(&gate()), Some((0, 2)));
        let mut swapped = gate();
        swapped.swap(0, 2);
        assert_eq!(pair(&swapped), None);
        assert_eq!(pair(&gate()[1..]), None);
        assert_eq!(pair(&gate()[..2]), None);
        let mut skipped = gate();
        skipped[2].kind = Kind::Skip("no tests".to_owned());
        assert_eq!(pair(&skipped), None);
        for word in ["--no-run", "--target-dir=elsewhere"] {
            let mut plans = gate();
            plans[2].step.args.push(word.to_owned());
            assert_eq!(pair(&plans), None, "{word}");
        }
    }

    #[test]
    fn a_smaller_host_builds_in_turn() {
        // A 64 GiB host reports 63,129 MiB.
        assert!(big_enough(32, Some(63_129 / 1024)));
        assert!(!big_enough(16, Some(61)));
        assert!(!big_enough(32, Some(60)));
        assert!(!big_enough(32, None));
    }

    #[test]
    fn a_suite_with_an_input_still_running_does_not_build_early() {
        assert_eq!(
            needs(&cargo_step("instr", &[], None)).inputs,
            ["build-instr-stage"]
        );
        let after = |_: &Step| Needs {
            inputs: vec!["seed"],
            limited: true,
        };
        let with_seed = |at: usize, kind: Kind| {
            let mut plans = gate();
            plans.insert(
                at,
                Plan {
                    step: cargo_step("seed", &["build"], None),
                    kind,
                },
            );
            plans
        };
        assert_eq!(
            pair(&gate(), after, |_, _| false),
            Some((0, 2)),
            "not in this plan"
        );
        assert_eq!(
            pair(&with_seed(0, Kind::Run), after, |_, _| false),
            Some((1, 3))
        );
        assert_eq!(pair(&with_seed(0, Kind::Beside), after, |_, _| false), None);
        assert_eq!(
            pair(&with_seed(0, Kind::Detached), after, |_, _| false),
            None
        );
        assert_eq!(pair(&with_seed(1, Kind::Run), after, |_, _| false), None);
    }

    #[test]
    fn a_suite_that_waits_for_a_running_group_does_not_build_early() {
        let member = crate::config::active()
            .steps
            .iter()
            .find(|s| s.role == Some(Role::FeatureMatrix))
            .unwrap();
        let group = spec::lookup(&member.name).unwrap().group.unwrap();
        let with_group = |at: usize| {
            let mut plans = gate();
            plans.insert(
                at,
                Plan {
                    step: plan_pr::plain_step(member, 0),
                    kind: Kind::Beside,
                },
            );
            plans
        };
        let before = |steps: &'static [&'static str]| {
            move |name: &str, step: &str| name == group && steps.contains(&step)
        };
        let tests_only = before(&["test"]);
        assert_eq!(pair(&with_group(0), needs, tests_only), None);
        assert_eq!(pair(&with_group(1), needs, tests_only), None);
        // The chain has joined the group when it reaches the product build.
        let both = before(&["build-test-dev-node", "test"]);
        assert_eq!(pair(&with_group(0), needs, both), Some((1, 3)));
        assert_eq!(pair(&with_group(1), needs, both), None);
        // Nothing waits for the group, or it starts after the tests.
        assert_eq!(pair(&with_group(0), needs, before(&[])), Some((1, 3)));
        assert_eq!(pair(&with_group(3), needs, tests_only), Some((0, 2)));
        // The manifest's own `joins_before` decides in a real plan.
        let real = |at| pair(&with_group(at), needs, spec::joins_group_before);
        assert_eq!(real(0), Some((1, 3)));
        assert_eq!(real(1), None);
    }

    #[test]
    fn a_suite_without_a_deadline_builds_in_turn() {
        assert!(needs(&gate()[2].step).limited);
        assert!(!needs(&cargo_step("no-such-step", &["nextest"], None)).limited);
        let unlimited = |_: &Step| Needs {
            inputs: Vec::new(),
            limited: false,
        };
        assert_eq!(pair(&gate(), unlimited, |_, _| false), None);
    }

    #[test]
    fn a_pass_after_the_shared_deadline_fails_the_suite() {
        let tmp = crate::tempdir::TempDir::new().unwrap();
        let plans = gate();
        for (limit, passes) in [
            (Duration::from_millis(1_010), false),
            (Duration::from_secs(600), true),
        ] {
            let product = BesideProduct::with(
                &plans,
                tmp.path().to_owned(),
                32,
                None,
                |_, _, _, limit, _, _, _| {
                    assert!(limit.is_some_and(|left| left <= Duration::from_secs(599)));
                    std::thread::park_timeout(Duration::from_millis(50));
                    let end = Instant::now() + Duration::from_millis(50);
                    while Instant::now() < end {
                        std::thread::yield_now();
                    }
                    Ok(StepResult::Ok(None))
                },
            )
            .unwrap();
            product.build.publish(BuildResult::Ready {
                elapsed: Duration::from_secs(1),
                limit,
            });
            let (result, seconds) = product.run_tests(&plans[2].step).unwrap().unwrap();
            assert_eq!(matches!(result, StepResult::Ok(_)), passes);
            assert!(seconds > 1.0);
        }
    }

    #[test]
    fn builds_that_share_a_target_directory_do_not_overlap() {
        let root = crate::tempdir::TempDir::new().unwrap();
        let mut product = Command::new("cargo");
        product
            .args(["build", "--target-dir"])
            .arg(root.path().join("target/demo"));
        let tests = |dir: &str| {
            let mut command = Command::new("cargo");
            command.env("CARGO_TARGET_DIR", dir);
            command
        };
        assert!(separate_targets(root.path(), &product, &tests("target")));
        assert!(!separate_targets(
            root.path(),
            &product,
            &tests("target/demo")
        ));
        assert!(!separate_targets(
            root.path(),
            &product,
            &tests("./target/demo/")
        ));
    }
}
