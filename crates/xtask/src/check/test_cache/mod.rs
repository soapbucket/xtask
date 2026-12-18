//! Invocation-scoped reuse for complete, independently launched checks.
mod evidence;
mod key;
mod select;
mod store;

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
#[cfg(test)]
use std::path::Path;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use super::{Kind, Plan, Runner, Step, runner, steps};
use crate::{tempdir::TempDir, test_budget};
use evidence::{Cases, Key, Pass, Record, Report};
use key::{Snapshot, digest};
use select::{Execution, Inventory};
use store::Store;

fn eligible(args: &[String], merge: bool) -> bool {
    // A narrow run (#5840) records no evidence, so it can never stand in for a full one.
    let narrow = args
        .windows(2)
        .any(|pair| matches!(pair, [flag, value] if flag == "--tests" && value != "scope"));
    !merge
        && !narrow
        && !args.iter().any(|arg| {
            matches!(
                arg.as_str(),
                "--train"
                    | "--rules"
                    | "--base-red"
                    | "--only"
                    | "--except"
                    | "--from"
                    | "--resume"
                    | "--sustained"
                    | "--no-test-cache"
                    | "--test-name"
            )
        })
}

#[derive(Default)]
struct Pending {
    fresh: Vec<Record>,
    hits: BTreeMap<(String, String), String>,
    misses: BTreeSet<String>,
    reused: usize,
    executed: usize,
    rejection: Option<&'static str>,
    node_hash: Option<String>,
    budget: Option<(Vec<Pass>, Report)>,
    lookup: Duration,
    build_list: Duration,
}

pub(super) struct Session {
    store: Store,
    root: PathBuf,
    scratch: Option<TempDir>,
    snapshot: Snapshot,
    suites: Vec<Step>,
    has_budget: bool,
    pending: Mutex<Pending>,
}

impl Session {
    pub(super) fn open(
        runner: &dyn Runner,
        args: &[String],
        plans: &[Plan],
        head: Option<&str>,
    ) -> Option<Self> {
        let merge = std::env::vars_os().any(|(name, _)| {
            let name = name.to_string_lossy();
            name == crate::config::env("GATE")
                || name.starts_with(&crate::config::env("TRAIN_"))
                || name.starts_with(&crate::config::env("QUEUE_"))
        });
        #[cfg(test)]
        let merge = merge && runner.fixture_cache().is_none();
        Self::open_for_launch(runner, args, plans, head, merge)
    }

    fn open_for_launch(
        runner: &dyn Runner,
        args: &[String],
        plans: &[Plan],
        head: Option<&str>,
        merge: bool,
    ) -> Option<Self> {
        if !eligible(args, merge)
            || plans
                .iter()
                .any(|p| matches!(p.kind, Kind::Missing(_) | Kind::Held))
        {
            return None;
        }
        let suites = plans
            .iter()
            .filter(|p| {
                matches!(p.kind, Kind::Run | Kind::Beside | Kind::Detached)
                    && select::eligible(&p.step)
            })
            .map(|p| p.step.clone())
            .collect::<Vec<_>>();
        if !suites.iter().any(|s| s.name == "test") {
            return None;
        }
        #[cfg(test)]
        if let Some(path) = runner.fixture_cache() {
            return Self::fixture(path);
        }
        let root = runner.standalone_root()?.canonicalize().ok()?;
        let store = Store::open(&root)?;
        let start = Instant::now();
        let Some(snapshot) = Snapshot::collect(&root, &suites) else {
            super::drive::stderr_line(
                "test-cache: disabled (unverified checkout, environment or build inputs)",
            );
            return None;
        };
        if head.is_some_and(|h| h != snapshot.head) {
            super::drive::stderr_line("test-cache: disabled (batch head changed)");
            return None;
        }
        let scratch = if plans
            .iter()
            .any(|p| steps::is(p.step.name, crate::config::Role::ProductBuild))
        {
            Some(
                TempDir::with_prefix("xtask-dev-node")
                    .inspect_err(|_| {
                        super::drive::stderr_line("test-cache: disabled (cannot stage dev node)");
                    })
                    .ok()?,
            )
        } else {
            None
        };
        Some(Self {
            root,
            store,
            scratch,
            snapshot,
            suites,
            has_budget: plans.iter().any(|p| p.step.name == "test-budget"),
            pending: Mutex::new(Pending {
                lookup: start.elapsed(),
                ..Pending::default()
            }),
        })
    }

    #[cfg(test)]
    fn fixture(path: &Path) -> Option<Self> {
        Some(Self {
            root: path.to_owned(),
            store: Store::fixture(path)?,
            scratch: None,
            has_budget: false,
            snapshot: Snapshot {
                head: "1".repeat(40),
                ..Snapshot::default()
            },
            suites: Vec::new(),
            pending: Mutex::default(),
        })
    }

    pub(super) fn reject(&self) {
        self.reject_with_reason("gate incomplete, warned or failed");
    }

    pub(super) fn reject_with_reason(&self, reason: &'static str) {
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .rejection
            .get_or_insert(reason);
    }

    fn node(&self) -> Option<PathBuf> {
        self.scratch
            .as_ref()
            .map(|d| d.path().join(runner::product_bin()))
    }

    pub(super) fn run(&self, step: &Step) -> Option<Result<bool, String>> {
        #[cfg(test)]
        if self.suites.is_empty() {
            if step.name != "test" {
                return None;
            }
            let record = evidence::fixture();
            let mut pending = self.pending.lock().ok()?;
            if let Some(hit) = self.store.read(&record.key) {
                pending
                    .hits
                    .insert((hit.key.package, hit.key.suite), hit.head);
                pending.reused += hit.cases.len();
            } else {
                pending.fresh.push(record);
                pending.executed += 1;
            }
            drop(pending);
            return Some(Ok(true));
        }
        if step.name == "test-budget" {
            let (cached, live) = self
                .pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .budget
                .take()?;
            return Some(evidence::budget(&self.root, &cached, &live));
        }
        let node = self.node();
        if node.is_some()
            && (steps::is(step.name, crate::config::Role::ProductBuild)
                || steps::is(step.name, crate::config::Role::CompanionTests)
                || crate::config::active()
                    .product
                    .as_ref()
                    .is_some_and(|p| p.run_readers.iter().any(|r| r == step.name)))
        {
            return Some(runner::supervised(
                &self.root,
                step,
                super::step_deadline(step),
                node.as_deref(),
                None,
            ));
        }
        if !self.suites.contains(step) {
            return None;
        }
        let exec = Execution {
            root: &self.root,
            node: node.as_deref(),
            start: Instant::now(),
            deadline: super::step_deadline(step),
        };
        Some(self.suite(&exec, step))
    }

    fn fallback(&self, exec: &Execution<'_>, step: &Step) -> Result<bool, String> {
        if step.name == "test" {
            self.reject_with_reason("unverified nextest inventory");
        }
        super::drive::stderr_line(&format!(
            "test-cache: {} uncached (unverified inventory)",
            step.name
        ));
        runner::supervised(&self.root, step, exec.remaining(), exec.node, None)
    }

    fn keys(
        &self,
        exec: &Execution<'_>,
        step: &Step,
        full: &Inventory,
    ) -> Option<BTreeMap<String, Key>> {
        let node = if runner::reads_test_dev_node(step) && self.scratch.is_some() {
            let hash = key::executable(exec.node?)?;
            self.pending.lock().ok()?.node_hash = Some(hash.clone());
            Some(hash)
        } else {
            None
        };
        let build = self.snapshot.builds.get(step.name)?;
        let mut keys = BTreeMap::new();
        for (pkg, cases) in full {
            let Some(source) = self.snapshot.crates.get(pkg) else {
                continue;
            };
            let test_package = crate::config::active()
                .product
                .as_ref()
                .and_then(|p| p.test_package.as_deref());
            let staged = if Some(pkg.as_str()) == test_package {
                node.as_deref()
            } else {
                None
            };
            let inputs = digest(&(
                source,
                build,
                &step.args,
                step.rustdocflags,
                steps::reusable_ignored(step.name),
                staged,
            ));
            keys.insert(pkg.clone(), Key::new(pkg, step.name, &inputs, cases));
        }
        Some(keys)
    }

    fn validate_live(&self, report: Option<Report>, expected: &Cases) -> Option<Report> {
        let live = report.filter(|r| evidence::covers(expected, &r.cases));
        if live.is_none() {
            self.reject_with_reason("incomplete or invalid live evidence");
        }
        live
    }

    // Both harnesses can compile test binaries while enumerating cases.
    fn inventory(&self, exec: &Execution<'_>, step: &Step) -> Option<Inventory> {
        let start = Instant::now();
        let inventory = exec.inventory(step, &self.snapshot);
        let elapsed = start.elapsed();
        self.pending.lock().ok()?.build_list += elapsed;
        inventory
    }

    fn suite(&self, exec: &Execution<'_>, step: &Step) -> Result<bool, String> {
        let nextest = step.name == "test";
        let report = test_budget::junit_path(&self.root, test_budget::PROFILE);
        if nextest {
            runner::clear_junit(&report)?;
        }
        let Some(full) = self.inventory(exec, step) else {
            return self.fallback(exec, step);
        };
        let lookup_start = Instant::now();
        let count = full.values().map(Cases::len).sum::<usize>();
        let ignored = steps::reusable_ignored(step.name);
        if count == 0 || ignored.is_some_and(|n| usize::try_from(n).ok() != Some(count)) {
            return self.fallback(exec, step);
        }
        let Some(keys) = self.keys(exec, step, &full) else {
            return self.fallback(exec, step);
        };
        let mut misses = full.clone();
        let mut hits = Vec::new();
        for key in keys.values() {
            if let Some(hit) = self.store.read(key) {
                misses.remove(&key.package);
                hits.push(hit);
            }
        }
        let filtered = select::filter(step, &full, &misses);
        let lookup = lookup_start.elapsed();
        if !misses.is_empty()
            && !hits.is_empty()
            && filtered
                .as_ref()
                .and_then(|s| self.inventory(exec, s))
                .as_ref()
                != Some(&misses)
        {
            return self.fallback(exec, step);
        }
        if exec.remaining().is_some_and(|d| d.is_zero()) {
            return Ok(false);
        }
        let expected = misses.values().flatten().cloned().collect::<Cases>();
        let validation_start;
        let live = if let Some(command) = filtered {
            let capture = runner::Capture {
                listing: false,
                expected: ignored.map(|_| u64::try_from(expected.len()).unwrap_or(u64::MAX)),
                stdout: OnceLock::new(),
            };
            if !runner::supervised(
                &self.root,
                &command,
                exec.remaining(),
                exec.node,
                Some(&capture),
            )? {
                return Ok(false);
            }
            validation_start = Instant::now();
            let parsed = if nextest {
                std::fs::read_to_string(&report)
                    .ok()
                    .and_then(|xml| evidence::junit(&xml))
            } else {
                capture
                    .stdout
                    .get()
                    .and_then(|v| std::str::from_utf8(v).ok())
                    .and_then(|s| evidence::libtest(s, &expected, step.name == "test-doctests"))
                    .map(|cases| Report {
                        cases,
                        ..Report::default()
                    })
            };
            let Some(live) = self.validate_live(parsed, &expected) else {
                // An unmodified live run still has the stock count and budget
                // checks. Never accept unverifiable coverage after skipping cases.
                if hits.is_empty() {
                    return Ok(true);
                }
                return Err(format!(
                    "{}: incomplete live evidence for cached selection",
                    step.name
                ));
            };
            live
        } else if misses.is_empty() {
            validation_start = Instant::now();
            Report::default()
        } else {
            return self.fallback(exec, step);
        };
        let cached = hits
            .iter()
            .flat_map(|r| r.cases.iter().cloned())
            .collect::<Vec<_>>();
        let all = full.values().flatten().cloned().collect::<Cases>();
        let combined = cached
            .iter()
            .chain(&live.cases)
            .cloned()
            .collect::<Vec<_>>();
        if combined.len() != count || !evidence::covers(&all, &combined) {
            return Ok(false);
        }
        let mut pending = self
            .pending
            .lock()
            .map_err(|e| format!("cache evidence lock: {e}"))?;
        pending.lookup += lookup + validation_start.elapsed();
        pending.reused += cached.len();
        pending.executed += live.cases.len();
        if live.retry {
            pending.rejection.get_or_insert("test passed on retry");
        }
        for hit in hits {
            pending
                .hits
                .insert((hit.key.package, hit.key.suite), hit.head);
        }
        for (package, cases) in misses {
            pending.misses.insert(package.clone());
            if let Some(key) = keys.get(&package) {
                let passed = live
                    .cases
                    .iter()
                    .filter(|p| cases.contains(&p.id()))
                    .cloned()
                    .collect();
                pending
                    .fresh
                    .push(Record::new(key.clone(), &self.snapshot.head, passed));
            }
        }
        if nextest && !self.has_budget {
            for (binary, name) in &live.flakes {
                super::drive::stderr_line(&test_budget::flake_line(binary, name));
            }
        } else if nextest && !cached.is_empty() {
            pending.budget = Some((cached, live));
        }
        drop(pending);
        Ok(true)
    }

    fn snapshot_matches(&self) -> bool {
        #[cfg(test)]
        if self.suites.is_empty() {
            return true;
        }
        Snapshot::collect(&self.root, &self.suites).as_ref() == Some(&self.snapshot)
    }

    pub(super) fn verify(&self) -> Result<(), String> {
        let start = Instant::now();
        let mut state = self
            .pending
            .lock()
            .map_err(|e| format!("cache evidence lock: {e}"))?;
        let stable = self.snapshot_matches()
            && state.node_hash.as_ref().is_none_or(|hash| {
                self.node().and_then(|p| key::executable(&p)).as_ref() == Some(hash)
            });
        state.lookup += start.elapsed();
        if !stable {
            state
                .rejection
                .get_or_insert("inputs changed during the run");
            if !state.hits.is_empty() {
                return Err("test-cache: inputs changed while reusing tests".to_owned());
            }
        }
        Ok(())
    }

    pub(super) fn report(&self, out: &mut dyn Write) -> Result<(), String> {
        let state = self
            .pending
            .lock()
            .map_err(|e| format!("cache evidence lock: {e}"))?;
        if let Some(reason) = state.rejection {
            super::drive::stderr_line(&format!("test-cache: publication disabled ({reason})"));
        }
        for ((pkg, suite), head) in &state.hits {
            writeln!(out, "{pkg} {suite}: cached (green at {head})").map_err(|e| e.to_string())?;
        }
        let hit = state
            .hits
            .keys()
            .map(|(name, _)| name)
            .collect::<BTreeSet<_>>()
            .len();
        let result = writeln!(
            out,
            "test-cache: hit_crates={hit} miss_crates={} reused_cases={} executed_cases={} lookup_validation_s={:.3} build_list_s={:.3}",
            state.misses.len(),
            state.reused,
            state.executed,
            state.lookup.as_secs_f64(),
            state.build_list.as_secs_f64()
        );
        drop(state);
        result.map_err(|e| e.to_string())
    }

    /// Called only after a successful footer write and, for batch, the state
    /// and last-batch writes and final batch record.
    pub(super) fn finish(self, green: bool, recorded: bool) {
        if green
            && recorded
            && let Ok(state) = self.pending.into_inner()
            && state.rejection.is_none()
            && state.budget.is_none()
        {
            let _published = self.store.publish(&state.fresh);
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_keeps_build_and_listing_time_out_of_lookup() {
        let tmp = TempDir::with_prefix("timings").unwrap();
        let mut session = Session::fixture(tmp.path()).unwrap();
        let state = session.pending.get_mut().unwrap();
        state.lookup = Duration::from_millis(125);
        state.build_list = Duration::from_millis(3250);
        let mut out = Vec::new();
        session.report(&mut out).unwrap();
        let log = String::from_utf8(out).unwrap();
        assert!(
            log.contains("lookup_validation_s=0.125 build_list_s=3.250"),
            "{log}"
        );
    }

    #[test]
    fn only_standalone_gate_sessions_can_reuse() {
        let tmp = TempDir::with_prefix("launch").unwrap();
        let record = evidence::fixture();
        let session = Session::fixture(tmp.path()).unwrap();
        session.pending.lock().unwrap().fresh.push(record.clone());
        session.finish(true, true);
        for (args, merge, runner, allowed) in [
            (vec!["--train", "--base", "main"], false, true, false),
            (vec!["--base", "main", "--train"], false, true, false),
            (vec!["--base", "main"], true, true, false),
            (vec!["--base", "main"], false, false, false),
            (vec!["--base", "main"], false, true, true),
            (vec!["--no-test-cache"], false, true, false),
            (vec!["--from", "test"], false, true, false),
            (vec!["--rules"], false, true, false),
            (vec!["--tests", "touched"], false, true, false),
            (vec!["--test-name", "nimbus::a::b"], false, true, false),
            (vec!["--tests", "scope"], false, true, true),
        ] {
            let args = args.into_iter().map(String::from).collect::<Vec<_>>();
            let mut opens = 0;
            let hit = eligible(&args, merge) && runner && {
                opens += 1;
                Store::fixture(tmp.path())
                    .unwrap()
                    .read(&record.key)
                    .is_some()
            };
            assert_eq!(hit, allowed);
            assert_eq!(opens, i32::from(allowed));
        }
    }

    // C1 exercises launch authorization with a populated cache.
    #[test]
    fn launch_checks_the_plan_and_runner_before_reusing_a_record() {
        let tmp = TempDir::with_prefix("launch").unwrap();
        let record = evidence::fixture();
        let session = Session::fixture(tmp.path()).unwrap();
        session.pending.lock().unwrap().fresh.push(record.clone());
        session.finish(true, true);
        let plans = [Plan {
            step: crate::check::drive::cargo_step(
                "test",
                &["nextest", "run", "--workspace", "--profile", "pr"],
                None,
            ),
            kind: Kind::Run,
        }];
        for (args, merge, runner, allowed) in [
            (vec!["--train", "--base", "main"], false, true, false),
            (vec!["--base", "main", "--train"], false, true, false),
            (vec!["--base", "main"], true, true, false),
            (vec!["--base", "main"], false, false, false),
            (vec!["--base", "main"], false, true, true),
            (vec!["--no-test-cache"], false, true, false),
            (vec!["--from", "test"], false, true, false),
            (vec!["--only", "test"], false, true, false),
            (vec!["--except", "doc"], false, true, false),
            (vec!["--resume"], false, true, false),
            (vec!["--sustained"], false, true, false),
            (vec!["--base-red"], false, true, false),
            (vec!["--rules"], false, true, false),
        ] {
            let args = args.into_iter().map(String::from).collect::<Vec<_>>();
            let launch = crate::check::tests::cache_runner(runner.then_some(tmp.path()));
            let session = Session::open_for_launch(&launch, &args, &plans, None, merge);
            assert_eq!(session.is_some(), allowed, "{args:?}");
            assert_eq!(
                session.and_then(|s| s.store.read(&record.key)).is_some(),
                allowed
            );
        }
    }
}
