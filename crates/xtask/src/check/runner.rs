//! The runner that shells out to cargo and git: steps, deadlines, process trees and the
//! batch toolchain checks.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead as _, BufReader, IsTerminal as _, Read, Write};
use std::net::Shutdown;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::test_budget;

use super::batch_state::{key_fields, sha256_hex};
use super::deadline::{deadline_env, deadline_for, override_warning};
use super::graph::{DocReaders, WorkspaceGraph, graph_from_manifests, scan_doc_readers};
use super::{
    BATCH_LOCK, BATCH_STATE, BatchDiff, BatchRunner, DetachedRun, LAST_BATCH, Runner,
    SHELL_DEADLINE_ENV, StateLock, StateWrite, Step, manifest_leaves_unsafe_lint, opts_into_unsafe,
};

use super::steps;
use crate::config::Role;

/// Where `check batch` writes the captured stdout of evidence steps, relative to the root.
pub const BATCH_EVIDENCE_DIR: &str = "target/xtask/batch-evidence";

/// The binding of one `check batch` invocation: the fields of its `batch-plan:` line and a run id
/// made once for it (#5757).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvidenceRun {
    /// The commit the batch tests.
    pub head: String,
    /// The commit the diff is from.
    pub base: String,
    /// The digest of the full plan.
    pub plan: String,
    /// The number of steps in the full plan.
    pub steps: usize,
    /// The process id and start time of this invocation.
    pub run: String,
}

impl EvidenceRun {
    /// The run fields as written in an evidence header and passed to the reader.
    #[must_use]
    pub fn fields(&self) -> String {
        format!(
            "{} steps={} run={}",
            key_fields(&self.head, &self.base, &self.plan),
            self.steps,
            self.run
        )
    }
}

/// The evidence an invocation hands from its evidence steps to `demo-m5`: the run binding and the
/// sha256 of each written artifact.
#[derive(Debug)]
pub struct Evidence {
    run: EvidenceRun,
    digests: Mutex<BTreeMap<String, String>>,
}

impl Evidence {
    /// A new evidence memory for `run`.
    #[must_use]
    pub fn new(run: EvidenceRun) -> Self {
        Self {
            run,
            digests: Mutex::new(BTreeMap::new()),
        }
    }

    /// The invocation binding.
    #[must_use]
    pub fn run(&self) -> &EvidenceRun {
        &self.run
    }

    /// The sha256 of the artifact written for `step` in this invocation, when it passed.
    #[must_use]
    pub fn digest(&self, step: &str) -> Option<String> {
        self.digests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(step)
            .cloned()
    }

    fn insert_digest(&self, step: &str, digest: String) {
        self.digests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(step.to_owned(), digest);
    }
}

/// What `check batch` passes to each step beside the step itself (#5757).
#[derive(Clone, Debug)]
pub struct StepContext {
    /// The one seed count the plan parsed for the many-seed run and `demo-m5`.
    pub seeds: u64,
    /// This invocation's evidence memory.
    pub evidence: Option<Arc<Evidence>>,
}

/// The command that re-runs this program under `$TESTSLOT`, or `None` when `testslot` is unset
/// or this run is already the wrapped one.
#[must_use]
pub fn wrap_command(
    testslot: Option<&str>,
    already_wrapped: bool,
    this: &Path,
    args: &[String],
) -> Option<Vec<String>> {
    let slot = testslot.filter(|s| !s.is_empty() && !already_wrapped)?;
    let mut command = vec![slot.to_owned(), "--".to_owned(), this.display().to_string()];
    command.extend(args.iter().cloned());
    Some(command)
}

/// The environment a cargo test step needs so its test binaries load on this platform (#4788).
///
/// On arm64 macOS the executable maps at `0x1_0000_0000` and the dyld shared region starts at
/// `0x1_8000_0000`, so a test binary spanning more than about 2 GB cannot load. The e2e `it` binary
/// was 2.28 GB, 1.59 GB of it `__LINKEDIT`. Strip symbols on macOS and skip both the dSYM and
/// the line tables that stripping would discard. Panic locations still include `file:line`.
/// Only `test`, `nextest` and `mutants` build test binaries (including mutants' scratch copies).
/// Linux keeps the profile as written.
#[must_use]
pub fn test_profile_env(args: &[String], macos: bool) -> &'static [(&'static str, &'static str)] {
    let subcommand = args
        .iter()
        .map(String::as_str)
        .find(|a| !a.starts_with('+'));
    if macos && matches!(subcommand, Some("test" | "nextest" | "mutants")) {
        &[
            ("CARGO_PROFILE_TEST_DEBUG", "none"),
            ("CARGO_PROFILE_TEST_SPLIT_DEBUGINFO", "off"),
            ("CARGO_PROFILE_TEST_STRIP", "symbols"),
        ]
    } else {
        &[]
    }
}

/// Consumers of a gate invocation's staged product binary: the companion suite, the heavy suite,
/// a `run` step in `product.run_readers`, or the main suite when it selects the package that runs
/// the binary (`product.test_package`).
pub(super) fn reads_test_dev_node(step: &Step) -> bool {
    let Some(product) = crate::config::active().product.as_ref() else {
        return false;
    };
    let Some(package) = product.test_package.as_deref() else {
        return false;
    };
    let has_pair = |flag: &str, value: &str| step.args.windows(2).any(|args| args == [flag, value]);
    steps::is(step.name, Role::CompanionTests)
        || steps::is(step.name, Role::HeavyTests)
        || product.run_readers.iter().any(|r| r == step.name)
        || (steps::is(step.name, Role::Tests)
            && has_pair("--profile", test_budget::PROFILE)
            && (has_pair("-p", package)
                || (step.args.iter().any(|arg| arg == "--workspace")
                    && !has_pair("--exclude", package))))
}

pub(super) const E2E_JOBS: usize = 8;

/// The command [`run_step_within`] spawns for `step`, before it attaches the pipes. A cargo step
/// carries [`test_profile_env`] for a `macos` host; a step with a program of its own does not.
#[must_use]
pub fn step_command(root: &Path, step: &Step, macos: bool) -> Command {
    step_command_for_phase(root, step, macos, CargoPhase::Stock)
}

fn step_command_for_phase(root: &Path, step: &Step, macos: bool, phase: CargoPhase<'_>) -> Command {
    // `$CARGO` is a toolchain's own cargo, which does not read `+toolchain`; the rustup
    // proxy on `PATH` does.
    let program = match step.program {
        Some(tool) => tool.to_owned(),
        None if step.args.first().is_some_and(|a| a.starts_with('+')) => "cargo".to_owned(),
        None => std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned()),
    };
    let mut command = Command::new(program);
    command.args(&step.args).current_dir(root);
    if step.rustdocflags {
        command.env("RUSTDOCFLAGS", "-D warnings");
    }
    if step.program.is_none() {
        // No debug info in gate builds unless the manifest keeps it or the caller set it; the
        // macOS test profile below still overrides the test profile.
        command.envs(crate::config::active().gate.build_env_here());
        command.envs(test_profile_env(&step.args, macos).iter().copied());
        let target = std::env::var_os("CARGO_TARGET_DIR")
            .map_or_else(|| PathBuf::from("target"), PathBuf::from);
        if (steps::is(step.name, Role::Experiments) || steps::is(step.name, Role::ExperimentsTest))
            && let Some([_, dir]) = step
                .args
                .windows(2)
                .find(|pair| matches!(*pair, [flag, _] if flag == "--target-dir"))
        {
            command.env("CARGO_TARGET_DIR", dir).env(
                "CARGO_BUILD_BUILD_DIR",
                Path::new(dir).with_file_name("build"),
            );
        }
        let spec = steps::lookup(step.name);
        if steps::is(step.name, Role::ProductBuild) {
            command
                .arg("--target-dir")
                .arg(root.join(&target).join("demo"));
        }
        let beside_doc = matches!(phase, CargoPhase::Beside) && steps::is_doc(step.name);
        match spec.and_then(|spec| spec.target_dir) {
            // A step with a target of its own builds beside the others with its own lock: the
            // companion suite, a feature matrix group, the forwarded runs.
            Some(dir) if !steps::is(step.name, Role::ProductBuild) => {
                command.env("CARGO_TARGET_DIR", target.join(dir));
                // A beside step with no `jobs` of its own takes the CPUs `gate.beside` gives one.
                let beside_cpus = spec
                    .filter(|spec| spec.lane == steps::Lane::Beside)
                    .and_then(|_| crate::config::active().gate.beside.as_ref())
                    .map(|cap| cap.cpus);
                if std::env::var_os("CARGO_BUILD_JOBS").is_none()
                    && let Some(jobs) = spec.and_then(|spec| spec.jobs).or(beside_cpus)
                {
                    command.env("CARGO_BUILD_JOBS", jobs.to_string());
                }
            }
            _ if beside_doc => {
                // PR docs stay on the chain and share its build.
                command.env("CARGO_TARGET_DIR", target.join("doc-beside"));
            }
            _ => {}
        }
        if steps::is(step.name, Role::Miri) {
            // Miri removes RUSTC_WORKSPACE_WRAPPER before invoking Cargo. Override the
            // Cargo config key it would otherwise reload from .cargo/config.toml.
            command.env("CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER", "");
        }
    }
    // The manifest's `env` for this step (#5687): a target-specific entry applies to its target.
    if let Some(def) = crate::config::active().steps.iter().find(|def| {
        def.name == step.name
            && def
                .target
                .as_deref()
                .is_none_or(|t| step.target.as_deref() == Some(t))
    }) {
        command.envs(&def.env);
    }
    if steps::lookup(step.name).is_some_and(|spec| spec.def.seeds)
        && let Some(seeds) = &crate::config::active().repo.seeds
        && let Ok(value) = std::env::var(&seeds.env)
    {
        command.env(&seeds.env, value);
    }
    command
}

/// The product binary's name, from the manifest's `[product]`.
pub(super) fn product_bin() -> &'static str {
    crate::config::active()
        .product
        .as_ref()
        .map_or("product", |p| p.bin.as_str())
}

fn stage_test_dev_node(root: &Path, stdout: &[u8], destination: &Path) -> Result<(), String> {
    let executable = String::from_utf8_lossy(stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find_map(|message| {
            if message.get("reason")?.as_str()? != "compiler-artifact"
                || message.pointer("/target/name")?.as_str()? != product_bin()
            {
                return None;
            }
            let path = message.get("executable")?.as_str()?;
            (!path.is_empty()).then(|| root.join(path))
        })
        .ok_or_else(|| format!("Cargo did not report a {} executable", product_bin()))?;
    std::fs::copy(&executable, destination).map_err(|e| {
        format!(
            "cannot stage {} executable {}: {e}",
            product_bin(),
            executable.display()
        )
    })?;
    let metadata = destination.metadata().map_err(|e| e.to_string())?;
    #[cfg(unix)]
    let executable = {
        use std::os::unix::fs::PermissionsExt as _;
        metadata.permissions().mode() & 0o111 != 0
    };
    #[cfg(not(unix))]
    let executable = true;
    if !metadata.is_file() || metadata.len() == 0 || !executable {
        return Err(format!(
            "unusable staged {} executable {}",
            product_bin(),
            destination.display()
        ));
    }
    Ok(())
}

fn write_experiment_nextest_config(
    root: &Path,
    step: &Step,
    options: Options<'_>,
) -> Result<(), String> {
    if step.name != "experiments-test" {
        return Ok(());
    }
    let at = step
        .args
        .iter()
        .position(|arg| arg == "--config-file")
        .ok_or("experiments-test has no --config-file")?;
    let relative = step.args.get(at + 1).ok_or("--config-file has no path")?;
    let path = root.join(relative);
    let parent = path.parent().ok_or("config path has no parent")?;
    std::fs::create_dir_all(parent).map_err(|e| options.io_error(parent, &e))?;
    let source = std::fs::read_to_string(root.join(".config/nextest.toml"))
        .map_err(|e| options.io_error(Path::new(".config/nextest.toml"), &e))?;
    let name = relative
        .strip_prefix("target/xtask/experiments/")
        .and_then(|path| path.strip_suffix("/nextest.toml"))
        .ok_or("experiments-test config path does not name an experiment")?;
    let config: toml::Table =
        toml::from_str(&source).map_err(|e| format!(".config/nextest.toml: {e}"))?;
    let mut expected_pr = config
        .get("profile")
        .and_then(|profiles| profiles.get(test_budget::PROFILE))
        .and_then(toml::Value::as_table)
        .cloned()
        .ok_or(".config/nextest.toml has no [profile.pr]")?;
    expected_pr.remove("default-filter");
    expected_pr.remove("overrides");
    let pr = source
        .split_once("\n[profile.pr]\n")
        .map(|(_, rest)| rest)
        .ok_or(".config/nextest.toml has no literal [profile.pr] section")?;
    let pr = pr.split("\n[profile.inventory]").next().unwrap_or(pr);
    let mut generated =
        format!("[store]\ndir = \"../../target/experiments/nextest/{name}\"\n\n[profile.pr]\n");
    // Workspace filters and overrides can name binaries absent from the experiment.
    let mut in_pr = true;
    let mut in_override = false;
    for line in pr.lines() {
        let trimmed = line.trim_start();
        if let Some(header) = trimmed
            .strip_prefix("[[profile.")
            .or_else(|| trimmed.strip_prefix("[profile."))
        {
            in_pr = false;
            in_override =
                header.starts_with("pr.overrides]") || header.starts_with("pr.overrides.");
        }
        let default_filter = in_pr
            && trimmed
                .split_once('=')
                .is_some_and(|(key, _)| key.trim_end() == "default-filter");
        if !in_override && !default_filter {
            generated.push_str(line);
            generated.push('\n');
        }
    }
    let generated_config: toml::Table = toml::from_str(&generated)
        .map_err(|e| format!("{}: generated nextest config: {e}", path.display()))?;
    let generated_pr = generated_config
        .get("profile")
        .and_then(|profiles| profiles.get(test_budget::PROFILE))
        .and_then(toml::Value::as_table);
    if generated_pr != Some(&expected_pr) {
        return Err(format!(
            "{}: generated [profile.pr] differs from workspace settings after removing default-filter and overrides",
            path.display()
        ));
    }
    let mut file = std::fs::File::create(&path).map_err(|e| options.io_error(&path, &e))?;
    file.write_all(generated.as_bytes())
        .map_err(|e| options.io_error(&path, &e))
}

/// The runner that shells out to git and cargo from the workspace root.
#[derive(Debug)]
pub struct SystemRunner {
    /// The workspace root.
    pub root: PathBuf,
}

impl SystemRunner {
    fn rust_sources(&self, dir: &Path) -> Result<Vec<PathBuf>, String> {
        fn walk(root: &Path, dir: &Path, files: &mut Vec<PathBuf>) -> Result<(), String> {
            match std::fs::symlink_metadata(dir) {
                Ok(meta) if meta.is_symlink() => {
                    return Err(format!("{}: symlink in Rust sources", dir.display()));
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(format!("{}: {e}", dir.display())),
            }
            let entries = std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            for entry in entries {
                let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
                let path = entry.path();
                let kind = entry
                    .file_type()
                    .map_err(|e| format!("{}: {e}", path.display()))?;
                // A symlink could loop or point outside the crate; fail wide rather than follow it.
                if kind.is_symlink() {
                    return Err(format!("{}: symlink in Rust sources", path.display()));
                }
                if kind.is_dir() {
                    walk(root, &path, files)?;
                } else if path.extension().is_some_and(|e| e == "rs") {
                    if !kind.is_file() {
                        return Err(format!("{}: not a regular source file", path.display()));
                    }
                    let relative = path
                        .strip_prefix(root)
                        .map_err(|e| format!("{}: {e}", path.display()))?;
                    files.push(relative.to_path_buf());
                }
            }
            Ok(())
        }
        let mut files = Vec::new();
        walk(&self.root, &self.root.join(dir), &mut files)?;
        files.sort();
        Ok(files)
    }

    fn write_target(&self, relative: &str, text: &str) -> Result<(), String> {
        let path = self.root.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        let mut file =
            std::fs::File::create(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        file.write_all(text.as_bytes())
            .map_err(|e| format!("{}: {e}", path.display()))
    }

    fn git(&self, args: &[&str]) -> Result<String, String> {
        crate::git::run(&self.root, args)
    }
    /// The paths that differ between `commit` and the working tree, plus the untracked ones.
    fn changed_from(&self, commit: &str) -> Result<Vec<PathBuf>, String> {
        let diff = self.git(&[
            "-c",
            "core.quotePath=false",
            "diff",
            "--name-only",
            "--no-renames",
            "--no-ext-diff",
            commit,
        ])?;
        let untracked = self.git(&[
            "-c",
            "core.quotePath=false",
            "ls-files",
            "--others",
            "--exclude-standard",
        ])?;
        Ok(diff
            .lines()
            .chain(untracked.lines())
            .map(PathBuf::from)
            .collect())
    }

    /// The commit a batch diffs from: the merge base of `base` and `HEAD`, with no note. A burst
    /// host gets a shallow clone (#4955): it may hold the base commit with no history joining it
    /// to `HEAD`, so there is no merge base. A batch base is a main commit before the batch, an
    /// ancestor of `HEAD`, so its tree is the merge base's: the base itself, with a note saying
    /// so. This host cannot prove that ancestry, so the run records no `last-batch` (#4991), the
    /// commit is the `base=` of the `batch-plan:` line and the `batch-green:` record, and `work.py
    /// done --to green` proves it on GitHub before it records the batch: a diverged base never
    /// records green.
    ///
    /// # Errors
    ///
    /// The git error when the clone is complete, or a message naming the base and how to ship it
    /// when a shallow clone does not hold it.
    fn batch_from(&self, base: &str) -> Result<(String, Option<String>), String> {
        let error = match self.git(&["merge-base", "HEAD", base]) {
            Ok(merge_base) => return Ok((merge_base.trim().to_owned(), None)),
            Err(error) => error,
        };
        let shallow = self
            .git(&["rev-parse", "--is-shallow-repository"])
            .is_ok_and(|s| s.trim() == "true");
        if !shallow {
            return Err(error);
        }
        let commit = self
            .git(&[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{base}^{{commit}}"),
            ])
            .map_err(|lookup| {
                let repo = &crate::config::active().repo;
                format!(
                    "base {base} is not in this shallow clone; name it on the burst command line \
                     as {} ({}), which burst ships, or fetch more history ({error}; {})",
                    repo.batch_base
                        .as_deref()
                        .unwrap_or("the batch base branch"),
                    repo.batch_base_publish
                        .as_deref()
                        .unwrap_or("publish it first"),
                    lookup.trim()
                )
            })?;
        let commit = commit.trim().to_owned();
        let note = format!(
            "note: shallow clone: no history joins {base} to HEAD; the diff is from its tree \
             {commit}, which is the merge base when the base is an ancestor of HEAD, as a batch \
             base is; work.py done --to green checks that on GitHub"
        );
        Ok((commit, Some(note)))
    }
}

fn merge_base(root: &Path, base: &str) -> Result<String, String> {
    crate::git::run(root, &["merge-base", "HEAD", base]).map(|commit| commit.trim().to_owned())
}

pub(super) fn diff_check(
    root: &Path,
    base: &str,
    diagnostics: &mut dyn Write,
) -> Result<bool, String> {
    let commit = merge_base(root, base)?;
    let output = Command::new("git")
        .current_dir(root)
        .args(["diff", "--check", "--no-ext-diff", &commit, "--"])
        .output()
        .map_err(|e| format!("git diff --check: {e}"))?;
    diagnostics
        .write_all(&output.stdout)
        .map_err(|e| e.to_string())?;
    diagnostics
        .write_all(&output.stderr)
        .map_err(|e| e.to_string())?;
    Ok(output.status.success())
}

impl Runner for SystemRunner {
    fn early_build_root(&self) -> Option<&Path> {
        Some(&self.root)
    }

    fn standalone_root(&self) -> Option<&Path> {
        Some(&self.root)
    }

    fn simd_miri_ready(&mut self, nightly: &str) -> bool {
        self.has_toolchain(nightly) && self.has_miri(nightly)
    }

    fn changed(&mut self, base: &str) -> Result<Vec<PathBuf>, String> {
        self.changed_from(&merge_base(&self.root, base)?)
    }

    fn doc_readers(&mut self, graph: &WorkspaceGraph) -> Result<DocReaders, String> {
        scan_doc_readers(&self.root, graph)
    }

    fn resolved_features(
        &mut self,
        selection: &[String],
        dev: bool,
    ) -> Result<BTreeMap<String, BTreeSet<String>>, String> {
        let edges = if dev {
            "normal,build,dev"
        } else {
            "normal,build"
        };
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
        let output = Command::new(&cargo)
            .args([
                "tree", "--locked", "--prefix", "none", "--format", "{p}|{f}",
            ])
            .args(["--edges", edges])
            .args(selection)
            .current_dir(&self.root)
            .output()
            .map_err(|e| format!("{cargo} tree: {e}"))?;
        if !output.status.success() {
            return Err(format!(
                "cargo tree {}: {}",
                selection.join(" "),
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        Ok(super::features::parse_tree(&String::from_utf8_lossy(
            &output.stdout,
        )))
    }

    fn may_hold_doctests(&mut self, dir: &str) -> Result<bool, String> {
        super::features::crate_may_hold_doctests(&self.root, dir)
    }

    fn graph(&mut self) -> Result<WorkspaceGraph, String> {
        let crates = self.root.join("crates");
        let mut manifests = Vec::new();
        for entry in std::fs::read_dir(&crates).map_err(|e| format!("{}: {e}", crates.display()))? {
            let entry = entry.map_err(|e| e.to_string())?;
            if !entry.path().is_dir() {
                continue;
            }
            let manifest = entry.path().join("Cargo.toml");
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_name| "non-UTF-8 crate directory")?;
            let text = match std::fs::read_to_string(&manifest) {
                Ok(text) => text,
                Err(e)
                    if e.kind() == std::io::ErrorKind::NotFound
                        && self
                            .git(&[
                                "--literal-pathspecs",
                                "ls-files",
                                "-z",
                                "--",
                                &format!("crates/{name}/"),
                            ])?
                            .is_empty() =>
                {
                    // Branch switches can leave untracked build artifacts in old crates.
                    continue;
                }
                Err(e) => return Err(format!("{}: {e}", manifest.display())),
            };
            manifests.push((format!("crates/{name}"), text));
        }
        // `fuzz/` is a workspace member outside `crates/` (#3102).
        match std::fs::read_to_string(self.root.join("fuzz/Cargo.toml")) {
            Ok(text) => manifests.push(("fuzz".to_owned(), text)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("fuzz/Cargo.toml: {e}")),
        }
        manifests.sort();
        graph_from_manifests(&manifests)
    }

    fn base_file(&mut self, base: &str, relative: &str) -> Result<Option<String>, String> {
        let merge_base = self.git(&["merge-base", "HEAD", base])?;
        let merge_base = merge_base.trim();
        // An empty listing means the path does not exist at the merge base.
        let listed = self.git(&[
            "--literal-pathspecs",
            "ls-tree",
            "--name-only",
            merge_base,
            "--",
            relative,
        ])?;
        if listed.trim().is_empty() {
            return Ok(None);
        }
        self.git(&["show", &format!("{merge_base}:{relative}")])
            .map(Some)
    }

    fn read_file(&mut self, relative: &str) -> Result<Option<String>, String> {
        let path = self.root.join(relative);
        match std::fs::read_to_string(&path) {
            Ok(text) => Ok(Some(text)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }

    fn exists(&mut self, relative: &str) -> Result<bool, String> {
        match std::fs::metadata(self.root.join(relative)) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(format!("{relative}: {e}")),
        }
    }

    fn test_sources(&mut self, dir: &str) -> Result<Vec<PathBuf>, String> {
        self.rust_sources(&Path::new(dir).join("tests"))
    }

    fn sibling_modules(&mut self, dir: &str) -> Result<BTreeMap<PathBuf, Vec<String>>, String> {
        let src = Path::new(dir).join("src");
        let files = self.rust_sources(&src)?;
        super::narrow::sibling_modules(self, &src, &files)
    }

    fn tool_version(&mut self, tool: &str) -> Option<String> {
        crate::doctor::installed_version(tool)
    }

    fn readiness(
        &mut self,
        query: &crate::config::Readiness,
        file: Option<&str>,
    ) -> Result<Option<String>, String> {
        crate::readiness::reason(&self.root, query, file)
    }

    fn experiment_inventory(&mut self) -> Result<Vec<crate::experiments::Experiment>, String> {
        crate::experiments::read_all(&self.root)
    }

    fn experiment_files(&mut self) -> Result<Vec<PathBuf>, String> {
        let files: BTreeSet<PathBuf> = crate::experiments::tracked(&self.root)?
            .into_iter()
            .map(PathBuf::from)
            .filter(|path| {
                path.extension().is_some_and(|ext| ext == "rs")
                    || path
                        .file_name()
                        .is_some_and(|leaf| leaf == "Cargo.toml" || leaf == "Cargo.lock")
            })
            .collect();
        Ok(files.into_iter().collect())
    }

    fn run(&mut self, step: &Step) -> Result<bool, String> {
        run_step(&self.root, step, &mut std::io::stderr())
    }

    fn run_for_gate(&mut self, step: &Step) -> Result<super::StepResult, String> {
        self.run_for_gate_in(step, None)
    }

    fn run_for_gate_in(
        &mut self,
        step: &Step,
        context: Option<&StepContext>,
    ) -> Result<super::StepResult, String> {
        let raw = deadline_env(step).and_then(|env| std::env::var(env).ok());
        let run = run_step_overridden_detailed(
            &self.root,
            step,
            &mut super::drive::step_output(),
            raw.as_deref(),
            Options {
                context,
                ..Options::default()
            },
        )?;
        Ok(classify_native_simd(step, &run))
    }

    fn detached(&self) -> DetachedRun {
        self.detached_in(None)
    }

    fn detached_in(&self, context: Option<Arc<StepContext>>) -> DetachedRun {
        let root = self.root.clone();
        Arc::new(move |step| {
            if steps::experiment_member(step.name) {
                run_experiment(&root, step)
            } else {
                let raw = deadline_env(step).and_then(|env| std::env::var(env).ok());
                let options = Options {
                    phase: CargoPhase::Beside,
                    context: context.as_deref(),
                    ..Options::default()
                };
                run_step_overridden_detailed(
                    &root,
                    step,
                    &mut super::drive::step_output(),
                    raw.as_deref(),
                    options,
                )
                .map(|run| run.passed)
            }
        })
    }

    fn test_dev_node_runner(&self) -> Result<Option<DetachedRun>, String> {
        let scratch = crate::tempdir::TempDir::with_prefix("xtask-dev-node")
            .map_err(|e| format!("create dev-node scratch directory: {e}"))?;
        let root = self.root.clone();
        Ok(Some(Arc::new(move |step| {
            let path = scratch.path().join(product_bin());
            let raw = deadline_env(step).and_then(|env| std::env::var(env).ok());
            run_step_overridden_detailed(
                &root,
                step,
                &mut super::drive::step_output(),
                raw.as_deref(),
                Options {
                    dev_node: Some(&path),
                    ..Options::default()
                },
            )
            .map(|run| run.passed)
        })))
    }
}

/// `pid` and every process below it, from `ps`; empty when `ps` fails.
fn process_tree(pid: u32) -> Vec<u32> {
    let Ok(output) = Command::new("ps").args(["-axo", "pid=,ppid="]).output() else {
        return vec![pid];
    };
    let table: Vec<(u32, u32)> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace().map(str::parse::<u32>);
            Some((fields.next()?.ok()?, fields.next()?.ok()?))
        })
        .collect();
    let mut tree = vec![pid];
    let mut next = 0;
    while let Some(parent) = tree.get(next).copied() {
        next += 1;
        for (child, ppid) in &table {
            if *ppid == parent && !tree.contains(child) {
                tree.push(*child);
            }
        }
    }
    tree
}

/// Kills the step and every descendant found through `ps`, including ones that made their own
/// group (a script that runs `set -m`). Best effort: a process that already exited is fine.
pub(crate) fn kill_step_tree(pid: u32) {
    // The root comes first in the tree, so nothing forks while the rest are killed.
    for target in process_tree(pid) {
        kill_process(target);
    }
}

fn kill_process(pid: u32) {
    kill_target(&pid.to_string());
}

/// `target` is a process id, or a process group's id behind a minus sign.
fn kill_target(target: &str) {
    drop(
        Command::new("kill")
            .args(["-KILL", "--", target])
            .stderr(Stdio::null())
            .status(),
    );
}

/// The process group of a build that runs beside another step. It ends with the build, with a
/// cancel and with this process, and takes along a helper that got a new parent and closed the
/// build's output. A process that left the group (`setsid`), as a compile cache's server does, stays.
///
/// The group's leader is a shell that waits on a pipe from this process and kills the group when
/// the pipe closes. So the group ends when `kill` cannot be started, and when this process is
/// interrupted or killed: the terminal's Ctrl-C does not reach the group.
struct BuildGroup {
    leader: Child,
    pipe: Mutex<Option<ChildStdin>>,
}

impl BuildGroup {
    fn open() -> std::io::Result<Self> {
        let mut leader = Command::new("/bin/sh")
            .args(["-c", "read -r line; kill -KILL 0"])
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let pipe = Mutex::new(leader.stdin.take());
        Ok(Self { leader, pipe })
    }

    fn add(&self, command: &mut Command) -> std::io::Result<()> {
        let id = i32::try_from(self.leader.id()).map_err(std::io::Error::other)?;
        // A read from the terminal would stop a process outside its foreground group.
        command.process_group(id).stdin(Stdio::null());
        Ok(())
    }

    /// Ends the group in two ways, since either one can fail. The leader is not reaped yet, so its
    /// id still names this group.
    fn end(&self) {
        kill_target(&format!("-{}", self.leader.id()));
        self.close();
    }

    fn close(&self) {
        drop(
            self.pipe
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take(),
        );
    }
}

impl Drop for BuildGroup {
    fn drop(&mut self) {
        self.end();
        drop(self.leader.wait());
    }
}

/// The writer's identity survives descriptor inheritance and reparenting. The reader can
/// also be shut down locally, so reaching EOF does not depend on finding every writer.
struct DeadlineOutput {
    reader: UnixStream,
    writer_id: PathBuf,
    #[cfg(target_os = "macos")]
    _dir: crate::tempdir::TempDir,
}

impl DeadlineOutput {
    #[cfg(target_os = "linux")]
    fn open() -> std::io::Result<(Self, Stdio)> {
        use std::os::fd::AsRawFd as _;

        let (reader, writer) = UnixStream::pair()?;
        let writer_id = std::fs::read_link(format!("/proc/self/fd/{}", writer.as_raw_fd()))?;
        Ok((Self { reader, writer_id }, OwnedFd::from(writer).into()))
    }

    #[cfg(target_os = "macos")]
    fn open() -> std::io::Result<(Self, Stdio)> {
        let dir = crate::tempdir::TempDir::with_prefix("xt")?;
        let writer_id = dir.path().join("out");
        let listener = std::os::unix::net::UnixListener::bind(&writer_id)?;
        let reader = UnixStream::connect(&writer_id)?;
        let (writer, _) = listener.accept()?;
        Ok((
            Self {
                reader,
                writer_id,
                _dir: dir,
            },
            OwnedFd::from(writer).into(),
        ))
    }
}

#[cfg(target_os = "linux")]
fn output_holders(ids: &[&Path]) -> Vec<u32> {
    let Ok(processes) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    processes
        .flatten()
        .filter_map(|process| {
            let pid = process.file_name().to_str()?.parse::<u32>().ok()?;
            let mut fds = std::fs::read_dir(process.path().join("fd")).ok()?.flatten();
            fds.any(|fd| std::fs::read_link(fd.path()).is_ok_and(|id| ids.contains(&id.as_path())))
                .then_some(pid)
        })
        .collect()
}

#[cfg(target_os = "macos")]
fn output_holders(ids: &[&Path]) -> Vec<u32> {
    let Ok(out) = Command::new("/usr/sbin/lsof")
        .args(["-nP", "-t", "-a", "-U", "--"])
        .args(ids)
        .stderr(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| line.parse().ok())
        .collect()
}

fn expire_step(pid: u32, outputs: &[&DeadlineOutput], group: Option<&BuildGroup>) {
    kill_step_tree(pid);
    if let Some(group) = group {
        group.end();
    }
    let ids: Vec<&Path> = outputs.iter().map(|out| out.writer_id.as_path()).collect();
    for holder in output_holders(&ids) {
        if holder != std::process::id() {
            kill_process(holder);
        }
    }
    for out in outputs {
        drop(out.reader.shutdown(Shutdown::Read));
    }
}

fn output_reader<T: Read + Send + 'static>(
    tracked: Option<&DeadlineOutput>,
    pipe: Option<T>,
) -> Option<Box<dyn Read + Send + '_>> {
    if let Some(out) = tracked {
        Some(Box::new(&out.reader))
    } else {
        pipe.map(|reader| -> Box<dyn Read + Send> { Box::new(reader) })
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "synchronous gate supervisor polls a child that closed its pipes before exiting"
)]
fn wait_for_step(
    mut child: Child,
    deadline: Option<Duration>,
    drained: &Receiver<()>,
    outputs: &[&DeadlineOutput],
    stop: Option<&AtomicBool>,
    group: Option<&BuildGroup>,
) -> std::io::Result<(ExitStatus, bool)> {
    if let Some(stop) = stop {
        let start = Instant::now();
        let tick = Duration::from_millis(10);
        let mut output_drained = false;
        loop {
            let left = deadline.map(|limit| limit.saturating_sub(start.elapsed()));
            if stop.load(Ordering::SeqCst) || left.is_some_and(|time| time.is_zero()) {
                expire_step(child.id(), outputs, group);
                return child.wait().map(|status| (status, true));
            }
            let pause = left.map_or(tick, |time| time.min(tick));
            if output_drained {
                if let Some(status) = child.try_wait()? {
                    return Ok((status, false));
                }
                std::thread::sleep(pause);
            } else {
                output_drained = drained.recv_timeout(pause).is_ok();
            }
        }
    }
    let Some(limit) = deadline else {
        return child.wait().map(|status| (status, false));
    };
    let start = Instant::now();
    // Keep the child unreaped while output is open. Its PID still identifies this
    // step if the leader exits before a worker closes the last descriptor.
    if drained.recv_timeout(limit).is_ok() {
        loop {
            if let Some(status) = child.try_wait()? {
                return Ok((status, false));
            }
            let left = limit.saturating_sub(start.elapsed());
            if left.is_zero() {
                break;
            }
            std::thread::sleep(left.min(Duration::from_millis(10)));
        }
    }
    expire_step(child.id(), outputs, group);
    child.wait().map(|status| (status, true))
}

/// Runs one step from `root`: `cargo`, or its `program`; true when it exits 0.
/// Program, experiment, and cargo test steps have deadlines; see `step_deadline`.
pub(super) fn run_step(
    root: &Path,
    step: &Step,
    diagnostics: &mut dyn Write,
) -> Result<bool, String> {
    let raw = deadline_env(step).and_then(|env| std::env::var(env).ok());
    run_step_overridden(root, step, diagnostics, raw.as_deref())
}

/// `run_step` with the override text passed in: the step runs under [`deadline_for`], and an
/// ignored override is named on `diagnostics` first (#2026), but only for a step that has a
/// deadline to ignore it for.
///
/// # Errors
///
/// As [`run_step_within`].
pub fn run_step_overridden(
    root: &Path,
    step: &Step,
    diagnostics: &mut dyn Write,
    raw: Option<&str>,
) -> Result<bool, String> {
    run_step_overridden_detailed(root, step, diagnostics, raw, Options::default())
        .map(|run| run.passed)
}

// DetachedRun has a bool verdict and a setup error. Keep both across this private boundary.
const DISK_FULL: &str = "\0xtask:experiment-disk-full\0";

fn run_experiment(root: &Path, step: &Step) -> Result<bool, String> {
    let raw = deadline_env(step).and_then(|env| std::env::var(env).ok());
    let disk_full = Cell::new(false);
    let options = Options {
        phase: CargoPhase::Beside,
        experiment_disk_full: Some(&disk_full),
        ..Options::default()
    };
    // Real stderr, not a block: the disk-full marker depends on seeing the write error.
    let result =
        run_step_overridden_detailed(root, step, &mut std::io::stderr(), raw.as_deref(), options)
            .map(|run| run.passed);
    match result {
        Ok(false) if disk_full.get() => Err(DISK_FULL.to_owned()),
        Err(message) if disk_full.get() => Err(format!("{DISK_FULL}{message}")),
        other => other,
    }
}

pub(super) fn experiment_verdict(
    result: Result<bool, String>,
    disk_full: &mut bool,
) -> Result<bool, String> {
    if let Err(error) = &result
        && let Some(message) = error.strip_prefix(DISK_FULL)
    {
        *disk_full = true;
        return if message.is_empty() {
            Ok(false)
        } else {
            Err(message.to_owned())
        };
    }
    result
}

/// [`run_step_overridden`] keeping the exit status and the native unavailable marker.
fn run_step_overridden_detailed(
    root: &Path,
    step: &Step,
    diagnostics: &mut dyn Write,
    raw: Option<&str>,
    options: Options<'_>,
) -> Result<StepRun, String> {
    let deadline = deadline_for(step, raw);
    if let Some(env) = deadline_env(step)
        && let Some(warning) = override_warning(env, raw).filter(|_| deadline.is_some())
    {
        // A diagnostics line that cannot be written must not stop the step.
        drop(writeln!(diagnostics, "{warning}"));
    }
    run_step_detailed_within(root, step, diagnostics, deadline, options)
}

/// The gate's verdict for one step run. Only the native SIMD step inspects the unavailable
/// marker: exit `75` with the exact raw line is `NotRun`, the same marker with a success exit
/// is the `#5244` refusal, and every other failure, signal or timeout stays `Failed`.
fn classify_native_simd(step: &Step, run: &StepRun) -> super::StepResult {
    if step.name != "simd-x86" || step.target.as_deref() != Some("native") {
        return super::StepResult::from_passed(run.passed, None);
    }
    if run.passed {
        return if run.saw_unavailable {
            super::StepResult::Failed
        } else {
            super::StepResult::Ok(None)
        };
    }
    if run.status.and_then(|status| status.code()) == Some(75) && run.saw_unavailable {
        return super::StepResult::NotRun("remote unavailable");
    }
    super::StepResult::Failed
}

/// What one supervised step run reports to the gate: whether it passed, the exit status when
/// the child ended on its own, and whether its raw stderr held the native driver's exact
/// unavailable line.
struct StepRun {
    passed: bool,
    status: Option<ExitStatus>,
    saw_unavailable: bool,
}

/// `run_step` with an explicit deadline: past it the runner kills the step's process tree
/// and any surviving holders of captured output, then stops draining. `None` waits for EOF
/// and the step's exit.
///
/// # Errors
///
/// Returns a message when the step cannot be spawned, waited on, or its output captured.
pub fn run_step_within(
    root: &Path,
    step: &Step,
    diagnostics: &mut dyn Write,
    deadline: Option<Duration>,
) -> Result<bool, String> {
    run_step_detailed_within(root, step, diagnostics, deadline, Options::default())
        .map(|run| run.passed)
}

#[derive(Clone, Copy, Default)]
pub(super) enum CargoPhase<'a> {
    #[default]
    Stock,
    Beside,
    Build(usize),
    Lint(&'a Path),
    StoreClippy(&'a Path),
    ScheduledLint(&'a Path, usize, &'a Cell<bool>),
    ScheduledStore(&'a Path, usize),
    Limited(usize),
}

impl CargoPhase<'_> {
    /// Default scratch locations and job limits before the scheduler divides the lint budget.
    pub(super) fn scratch_dirs(self) -> Option<(PathBuf, PathBuf, &'static str)> {
        match self {
            Self::Lint(path) => Some((path.join("target"), path.join("build"), "8")),
            Self::StoreClippy(path) => {
                Some((path.join("matrix-target"), path.join("matrix-build"), "4"))
            }
            Self::ScheduledLint(path, ..) => Self::Lint(path).scratch_dirs(),
            Self::ScheduledStore(path, _) => Self::StoreClippy(path).scratch_dirs(),
            Self::Stock | Self::Beside | Self::Build(_) | Self::Limited(_) => None,
        }
    }

    pub(super) fn configure(self, command: &mut Command) {
        if let Some((target, build, jobs)) = self.scratch_dirs() {
            command
                .env("CARGO_TARGET_DIR", target)
                .env("CARGO_BUILD_BUILD_DIR", build)
                .env("CARGO_BUILD_JOBS", jobs);
        }
        let jobs = match self {
            Self::Stock | Self::Beside | Self::Lint(_) | Self::StoreClippy(_) => return,
            Self::Build(jobs) => {
                command.arg("--no-run");
                jobs
            }
            Self::ScheduledLint(_, jobs, _)
            | Self::ScheduledStore(_, jobs)
            | Self::Limited(jobs) => jobs,
        };
        command.env("CARGO_BUILD_JOBS", jobs.to_string());
    }
}

#[derive(Clone, Copy, Default)]
struct Options<'a> {
    capture: Option<&'a Capture>,
    phase: CargoPhase<'a>,
    stop: Option<&'a AtomicBool>,
    started: Option<&'a dyn Fn()>,
    dev_node: Option<&'a Path>,
    context: Option<&'a StepContext>,
    experiment_disk_full: Option<&'a Cell<bool>>,
}

impl Options<'_> {
    fn io_error(self, path: &Path, error: &std::io::Error) -> String {
        if error.kind() == std::io::ErrorKind::StorageFull
            && let Some(full) = self.experiment_disk_full
        {
            full.set(true);
        }
        format!("{}: {error}", path.display())
    }

    fn canceled(&self) -> bool {
        self.stop.is_some_and(|stop| stop.load(Ordering::SeqCst))
    }
}

pub(super) fn run_train_step(
    root: &Path,
    step: &Step,
    phase: CargoPhase<'_>,
    deadline: Option<Duration>,
    stop: &AtomicBool,
    started: Option<&dyn Fn()>,
    (dev_node, context): (Option<&Path>, Option<&StepContext>),
) -> Result<super::StepResult, String> {
    if !matches!(phase, CargoPhase::Build(_))
        && !steps::is(step.name, Role::Tests)
        && !steps::is(step.name, Role::CompanionTests)
        && let Some(env) = deadline_env(step)
        && let Some(warning) = override_warning(env, std::env::var(env).ok().as_deref())
    {
        // A diagnostics line that cannot be written must not stop the step.
        drop(writeln!(super::drive::step_output(), "{warning}"));
    }
    let options = Options {
        capture: None,
        phase,
        stop: Some(stop),
        started,
        dev_node,
        context,
        experiment_disk_full: None,
    };
    let run = run_step_detailed_within(
        root,
        step,
        &mut super::drive::step_output(),
        deadline,
        options,
    )?;
    if let CargoPhase::ScheduledLint(_, _, exited) = phase {
        // Only a drained, reaped child with a normal exit code establishes quiescence.
        exited.set(run.status.and_then(|status| status.code()).is_some());
    }
    Ok(classify_native_simd(step, &run))
}

pub(super) struct Capture {
    pub listing: bool,
    pub expected: Option<u64>,
    pub stdout: std::sync::OnceLock<Vec<u8>>,
}

/// Use the ordinary supervisor, including output deadlines and process cleanup,
/// for both discovery and narrowed executions.
pub(super) fn supervised(
    root: &Path,
    step: &Step,
    deadline: Option<Duration>,
    dev_node: Option<&Path>,
    capture: Option<&Capture>,
) -> Result<bool, String> {
    if deadline.is_some_and(|d| d.is_zero()) {
        return Ok(false);
    }
    let options = Options {
        capture,
        dev_node,
        ..Options::default()
    };
    run_step_detailed_within(
        root,
        step,
        &mut super::drive::step_output(),
        deadline,
        options,
    )
    .map(|run| run.passed)
}

pub(super) fn clear_junit(report: &Path) -> Result<(), String> {
    remove_junit(report).map_err(|e| format!("{}: {e}", report.display()))
}

fn remove_junit(report: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(report) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// [`run_step_within`] keeping the exit status and the native unavailable marker. In-process
/// steps have no child status and no stderr marker.
/// [`run_step_detailed_inner`] with the step's times, exit code and output copied into the run
/// log under its label.
fn run_step_detailed_within(
    root: &Path,
    step: &Step,
    diagnostics: &mut dyn Write,
    deadline: Option<Duration>,
    options: Options<'_>,
) -> Result<StepRun, String> {
    let label = super::select::step_label(step);
    let nextest = step.args.iter().any(|arg| arg == "nextest");
    crate::run_log::started(&label, nextest);
    let mut tee = crate::run_log::Tee {
        label: &label,
        inner: diagnostics,
    };
    let run = run_step_detailed_inner(root, step, &mut tee, deadline, options);
    if let Err(error) = &run {
        crate::run_log::output(&label, format!("{error}\n").as_bytes());
    }
    crate::run_log::ended(
        &label,
        run.as_ref()
            .ok()
            .and_then(|run| run.status)
            .and_then(|status| status.code()),
    );
    run
}

fn run_step_detailed_inner(
    root: &Path,
    step: &Step,
    diagnostics: &mut dyn Write,
    deadline: Option<Duration>,
    options: Options<'_>,
) -> Result<StepRun, String> {
    let ended = |passed| StepRun {
        passed,
        status: None,
        saw_unavailable: false,
    };
    if options.canceled() {
        return Ok(ended(false));
    }
    let spec = steps::lookup(step.name);
    if spec.is_some_and(|spec| spec.def.fetch_results)
        && let Err(why) = crate::results::fetch_for_gate(root)
    {
        // A step that reads result files does not start without them.
        writeln!(diagnostics, "results: {why}").map_err(|e| e.to_string())?;
        return Ok(ended(false));
    }
    if let Some(spec) = spec {
        if let Some(in_process) = spec.in_process {
            return in_process.run(root, step, diagnostics).map(ended);
        }
        if step.program.is_none()
            && step.args.is_empty()
            && let steps::Rules::InProcess(in_process) = spec.rules
        {
            return in_process.run(root, step, diagnostics).map(ended);
        }
    }
    // The deadline covers the setup below too: a suite may have only a little of it left.
    let entered = Instant::now();
    // A report this step will write is removed first, so a later step never reads a stale one.
    let build_only = matches!(options.phase, CargoPhase::Build(_));
    let evidence_spec = spec.is_some_and(|spec| spec.evidence);
    let evidence_file = root
        .join(BATCH_EVIDENCE_DIR)
        .join(format!("{}.out", step.name));
    let report = (!build_only && !options.capture.is_some_and(|c| c.listing))
        .then(|| {
            test_budget::report_of(root, &step.args).or_else(|| {
                // Only this run's report can satisfy the named-report step (#5840).
                steps::is(step.name, Role::NamedTests)
                    .then(|| test_budget::junit_path(root, super::narrow::NAMED_PROFILE))
            })
        })
        .flatten();
    if let Some(report) = &report {
        remove_junit(report).map_err(|e| options.io_error(report, &e))?;
    }
    write_experiment_nextest_config(root, step, options)?;
    let expected = options.capture.map_or_else(
        || {
            let s = spec?;
            s.expected_passes
        },
        |c| c.expected,
    );
    let mut command = step_command_for_phase(root, step, cfg!(target_os = "macos"), options.phase);
    if options.capture.is_some_and(|c| c.listing) {
        command.env("CARGO_NET_OFFLINE", "true");
    }
    options.phase.configure(&mut command);
    if let Some(env) = crate::config::active()
        .product
        .as_ref()
        .and_then(|p| p.test_env.as_deref())
    {
        // Only a consumer of this gate's staged binary sees the variable, as an absolute path.
        command.env_remove(env);
        if let Some(path) = options.dev_node.filter(|_| {
            !build_only
                && !options.capture.is_some_and(|capture| capture.listing)
                && reads_test_dev_node(step)
        }) {
            command.env(env, std::path::absolute(path).map_err(|e| e.to_string())?);
        }
    }
    let stage_node = options
        .dev_node
        .filter(|_| !build_only && steps::is(step.name, Role::ProductBuild));
    let capture_stdout = expected.is_some() || stage_node.is_some() || options.capture.is_some();
    // Stdout nobody captures would reach the terminal from the child; a step in a block sends
    // it to the block instead, so the block holds both streams.
    let forward = (!capture_stdout).then(super::drive::bound_block).flatten();
    // Outside a block, stdout reaches the terminal through xtask while a run log is open, so the
    // log sees it too.
    let echo = !capture_stdout && forward.is_none() && crate::run_log::active();
    let pipe_stdout = capture_stdout || forward.is_some() || echo;
    let program = command.get_program().to_string_lossy().into_owned();
    let capture_socket = || DeadlineOutput::open().map_err(|e| format!("{program}: capture: {e}"));
    let mut tracked_stderr = None;
    let mut tracked_stdout = None;
    if deadline.is_some() || options.stop.is_some() {
        let (output, writer) = capture_socket()?;
        tracked_stderr = Some(output);
        command.stderr(writer);
        if pipe_stdout {
            let (output, writer) = capture_socket()?;
            tracked_stdout = Some(output);
            command.stdout(writer);
        }
    } else {
        command.stderr(Stdio::piped());
        if pipe_stdout {
            command.stdout(Stdio::piped());
        }
    }
    if std::io::stderr().is_terminal() && std::env::var_os("CARGO_TERM_COLOR").is_none() {
        command.env("CARGO_TERM_COLOR", "always");
    }
    let label = step
        .target
        .as_ref()
        .map_or_else(|| step.name.to_owned(), |t| format!("{} {t}", step.name));
    if options.canceled() {
        return Ok(ended(false));
    }
    if !build_only && evidence_spec {
        match std::fs::remove_file(&evidence_file) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("{}: {e}", evidence_file.display())),
        }
    }
    if let Some(context) = options.context
        && spec.is_some_and(|spec| spec.def.seeds)
        && let Some(seeds) = &crate::config::active().repo.seeds
    {
        command.env(&seeds.env, context.seeds.to_string());
    }
    let reads_evidence = spec.is_some_and(|spec| {
        !spec.reads.is_empty()
            && spec
                .def
                .evidence_args
                .first()
                .is_some_and(|flag| step.args.contains(flag))
    });
    let evidence_reader = if !build_only && reads_evidence {
        let name = step.name;
        let context = options
            .context
            .ok_or_else(|| format!("{name}: evidence mode without a batch evidence run"))?;
        let evidence = context
            .evidence
            .as_ref()
            .ok_or_else(|| format!("{name}: evidence mode without a batch evidence run"))?;
        let reads = spec.map_or(&[][..], |spec| spec.reads.as_slice());
        let mut digests = Vec::new();
        let mut missing = Vec::new();
        for read in reads {
            if let Some(digest) = evidence.digest(read) {
                digests.push(format!("{read}={digest}"));
            } else {
                missing.push(*read);
            }
        }
        if !missing.is_empty() {
            return Err(format!(
                "{name}: no evidence digest for {} in this run",
                missing.join(", ")
            ));
        }
        Some((evidence.run().fields(), digests.join(",")))
    } else {
        None
    };
    if let Some((run_fields, digests)) = &evidence_reader {
        command.env("XTASK_BATCH_EVIDENCE_RUN", run_fields);
        command.env("XTASK_BATCH_EVIDENCE_SHA256", digests);
    }
    // A step stays in the terminal's foreground group so Ctrl-C reaches it. A build that runs
    // early has a group of its own, so that canceling it ends everything it started.
    let group = build_only
        .then(BuildGroup::open)
        .transpose()
        .map_err(|e| format!("{program}: process group: {e}"))?;
    if let Some(group) = &group {
        group
            .add(&mut command)
            .map_err(|e| format!("{program}: process group: {e}"))?;
    }
    let mut child = command
        .spawn()
        .map_err(|e| format!("{program}: cannot spawn: {e}"))?;
    // The command holds the socket writers for reuse. Only the child should inherit them.
    drop(command);
    let outputs: Vec<_> = [&tracked_stderr, &tracked_stdout]
        .into_iter()
        .filter_map(Option::as_ref)
        .collect();
    if options.canceled() {
        expire_step(child.id(), &outputs, group.as_ref());
        child
            .wait()
            .map_err(|e| format!("{program}: cannot wait: {e}"))?;
        return Ok(ended(false));
    }
    let Some(mut stderr) = output_reader(tracked_stderr.as_ref(), child.stderr.take()) else {
        expire_step(child.id(), &outputs, group.as_ref());
        child
            .wait()
            .map_err(|e| format!("{program}: cannot wait: {e}"))?;
        return Err("step stderr pipe missing".to_owned());
    };
    let stdout = output_reader(tracked_stdout.as_ref(), child.stdout.take());
    if let Some(started) = options.started {
        started();
    }
    // Drain stdout beside stderr so a full pipe never stalls the child.
    let left = deadline.map(|limit| limit.saturating_sub(entered.elapsed()));
    let (captured, summary, status) = std::thread::scope(|scope| {
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let (stop, group) = (options.stop, group.as_ref());
        let waiter =
            scope.spawn(move || wait_for_step(child, left, &done_rx, &outputs, stop, group));
        let reader = stdout.map(|mut out| {
            let forward = forward.clone();
            let label = &label;
            scope.spawn(move || {
                if let Some(block) = forward {
                    forward_stdout(&mut out, &block, label).map(|()| Vec::new())
                } else if echo {
                    echo_stdout(&mut out, label).map(|()| Vec::new())
                } else {
                    let mut text = Vec::new();
                    out.read_to_end(&mut text).map(|_| text)
                }
            })
        });
        let captured = capture_stderr(
            &mut stderr,
            diagnostics,
            options.experiment_disk_full.is_some(),
        );
        if captured.is_err() && (deadline.is_some() || stop.is_some()) {
            // A failed diagnostics sink must not make an open writer look drained.
            drop(std::io::copy(&mut stderr, &mut std::io::sink()));
        }
        drop(stderr);
        let summary = reader.map(|r| {
            r.join()
                .unwrap_or_else(|_| Err(std::io::Error::other("stdout reader panicked")))
        });
        let _sent = done_tx.send(());
        let status = waiter
            .join()
            .unwrap_or_else(|_| Err(std::io::Error::other("step supervisor panicked")));
        (captured, summary, status)
    });
    // Nothing the build started may outlive it, since a later cancel could not reach it.
    drop(group);
    let (status, timed_out) = status.map_err(|e| format!("{program}: cannot wait: {e}"))?;
    if let Some(full) = options.experiment_disk_full
        && captured.as_ref().map_or_else(
            |error| error.kind() == std::io::ErrorKind::StorageFull,
            |capture| (timed_out || !status.success()) && capture.disk_full,
        )
    {
        full.set(true);
    }
    if options.canceled() {
        return Ok(ended(false));
    }
    // `test-budget` does not run after a failed test step, so a flake in a red run prints here.
    if !status.success()
        && report.is_some_and(|r| r == test_budget::junit_path(root, test_budget::PROFILE))
    {
        test_budget::write_flakes_of_failed_run(root, diagnostics);
    }
    if timed_out {
        let secs = deadline.map_or(0, |d| d.as_secs());
        writeln!(
            diagnostics,
            "step {label}: no exit within {secs}s ({}); stopped output capture",
            deadline_env(step).unwrap_or(SHELL_DEADLINE_ENV)
        )
        .map_err(|e| e.to_string())?;
        return Ok(StepRun {
            passed: false,
            status: None,
            saw_unavailable: false,
        });
    }
    let captured = captured.map_err(|e| format!("{status}: stderr capture: {e}"))?;
    let summary = summary
        .transpose()
        .map_err(|e| format!("{status}: stdout: {e}"))?;
    if let (Some(want), Some(summary)) = (expected, summary.as_deref()) {
        let text = String::from_utf8_lossy(summary);
        write!(diagnostics, "{text}").map_err(|e| e.to_string())?;
        // Summed over every `test result:` line: a shared-build ignored step runs each `it`
        // binary of the workspace, and those that match no filter print `0 passed` (#4955).
        let counts = crate::libtest::parse_libtest_sum(&text);
        if status.success() && counts.map(|(passed, failed, _)| (passed, failed)) != Some((want, 0))
        {
            writeln!(
                diagnostics,
                "step {label}: expected {want} passed and 0 failed, libtest reported {counts:?}"
            )
            .map_err(|e| e.to_string())?;
            return Ok(StepRun {
                passed: false,
                status: Some(status),
                saw_unavailable: captured.saw_unavailable,
            });
        }
    }
    if status.success()
        && !build_only
        && evidence_spec
        && let Some(context) = options.context
        && let Some(evidence) = &context.evidence
    {
        let summary = summary.as_deref().unwrap_or_default();
        let run = evidence.run();
        let mut bytes =
            format!("batch-evidence v1 step={} {}\n", step.name, run.fields()).into_bytes();
        bytes.extend_from_slice(summary);
        let dir = root.join(BATCH_EVIDENCE_DIR);
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        replace_file(&evidence_file, &bytes)?;
        evidence.insert_digest(step.name, sha256_hex(&bytes));
    }
    if let Some(path) = stage_node
        && status.success()
        && let Err(error) = stage_test_dev_node(root, summary.as_deref().unwrap_or_default(), path)
    {
        writeln!(diagnostics, "step {label}: {error}").map_err(|e| e.to_string())?;
        return Ok(StepRun {
            passed: false,
            status: Some(status),
            saw_unavailable: captured.saw_unavailable,
        });
    }
    if let (Some(capture), Some(bytes)) = (options.capture, summary) {
        if !capture.listing && expected.is_none() {
            diagnostics.write_all(&bytes).map_err(|e| e.to_string())?;
        }
        if capture.stdout.set(bytes).is_err() {
            return Err("duplicate test output".to_owned());
        }
    }
    if !status.success() {
        let tail = &captured.tail;
        // ExitStatus's Display includes the terminating signal on Unix. Keep the full
        // status rather than reducing it to success(), even when the child said nothing.
        let stderr = if tail.is_empty() {
            " <empty>".to_owned()
        } else {
            format!("\n{}", String::from_utf8_lossy(tail))
        };
        // Start on a new line when the child's last forwarded line had no newline.
        let lead = if tail.last().is_some_and(|b| *b != b'\n') {
            "\n"
        } else {
            ""
        };
        // The log already holds this output; it keeps only the status line.
        crate::run_log::output(&label, format!("step {label}: {status}\n").as_bytes());
        crate::run_log::muted(|| {
            writeln!(
                diagnostics,
                "{lead}step {label}: {status}; stderr tail:{stderr}"
            )
        })
        .map_err(|e| format!("{status}: cannot print diagnostics: {e}"))?;
    }
    Ok(StepRun {
        passed: status.success(),
        status: Some(status),
        saw_unavailable: captured.saw_unavailable,
    })
}

/// Copies a child's stdout into its step's block as it arrives, so the block keeps the order of
/// the two streams.
/// Copies a child's stdout to xtask's stdout as it arrives, and into the run log under the
/// step's `label`.
fn echo_stdout(source: &mut dyn Read, label: &str) -> std::io::Result<()> {
    let mut chunk = [0_u8; 4096];
    loop {
        match source.read(&mut chunk) {
            Ok(0) => return Ok(()),
            Ok(n) => {
                let bytes = chunk.get(..n).unwrap_or_default();
                let mut out = std::io::stdout().lock();
                out.write_all(bytes)?;
                out.flush()?;
                crate::run_log::output(label, bytes);
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

/// The bytes also go to the run log under the step's `label`.
fn forward_stdout(
    source: &mut dyn Read,
    block: &super::drive::BlockHandle,
    label: &str,
) -> std::io::Result<()> {
    let mut chunk = [0_u8; 4096];
    loop {
        match source.read(&mut chunk) {
            Ok(0) => return Ok(()),
            Ok(n) => {
                let bytes = chunk.get(..n).unwrap_or_default();
                block.write(super::drive::Stream::Out, bytes);
                crate::run_log::output(label, bytes);
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

/// The forwarded stderr's final 2 KiB, and whether its raw stream held the native driver's
/// exact unavailable line at the start of a line.
pub(super) struct CapturedStderr {
    tail: Vec<u8>,
    saw_unavailable: bool,
    disk_full: bool,
}

fn disk_full_diagnostic(tail: &[u8], previous_len: usize, eof: bool) -> bool {
    let boundary = |byte: &u8| !byte.is_ascii_alphanumeric() && *byte != b'_';
    [
        b"No space left on device".as_slice(),
        b"ENOSPC",
        b"os error 28",
    ]
    .into_iter()
    .any(|marker| {
        // A marker ending at the previous chunk's edge still needs its right boundary.
        tail.windows(marker.len())
            .enumerate()
            .skip(previous_len.saturating_sub(marker.len()))
            .any(|(start, window)| {
                window == marker
                    && start
                        .checked_sub(1)
                        .and_then(|i| tail.get(i))
                        .is_none_or(boundary)
                    && tail.get(start + marker.len()).map_or(eof, boundary)
            })
    })
}

/// Forwards stderr by line, flushing at 4 KiB even without a newline; keeps its final 2 KiB.
/// Tracks the start of each raw line across chunk boundaries, so a marker that begins partway
/// through a 4 KiB chunk, a long line that ends in the same text, or one echoed in the tail is
/// never mistaken for the driver's line.
pub(super) fn capture_stderr(
    source: impl Read,
    out: &mut dyn Write,
    experiment: bool,
) -> std::io::Result<CapturedStderr> {
    const LIMIT: usize = 2 * 1024;
    let mut source = BufReader::new(source);
    let mut tail = Vec::with_capacity(LIMIT);
    let mut buffer = Vec::with_capacity(4096);
    let mut at_line_start = true;
    let mut saw_unavailable = false;
    let mut disk_full = false;
    loop {
        buffer.clear();
        // Take caps read_until's buffer even when the child never writes a newline.
        let count = source.by_ref().take(4096).read_until(b'\n', &mut buffer)?;
        let previous_len = tail.len();
        tail.extend_from_slice(&buffer);
        if experiment && !disk_full {
            disk_full = disk_full_diagnostic(&tail, previous_len, count == 0);
        }
        if count == 0 {
            return Ok(CapturedStderr {
                tail,
                saw_unavailable,
                disk_full,
            });
        }
        out.write_all(&buffer)?;
        if at_line_start && buffer.as_slice() == b"simd-x86: remote unavailable\n" {
            saw_unavailable = true;
        }
        at_line_start = buffer.last().is_some_and(|byte| *byte == b'\n');
        tail.drain(..tail.len().saturating_sub(LIMIT));
    }
}

/// Whether any `.rs` file under `dir` opts into unsafe code.
fn dir_opts_into_unsafe(dir: &Path) -> Result<bool, String> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    };
    for entry in entries {
        let path = entry.map_err(|e| e.to_string())?.path();
        let found = if path.is_dir() {
            dir_opts_into_unsafe(&path)?
        } else if path.extension().is_some_and(|e| e == "rs") {
            let text =
                std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            opts_into_unsafe(&text)
        } else {
            false
        };
        if found {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The stdout lines of `rustup <args>`; empty when rustup cannot run or fails.
fn rustup_lines(args: &[&str]) -> Vec<String> {
    Command::new("rustup")
        .args(args)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map_or_default(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .map(str::to_owned)
                .collect()
        })
}

/// Whether a `rustup toolchain list` name is `nightly`, with or without the host triple. A dated
/// nightly does not count as the floating `nightly` channel (#6163).
pub(super) fn toolchain_matches(listed: &str, nightly: &str) -> bool {
    crate::doctor::toolchain_listed(listed, nightly)
}

impl BatchRunner for SystemRunner {
    fn root_dir(&self) -> Option<PathBuf> {
        Some(self.root.clone())
    }

    fn has_toolchain(&mut self, nightly: &str) -> bool {
        rustup_lines(&["toolchain", "list"]).iter().any(|l| {
            l.split_whitespace()
                .next()
                .is_some_and(|n| toolchain_matches(n, nightly))
        })
    }

    fn has_miri(&mut self, nightly: &str) -> bool {
        rustup_lines(&["component", "list", "--installed", "--toolchain", nightly])
            .iter()
            .any(|l| l.starts_with("miri-") || l == "miri")
    }

    fn has_unsafe(&mut self, dir: &str) -> Result<bool, String> {
        let krate = self.root.join(dir);
        let manifest = krate.join("Cargo.toml");
        match std::fs::read_to_string(&manifest) {
            Ok(text) if manifest_leaves_unsafe_lint(&text) => return Ok(true),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("{}: {e}", manifest.display())),
        }
        dir_opts_into_unsafe(&krate.join("src"))
    }

    fn dirty(&mut self) -> Result<bool, String> {
        let status = self.git(&["status", "--porcelain", "--untracked-files=all"])?;
        Ok(status
            .lines()
            .any(|l| !l.get(3..).unwrap_or(l).starts_with("target/")))
    }

    fn fuzz_steps(&mut self) -> Result<Vec<Step>, String> {
        crate::fuzz_inventory::plan(&self.root)
    }

    fn record_batch(&mut self) -> Result<(), String> {
        let head = self.git(&["rev-parse", "HEAD"])?;
        self.write_target(LAST_BATCH, head.trim())
    }

    fn github_base(&mut self) -> Result<(String, String), String> {
        let cmd = &crate::config::active().repo.batch_base_cmd;
        let (program, args) = cmd
            .split_first()
            .ok_or_else(|| format!("{} names no repo.batch_base_cmd", crate::config::FILE))?;
        let output = Command::new(program)
            .args(args)
            .current_dir(&self.root)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("{program}: cannot run: {e}"))?;
        parse_batch_base(output.status.success(), &output.stdout, &output.stderr)
    }

    fn head(&mut self) -> Result<String, String> {
        Ok(self.git(&["rev-parse", "HEAD"])?.trim().to_owned())
    }

    fn batch_changes(&mut self, base: &str) -> Result<BatchDiff, String> {
        let (from, note) = self.batch_from(base)?;
        let changed = self.changed_from(&from)?;
        Ok(BatchDiff {
            from,
            changed,
            note,
        })
    }

    fn experiments(&mut self) -> Result<Vec<crate::experiments::Experiment>, String> {
        self.experiment_inventory()
    }

    fn state_writer(&self) -> StateWrite {
        let path = self.root.join(BATCH_STATE);
        Arc::new(move |text| replace_file(&path, text.as_bytes()))
    }

    fn lock_state(&mut self) -> Result<StateLock, String> {
        let path = self.root.join(BATCH_LOCK);
        let shown = |e: std::io::Error| format!("{}: {e}", path.display());
        // The lock is on a file of its own: each state write renames a new file over the state,
        // so a lock on the state file would lock a file the next write replaces.
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(shown)?;
        match file.try_lock() {
            Ok(()) => Ok(Box::new(file)),
            Err(std::fs::TryLockError::WouldBlock) => Err(format!(
                "check batch: another `cargo xtask check batch` is running on {}; wait for it to \
                 end, or stop it, then run again",
                path.display()
            )),
            Err(std::fs::TryLockError::Error(e)) => Err(shown(e)),
        }
    }
}

/// Replaces the file at `path` with `text` so a reader sees the old file or the new one, never a
/// part of either (#4991): the text goes to `<name>.tmp` in the same directory, which is synced
/// and renamed over `path`, and then the directory is synced so the rename outlives a crash. It
/// never creates the directory. A temp file a failed write leaves is removed, and one a killed
/// write leaves is never read and is truncated by the next write.
fn replace_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(format!("{}: not a file path", path.display()));
    };
    let mut temp = name.to_os_string();
    temp.push(".tmp");
    let temp = dir.join(temp);
    let written = std::fs::File::create(&temp)
        .and_then(|mut file| {
            file.write_all(bytes)?;
            file.sync_all()
        })
        .and_then(|()| std::fs::rename(&temp, path));
    if let Err(e) = written {
        drop(std::fs::remove_file(&temp));
        return Err(format!("{}: {e}", temp.display()));
    }
    std::fs::File::open(dir)
        .and_then(|dir| dir.sync_all())
        .map_err(|e| format!("{}: {e}", dir.display()))
}

/// Reads `work.py batch-base` output: a 40-hex commit alone on stdout and a `batch base:` line on
/// stderr naming its source. Anything else is an error carrying the last stderr line, so a
/// missing `gh`, an API failure or a malformed answer never passes as a base.
///
/// # Errors
///
/// Returns the reason the output is not a base.
pub fn parse_batch_base(
    success: bool,
    stdout: &[u8],
    stderr: &[u8],
) -> Result<(String, String), String> {
    let stderr = String::from_utf8_lossy(stderr);
    let last = stderr
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    if !success {
        return Err(format!(
            "the batch base command failed: {}",
            if last.is_empty() { "<no output>" } else { last }
        ));
    }
    let sha = String::from_utf8_lossy(stdout).trim().to_owned();
    if sha.len() != 40
        || !sha
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err(format!("the batch base command printed no commit: {sha:?}"));
    }
    let source = stderr
        .lines()
        .find_map(|l| l.trim().strip_prefix("batch base: "))
        .and_then(|rest| rest.strip_prefix(sha.as_str()))
        .map(|rest| {
            rest.trim()
                .trim_start_matches('(')
                .trim_end_matches(')')
                .to_owned()
        })
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("the batch base command named no source for {sha}"))?;
    Ok((sha, source))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alive(pid: &str) -> bool {
        Command::new("kill")
            .args(["-0", pid.trim()])
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
    }

    /// Whether process `pid`, a `sleep 60`, ends within 10 s.
    fn ends(pid: &str) -> bool {
        let limit = Instant::now() + Duration::from_secs(10);
        while alive(pid) && Instant::now() < limit {
            std::thread::park_timeout(Duration::from_millis(20));
        }
        let ended = !alive(pid);
        if !ended {
            kill_process(pid.trim().parse().unwrap());
        }
        ended
    }

    #[test]
    fn a_closed_pipe_ends_the_build_group() {
        // As when xtask is killed, or when it cannot start `kill`.
        let group = BuildGroup::open().unwrap();
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "sleep 60 > /dev/null 2>&1 & echo $!"]);
        group.add(&mut command).unwrap();
        let helper = String::from_utf8(command.output().unwrap().stdout).unwrap();
        assert!(alive(&helper));
        group.close();
        assert!(ends(&helper));
    }

    #[test]
    fn an_early_build_that_passes_leaves_no_helper() {
        let dir = crate::tempdir::TempDir::new().unwrap();
        let script = "sleep 60 < /dev/null > /dev/null 2>&1 & echo $! > helper";
        let mut step = super::super::drive::cargo_step("test", &["-c", script], None);
        step.program = Some("/bin/sh");
        let result = run_train_step(
            dir.path(),
            &step,
            CargoPhase::Build(1),
            Some(Duration::from_secs(30)),
            &AtomicBool::new(false),
            None,
            (None, None),
        );
        assert_eq!(result, Ok(super::super::StepResult::Ok(None)));
        let helper = std::fs::read_to_string(dir.path().join("helper")).unwrap();
        assert!(ends(&helper));
    }

    /// The server a compile cache starts on demand has to outlive the build that started it.
    #[test]
    #[ignore = "needs sccache and rustc on PATH"]
    fn a_compile_cache_server_outlives_the_build_group() {
        let dir = crate::tempdir::TempDir::new().unwrap();
        std::fs::File::create(dir.path().join("lib.rs")).unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let sccache = |args: &[&str]| {
            let mut command = Command::new("sccache");
            command
                .args(args)
                .current_dir(dir.path())
                .env_clear()
                .envs(
                    ["PATH", "HOME", "RUSTUP_HOME", "RUSTUP_TOOLCHAIN"]
                        .into_iter()
                        .filter_map(|name| Some((name, std::env::var_os(name)?))),
                )
                .env("SCCACHE_CONF", "/dev/null")
                .env("SCCACHE_DIR", dir.path().join("cache"))
                .env("SCCACHE_SERVER_PORT", port.to_string())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            command
        };
        let group = BuildGroup::open().unwrap();
        let mut compile = sccache(&[
            "rustc",
            "--crate-type",
            "lib",
            "--emit",
            "metadata",
            "lib.rs",
        ]);
        group.add(&mut compile).unwrap();
        assert!(compile.status().unwrap().success());
        let up = || std::net::TcpStream::connect(("127.0.0.1", port)).is_ok();
        assert!(up(), "no server started");
        drop(group);
        std::thread::park_timeout(Duration::from_millis(500));
        assert!(up(), "the server ended with the group");
        assert!(sccache(&["--stop-server"]).status().unwrap().success());
    }

    #[test]
    fn only_beside_docs_use_a_separate_cargo_target() {
        let root = Path::new(".");
        let target = std::env::var_os("CARGO_TARGET_DIR")
            .map_or_else(|| PathBuf::from("target"), PathBuf::from)
            .join("doc-beside");
        for name in ["doc", "doc-default", "test-doc"] {
            let step = super::super::drive::cargo_step(name, &["doc"], None);
            let batch = step_command_for_phase(root, &step, false, CargoPhase::Beside);
            assert!(
                batch.get_envs().any(|(key, value)| {
                    key == "CARGO_TARGET_DIR" && value == Some(target.as_os_str())
                }),
                "{name}"
            );
            let pr = step_command(root, &step, false);
            assert!(
                !pr.get_envs().any(|(key, _)| key == "CARGO_TARGET_DIR"),
                "{name}"
            );
        }
    }

    fn build_git_assignments(command: &Command) -> Vec<Option<String>> {
        command
            .get_envs()
            .filter(|(key, _)| *key == "NIMBUS_BUILD_GIT")
            .map(|(_, value)| value.map(|value| value.to_string_lossy().into_owned()))
            .collect()
    }

    /// #5687: a step's manifest `env` reaches its command under every phase, leaves its
    /// arguments and job limit alone, and no other step gets it.
    #[test]
    fn step_env_survives_phase_configuration() {
        let root = Path::new(".");
        let build_pins = super::super::drive::cargo_step(
            "build-mid-size-pins",
            &["test", "--profile", "release-test", "-p", "ivy", "--no-run"],
            None,
        );
        let test_pins = super::super::drive::cargo_step(
            "test-mid-size-pins",
            &[
                "test",
                "--profile",
                "release-test",
                "-p",
                "ivy",
                "--",
                "--ignored",
            ],
            None,
        );
        let release_check = super::super::drive::cargo_step(
            "release-check",
            &["check", "--release", "--workspace", "--locked"],
            None,
        );
        for (label, phase, expected_jobs) in [
            ("stock", CargoPhase::Stock, None),
            ("beside", CargoPhase::Beside, None),
            ("limited", CargoPhase::Limited(3), Some("3")),
        ] {
            for step in [&build_pins, &test_pins] {
                let mut command = step_command_for_phase(root, step, false, phase);
                phase.configure(&mut command);
                let args: Vec<String> = command
                    .get_args()
                    .map(|arg| arg.to_string_lossy().into_owned())
                    .collect();
                assert_eq!(args, step.args, "{} arguments under {label}", step.name);
                assert_eq!(
                    build_git_assignments(&command),
                    [Some("0000000000004600".to_owned())],
                    "{} under {label}",
                    step.name
                );
                let jobs = command
                    .get_envs()
                    .find(|(key, _)| *key == "CARGO_BUILD_JOBS")
                    .and_then(|(_, value)| value)
                    .map(|value| value.to_string_lossy().into_owned());
                assert_eq!(
                    jobs.as_deref(),
                    expected_jobs,
                    "{} under {label}",
                    step.name
                );
            }
            let mut command = step_command_for_phase(root, &release_check, false, phase);
            phase.configure(&mut command);
            assert!(build_git_assignments(&command).is_empty(), "{label}");
        }
    }
}
