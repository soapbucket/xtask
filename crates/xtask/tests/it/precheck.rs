//! `cargo xtask precheck`: the fmt, hygiene, generated-page, fast path-triggered and clippy half
//! of `check pr` with a stub runner.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use xtask::check::{
    CrateNode, DetachedRun, DocReaders, PRECHECK_USAGE, Runner, Step, WorkspaceGraph, run_check,
    run_precheck,
};

/// Runs `f` on its own thread and gives up after a deadline, so a mutant that makes the code
/// under test loop forever fails the test at once instead of hanging the whole test binary.
fn bounded<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || drop(tx.send(f())));
    rx.recv_timeout(std::time::Duration::from_secs(10))
        .map_err(|e| format!("did not finish: {e}"))
}

/// A runner that records every step it is asked to run and fails one named step.
#[derive(Clone)]
struct Stub {
    /// The `step <name> [<target>]` label that fails; every other step passes.
    failing: Option<&'static str>,
    /// The label whose run returns a runner error instead of a pass or fail.
    erroring: Option<&'static str>,
    changed: Vec<PathBuf>,
    ran: Arc<Mutex<Vec<Step>>>,
    bases: Arc<Mutex<Vec<String>>>,
}

impl Stub {
    fn new(changed: &[&str]) -> Self {
        Self {
            failing: None,
            erroring: None,
            changed: changed.iter().map(PathBuf::from).collect(),
            ran: Arc::new(Mutex::new(Vec::new())),
            bases: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn failing(mut self, label: &'static str) -> Self {
        self.failing = Some(label);
        self
    }

    fn erroring(mut self, label: &'static str) -> Self {
        self.erroring = Some(label);
        self
    }

    /// The steps run so far, in the order they started.
    fn ran_steps(&self) -> Vec<Step> {
        self.ran.lock().map_or_default(|r| r.clone())
    }

    fn bases(&self) -> Vec<String> {
        self.bases.lock().map_or_default(|b| b.clone())
    }
}

/// Records `step` and passes or fails it as configured.
fn stub_exec(stub: &Stub, step: &Step) -> Result<bool, String> {
    stub.ran
        .lock()
        .map_err(|e| e.to_string())?
        .push(step.clone());
    let label = step
        .target
        .as_ref()
        .map_or_else(|| step.name.to_owned(), |t| format!("{} {t}", step.name));
    if stub.erroring == Some(label.as_str()) {
        return Err("typos: cannot spawn".to_owned());
    }
    Ok(stub.failing != Some(label.as_str()))
}

impl Runner for Stub {
    fn changed(&mut self, base: &str) -> Result<Vec<PathBuf>, String> {
        self.bases
            .lock()
            .map_err(|e| e.to_string())?
            .push(base.to_owned());
        Ok(self.changed.clone())
    }
    fn graph(&mut self) -> Result<WorkspaceGraph, String> {
        Ok(graph())
    }
    fn doc_readers(&mut self, _graph: &WorkspaceGraph) -> Result<DocReaders, String> {
        Ok(DocReaders::default())
    }
    fn read_file(&mut self, relative: &str) -> Result<Option<String>, String> {
        Ok(match relative {
            ".config/tools.toml" => Some("[pr]\ncargo-nextest = \"0.9.150\"\n".to_owned()),
            _ => None,
        })
    }
    fn tool_version(&mut self, _tool: &str) -> Option<String> {
        Some("9.9.9".to_owned())
    }
    fn run(&mut self, step: &Step) -> Result<bool, String> {
        stub_exec(self, step)
    }
    fn detached(&self) -> DetachedRun {
        let stub = self.clone();
        Arc::new(move |step| stub_exec(&stub, step))
    }
}

fn node(name: &str, deps: &[&str]) -> CrateNode {
    CrateNode {
        name: name.to_owned(),
        dir: format!("crates/{name}"),
        deps: deps.iter().map(|d| (*d).to_owned()).collect(),
        testing: ["fable", "hearth", "quarry", "sprout", "wisp"].contains(&name),
        train_only: false,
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

/// Runs `run_precheck` on a clone of `stub` under the deadline and returns the stub back.
fn precheck(stub: &Stub, args: &[&str]) -> Result<(bool, Vec<String>, Stub), String> {
    let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
    let mut owned = stub.clone();
    let (result, owned) = bounded(move || {
        let mut out = Vec::new();
        let result = run_precheck(&args, &mut owned, &mut out).map(|ok| (ok, out));
        (result, owned)
    })?;
    let (ok, out) = result?;
    let text = String::from_utf8(out).map_err(|e| e.to_string())?;
    Ok((ok, text.lines().map(str::to_owned).collect(), owned))
}

/// Runs `run_check` on a clone of `stub` under the deadline and returns the stub back.
fn check(stub: &Stub) -> Result<Stub, String> {
    let mut owned = stub.clone();
    bounded(move || {
        let mut out = Vec::new();
        drop(run_check(&[], &mut owned, &mut out));
        owned
    })
}

/// The steps precheck covers, in the order they started.
fn precheck_steps(steps: &[Step]) -> Vec<Step> {
    steps
        .iter()
        .filter(|s| {
            matches!(
                s.name,
                "fmt" | "hygiene" | "command-table" | "doc-links" | "notices"
            ) || s.name.starts_with("clippy")
        })
        .cloned()
        .collect()
}

/// The `step <name> [<target>]` label of `step`, as the runner sees it.
fn label(step: &Step) -> String {
    step.target
        .as_ref()
        .map_or_else(|| step.name.to_owned(), |t| format!("{} {t}", step.name))
}

/// A stable order for the steps `check pr` starts on their own threads.
fn sorted(mut steps: Vec<Step>) -> Vec<Step> {
    steps.sort_by(|a, b| (a.name, &a.target, &a.args).cmp(&(b.name, &b.target, &b.args)));
    steps
}

#[test]
fn unformatted_file_fails_naming_fmt() -> Result<(), String> {
    let stub = Stub::new(&["crates/wisp/src/lib.rs"]).failing("fmt");
    let (ok, lines, stub) = precheck(&stub, &[])?;
    assert!(!ok, "{lines:?}");
    assert_eq!(
        lines.last().map(String::as_str),
        Some("precheck failed: fmt")
    );
    let ran = stub.ran_steps();
    assert_eq!(ran.len(), 1, "a later step ran: {lines:?}");
    assert_eq!(ran.first().map(label).as_deref(), Some("fmt"));
    Ok(())
}

#[test]
fn taplo_typos_clippy_failures_name_their_step() -> Result<(), String> {
    for (failing, named, changed) in [
        ("hygiene taplo", "taplo", "crates/wisp/src/lib.rs"),
        ("hygiene typos", "typos", "crates/wisp/src/lib.rs"),
        ("clippy", "clippy", "crates/wisp/src/lib.rs"),
        (
            "clippy-sprout-s3-only",
            "clippy",
            "crates/sprout/src/lib.rs",
        ),
        (
            "clippy-sprout-conformance",
            "clippy",
            "crates/sprout/src/lib.rs",
        ),
    ] {
        let stub = Stub::new(&[changed]).failing(failing);
        let (ok, lines, stub) = precheck(&stub, &[])?;
        assert!(!ok, "{failing}: {lines:?}");
        assert_eq!(
            lines.last().map(String::as_str),
            Some(format!("precheck failed: {named}").as_str()),
            "{failing}: {lines:?}"
        );
        let ran = stub.ran_steps();
        // Nothing ran after the failure: the failing step is the last recorded and every
        // earlier step printed its own ok line.
        assert_eq!(ran.last().map(label).as_deref(), Some(failing), "{lines:?}");
        assert_eq!(
            lines.len(),
            ran.len() + 1,
            "{failing}: every passed step has a line, then the failure: {lines:?}"
        );
    }
    Ok(())
}

#[test]
fn scope_matches_check_pr() -> Result<(), String> {
    for changed in [
        &["crates/wisp/src/lib.rs"][..],
        &["crates/sprout/src/lib.rs", "crates/wisp/src/lib.rs"][..],
        &["docs/a.md"][..],
    ] {
        let stub = Stub::new(changed);
        let (_, lines, pre) = precheck(&stub, &[])?;
        let checked = check(&stub)?;
        assert_eq!(
            sorted(precheck_steps(&pre.ran_steps())),
            sorted(precheck_steps(&checked.ran_steps())),
            "{changed:?}: {lines:?}"
        );
    }
    Ok(())
}

#[test]
fn clean_tree_exits_zero() -> Result<(), String> {
    let (ok, lines, stub) = precheck(&Stub::new(&["crates/wisp/src/lib.rs"]), &[])?;
    assert!(ok, "{lines:?}");
    let labels: Vec<String> = stub
        .ran_steps()
        .iter()
        .map(|s| s.target.clone().unwrap_or_else(|| s.name.to_owned()))
        .collect();
    assert_eq!(
        labels,
        [
            "fmt",
            "taplo",
            "typos",
            "command-table",
            "doc-links",
            "clippy"
        ],
        "{lines:?}"
    );
    assert!(
        stub.bases() == ["origin/main".to_owned()],
        "{:?}",
        stub.bases()
    );
    for absent in ["doc", "test", "build-compile", "terraform-identity"] {
        assert!(
            stub.ran_steps().iter().all(|s| s.name != absent),
            "{absent} ran: {lines:?}"
        );
    }
    Ok(())
}

#[test]
fn docs_only_scope_skips_clippy() -> Result<(), String> {
    let (ok, lines, stub) = precheck(&Stub::new(&["docs/a.md"]), &[])?;
    assert!(ok, "{lines:?}");
    let labels: Vec<String> = stub.ran_steps().iter().map(label).collect();
    assert_eq!(
        labels,
        [
            "fmt",
            "hygiene taplo",
            "hygiene typos",
            "command-table",
            "doc-links"
        ],
        "{lines:?}"
    );
    assert_eq!(
        lines.last().map(String::as_str),
        Some("clippy: skipped (scope none)")
    );
    Ok(())
}

#[test]
fn unknown_flag_is_usage_error() {
    let mut stub = Stub::new(&[]);
    let args = ["--nope".to_owned()];
    let err = run_precheck(&args, &mut stub, &mut Vec::new())
        .expect_err("an unknown flag is a usage error");
    assert_eq!(err, PRECHECK_USAGE);
    let args = ["--base".to_owned()];
    let err = run_precheck(&args, &mut stub, &mut Vec::new())
        .expect_err("a missing --base value is a usage error");
    assert_eq!(err, PRECHECK_USAGE);
}

#[test]
fn runner_error_names_the_step_and_fails() -> Result<(), String> {
    let stub = Stub::new(&["crates/wisp/src/lib.rs"]).erroring("hygiene typos");
    let (ok, lines, stub) = precheck(&stub, &[])?;
    assert!(!ok, "{lines:?}");
    assert_eq!(
        lines.last().map(String::as_str),
        Some("precheck failed: typos: typos: cannot spawn")
    );
    // fmt and taplo passed and printed their lines before the error; clippy never ran.
    assert_eq!(stub.ran_steps().len(), 3, "{lines:?}");
    assert!(
        lines.iter().any(|l| l.starts_with("step fmt: ok")),
        "{lines:?}"
    );
    Ok(())
}

#[test]
fn custom_base_reaches_the_runner() -> Result<(), String> {
    let (ok, lines, stub) = precheck(
        &Stub::new(&["crates/wisp/src/lib.rs"]),
        &["--base", "other"],
    )?;
    assert!(ok, "{lines:?}");
    assert_eq!(stub.bases(), ["other".to_owned()]);
    Ok(())
}
