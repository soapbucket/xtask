//! The workspace manifest: every fact about the workspace xtask gates, read from
//! `.config/xtask.toml` at the workspace root (schema 1).
//!
//! xtask names no workspace of its own (owner, Dec 17 2026: "no circular references"). The
//! repository refs, the paths it reads, the packages with a gate role, the product binary, the
//! forwarded commands, the feature matrices and every gate step come from this file. A missing
//! file, an unknown key, a wrong type or a step that names a step the file does not declare is an
//! error that names the file and the key.
//!
//! The command loads the manifest once and installs it with [`install`]; the planner and the step
//! runner read it through [`active`]. A process that installs none sees an empty manifest, which
//! plans no step.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::OnceLock;

use serde::Deserialize;

/// The manifest's path relative to the workspace root.
pub const FILE: &str = ".config/xtask.toml";

/// The schema this build reads.
pub const SCHEMA: u32 = 1;

/// The variable naming a manifest file to read when the workspace has none, and the one a
/// process uses before it installs any. The test suites point it at the fixture workspace.
pub const MANIFEST_ENV: &str = "XTASK_MANIFEST";

/// The whole manifest.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The schema version; this build reads [`SCHEMA`].
    pub schema: u32,
    /// Branches, base refs and the environment name prefix.
    #[serde(default)]
    pub repo: Repo,
    /// Files and directories xtask reads or classifies.
    #[serde(default)]
    pub paths: Paths,
    /// Packages with a gate role.
    #[serde(default)]
    pub packages: Packages,
    /// The product binary that end-to-end tests run.
    pub product: Option<Product>,
    /// Commands `cargo xtask` forwards to a workspace binary.
    pub forward: Option<Forward>,
    /// Feature matrices linted one isolated feature set at a time, by package.
    #[serde(default)]
    pub feature_matrix: BTreeMap<String, FeatureMatrix>,
    /// Over-budget tests a train-tier package defers when it is only a dependent.
    #[serde(default)]
    pub train_deferred: Vec<TrainDeferred>,
    /// The fuzz inventory's settings, read by `gatekit::fuzz_inventory`.
    pub fuzz: Option<Fuzz>,
    /// The durability and format paths that keep a plain `check pr` whole.
    #[serde(default)]
    pub durability: Durability,
    /// Deadline classes the steps name, beside the built-in ones.
    #[serde(default)]
    pub deadline: BTreeMap<String, DeadlineDef>,
    /// How the gate schedules its Cargo work: the early test build and the lint directory.
    #[serde(default)]
    pub gate: GateConfig,
    /// Large result files kept outside the repository and listed in committed manifests.
    #[serde(default)]
    pub results: ResultsConfig,
    /// The gate steps, in plan order.
    #[serde(default, rename = "step")]
    pub steps: Vec<StepDef>,
    /// What the loader derives from the rest.
    #[serde(skip)]
    pub derived: Derived,
}

/// What the loader derives from the manifest: the feature-matrix step names and the step catalog.
#[derive(Debug, Clone, Default)]
pub struct Derived {
    /// The step names of each feature-matrix entry, `<entry>-<set>`, by entry name.
    matrix_step_names: BTreeMap<String, Vec<String>>,
    /// The step catalog built from `steps`, once per process.
    pub(crate) specs: OnceLock<Vec<crate::check::steps::StepSpec>>,
}

/// `[repo]`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Repo {
    /// The base a PR gate diffs from when no `--base` is given, such as `origin/main`.
    #[serde(default = "default_main")]
    pub main: String,
    /// The shared batch base branch a burst host diffs from, named in messages.
    #[serde(default)]
    pub batch_base: Option<String>,
    /// The command that prints the batch base recorded upstream (`<sha> <source>`).
    #[serde(default)]
    pub batch_base_cmd: Vec<String>,
    /// The command a person runs to publish the batch base, named in messages.
    #[serde(default)]
    pub batch_base_publish: Option<String>,
    /// The prefix of the environment variables the merge train and the test cache read.
    #[serde(default = "default_prefix")]
    pub env_prefix: String,
    /// The cross-checkout test cache, when a host is set up for one.
    #[serde(default)]
    pub test_cache: Option<TestCache>,
    /// The variable that sets the batch's seed count, and its default.
    #[serde(default)]
    pub seeds: Option<Seeds>,
    /// The memory a `check batch` host needs, in GiB; a host that reports less is refused.
    #[serde(default)]
    pub batch_memory_gib: Option<u64>,
    /// Name prefixes, beside the built-in ones, of detached worktrees `worktree gc` may remove.
    #[serde(default)]
    pub worktree_throwaway: Vec<String>,
}

impl Default for Repo {
    fn default() -> Self {
        Self {
            main: default_main(),
            batch_base: None,
            batch_base_cmd: Vec::new(),
            batch_base_publish: None,
            env_prefix: default_prefix(),
            test_cache: None,
            seeds: None,
            batch_memory_gib: None,
            worktree_throwaway: Vec::new(),
        }
    }
}

impl Default for Paths {
    fn default() -> Self {
        Self {
            tools: default_tools(),
            nightly: default_nightly(),
            heavy_tests: default_heavy(),
            command_page: None,
            link_allowlist: None,
            bench_outputs: Vec::new(),
            experiments: None,
            factory_env: None,
            dockerfile: None,
            cache_inputs: Vec::new(),
            doc_ref_markers: Vec::new(),
            path_markers: Vec::new(),
            ref_files: Vec::new(),
            unscoped: Vec::new(),
            scripts: Vec::new(),
            full_train: Vec::new(),
            experiment_inputs: default_experiment_inputs(),
            xtask_pin: default_xtask_pin(),
            xtask_pin_companions: Vec::new(),
            xtask_parity: None,
        }
    }
}

fn default_main() -> String {
    "origin/main".to_owned()
}

fn default_prefix() -> String {
    "XTASK".to_owned()
}

/// `[gate]`: how the gate schedules its Cargo work. Every key is optional; without the table
/// only an explicit `XTASK_GATE_SCHEDULE` starts the test build early.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GateConfig {
    /// The early-build schedule of every eligible full gate: `serial`, `scratch` or `warm`.
    /// `XTASK_GATE_SCHEDULE` overrides it.
    pub schedule: Option<GateSchedule>,
    /// The job split, 1 to 3, of a `scratch` or `warm` schedule. `XTASK_GATE_SPLIT` overrides it.
    pub split: Option<u8>,
    /// The host on which a quiet `check pr --train --base <rev>` with no schedule starts its test
    /// build early, as measured there. Without it that gate stays serial.
    pub train_host: Option<TrainHost>,
    /// The most bytes, in GiB, the warm lint directory keeps between gates (default 16).
    pub lint_cache_gib: Option<u64>,
    /// Estimated seconds by step label for `check batch --hosts`, over the built-in estimates.
    /// A `--times` log overrides both.
    #[serde(default)]
    pub step_secs: BTreeMap<String, f64>,
    /// Whether gate builds keep the profiles' debug info. By default (`false`) every gate Cargo
    /// step runs with `CARGO_PROFILE_DEV_DEBUG=0` and `CARGO_PROFILE_TEST_DEBUG=0`, unless the
    /// caller set them: smaller and faster builds with the same verdicts.
    #[serde(default)]
    pub debug_info: bool,
    /// Which packages get their own `build-compile` and `test-compile` passes. Without the key,
    /// every scoped package.
    pub per_crate_compile: Option<PerCrateCompile>,
    /// Which packages the `doctests` step tests. Without the key, every scoped package.
    pub doctests: Option<DoctestScope>,
    /// The share of the host one beside step may use; it caps how many run at once. Without the
    /// table, every beside step starts when the chain reaches it.
    pub beside: Option<BesideCap>,
}

/// `[results]`: folders whose data files live in a store outside the repository. Each covered
/// folder commits a manifest that lists every file's path, size, SHA-256 and store key; `results
/// record`, `results fetch` and `results check` read it. Without `covered`, no folder is covered
/// and nothing changes.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResultsConfig {
    /// The manifest's file name inside each covered folder (default `results.toml`).
    #[serde(default = "default_results_manifest")]
    pub manifest: String,
    /// The store's URL prefix: `file:///<dir>` or `s3://<bucket>[/<prefix>]`. `results record`
    /// needs it; `results fetch` reads the store each manifest names.
    pub store: Option<String>,
    /// Globs of the covered folders, relative to the root: their data files are listed in the
    /// manifest, not committed.
    #[serde(default)]
    pub covered: Vec<String>,
}

impl Default for ResultsConfig {
    fn default() -> Self {
        Self {
            manifest: default_results_manifest(),
            store: None,
            covered: Vec::new(),
        }
    }
}

fn default_results_manifest() -> String {
    "results.toml".to_owned()
}

impl ResultsConfig {
    /// The `[results]` rules the types cannot state.
    fn check(&self) -> Result<(), String> {
        let name = self.manifest.as_str();
        if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\']) {
            return Err(format!(
                "{FILE}: results.manifest must be a file name with no `/`, not {name:?}"
            ));
        }
        if let Some(store) = &self.store {
            crate::results::Store::parse(store)
                .map_err(|why| format!("{FILE}: results.store: {why}"))?;
        }
        for glob in &self.covered {
            if glob.is_empty()
                || glob.starts_with('/')
                || glob
                    .split('/')
                    .any(|part| part.is_empty() || part == "." || part == "..")
            {
                return Err(format!(
                    "{FILE}: results.covered holds {glob:?}; a glob is relative to the root with no empty, `.` or `..` part"
                ));
            }
        }
        Ok(())
    }
}

/// `[gate] per_crate_compile`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PerCrateCompile {
    /// Every scoped package.
    #[default]
    All,
    /// Only packages whose resolved features differ from the workspace lint's build, which
    /// checks every target of the others already. A package whose resolution cannot be read
    /// keeps its passes.
    Divergent,
}

/// `[gate] doctests`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DoctestScope {
    /// Every scoped package.
    #[default]
    All,
    /// Only packages whose library sources may hold a doctest: a code fence or a `doc`
    /// attribute, which may include one from a file.
    Found,
}

/// `[gate.beside]`: what one beside step may use of the host.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BesideCap {
    /// The CPUs one beside step uses: `CARGO_BUILD_JOBS` for a beside step with a target
    /// directory of its own and no `jobs`, unless the caller set it.
    pub cpus: u32,
    /// The memory one beside step may take, in GiB.
    pub memory_gib: u64,
}

impl BesideCap {
    /// How many beside steps may run at once on a host with `cpus` CPUs and `memory_gib` GiB
    /// (`None` when unknown): as many as both fit, and at least one.
    #[must_use]
    pub fn bound(&self, cpus: usize, memory_gib: Option<u64>) -> usize {
        let by_cpu = cpus / usize::try_from(self.cpus.max(1)).unwrap_or(usize::MAX);
        let by_memory = memory_gib.map_or(usize::MAX, |gib| {
            usize::try_from(gib / self.memory_gib.max(1)).unwrap_or(usize::MAX)
        });
        by_cpu.min(by_memory).max(1)
    }
}

/// A `[gate] schedule`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GateSchedule {
    /// No early build.
    Serial,
    /// The early build with fresh lint directories.
    Scratch,
    /// The early build with the leased warm lint directory.
    Warm,
}

impl GateSchedule {
    /// The word `XTASK_GATE_SCHEDULE` takes for this schedule.
    #[must_use]
    pub const fn word(self) -> &'static str {
        match self {
            Self::Serial => "serial",
            Self::Scratch => "scratch",
            Self::Warm => "warm",
        }
    }
}

/// `[gate.train_host]`: the Linux host shape the automatic early train build was measured on.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrainHost {
    /// The CPU count the host reports.
    pub cpus: usize,
    /// The CPU architecture, as Rust names it (`aarch64`, `x86_64`).
    pub arch: String,
}

impl TrainHost {
    /// Whether a Linux host with `cpus` CPUs and architecture `arch` is this one.
    #[must_use]
    pub fn matches(&self, linux: bool, arch: &str, cpus: usize) -> bool {
        linux && self.arch == arch && self.cpus == cpus
    }
}

/// `[repo.test_cache]`: the shared test cache of a gate host.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TestCache {
    /// The cache directory.
    pub dir: String,
    /// The account the gate launcher runs as.
    pub user: String,
    /// The immutable launcher that alone may open the cache.
    pub launcher: String,
}

/// `[repo.seeds]`: the count a `{seeds}` argument takes.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Seeds {
    /// The variable that overrides it.
    pub env: String,
    /// The count without the variable.
    pub default: u64,
}

/// `[paths]`, each relative to the workspace root.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Paths {
    /// The tool list (`[pr]`, `[batch]` and `[on-demand]` tiers), which `doctor` reads.
    #[serde(default = "default_tools")]
    pub tools: String,
    /// The file that names the pinned nightly toolchain.
    #[serde(default = "default_nightly")]
    pub nightly: String,
    /// The heavy-tier test list.
    #[serde(default = "default_heavy")]
    pub heavy_tests: String,
    /// The page that holds the generated command table.
    pub command_page: Option<String>,
    /// The anchors `doc-links` may leave unresolved.
    pub link_allowlist: Option<String>,
    /// Where committed bench output lives, beside each experiment's `results/`.
    #[serde(default)]
    pub bench_outputs: Vec<String>,
    /// The folder of one-off experiment crates.
    pub experiments: Option<String>,
    /// The shell environment the builder image sources.
    pub factory_env: Option<String>,
    /// The builder image's Dockerfile, for `check linux`.
    pub dockerfile: Option<String>,
    /// Paths whose content keys every test cache entry.
    #[serde(default)]
    pub cache_inputs: Vec<String>,
    /// Top-level directories whose files a crate reads by path: a changed file there selects only
    /// the crates that name it.
    #[serde(default)]
    pub doc_ref_markers: Vec<String>,
    /// Top-level directories and root files a crate may name by path, recorded as readers but
    /// never written in a literal joined form.
    #[serde(default)]
    pub path_markers: Vec<String>,
    /// Root files a crate may name, recorded as readers when a source names them.
    #[serde(default)]
    pub ref_files: Vec<String>,
    /// Globs of paths that select no crate unless one reads them: docs, specs, scripts with
    /// their own steps.
    #[serde(default)]
    pub unscoped: Vec<String>,
    /// Globs of scripts the light tier checks directly.
    #[serde(default)]
    pub scripts: Vec<String>,
    /// Globs of paths whose change runs every scoped train-only crate in full, beside the heavy
    /// tier file: the gate's own tooling, whose tests read the whole workspace.
    #[serde(default)]
    pub full_train: Vec<String>,
    /// Globs, relative to one experiment's folder, of the files its Cargo build reads. A change
    /// to one plans that experiment's build and test steps; any other change in the folder
    /// (results, pinned data, result manifests, docs) plans none, unless the experiment's own
    /// sources name the file (`include_str!`, `include_bytes!`, `include!`, `#[path]`).
    #[serde(default = "default_experiment_inputs")]
    pub experiment_inputs: Vec<String>,
    /// The file that pins the build of xtask the workspace runs. A diff that changes it and
    /// nothing else but its companions and the parity goldens plans the short gate: the
    /// clean-tree steps and the `xtask-parity` step.
    #[serde(default = "default_xtask_pin")]
    pub xtask_pin: String,
    /// Globs of files a pin change may carry and still plan the short gate, such as the shim
    /// that runs the pinned build.
    #[serde(default)]
    pub xtask_pin_companions: Vec<String>,
    /// The golden `--plan-only` outputs the `xtask-parity` step compares the pinned build's
    /// clean-tree plans with. Without them the step is skipped with a note.
    pub xtask_parity: Option<ParityGoldens>,
}

/// `[paths.xtask_parity]`: the golden clean-tree plans, each the whole stdout of one
/// `--plan-only` run at `HEAD` with `--base HEAD`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ParityGoldens {
    /// `check pr --plan-only --base HEAD`.
    pub pr: String,
    /// `check pr --all --plan-only --base HEAD`.
    pub all: String,
    /// `check batch --plan-only --base HEAD`.
    pub batch: String,
}

impl ParityGoldens {
    /// The golden paths in the order the step compares them: `pr`, `all`, `batch`.
    #[must_use]
    pub fn paths(&self) -> [&str; 3] {
        [&self.pr, &self.all, &self.batch]
    }
}

fn default_tools() -> String {
    ".config/tools.toml".to_owned()
}

fn default_nightly() -> String {
    ".config/nightly-toolchain".to_owned()
}

fn default_experiment_inputs() -> Vec<String> {
    [
        "src/**",
        "tests/**",
        "benches/**",
        "examples/**",
        "build.rs",
        "Cargo.toml",
        "Cargo.lock",
        ".cargo/**",
    ]
    .map(str::to_owned)
    .to_vec()
}

fn default_heavy() -> String {
    ".config/heavy-tests.toml".to_owned()
}

fn default_xtask_pin() -> String {
    ".config/xtask-pin.toml".to_owned()
}

/// `[durability]`: the paths whose diff keeps the full `check pr` test scope and every step a
/// plain `check pr` otherwise defers to `check batch` (#5840). Matched against the lowercase path.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Durability {
    /// Globs of durability and format paths.
    #[serde(default)]
    pub globs: Vec<String>,
    /// Whole path tokens, split on `/`, `_`, `.` and `-`, that make a path a durability path.
    #[serde(default)]
    pub tokens: Vec<String>,
}

/// `[packages]`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Packages {
    /// Crates whose regular dependencies turn `testing` on for other crates: linted in their own
    /// `build-compile` step so the workspace lint keeps production features.
    #[serde(default)]
    pub testing_unifiers: Vec<String>,
    /// Train-tier packages that still run their non-heavy tests when scoped as dependents.
    #[serde(default)]
    pub train_pr: Vec<String>,
    /// Packages whose own tests walk sibling crates, so their test cache key covers every crate.
    #[serde(default)]
    pub cache_sibling_walkers: Vec<String>,
    /// Packages whose build script the test cache trusts: its output is keyed by the sources.
    #[serde(default)]
    pub build_script_ok: Vec<String>,
    /// Paths outside a package's directory that select it as touched, by package: a change to
    /// one runs its tests and its dependents'.
    #[serde(default)]
    pub inputs: BTreeMap<String, Vec<String>>,
    /// The tests an `inventory-tests` step runs, as full test paths; `{inventory_filter}` is
    /// `test(=<path>) | ...` over them.
    #[serde(default)]
    pub inventory_tests: Vec<String>,
}

/// `[product]`: the binary the end-to-end tests run.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Product {
    /// The package that builds it.
    pub package: String,
    /// That package's directory, relative to the root.
    pub dir: String,
    /// The binary target.
    pub bin: String,
    /// The package whose tests run it, staged once per gate.
    pub test_package: Option<String>,
    /// The variable that points those tests at the staged binary.
    pub test_env: Option<String>,
    /// The `run` steps that run the staged binary too: a batch builds it once, before the first
    /// compile, and a filtered batch that keeps one of them keeps the build.
    #[serde(default)]
    pub run_readers: Vec<String>,
    /// The heavy-tier tests that run the staged binary: `check heavy` builds it first when it
    /// runs one of them.
    #[serde(default)]
    pub heavy_readers: Vec<HeavyReader>,
}

/// One heavy-tier test that runs the staged product binary.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeavyReader {
    /// The nextest binary id, as in the heavy tier file.
    pub binary: String,
    /// The test's full path inside the binary.
    pub name: String,
}

/// `[forward]`: commands `cargo xtask` runs as `cargo run -p <package> -- <command>`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Forward {
    /// The package whose binary runs them.
    pub package: String,
    /// Each command, as listed in `--help`.
    #[serde(default)]
    pub commands: Vec<ForwardCommand>,
    /// Commands that always build in release.
    #[serde(default)]
    pub release: Vec<String>,
}

/// One forwarded command.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForwardCommand {
    /// The command and its arguments, as `--help` prints them; the first word is its name.
    pub usage: String,
    /// One line on what it does.
    pub summary: String,
    /// The package whose binary runs it, when not `forward.package`.
    pub package: Option<String>,
}

impl ForwardCommand {
    /// The command name: the first word of its usage.
    #[must_use]
    pub fn name(&self) -> &str {
        self.usage.split_whitespace().next().unwrap_or_default()
    }
}

/// `[feature_matrix.<package>]`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeatureMatrix {
    /// The background group its steps share (one at a time, one target directory).
    pub group: String,
    /// Cargo jobs for the group, so it stays bounded beside the chain.
    #[serde(default = "default_jobs")]
    pub jobs: u32,
    /// The feature flags the workspace-wide steps add when the package is in scope.
    pub workspace: Option<String>,
    /// The steps the group joins before, by name.
    #[serde(default)]
    pub joins_before: Vec<String>,
    /// Each isolated set: the step suffix and its features (none for `--no-default-features`
    /// alone).
    pub sets: Vec<FeatureSet>,
}

const fn default_jobs() -> u32 {
    4
}

/// One feature set of a matrix.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeatureSet {
    /// The suffix of the step name.
    pub name: String,
    /// The comma-separated features, or none.
    pub features: Option<String>,
}

/// `[fuzz]`: what the fuzz inventory reads.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fuzz {
    /// Source directories whose private decode, parse and verify functions count as decoders.
    #[serde(default)]
    pub delegated: Vec<String>,
    /// Fuzz targets that get the higher RSS limit and the single-allocation limit; without the
    /// key, `gatekit::fuzz_inventory`'s default list.
    pub memory_heavy: Option<Vec<String>>,
}

/// One `[[train_deferred]]` row.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrainDeferred {
    /// Nextest binary id, `<package>::<binary>`.
    pub binary: String,
    /// Full path of the test deferred to the train.
    pub test: String,
    /// Full path of the test that still runs per PR.
    pub stand_in: String,
}

/// `[deadline.<class>]`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeadlineDef {
    /// The variable that overrides it, in seconds.
    pub env: String,
    /// The default, in seconds.
    pub secs: u64,
}

/// A gate tier a step runs in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Tier {
    /// `check pr`.
    Pr,
    /// `precheck`.
    Precheck,
    /// `check pr --rules`.
    Rules,
    /// `check batch`.
    Batch,
    /// `check heavy`.
    Heavy,
}

/// Where a step runs relative to the serial Cargo chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Lane {
    /// On the serial chain.
    #[default]
    Chain,
    /// On its own thread when the chain reaches it.
    Beside,
    /// On its own thread from the start.
    Detached,
}

/// What xtask builds for a step it plans itself. A step without a role runs its `cmd`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Role {
    /// Clippy over the scoped packages, all targets.
    Lint,
    /// One isolated feature set per step of a `[feature_matrix]`.
    FeatureMatrix,
    /// The release-profile compile of the scoped packages.
    ReleaseCheck,
    /// Lib clippy (or check for dependents) per scoped package; plans `test-compile` beside it.
    BuildCompile,
    /// `check --tests` per scoped package.
    TestCompile,
    /// Workspace rustdoc; plans `doc-default` and `test-doc` per `testing` package after it.
    Doc,
    /// Rustdoc of one `testing` package with default features.
    DocDefault,
    /// Rustdoc of one `testing` package with `testing` on.
    TestDoc,
    /// The nextest suite.
    Tests,
    /// The time budget check of the nextest report.
    TestBudget,
    /// The doctests.
    Doctests,
    /// A nextest suite run beside the main one, on its own target directory.
    CompanionTests,
    /// The tests `check pr --test-name` names, under the `named` nextest profile.
    NamedTests,
    /// A fixed list of tests (`packages.inventory_tests`) in one package, run on the full
    /// `check pr` tier when that package is not in scope; planned after the test budget.
    InventoryTests,
    /// The check that every `--test-name` test is in the `named` report.
    NamedReport,
    /// The product binary build its end-to-end tests run, staged once.
    ProductBuild,
    /// The third-party notices compare.
    Notices,
    /// The dependency advisory check: refreshes the advisory database and the locked
    /// dependencies once, then checks advisories offline and reports each finding.
    Advisories,
    /// The whitespace check against the merge base.
    DiffCheck,
    /// The generated command table.
    CommandTable,
    /// The docs link anchors.
    DocLinks,
    /// The changed tests rerun on the merge base.
    BaseRed,
    /// One live experiment crate's build.
    Experiments,
    /// One live experiment crate's tests.
    ExperimentsTest,
    /// The time budget of one experiment's tests.
    ExperimentsTestBudget,
    /// One archived experiment's commit check.
    ExperimentsArchive,
    /// The fuzz targets the change affects.
    Fuzz,
    /// The full fuzz smoke.
    FuzzAll,
    /// Miri over each changed crate that can hold unsafe code.
    Miri,
    /// The direct-architecture SIMD script, once per mode (`miri`, `native`).
    Simd,
    /// The heavy-tier nextest run.
    HeavyTests,
    /// The heavy-tier report.
    HeavyReport,
    /// On a merge gate, the heavy entries the change adds or changes (#13), run once each with
    /// no retry; planned with its report.
    HeavyChanged,
    /// The report of [`Role::HeavyChanged`]: each selected entry ran once, within its budget.
    HeavyChangedReport,
    /// A run of the forwarded binary; such runs share one target and run in `after` order.
    Run,
    /// The release build the first run needs, started beside the chain after `release-check`.
    RunPrebuild,
    /// The `--no-run` build of an ignored-test step's own release build.
    IgnoredPrebuild,
    /// On a diff that changes only the xtask pin (`paths.xtask_pin`), the pinned build's
    /// clean-tree plans compared with the goldens in `paths.xtask_parity`. Built in: xtask
    /// plans it under the name [`PARITY_STEP`] when no step declares the role.
    XtaskParity,
}

/// The name of the built-in [`Role::XtaskParity`] step.
pub const PARITY_STEP: &str = "xtask-parity";

/// The build an ignored-test step runs from.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, untagged)]
pub enum IgnoredBuild {
    /// `"shared"`: the nextest step's package and feature selection.
    Shared(SharedBuild),
    /// An optimized build of one package in its own target directory.
    Release {
        /// The package.
        package: String,
        /// The Cargo profile.
        profile: String,
        /// The step that prebuilds it (`role = "ignored-prebuild"`).
        prebuild: String,
        /// Its target directory, relative to the root.
        target_dir: String,
    },
}

/// The one word `"shared"`.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SharedBuild {
    /// The nextest step's selection.
    Shared,
}

/// `ignored = { ... }`: a `cargo test --test it -- --ignored <filters> <tail>` step.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ignored {
    /// The test filters.
    pub filters: Vec<String>,
    /// Arguments after the filters.
    #[serde(default)]
    pub tail: Vec<String>,
    /// The build it runs from.
    pub build: IgnoredBuild,
    /// Whether its result may come from the test cache.
    #[serde(default)]
    pub reusable: bool,
}

/// Arguments built from the changed files: the existing ones matching `globs`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChangedArgs {
    /// The globs a changed file must match.
    pub globs: Vec<String>,
    /// The step is planned with no matching file too, `{changed}` then expanding to nothing.
    #[serde(default)]
    pub optional: bool,
}

/// `readiness = { ... }`: a query whose reply says why the step does not run on this host.
/// xtask runs `cargo run -q -p <package> -- --root <root> <query> [<file text>]` from the
/// workspace root and reads `{"reason": <text or null>}`; a reason plans the step as skipped.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Readiness {
    /// The workspace package whose binary answers.
    pub package: String,
    /// The query.
    pub query: String,
    /// The file whose text, when it exists, is the query's argument.
    pub file: String,
}

/// One `[[step]]`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepDef {
    /// The name on the output line, `--only` and the batch state.
    pub name: String,
    /// The tiers that plan it.
    pub tier: BTreeSet<Tier>,
    /// Where it runs.
    #[serde(default)]
    pub lane: Lane,
    /// Its deadline class: built in (`shell`, `test`, `experiment`, `base-red`) or a
    /// `[deadline.<class>]`.
    pub deadline: Option<String>,
    /// What xtask builds for it; without one it runs `cmd`.
    pub role: Option<Role>,
    /// The command: `cargo` then its arguments, or a program and its arguments. `{base}`,
    /// `{features}`, `{seeds}`, `{nightly}` and `{changed}` expand.
    #[serde(default)]
    pub cmd: Vec<String>,
    /// What the step runs on, printed after its name.
    pub target: Option<String>,
    /// A `cargo test --ignored` step.
    pub ignored: Option<Ignored>,
    /// The libtest pass count an ignored step must report.
    pub passes: Option<u64>,
    /// Changed-path globs that plan the step; empty plans it on every diff.
    #[serde(default)]
    pub when: Vec<String>,
    /// Plain `check pr` leaves it to `check batch` unless the diff touches a `[durability]`
    /// path; `--train`, `--all` and the batch plan it (#5840).
    #[serde(default)]
    pub deferred: bool,
    /// Packages one of which must be in scope.
    #[serde(default)]
    pub when_crates: Vec<String>,
    /// Text in a changed Rust source that plans the step too.
    #[serde(default)]
    pub when_contains: Vec<String>,
    /// The reason printed when the step is not planned, which then shows as skipped.
    pub skip: Option<String>,
    /// `{changed}` arguments; the step is planned only when one exists.
    pub changed: Option<ChangedArgs>,
    /// A file that must exist for the step to plan.
    pub requires: Option<String>,
    /// Planned only on the light tier (and in `--rules`).
    #[serde(default)]
    pub light_only: bool,
    /// `check pr --all` plans it as if every path had changed.
    #[serde(default)]
    pub with_all: bool,
    /// Every merge gate (`check pr --train --base <rev>`) plans it as if every path had changed,
    /// so a merge sees what changed outside the diff, such as a newly published advisory.
    #[serde(default)]
    pub with_merge: bool,
    /// The step this one starts after, when both are planned.
    pub after: Option<String>,
    /// Steps whose evidence this one waits for.
    #[serde(default)]
    pub reads: Vec<String>,
    /// Arguments added when every step in `reads` runs; `{evidence}` names the directory.
    #[serde(default)]
    pub evidence_args: Vec<String>,
    /// Whether its passing output is kept as batch evidence.
    #[serde(default)]
    pub evidence: bool,
    /// The background group it belongs to.
    pub group: Option<String>,
    /// The note printed when it fails.
    pub fail_note: Option<String>,
    /// Its Cargo target directory, under the gate's target directory.
    pub target_dir: Option<String>,
    /// Cargo jobs for it when the caller sets none.
    pub jobs: Option<u32>,
    /// The `check batch` flag that plans it; without the flag it is skipped on demand.
    pub demand: Option<String>,
    /// The tool it runs beyond cargo: a missing one skips the step, or fails it for nextest.
    pub tool: Option<String>,
    /// Variables set for its command, such as a fixed build stamp that keeps a shared build
    /// independent of `HEAD`.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Runs with `RUSTDOCFLAGS="-D warnings"`.
    #[serde(default)]
    pub rustdocflags: bool,
    /// Gets the seed count in its environment.
    #[serde(default)]
    pub seeds: bool,
    /// The feature matrix this step expands (`role = "feature-matrix"`).
    pub matrix: Option<String>,
    /// The host readiness query of a `run` step.
    pub readiness: Option<Readiness>,
    /// Without its `demand` flag the batch lists no line for it, not even a skip.
    #[serde(default)]
    pub unlisted: bool,
    /// The step reads result files: a gate fetches every covered folder's manifest from the
    /// `[results]` store, once per run, before it starts the step.
    #[serde(default)]
    pub fetch_results: bool,
}

impl StepDef {
    /// Whether `tier` plans this step.
    #[must_use]
    pub fn in_tier(&self, tier: Tier) -> bool {
        self.tier.contains(&tier)
    }
}

impl Config {
    /// Reads and checks `<root>/.config/xtask.toml`.
    ///
    /// # Errors
    ///
    /// Returns a message naming the file when it is missing, does not parse, holds an unknown
    /// key or a wrong type, or fails [`Config::check`].
    pub fn load(root: &Path) -> Result<Self, String> {
        let path = root.join(FILE);
        match std::env::var_os(MANIFEST_ENV) {
            Some(file) if !path.is_file() => Self::load_file(Path::new(&file)),
            _ => Self::load_file(&path),
        }
    }

    /// Reads and checks the manifest at `path`.
    ///
    /// # Errors
    ///
    /// As [`Config::load`].
    pub fn load_file(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path).map_err(|e| {
            format!(
                "{FILE}: cannot read the workspace manifest at {}: {e}",
                path.display()
            )
        })?;
        Self::parse(&text)
    }

    /// Parses and checks manifest text.
    ///
    /// # Errors
    ///
    /// Returns a message naming [`FILE`] and the key at fault.
    pub fn parse(text: &str) -> Result<Self, String> {
        let layout = toml::from_str::<toml::Table>(text)
            .is_ok_and(|table| crate::args_layout::detect(&table));
        let mut config: Self = if layout {
            crate::args_layout::parse(text)?
        } else {
            toml::from_str(text).map_err(|error| crate::toml_error(FILE, text, &error))?
        };
        config.check()?;
        for def in &config.steps {
            if let Some(matrix) = def
                .matrix
                .as_ref()
                .and_then(|m| config.feature_matrix.get(m))
            {
                let names = matrix
                    .sets
                    .iter()
                    .map(|set| format!("{}-{}", def.name, set.name))
                    .collect();
                config
                    .derived
                    .matrix_step_names
                    .insert(def.name.clone(), names);
            }
        }
        Ok(config)
    }

    /// The cross-key rules the types cannot state.
    ///
    /// # Errors
    ///
    /// Returns a message naming [`FILE`] and the key at fault.
    pub fn check(&self) -> Result<(), String> {
        if self.schema != SCHEMA {
            return Err(format!(
                "{FILE}: schema = {} is not supported; this xtask reads schema {SCHEMA}",
                self.schema
            ));
        }
        if self.repo.env_prefix.is_empty()
            || !self
                .repo
                .env_prefix
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        {
            return Err(format!(
                "{FILE}: repo.env_prefix must be upper-case letters, digits or `_`, not {:?}",
                self.repo.env_prefix
            ));
        }
        self.gate.check()?;
        self.results.check()?;
        let names: BTreeSet<&str> = self.steps.iter().map(|s| s.name.as_str()).collect();
        for reader in self.product.iter().flat_map(|p| &p.run_readers) {
            if !self
                .steps
                .iter()
                .any(|s| s.name == *reader && s.role == Some(Role::Run))
            {
                return Err(format!(
                    "{FILE}: product.run_readers names `{reader}`, which is not a `run` step"
                ));
            }
        }
        let mut labels = BTreeSet::new();
        for (at, step) in self.steps.iter().enumerate() {
            let key = format!("step[{at}] ({})", step.name);
            if step.name.is_empty() || step.name.contains([' ', ',']) {
                return Err(format!(
                    "{FILE}: {key}.name must be a non-empty word without spaces or commas"
                ));
            }
            if step.tier.is_empty() {
                return Err(format!("{FILE}: {key}.tier names no tier"));
            }
            let label = (step.name.as_str(), step.target.as_deref());
            if !labels.insert(label) {
                return Err(format!(
                    "{FILE}: {key} repeats a name and target another step has"
                ));
            }
            if step.name == PARITY_STEP && step.role != Some(Role::XtaskParity) {
                return Err(format!(
                    "{FILE}: {key}.name `{PARITY_STEP}` is the built-in pin parity step's; give it role = \"{PARITY_STEP}\" or another name"
                ));
            }
            let runs = step.role.is_some() || step.ignored.is_some() || !step.cmd.is_empty();
            if !runs {
                return Err(format!(
                    "{FILE}: {key} needs a role, a cmd or an ignored table"
                ));
            }
            for (field, named) in [
                ("after", step.after.iter().collect::<Vec<_>>()),
                ("reads", step.reads.iter().collect()),
            ] {
                if let Some(missing) = named.into_iter().find(|n| !names.contains(n.as_str())) {
                    return Err(format!(
                        "{FILE}: {key}.{field} names `{missing}`, which no step declares"
                    ));
                }
            }
            if let Some(class) = &step.deadline
                && !BUILTIN_DEADLINES.iter().any(|(n, _, _)| n == class)
                && !self.deadline.contains_key(class)
            {
                return Err(format!(
                    "{FILE}: {key}.deadline names `{class}`, neither built in nor a [deadline.{class}]"
                ));
            }
            if step.role == Some(Role::FeatureMatrix) {
                match &step.matrix {
                    Some(m) if self.feature_matrix.contains_key(m) => {}
                    Some(m) => {
                        return Err(format!(
                            "{FILE}: {key}.matrix names `{m}`, which has no [feature_matrix.{m}]"
                        ));
                    }
                    None => return Err(format!("{FILE}: {key} needs a matrix")),
                }
            }
            if let Some(Ignored {
                build: IgnoredBuild::Release { prebuild, .. },
                ..
            }) = &step.ignored
                && !names.contains(prebuild.as_str())
            {
                return Err(format!(
                    "{FILE}: {key}.ignored.build.prebuild names `{prebuild}`, which no step declares"
                ));
            }
        }
        Ok(())
    }

    /// The environment variable `<env_prefix>_<suffix>`.
    #[must_use]
    pub fn env(&self, suffix: &str) -> String {
        format!("{}_{suffix}", self.repo.env_prefix)
    }

    /// The first step with `role`, if the manifest declares one.
    #[must_use]
    pub fn role(&self, role: Role) -> Option<&StepDef> {
        self.steps.iter().find(|s| s.role == Some(role))
    }

    /// The name of the first step with `role`.
    #[must_use]
    pub fn role_name(&self, role: Role) -> Option<&str> {
        self.role(role).map(|s| s.name.as_str())
    }

    /// The step names a feature-matrix entry expands to, one per set.
    #[must_use]
    pub fn matrix_names(&self, def: &StepDef) -> Vec<&str> {
        self.derived
            .matrix_step_names
            .get(&def.name)
            .map_or_default(|names| names.iter().map(String::as_str).collect())
    }

    /// The forwarded command names.
    #[must_use]
    pub fn forwarded(&self) -> Vec<&str> {
        self.forward
            .iter()
            .flat_map(|f| &f.commands)
            .map(ForwardCommand::name)
            .collect()
    }
}

/// The debug-info variables a gate Cargo step gets when `gate.debug_info` is off.
pub const NO_DEBUG_INFO: [(&str, &str); 2] = [
    ("CARGO_PROFILE_DEV_DEBUG", "0"),
    ("CARGO_PROFILE_TEST_DEBUG", "0"),
];

impl GateConfig {
    /// The variables every gate Cargo step sets: [`NO_DEBUG_INFO`] unless `debug_info` is on,
    /// without any variable `caller` already holds.
    #[must_use]
    pub fn build_env<F: Fn(&str) -> bool>(&self, caller: F) -> Vec<(&'static str, &'static str)> {
        if self.debug_info {
            return Vec::new();
        }
        NO_DEBUG_INFO
            .into_iter()
            .filter(|(name, _)| !caller(name))
            .collect()
    }

    /// [`GateConfig::build_env`] against this process's environment.
    #[must_use]
    pub fn build_env_here(&self) -> Vec<(&'static str, &'static str)> {
        self.build_env(|name| std::env::var_os(name).is_some())
    }

    /// The `[gate]` rules the types cannot state.
    fn check(&self) -> Result<(), String> {
        if let Some(split) = self.split {
            if !(1..=3).contains(&split) {
                return Err(format!("{FILE}: gate.split must be 1, 2 or 3, not {split}"));
            }
            if !matches!(
                self.schedule,
                Some(GateSchedule::Scratch | GateSchedule::Warm)
            ) {
                return Err(format!(
                    "{FILE}: gate.split needs gate.schedule = \"scratch\" or \"warm\""
                ));
            }
        }
        if self.lint_cache_gib == Some(0) {
            return Err(format!("{FILE}: gate.lint_cache_gib must be at least 1"));
        }
        if let Some((label, _)) = self
            .step_secs
            .iter()
            .find(|(_, secs)| !secs.is_finite() || **secs < 0.0)
        {
            return Err(format!(
                "{FILE}: gate.step_secs.{label:?} must be a finite number of seconds, at least 0"
            ));
        }
        if let Some(beside) = &self.beside
            && (beside.cpus == 0 || beside.memory_gib == 0)
        {
            return Err(format!(
                "{FILE}: gate.beside needs a nonzero cpus and memory_gib"
            ));
        }
        if let Some(host) = &self.train_host
            && (host.cpus == 0 || host.arch.is_empty())
        {
            return Err(format!(
                "{FILE}: gate.train_host needs a nonzero cpus and an arch"
            ));
        }
        Ok(())
    }
}

/// The environment variable `<env_prefix>_<suffix>` of the installed manifest.
#[must_use]
pub fn env(suffix: &str) -> String {
    active().env(suffix)
}

/// The deadline classes xtask defines: name, override variable and default seconds.
pub const BUILTIN_DEADLINES: [(&str, &str, u64); 4] = [
    ("shell", "XTASK_SHELL_STEP_DEADLINE_SECS", 600),
    ("test", "XTASK_TEST_STEP_DEADLINE_SECS", 3600),
    ("experiment", "XTASK_EXPERIMENT_STEP_DEADLINE_SECS", 1800),
    ("base-red", "XTASK_BASE_RED_DEADLINE_SECS", 900),
];

static ACTIVE: OnceLock<Config> = OnceLock::new();

/// Makes `config` the manifest of this process. The first call wins; later ones return the
/// manifest already installed, so a test helper may call it every time.
pub fn install(config: Config) -> &'static Config {
    ACTIVE.get_or_init(|| config)
}

/// The installed manifest. Before any is installed, the one [`MANIFEST_ENV`] names when it
/// loads, else an empty one (no steps, no paths). Unit tests get the fixture workspace's manifest.
#[must_use]
pub fn active() -> &'static Config {
    static EMPTY: OnceLock<Config> = OnceLock::new();
    #[cfg(test)]
    install_fixture();
    if let Some(config) = ACTIVE.get() {
        return config;
    }
    if let Some(file) = std::env::var_os(MANIFEST_ENV)
        && let Ok(text) = std::fs::read_to_string(file)
        && let Ok(config) = Config::parse(&text)
    {
        return install(config);
    }
    EMPTY.get_or_init(Config::default)
}

#[cfg(test)]
fn install_fixture() {
    if ACTIVE.get().is_none() {
        match Config::parse(include_str!("../testdata/fixture/.config/xtask.toml")) {
            Ok(config) => drop(install(config)),
            Err(why) => panic!("fixture manifest: {why}"),
        }
    }
}

/// Whether `path` matches `glob`: `*` matches within one path component, `**` any number of
/// whole components, and a glob ending in `/**` everything below its directory.
#[must_use]
pub fn glob_match(glob: &str, path: &str) -> bool {
    let glob: Vec<&str> = glob.split('/').collect();
    let path: Vec<&str> = path.split('/').collect();
    match_parts(&glob, &path)
}

fn match_parts(glob: &[&str], path: &[&str]) -> bool {
    match glob.split_first() {
        None => path.is_empty(),
        Some((&"**", rest)) => (0..=path.len())
            .any(|skip| path.get(skip..).is_some_and(|tail| match_parts(rest, tail))),
        Some((first, rest)) => path
            .split_first()
            .is_some_and(|(head, tail)| match_part(first, head) && match_parts(rest, tail)),
    }
}

fn match_part(glob: &str, text: &str) -> bool {
    match glob.split_once('*') {
        None => glob == text,
        Some((prefix, rest)) => {
            let Some(after) = text.strip_prefix(prefix) else {
                return false;
            };
            (0..=after.len())
                .filter(|at| after.is_char_boundary(*at))
                .any(|at| after.get(at..).is_some_and(|tail| match_part(rest, tail)))
        }
    }
}

/// Whether any glob in `globs` matches `path`.
#[must_use]
pub fn any_match(globs: &[String], path: &Path) -> bool {
    let path = path.to_string_lossy();
    globs.iter().any(|glob| glob_match(glob, &path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs_match_components() {
        assert!(glob_match("docs/**", "docs/a/b.md"));
        assert!(glob_match("docs/**", "docs/a.md"));
        assert!(!glob_match("docs/**", "docsx/a.md"));
        assert!(glob_match("**/*.md", "a.md"));
        assert!(glob_match("**/*.md", "x/y/a.md"));
        assert!(!glob_match("**/*.md", "x/y/a.rs"));
        assert!(glob_match("scripts/*.sh", "scripts/a.sh"));
        assert!(!glob_match("scripts/*.sh", "scripts/x/a.sh"));
        assert!(glob_match("lib/src/spline/**/*.rs", "lib/src/spline/q.rs"));
        assert!(glob_match("Cargo.lock", "Cargo.lock"));
    }

    #[test]
    fn the_fixture_manifest_loads() {
        let config = active();
        assert_eq!(config.schema, SCHEMA);
        assert!(!config.steps.is_empty());
    }

    #[test]
    fn errors_name_the_file_and_the_key() {
        let missing = Config::load_file(Path::new("/nonexistent/xtask.toml")).unwrap_err();
        assert!(missing.starts_with(".config/xtask.toml: "), "{missing}");
        let schema = Config::parse("schema = 2\n").unwrap_err();
        assert!(schema.contains("schema = 2"), "{schema}");
        let unknown = Config::parse("schema = 1\n[repo]\nmian = \"x\"\n").unwrap_err();
        assert!(
            unknown.starts_with(".config/xtask.toml: ") && unknown.contains("mian"),
            "{unknown}"
        );
        let typed = Config::parse("schema = 1\n[paths]\nunscoped = \"docs\"\n").unwrap_err();
        assert!(typed.contains("unscoped"), "{typed}");
        let after = Config::parse(
            "schema = 1\n[[step]]\nname = \"a\"\ntier = [\"pr\"]\ncmd = [\"true\"]\nafter = \"b\"\n",
        )
        .unwrap_err();
        assert!(after.contains("step[0] (a).after names `b`"), "{after}");
        let prefix = Config::parse("schema = 1\n[repo]\nenv_prefix = \"lower\"\n").unwrap_err();
        assert!(prefix.contains("repo.env_prefix"), "{prefix}");
    }

    #[test]
    fn the_gate_table_is_optional_and_checked() {
        let none = Config::parse("schema = 1\n").unwrap();
        assert_eq!(none.gate.schedule, None);
        assert_eq!(none.gate.train_host, None);
        let full = Config::parse(
            "schema = 1\n[gate]\nschedule = \"warm\"\nsplit = 2\nlint_cache_gib = 8\n\
             [gate.train_host]\ncpus = 32\narch = \"aarch64\"\n",
        )
        .unwrap();
        assert_eq!(full.gate.schedule, Some(GateSchedule::Warm));
        assert_eq!(full.gate.split, Some(2));
        assert_eq!(full.gate.lint_cache_gib, Some(8));
        let host = full.gate.train_host.unwrap();
        assert!(host.matches(true, "aarch64", 32));
        assert!(!host.matches(false, "aarch64", 32));
        assert!(!host.matches(true, "x86_64", 32));
        assert!(!host.matches(true, "aarch64", 16));
        for (text, key) in [
            ("[gate]\nschedule = \"wam\"\n", "schedule"),
            (
                "[gate]\nschedule = \"warm\"\nsplit = 4\n",
                "gate.split must be",
            ),
            ("[gate]\nsplit = 1\n", "gate.split needs"),
            (
                "[gate]\nschedule = \"serial\"\nsplit = 1\n",
                "gate.split needs",
            ),
            ("[gate]\nlint_cache_gib = 0\n", "gate.lint_cache_gib"),
            ("[gate]\nstep_secs = { fmt = -1.0 }\n", "gate.step_secs"),
            ("[gate]\nstep_secs = { fmt = nan }\n", "gate.step_secs"),
            (
                "[gate.train_host]\ncpus = 0\narch = \"aarch64\"\n",
                "gate.train_host",
            ),
            ("[gate]\nsplt = 1\n", "splt"),
            ("[gate.beside]\ncpus = 0\nmemory_gib = 8\n", "gate.beside"),
            ("[gate]\ndoctests = \"some\"\n", "doctests"),
            ("[gate]\nper_crate_compile = \"few\"\n", "per_crate_compile"),
        ] {
            let error = Config::parse(&format!("schema = 1\n{text}")).unwrap_err();
            assert!(error.contains(key), "{text}: {error}");
        }
    }

    #[test]
    fn the_new_gate_keys_default_to_the_earlier_behavior() {
        let none = Config::parse("schema = 1\n").unwrap();
        assert_eq!(none.gate.per_crate_compile, None);
        assert_eq!(none.gate.doctests, None);
        assert_eq!(none.gate.beside, None);
        let set = Config::parse(
            "schema = 1\n[gate]\nper_crate_compile = \"divergent\"\ndoctests = \"found\"\n\
             debug_info = true\n[gate.beside]\ncpus = 4\nmemory_gib = 8\n",
        )
        .unwrap();
        assert_eq!(set.gate.per_crate_compile, Some(PerCrateCompile::Divergent));
        assert_eq!(set.gate.doctests, Some(DoctestScope::Found));
        assert!(set.gate.debug_info);
        assert_eq!(
            set.gate.beside,
            Some(BesideCap {
                cpus: 4,
                memory_gib: 8
            })
        );
    }

    #[test]
    fn gate_builds_carry_no_debug_info_unless_asked_or_set() {
        let gate = GateConfig::default();
        assert_eq!(gate.build_env(|_| false), NO_DEBUG_INFO);
        assert_eq!(
            gate.build_env(|name| name == "CARGO_PROFILE_DEV_DEBUG"),
            [("CARGO_PROFILE_TEST_DEBUG", "0")]
        );
        let keep = GateConfig {
            debug_info: true,
            ..GateConfig::default()
        };
        assert_eq!(keep.build_env(|_| false), []);
    }

    #[test]
    fn the_beside_bound_fits_cpu_and_memory_and_is_at_least_one() {
        let cap = BesideCap {
            cpus: 4,
            memory_gib: 16,
        };
        assert_eq!(cap.bound(32, Some(128)), 8);
        assert_eq!(cap.bound(32, Some(40)), 2);
        assert_eq!(cap.bound(32, None), 8);
        assert_eq!(cap.bound(2, Some(8)), 1);
    }
}
