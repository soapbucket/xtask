//! Builds the `tests` step's binaries beside the product build that precedes the tests.
//!
//! The product build has a target directory of its own, so the two builds never wait for one Cargo
//! lock. The plan, its order and its result lines stay as they are: the `tests` step reports the
//! time of its build and of its run, and its deadline covers both.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use super::{
    BlockHandle, Blocks, BuildResult, CargoPhase, CargoRun, EarlyBuild, Kind, Outcome, Plan, Role,
    Runner, Schedule, Step, StepContext, Timing, event, host_memory_gib, run_train_step, spec,
    start_build, step_deadline, stock_build_dirs, timed,
};
use crate::check::{DetachedRun, StepResult};

/// The smallest host the overlap was measured on: 32 CPUs and 64 GiB, of which a 64 GiB host
/// reports a little less.
const MIN_CPUS: usize = 32;
const MIN_MEMORY_GIB: u64 = 60;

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

/// The product build and the `tests` step after it, when both run on the chain.
fn pair(plans: &[Plan]) -> Option<(usize, usize)> {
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
    (product < main && builds).then_some((product, main))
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
        let (product, main) = pair(plans)?;
        let tests = build_only(&plans.get(main)?.step);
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
        Some(
            timed(|| {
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
            })
            .map(|(result, seconds)| (result, elapsed.as_secs_f64() + seconds)),
        )
    }

    pub(super) fn failure(&self) -> Option<Outcome> {
        self.build.failure()
    }
}

#[cfg(test)]
mod tests {
    use super::{BesideProduct, big_enough, pair};
    use crate::check::drive::{
        CargoPhase, Kind, Plan, PoolConfig, Role, cargo_step, run_plan, spec,
    };
    use crate::check::{DetachedRun, Runner, Step, StepResult, WorkspaceGraph, plan_pr};
    use std::path::{Path, PathBuf};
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
        assert!(big_enough(32, Some(61)));
        assert!(!big_enough(16, Some(61)));
        assert!(!big_enough(32, Some(31)));
        assert!(!big_enough(32, None));
    }
}
