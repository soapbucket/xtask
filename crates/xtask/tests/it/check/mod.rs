//! `cargo xtask check pr`: scoping from a fixture graph and the step runner with a stub.

use std::path::PathBuf;
use std::process::Command;

use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex};

use xtask::check::CargoInputs::Unread;
use xtask::check::{
    BATCH_EVIDENCE_DIR, BATCH_LOCK, BATCH_STATE, BatchDiff, BatchRunner, CargoInputs, CrateNode,
    DetachedRun, DocReaders, Evidence, EvidenceRun, Runner, Scope, StateLock, StateWrite, Step,
    StepContext, StepResult, StopHook, SystemRunner, WorkspaceGraph, doc_refs,
    graph_from_manifests, manifest_leaves_unsafe_lint, opts_into_unsafe, parse_batch_base,
    run_batch, run_check, step_command, test_profile_env, wrap_command,
};
use xtask::experiments::{Experiment, parse_readme};

mod base_red;
mod deadline;
mod drive;
mod features;
mod graph;
mod narrow;
mod parity;
mod plan_batch;
mod plan_only;
mod plan_pr;
mod runner;
mod scope;
mod select;
mod steps;

/// Runs `f` on its own thread and gives up after a deadline, so a mutant that makes the code
/// under test loop forever fails the test at once instead of hanging the whole test binary.
/// The deadline only guards the failure path: real calls finish in milliseconds. On a timeout the
/// worker thread is left spinning on purpose; that only happens while a test is already failing.
fn bounded<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    bounded_for(10, f)
}

/// [`bounded`] with its own limit, for a test that runs a real script.
pub(crate) fn bounded_for<T: Send + 'static>(
    secs: u64,
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || drop(tx.send(f())));
    rx.recv_timeout(std::time::Duration::from_secs(secs))
        .map_err(|e| format!("did not finish: {e}"))
}

/// `scope_for` under the deadline; a hang panics here.
fn scope_for(changed: &[PathBuf], graph: &WorkspaceGraph) -> Scope {
    scope_with(changed, graph, &DocReaders::default())
}

/// `scope_for` with a stub docs-reader table, under the deadline.
fn scope_with(changed: &[PathBuf], graph: &WorkspaceGraph, readers: &DocReaders) -> Scope {
    scope_full(changed, graph, readers, &Unread)
}

/// `scope_for` with a stub docs-reader table and root Cargo inputs, under the deadline.
fn scope_full(
    changed: &[PathBuf],
    graph: &WorkspaceGraph,
    readers: &DocReaders,
    cargo: &CargoInputs,
) -> Scope {
    let (changed, graph, readers, cargo) = (
        changed.to_vec(),
        graph.clone(),
        readers.clone(),
        cargo.clone(),
    );
    match bounded(move || xtask::check::scope_for(&changed, &graph, &readers, &cargo)) {
        Ok(scope) => scope,
        Err(e) => std::panic::panic_any(format!("scope_for {e}")),
    }
}

fn readers() -> DocReaders {
    let mut readers = DocReaders::default();
    for (name, refs) in [
        ("fable", &["docs/fable", "docs/api/v1.md"][..]),
        ("hearth", &["docs/limits.md"][..]),
    ] {
        readers.by_crate.insert(
            name.to_owned(),
            refs.iter().map(|r| (*r).to_owned()).collect(),
        );
    }
    readers
}

fn node(name: &str, deps: &[&str]) -> CrateNode {
    CrateNode {
        name: name.to_owned(),
        dir: format!("crates/{name}"),
        deps: deps.iter().map(|d| (*d).to_owned()).collect(),
        train_only: false,
        testing: ["fable", "hearth", "quarry", "sprout", "wisp"].contains(&name),
    }
}

fn graph() -> WorkspaceGraph {
    WorkspaceGraph {
        crates: vec![
            node("fable", &[]),
            node("sprout", &["fable"]),
            node("wisp", &["sprout"]),
            node("hearth", &["sprout"]),
            node("quarry", &["harbor"]),
            node("harbor", &["fable"]),
            node("xtask", &[]),
        ],
    }
}

fn paths(items: &[&str]) -> Vec<PathBuf> {
    items.iter().map(PathBuf::from).collect()
}

fn names(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

/// Lets steps prove they run at the same time: each one waits until `need` steps have arrived.
struct Rendezvous {
    need: usize,
    arrived: Mutex<usize>,
    all_here: Condvar,
}

impl Rendezvous {
    fn new(need: usize) -> Arc<Self> {
        Arc::new(Self {
            need,
            arrived: Mutex::new(0),
            all_here: Condvar::new(),
        })
    }

    /// Waits for the other steps. The 5 s limit is only a hang guard: a serial run never gets
    /// the second step started, so it fails here instead of hanging the test binary.
    #[expect(
        clippy::significant_drop_tightening,
        reason = "the guard is handed to the condvar and released there"
    )]
    fn meet(&self) -> Result<(), String> {
        let mut arrived = self.arrived.lock().map_err(|e| e.to_string())?;
        *arrived += 1;
        self.all_here.notify_all();
        let (_arrived, result) = self
            .all_here
            .wait_timeout_while(arrived, std::time::Duration::from_secs(5), |n| {
                *n < self.need
            })
            .map_err(|e| e.to_string())?;
        let timed_out = result.timed_out();
        if timed_out {
            return Err("steps did not run at the same time".to_owned());
        }
        Ok(())
    }
}

/// A one-shot signal between stub steps.
struct Signal {
    raised: Mutex<bool>,
    changed: Condvar,
}

impl Signal {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            raised: Mutex::new(false),
            changed: Condvar::new(),
        })
    }

    fn raise(&self) {
        if let Ok(mut raised) = self.raised.lock() {
            *raised = true;
        }
        self.changed.notify_all();
    }

    /// Waits for `raise`. The 5 s limit is only a hang guard.
    #[expect(
        clippy::significant_drop_tightening,
        reason = "the guard is handed to the condvar and released there"
    )]
    fn wait(&self) -> Result<(), String> {
        let raised = self.raised.lock().map_err(|e| e.to_string())?;
        let timed_out = self
            .changed
            .wait_timeout_while(raised, std::time::Duration::from_secs(5), |r| !*r)
            .map_err(|e| e.to_string())?
            .1
            .timed_out();
        if timed_out {
            return Err("signal never raised".to_owned());
        }
        Ok(())
    }
}

/// Makes the stub step `waiter` start only after the driver has set its stop flag (the stub's
/// stop hook raises `signal`), so a test can tell whether the driver stops the steps that had
/// not started.
#[derive(Clone)]
struct Ordering {
    waiter: &'static str,
    signal: Arc<Signal>,
}

#[derive(Clone)]
struct Stub {
    panicking: Option<&'static str>,
    ordering: Option<Ordering>,
    failing: Option<&'static str>,
    unspawnable: Option<&'static str>,
    changed: Vec<PathBuf>,
    ran: Arc<Mutex<Vec<Step>>>,
    detached_ran: Arc<Mutex<Vec<Step>>>,
    meeting: Option<(Vec<&'static str>, Arc<Rendezvous>)>,
    bases: Vec<String>,
    graph: Option<WorkspaceGraph>,
    missing_tools: Vec<&'static str>,
    readers: Result<DocReaders, String>,
    reader_calls: Arc<Mutex<u32>>,
    heavy: Option<String>,
    present: Vec<&'static str>,
    files: BTreeMap<String, String>,
    /// The files at the merge base; `None` refuses, as a runner that cannot read the base.
    base_files: Option<BTreeMap<String, String>>,
    experiments: Result<Vec<Experiment>, String>,
    /// The experiment sources [`Runner::experiment_files`] lists; empty reaches no experiment.
    experiment_files: Vec<&'static str>,
    native_unavailable: bool,
    /// A step name and what the stub does while that step runs, before its result.
    during: Option<(&'static str, During)>,
    /// Every crate's `tests/` sources for [`Runner::test_sources`]; `None` refuses the listing.
    test_sources: Option<Vec<String>>,
}

/// What a stub step does while it runs ([`Stub`]'s `during`), from any thread.
type During = Arc<dyn Fn() + Send + Sync>;

impl Stub {
    fn new(failing: Option<&'static str>, changed: &[&str]) -> Self {
        Self {
            failing,
            panicking: None,
            ordering: None,
            unspawnable: None,
            changed: paths(changed),
            ran: Arc::new(Mutex::new(Vec::new())),
            detached_ran: Arc::new(Mutex::new(Vec::new())),
            meeting: None,
            bases: Vec::new(),
            graph: None,
            missing_tools: Vec::new(),
            readers: Ok(DocReaders::default()),
            reader_calls: Arc::new(Mutex::new(0)),
            heavy: None,
            present: Vec::new(),
            files: BTreeMap::new(),
            base_files: None,
            experiments: Ok(Vec::new()),
            experiment_files: Vec::new(),
            native_unavailable: false,
            during: None,
            test_sources: None,
        }
    }

    /// The steps run so far, in the order they started.
    fn ran_steps(&self) -> Vec<Step> {
        self.ran.lock().map_or_default(|r| r.clone())
    }

    /// The steps started through [`Runner::detached`].
    fn detached_steps(&self) -> Vec<Step> {
        self.detached_ran.lock().map_or_default(|r| r.clone())
    }
}

/// What a stub step does, from any thread: record it, meet the others when named, then pass or
/// fail as configured.
fn stub_exec(stub: &Stub, step: &Step) -> Result<bool, String> {
    stub.ran
        .lock()
        .map_err(|e| e.to_string())?
        .push(step.clone());
    if let Some(order) = &stub.ordering
        && order.waiter == step.name
    {
        order.signal.wait()?;
    }
    if let Some((named, during)) = &stub.during
        && *named == step.name
    {
        during();
    }
    assert!(stub.panicking != Some(step.name), "stub step panics");
    if stub.unspawnable == Some(step.name) {
        return Err(format!("cargo: cannot spawn for {}", step.name));
    }
    if let Some((named, rendezvous)) = &stub.meeting
        && named.contains(&step.name)
    {
        rendezvous.meet()?;
    }
    Ok(stub.failing != Some(step.name))
}

impl Runner for Stub {
    fn simd_miri_ready(&mut self, _nightly: &str) -> bool {
        !self.missing_tools.contains(&"miri")
    }

    fn changed(&mut self, base: &str) -> Result<Vec<PathBuf>, String> {
        self.bases.push(base.to_owned());
        Ok(self.changed.clone())
    }
    fn graph(&mut self) -> Result<WorkspaceGraph, String> {
        Ok(self.graph.clone().unwrap_or_else(graph))
    }
    fn doc_readers(&mut self, _graph: &WorkspaceGraph) -> Result<DocReaders, String> {
        *self.reader_calls.lock().map_err(|e| e.to_string())? += 1;
        self.readers.clone()
    }
    fn read_file(&mut self, relative: &str) -> Result<Option<String>, String> {
        if let Some(text) = self.files.get(relative) {
            return Ok(Some(text.clone()));
        }
        Ok(match relative {
            ".config/tools.toml" => Some(TOOLS.to_owned()),
            ".config/nightly-toolchain" => Some(NIGHTLY.to_owned()),
            xtask::test_budget::HEAVY_FILE => self.heavy.clone(),
            other
                if self.present.contains(&other)
                    || (std::path::Path::new(other)
                        .extension()
                        .is_some_and(|e| e == "rs")
                        && self.changed.contains(&PathBuf::from(other))) =>
            {
                Some(String::new())
            }
            _ => None,
        })
    }
    fn base_file(&mut self, _base: &str, relative: &str) -> Result<Option<String>, String> {
        self.base_files
            .as_ref()
            .map(|files| files.get(relative).cloned())
            .ok_or_else(|| format!("stub has no base for {relative}"))
    }
    fn tool_version(&mut self, tool: &str) -> Option<String> {
        (!self.missing_tools.contains(&tool)).then(|| "9.9.9".to_owned())
    }
    fn test_sources(&mut self, dir: &str) -> Result<Vec<PathBuf>, String> {
        let all = self
            .test_sources
            .as_ref()
            .ok_or_else(|| format!("stub cannot list {dir}/tests"))?;
        let tests = std::path::Path::new(dir).join("tests");
        Ok(all
            .iter()
            .map(PathBuf::from)
            .filter(|p| p.starts_with(&tests))
            .collect())
    }
    fn experiment_inventory(&mut self) -> Result<Vec<Experiment>, String> {
        self.experiments.clone()
    }
    fn experiment_files(&mut self) -> Result<Vec<PathBuf>, String> {
        Ok(self.experiment_files.iter().map(PathBuf::from).collect())
    }
    fn run(&mut self, step: &Step) -> Result<bool, String> {
        stub_exec(self, step)
    }
    fn run_for_gate(&mut self, step: &Step) -> Result<StepResult, String> {
        let passed = self.run(step)?;
        let unavailable = self.native_unavailable
            && step.name == "simd-x86"
            && step.target.as_deref() == Some("native");
        Ok(if passed && unavailable {
            StepResult::NotRun("remote unavailable")
        } else if passed {
            StepResult::Ok(None)
        } else {
            StepResult::Failed
        })
    }
    fn stop_hook(&self) -> StopHook {
        let signal = self.ordering.as_ref().map(|o| Arc::clone(&o.signal));
        Arc::new(move || {
            if let Some(signal) = &signal {
                signal.raise();
            }
        })
    }
    fn detached(&self) -> DetachedRun {
        let stub = self.clone();
        Arc::new(move |step| {
            stub.detached_ran
                .lock()
                .map_err(|e| e.to_string())?
                .push(step.clone());
            stub_exec(&stub, step)
        })
    }
}

fn check(stub: &mut Stub, args: &[&str]) -> Result<(bool, Vec<String>), String> {
    let args = names(args);
    let mut owned = stub.clone();
    let (result, owned) = bounded(move || {
        let mut out = Vec::new();
        let result = run_check(&args, &mut owned, &mut out).map(|ok| (ok, out));
        (result, owned)
    })?;
    *stub = owned;
    let (ok, out) = result?;
    let text = String::from_utf8(out).map_err(|e| e.to_string())?;
    Ok((ok, text.lines().map(str::to_owned).collect()))
}

fn assert_failure_stops_test(
    failing: &'static str,
    changed: &str,
) -> Result<(Stub, Vec<String>), String> {
    let mut stub = Stub::new(Some(failing), &[changed]);
    let (ok, lines) = check(&mut stub, &[])?;
    assert!(!ok, "{failing}: {lines:?}");
    assert!(
        lines.iter().any(|line| line == "step test: not run"),
        "{failing}: {lines:?}"
    );
    Ok((stub, lines))
}

/// A scratch directory under the system temp dir, removed on drop.
struct Scratch(PathBuf, xtask::tempdir::TempDir);

impl Scratch {
    /// Creates a directory no other call shares, and never touches a path it did not create.
    fn new(tag: &str) -> Result<Self, String> {
        let dir = xtask::tempdir::TempDir::with_prefix(&format!("xtask-{tag}"))
            .map_err(|e| e.to_string())?;
        Ok(Self(dir.path().to_path_buf(), dir))
    }
}

#[test]
fn scratch_with_one_tag_twice_keeps_both() -> Result<(), String> {
    let first = Scratch::new("dup")?;
    put(&first.0.join("file"), "kept").map_err(|e| e.to_string())?;
    let second = Scratch::new("dup")?;
    assert_ne!(first.0, second.0);
    assert_eq!(first.1.path(), first.0);
    assert!(
        first.0.join("file").is_file(),
        "the second call deleted the first"
    );
    Ok(())
}

fn put(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    std::fs::File::create(path)?.write_all(text.as_bytes())
}

fn git(dir: &std::path::Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(dir)
        .output()
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git {args:?} failed: {stderr}"));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// A `TESTSLOT` script in `dir` that logs each call to `slot.log`, refuses a fourth call (so a
/// wrongly recursive wrapper ends at once) and then runs `body`.
fn slot_script(dir: &std::path::Path, body: &str) -> Result<PathBuf, String> {
    use std::os::unix::fs::PermissionsExt as _;
    let slot = dir.join("slot.sh");
    let log = dir.join("slot.log");
    let text = format!(
        "#!/bin/sh\necho x >> '{}'\n[ \"$(wc -l < '{}')\" -gt 3 ] && exit 97\n{body}\n",
        log.display(),
        log.display()
    );
    put(&slot, &text).map_err(|e| e.to_string())?;
    std::fs::set_permissions(&slot, std::fs::Permissions::from_mode(0o755))
        .map_err(|e| e.to_string())?;
    Ok(slot)
}

fn slot_calls(dir: &std::path::Path) -> usize {
    std::fs::read_to_string(dir.join("slot.log")).map_or(0, |t| t.lines().count())
}

/// Runs `xtask <args>` with `TESTSLOT` set and no cargo, so a direct run fails fast.
fn under_slot(slot: &std::path::Path, args: &[&str]) -> Result<std::process::Output, String> {
    Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(args)
        .env("TESTSLOT", slot)
        .env("CARGO", "/nonexistent/serverd-no-cargo")
        .env_remove("XTASK_UNDER_TESTSLOT")
        .output()
        .map_err(|e| e.to_string())
}

const TOOLS: &str = "[pr]\ncargo-vet = \"*\"\ncargo-nextest = \"*\"\n[batch]\ncargo-deny = \"*\"\n[on-demand]\ncargo-mutants = \"*\"\ncargo-fuzz = \"*\"\n";
const NIGHTLY: &str = "nightly-2026-10-13\n";

/// #6176: an experiment `dep` that path-depends on `quarry`, which depends on `hearth` (through a
/// `[target.*]` table), which depends on `fable`; `quarry` dev-depends on `sprout`.
const PATH_DEPENDENCY_FILES: &[(&str, &str)] = &[
    (
        "experiments/dep/Cargo.toml",
        "[package]\nname = \"dep\"\n[workspace]\n\n[dependencies]\n\
         quarry = { path = \"../../crates/quarry\", features = [\"testing\"] }\n",
    ),
    ("experiments/dep/Cargo.lock", ""),
    ("experiments/dep/src/main.rs", "fn main() {}\n"),
    (
        "crates/quarry/Cargo.toml",
        "[package]\nname = \"quarry\"\n[dependencies]\nhearth = { path = \"../hearth\" }\n\
         [dev-dependencies]\nsprout = { path = \"../sprout\" }\n",
    ),
    (
        "crates/hearth/Cargo.toml",
        "[package]\nname = \"hearth\"\n[target.'cfg(unix)'.dependencies]\n\
         fable = { path = \"../fable\" }\n",
    ),
];

/// Changes that reach `dep` in [`PATH_DEPENDENCY_FILES`] only through its path dependencies.
const PATH_DEPENDENCY_REACHES: &[&str] = &[
    "crates/quarry/src/lib.rs",
    "crates/quarry/Cargo.toml",
    "crates/hearth/src/lib.rs",
    "crates/fable/src/lib.rs",
    "crates/fable/Cargo.toml",
    "Cargo.toml",
];

/// Changes that do not reach `dep`: a dependency's tests, benches or Markdown, a crate only a
/// dependency's dev-dependencies name, and an unrelated crate.
const PATH_DEPENDENCY_MISSES: &[&str] = &[
    "crates/fable/tests/it/main.rs",
    "crates/quarry/benches/liseli_fina.rs",
    "crates/hearth/README.md",
    "crates/sprout/src/lib.rs",
    "crates/wisp/src/lib.rs",
];

/// The experiments a README header block names: `(folder, header lines)` pairs, each parsed as
/// `check batch` would parse the README of a folder that has a `Cargo.toml`.
fn experiments_of(readmes: &[(&str, &str)]) -> Result<Vec<Experiment>, String> {
    let mut all = readmes
        .iter()
        .map(|(name, header)| parse_readme(name, &format!("# {name}\n\n{header}\n"), true))
        .collect::<Result<Vec<_>, _>>()?;
    // The real scan lists folders in name order.
    all.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(all)
}

fn default_experiments() -> Vec<Experiment> {
    experiments_of(&[
        ("live-one", "Status: live"),
        (
            "old-one",
            "Status: archived at abc1234; rerun from that commit",
        ),
        ("python-one", "Status: live\nLang: python"),
    ])
    .unwrap_or_default()
}
const FUZZ_TABLE: &str = "[package]\nname = \"fable-fuzz\"\n[dependencies]\nlibfuzzer-sys = \"0.4\"\n[dependencies.fable]\npath = \"../crates/fable\"\n[[bin]]\nname = \"container\"\n";
const FUZZ_STORE: &str = "[package]\nname = \"sprout-fuzz\"\n[dependencies]\nsprout = { path = \"../crates/sprout\" }\n[[bin]]\nname = \"frame\"\n";
const FUZZ: &str = "[package]\nname = \"fable-fuzz\"\n[dependencies]\nfable = { path = \"../crates/fable\" }\nlibfuzzer-sys = \"0.4\"\n[[bin]]\nname = \"container\"\npath = \"fuzz_targets/container.rs\"\n";

/// The `TWO_PROCESS_SEEDS` override in [`BatchStub`].
#[derive(Clone)]
enum SeedsOverride {
    /// Read the variable from the test process's environment.
    FromEnv,
    /// Force the variable unset.
    Unset,
    /// Supply this value.
    Value(String),
}

/// A batch runner over the `Stub`: files, missing tools and unsafe crates are plain data.
#[derive(Clone)]
struct BatchStub {
    inner: Stub,
    files: BTreeMap<String, String>,
    experiments: Result<Vec<Experiment>, String>,
    missing: Vec<&'static str>,
    no_nightly: bool,
    no_miri: bool,
    unsafe_dirs: Vec<&'static str>,
    recorded: bool,
    dirty: bool,
    absent_dirs: Vec<String>,
    /// What `github_base` answers; `None` is a runner without GitHub access.
    github: Option<Result<(String, String), String>>,
    /// The note `batch_changes` returns: `Some` is the shallow fallback's unproven base.
    diff_note: Option<String>,
    /// The batch state file, shared by the clones a run hands to its step threads.
    state: Arc<Mutex<Option<String>>>,
    /// The commit `head` answers: [`STUB_HEAD`] unless a test moves it.
    head: String,
    /// The commit `batch_changes` diffs from: [`STUB_FROM`] unless a test moves it.
    from: String,
    /// With a root, the batch state and the batch diff are the real files under it, read and
    /// written by the [`SystemRunner`]; `state` is then unused.
    state_root: Option<PathBuf>,
    /// Overrides `TWO_PROCESS_SEEDS` for the plan.
    two_process_seeds: SeedsOverride,
}

impl BatchStub {
    fn new(changed: &[&str]) -> Self {
        let files = [
            (".config/tools.toml", TOOLS),
            (".config/nightly-toolchain", NIGHTLY),
            ("target/xtask/last-batch", "deadbeef\n"),
        ];
        Self {
            inner: Stub::new(None, changed),
            files: files
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .chain(
                    changed
                        .iter()
                        .filter(|path| {
                            std::path::Path::new(path)
                                .extension()
                                .is_some_and(|e| e == "rs")
                        })
                        .map(|path| ((*path).to_owned(), String::new())),
                )
                .collect(),
            experiments: Ok(default_experiments()),
            missing: Vec::new(),
            no_nightly: false,
            no_miri: false,
            unsafe_dirs: Vec::new(),
            recorded: false,
            dirty: false,
            absent_dirs: Vec::new(),
            github: None,
            diff_note: None,
            state: Arc::new(Mutex::new(None)),
            head: STUB_HEAD.to_owned(),
            from: STUB_FROM.to_owned(),
            state_root: None,
            two_process_seeds: SeedsOverride::FromEnv,
        }
    }

    /// The system runner over the real state root, when the stub has one.
    fn on_disk(&self) -> Option<SystemRunner> {
        self.state_root.clone().map(|root| SystemRunner { root })
    }

    /// The batch state file's text, empty when there is none.
    fn state(&self) -> String {
        self.state
            .lock()
            .map_or_default(|s| s.clone().unwrap_or_default())
    }
}

impl Runner for BatchStub {
    fn simd_miri_ready(&mut self, _nightly: &str) -> bool {
        !self.no_nightly && !self.no_miri
    }

    fn changed(&mut self, base: &str) -> Result<Vec<PathBuf>, String> {
        self.inner.changed(base)
    }
    fn graph(&mut self) -> Result<WorkspaceGraph, String> {
        self.inner.graph()
    }
    fn read_file(&mut self, relative: &str) -> Result<Option<String>, String> {
        if relative == BATCH_STATE {
            if let Some(mut disk) = self.on_disk() {
                return disk.read_file(relative);
            }
            return Ok(self.state.lock().map_err(|e| e.to_string())?.clone());
        }
        Ok(self.files.get(relative).cloned())
    }
    fn experiment_files(&mut self) -> Result<Vec<PathBuf>, String> {
        self.inner.experiment_files()
    }
    fn tool_version(&mut self, tool: &str) -> Option<String> {
        (!self.missing.contains(&tool)).then(|| "9.9.9".to_owned())
    }
    fn seeds(&mut self) -> Result<Option<String>, String> {
        match &self.two_process_seeds {
            SeedsOverride::FromEnv => Ok(std::env::var("TWO_PROCESS_SEEDS").ok()),
            SeedsOverride::Unset => Ok(None),
            SeedsOverride::Value(value) => Ok(Some(value.clone())),
        }
    }
    fn run(&mut self, step: &Step) -> Result<bool, String> {
        self.inner.run(step)
    }
    fn run_for_gate(&mut self, step: &Step) -> Result<StepResult, String> {
        self.inner.run_for_gate(step)
    }
    fn detached(&self) -> DetachedRun {
        self.inner.detached()
    }
    fn stop_hook(&self) -> StopHook {
        self.inner.stop_hook()
    }
}

impl BatchRunner for BatchStub {
    fn has_toolchain(&mut self, _nightly: &str) -> bool {
        !self.no_nightly
    }
    fn has_miri(&mut self, _nightly: &str) -> bool {
        !self.no_miri
    }
    fn has_unsafe(&mut self, dir: &str) -> Result<bool, String> {
        Ok(self.unsafe_dirs.contains(&dir))
    }
    fn dirty(&mut self) -> Result<bool, String> {
        Ok(self.dirty)
    }
    /// The shape of `fuzz_inventory::plan`: one step per `[[bin]]`, an error for a missing seed.
    fn fuzz_steps(&mut self) -> Result<Vec<Step>, String> {
        let manifest = self
            .files
            .get("fuzz/Cargo.toml")
            .cloned()
            .unwrap_or_default();
        let mut steps = Vec::new();
        for target in manifest
            .lines()
            .filter_map(|l| l.strip_prefix("name = \""))
            .filter_map(|l| l.strip_suffix('"'))
            .skip(1)
        {
            if self
                .absent_dirs
                .iter()
                .any(|d| d == &format!("fuzz/corpus/{target}"))
            {
                return Err(format!("missing seed fuzz/corpus/{target}/seed"));
            }
            steps.push(Step {
                name: "fuzz",
                args: Vec::new(),
                target: Some(target.to_owned()),
                rustdocflags: false,
                program: None,
            });
        }
        Ok(steps)
    }
    fn record_batch(&mut self) -> Result<(), String> {
        self.recorded = true;
        Ok(())
    }
    fn experiments(&mut self) -> Result<Vec<Experiment>, String> {
        self.experiments.clone()
    }
    fn github_base(&mut self) -> Result<(String, String), String> {
        self.github
            .clone()
            .unwrap_or_else(|| Err("no GitHub access in this runner".to_owned()))
    }
    fn head(&mut self) -> Result<String, String> {
        Ok(self.head.clone())
    }
    fn batch_changes(&mut self, base: &str) -> Result<BatchDiff, String> {
        Ok(BatchDiff {
            from: self.from.clone(),
            changed: self.inner.changed(base)?,
            note: self.diff_note.clone(),
        })
    }
    fn state_writer(&self) -> StateWrite {
        if let Some(disk) = self.on_disk() {
            return disk.state_writer();
        }
        let state = Arc::clone(&self.state);
        Arc::new(move |text| {
            *state.lock().map_err(|e| e.to_string())? = Some(text.to_owned());
            Ok(())
        })
    }
    fn lock_state(&mut self) -> Result<StateLock, String> {
        match self.on_disk() {
            Some(mut disk) => disk.lock_state(),
            None => Ok(Box::new(())),
        }
    }
}

/// The commit [`BatchStub`] tests and the one its diff is from.
const STUB_HEAD: &str = "1111111111111111111111111111111111111111";
const STUB_FROM: &str = "2222222222222222222222222222222222222222";

fn batch(stub: &mut BatchStub, args: &[&str]) -> Result<(bool, Vec<String>), String> {
    let args = names(args);
    let mut owned = stub.clone();
    let (result, owned) = bounded(move || {
        let mut out = Vec::new();
        let result = run_batch(&args, &mut owned, &mut out).map(|ok| (ok, out));
        (result, owned)
    })?;
    *stub = owned;
    let (ok, out) = result?;
    let text = String::from_utf8(out).map_err(|e| e.to_string())?;
    Ok((ok, text.lines().map(str::to_owned).collect()))
}

/// Like `batch`, but keeps the printed lines when the run ends in an error.
fn batch_raw(
    stub: &BatchStub,
    args: &[&str],
) -> Result<(Result<bool, String>, Vec<String>), String> {
    let args = names(args);
    let mut owned = stub.clone();
    bounded(move || {
        let mut out = Vec::new();
        let result = run_batch(&args, &mut owned, &mut out);
        let text = String::from_utf8_lossy(&out).into_owned();
        (result, text.lines().map(str::to_owned).collect())
    })
}

fn ran(stub: &BatchStub, name: &str) -> Vec<Step> {
    stub.inner
        .ran_steps()
        .into_iter()
        .filter(|s| s.name == name)
        .collect()
}

fn first_args(stub: &BatchStub, name: &str) -> Option<Vec<String>> {
    ran(stub, name).first().map(|s| s.args.clone())
}

/// The two orderings `check heavy` depends on, checked by position so a thread scheduling `fmt`
/// or `scorecard` anywhere cannot make it flake. Each missing step names itself.
fn heavy_chain_order(chain: &[&str]) -> Result<(), String> {
    let doc_at = chain
        .iter()
        .position(|n| *n == "doc")
        .ok_or("missing doc step")?;
    let test_at = chain
        .iter()
        .position(|n| *n == "test")
        .ok_or("missing test step")?;
    let budget_at = chain
        .iter()
        .position(|n| *n == "test-budget")
        .ok_or("missing test-budget step")?;
    if doc_at >= test_at {
        return Err(format!("doc must run before test: {chain:?}"));
    }
    if test_at >= budget_at {
        return Err(format!("test must run before test-budget: {chain:?}"));
    }
    Ok(())
}

#[test]
fn heavy_chain_order_refuses_a_missing_or_swapped_step() {
    assert_eq!(heavy_chain_order(&["doc", "test", "test-budget"]), Ok(()));
    // A step between them, or a thread step placed anywhere, is allowed.
    assert_eq!(
        heavy_chain_order(&[
            "fmt",
            "doc",
            "hosted-probe-build",
            "test",
            "vet",
            "test-budget"
        ]),
        Ok(())
    );
    let cases = [
        (vec!["doc", "test-budget"], "missing test step"),
        (vec!["doc", "test"], "missing test-budget step"),
        (vec!["test", "test-budget"], "missing doc step"),
        (
            vec!["doc", "test-budget", "test"],
            "test must run before test-budget",
        ),
        (
            vec!["test", "doc", "test-budget"],
            "doc must run before test",
        ),
    ];
    for (chain, needle) in cases {
        let error = heavy_chain_order(&chain).expect_err("refused");
        assert!(error.contains(needle), "{chain:?}: {error}");
    }
}

fn heavy_stub() -> BatchStub {
    let mut stub = BatchStub::new(&[]);
    stub.files.insert(
        xtask::test_budget::HEAVY_FILE.to_owned(),
        "[sprout]\nwork = \"budget_s=60 | slow\"\n".to_owned(),
    );
    stub
}

#[test]
fn heavy_plan_runs_the_tier_its_report_and_the_fuzz_smoke() -> Result<(), String> {
    let mut stub = heavy_stub();
    let mut out = Vec::new();
    assert!(xtask::check::run_heavy(&[], &mut stub, &mut out)?);
    assert_eq!(
        stub.inner
            .ran_steps()
            .iter()
            .map(|s| s.name)
            .collect::<Vec<_>>(),
        ["test-heavy", "heavy-report", "fuzz-all"]
    );
    Ok(())
}

/// #2711: `check heavy` runs exactly the heavy tier, then reports its times.
/// #4896: a heavy tier that holds a test reading the product binary builds it once, right before
/// the heavy suite; one without such a test builds nothing.
#[test]
fn check_heavy_builds_the_product_only_for_a_reading_test() -> Result<(), String> {
    for (heavy, want) in [
        (
            "[\"ember::it\"]\n\"tour_m4::tour_m4_rore_ruka\" = \"budget_s=60 | slow\"\n",
            &[
                "build-test-dev-node",
                "test-heavy",
                "heavy-report",
                "fuzz-all",
            ][..],
        ),
        (
            "[\"ember::it\"]\n\"tour_m1::other\" = \"budget_s=60 | slow\"\n",
            &["test-heavy", "heavy-report", "fuzz-all"][..],
        ),
    ] {
        let mut stub = BatchStub::new(&[]);
        stub.files
            .insert(xtask::test_budget::HEAVY_FILE.to_owned(), heavy.to_owned());
        let mut out = Vec::new();
        let ok = xtask::check::run_heavy(&[], &mut stub, &mut out)?;
        let text = String::from_utf8(out).map_err(|e| e.to_string())?;
        assert!(ok, "{text}");
        let ran = stub.inner.ran_steps();
        assert_eq!(
            ran.iter().map(|s| s.name).collect::<Vec<_>>(),
            want,
            "{text}"
        );
    }
    Ok(())
}

#[test]
fn check_heavy_runs_exactly_the_heavy_tier_then_reports() -> Result<(), String> {
    let mut stub = BatchStub::new(&[]);
    let heavy = "[\"nimbus::it\"]\n\"a::b\" = \"budget_s=60 | slow\"\n[sprout]\n\"c\" = \"budget_s=60 | slower\"\n";
    stub.files
        .insert(xtask::test_budget::HEAVY_FILE.to_owned(), heavy.to_owned());
    let mut out = Vec::new();
    assert!(xtask::check::run_heavy(&[], &mut stub, &mut out)?);
    let ran = stub.inner.ran_steps();
    assert_eq!(
        ran.iter().map(|s| s.name).collect::<Vec<_>>(),
        ["test-heavy", "heavy-report", "fuzz-all"]
    );
    assert_eq!(
        ran.first().map(|s| s.args.clone()),
        Some(names(&[
            "nextest",
            "run",
            "--profile",
            "heavy",
            "--workspace",
            "--features",
            "sprout/gcs,sprout/s3",
            "--locked",
            "--no-fail-fast",
            "--run-ignored",
            "all",
            "-E",
            "(binary_id(=nimbus::it) & test(=a::b)) | (binary_id(=sprout) & test(=c))",
        ]))
    );
    let text = String::from_utf8(out).map_err(|e| e.to_string())?;
    assert!(
        text.ends_with("check-result: ok=3 failed=0 not_run=0 held=0\n"),
        "{text}"
    );
    // An argument, a missing file and an empty tier are refused before any step runs.
    let mut refused = BatchStub::new(&[]);
    refused
        .files
        .insert(xtask::test_budget::HEAVY_FILE.to_owned(), heavy.to_owned());
    let usage = xtask::check::run_heavy(&names(&["--all"]), &mut refused, &mut Vec::new());
    assert_eq!(usage, Err(xtask::check::HEAVY_USAGE.to_owned()));
    refused.files.remove(xtask::test_budget::HEAVY_FILE);
    let none = xtask::check::run_heavy(&[], &mut refused, &mut Vec::new()).unwrap_err();
    assert!(none.contains(".config/heavy-tests.toml"), "{none}");
    refused.files.insert(
        xtask::test_budget::HEAVY_FILE.to_owned(),
        "# nothing listed\n".to_owned(),
    );
    let empty = xtask::check::run_heavy(&[], &mut refused, &mut Vec::new()).unwrap_err();
    assert!(empty.contains("empty"), "{empty}");
    assert_eq!(refused.inner.ran_steps().len(), 0);
    Ok(())
}

/// #2711, #6163: without the nightly toolchain the fuzz smoke is skipped with the install command
/// and never runs, the test tier and its report still ran, and the run passes. The `missing`
/// mark is the skip line now.
#[test]
fn check_heavy_marks_fuzz_missing_without_the_nightly_toolchain() -> Result<(), String> {
    let mut stub = BatchStub::new(&[]);
    stub.files.insert(
        xtask::test_budget::HEAVY_FILE.to_owned(),
        "[\"nimbus::it\"]\n\"a::b\" = \"budget_s=60 | slow\"\n".to_owned(),
    );
    stub.no_nightly = true;
    let mut out = Vec::new();
    assert!(xtask::check::run_heavy(&[], &mut stub, &mut out)?);
    let ran = stub.inner.ran_steps();
    assert_eq!(
        ran.iter().map(|s| s.name).collect::<Vec<_>>(),
        ["test-heavy", "heavy-report"]
    );
    let text = String::from_utf8(out).map_err(|e| e.to_string())?;
    let want = format!(
        "step fuzz-all: skipped: tool nightly-2026-10-13 not installed; install: {}",
        xtask::check::install_command("nightly-2026-10-13")
    );
    assert!(text.contains(&want), "{text}");
    assert!(
        text.ends_with("check-result: ok=3 failed=0 not_run=0 held=0\n"),
        "{text}"
    );
    Ok(())
}

// The metadata is parsed through the production graph reader, including on the base.
fn train_graph(marked: bool) -> Result<WorkspaceGraph, String> {
    let key = if marked {
        "[package.metadata.gate]\ntier = \"train\"\n"
    } else {
        ""
    };
    let manifests = [
        ("quarry", ""),
        ("gatekit", ""),
        ("xtask", "[dependencies]\ngatekit = { path = \"../gatekit\" }\n"),
        ("ember", "[dependencies]\nquarry = { path = \"../quarry\" }\ngatekit = { path = \"../gatekit\" }\n"),
        ("ivy", "[dev-dependencies]\nember = { path = \"../ember\" }\n"),
    ].map(|(name, deps)| (format!("crates/{name}"), format!(
        "[package]\nname = \"{name}\"\n{deps}{}[features]\ntesting = []\n",
        if matches!(name, "ember" | "ivy") { key } else { "" }
    )));
    graph_from_manifests(&manifests)
}

fn train_plan(
    graph: WorkspaceGraph,
    changed: &[&str],
    flags: &[&str],
) -> Result<(Vec<Step>, Vec<String>), String> {
    let mut stub = Stub::new(None, changed);
    stub.graph = Some(graph);
    let (ok, lines) = check(&mut stub, flags)?;
    assert!(ok, "{lines:?}");
    // fmt runs beside the chain, so compare plans in a stable order.
    let mut plan = stub.ran_steps();
    plan.sort_by(|a, b| (a.name, &a.args).cmp(&(b.name, &b.args)));
    Ok((plan, lines))
}

fn selected(step: &Step, package: &str) -> bool {
    step.args.windows(2).any(|w| w == ["-p", package])
        || (step.args.iter().any(|a| a == "--workspace")
            && !step.args.windows(2).any(|w| w == ["--exclude", package]))
}

/// The steps plain `check pr` defers to `check batch` on a diff with no durability or format
/// path (#5840): the manifest's `deferred` steps.
fn deferred_steps() -> Vec<&'static str> {
    xtask::config::active()
        .steps
        .iter()
        .filter(|def| def.deferred)
        .map(|def| def.name.as_str())
        .collect()
}

/// Asserts which steps select a train-tier package. A clippy-only dependent keeps clippy
/// and release-check, plus nextest for a package in the manifest's `packages.train_pr`. A step
/// plain `check pr` deferred to the batch, so absent from the plan, is not checked.
fn assert_train_steps(plan: &[Step], package: &str, full: bool) {
    let pr_tested = !full
        && xtask::config::active()
            .packages
            .train_pr
            .iter()
            .any(|p| p == package);
    for name in [
        "clippy",
        "release-check",
        "build-compile",
        "test-compile",
        "doc",
        "doc-default",
        "test-doc",
        "test",
        "test-doctests",
    ] {
        if deferred_steps().contains(&name) && !plan.iter().any(|s| s.name == name) {
            continue;
        }
        // One crate in scope: `clippy --all-targets` is its only test type check (#4928).
        let alone = plan
            .iter()
            .find(|s| s.name == "clippy")
            .is_some_and(|s| s.args.iter().filter(|a| *a == "-p").count() == 1);
        assert_eq!(
            plan.iter().any(|s| s.name == name && selected(s, package)),
            (full && !(alone && name == "test-compile"))
                || matches!(name, "clippy" | "release-check")
                || (pr_tested && name == "test"),
            "{package} {name}: {plan:?}"
        );
    }
}

const ALLOW: &str = "#![allow(unsafe_code, reason = \"x\")]\n";

fn program_step(program: Option<&'static str>) -> Step {
    Step {
        name: "terraform-x",
        args: Vec::new(),
        target: None,
        rustdocflags: false,
        program,
    }
}
