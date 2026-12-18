//! The gate step catalog: every step's lane, deadline, pass count, precheck and rules inclusion,
//! role and in-process runner, read from the manifest's `[[step]]` entries (`crate::config`).
//! Code refers to a step by its [`Role`], never by its name: the names are the manifest's.

use std::io::Write;
use std::path::Path;

use gatekit::step::Step;

use crate::config::{self, Config, IgnoredBuild, Role, StepDef, Tier};

pub(super) use crate::config::Lane;

/// Environment variable that sets the deadline, in seconds, of a step that runs a `program`.
pub const SHELL_DEADLINE_ENV: &str = "XTASK_SHELL_STEP_DEADLINE_SECS";

/// Default deadline of a step that runs a `program`: generous, but finite so a stuck stub fails
/// the gate instead of hanging it (#1710).
pub const SHELL_DEADLINE_SECS: u64 = 600;

/// Environment variable that sets the deadline, in seconds, of one experiment crate's build.
pub const EXPERIMENT_DEADLINE_ENV: &str = "XTASK_EXPERIMENT_STEP_DEADLINE_SECS";

/// Default deadline of one experiment crate's `cargo check`.
pub const EXPERIMENT_DEADLINE_SECS: u64 = 1800;

/// Environment override for each cargo test step, in seconds.
pub const TEST_DEADLINE_ENV: &str = "XTASK_TEST_STEP_DEADLINE_SECS";

/// Default deadline for each cargo test step.
pub const TEST_DEADLINE_SECS: u64 = 3600;

/// Environment override for the `base-red` step, in seconds.
pub const BASE_RED_DEADLINE_ENV: &str = "XTASK_BASE_RED_DEADLINE_SECS";

/// Default deadline of the `base-red` step (#4599): both base builds, the base run and the head
/// rerun together. Past it the step kills its cargo, removes the base tree and still ends ok.
pub const BASE_RED_DEADLINE: u64 = 900;

/// A step's deadline: the variable that overrides it and its default seconds, or none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Deadline {
    env: Option<&'static str>,
    secs: Option<u64>,
}

impl Deadline {
    /// No deadline.
    pub(super) const NONE: Self = Self {
        env: None,
        secs: None,
    };

    /// The shell deadline of a program step the catalog does not list.
    pub(super) const SHELL: Self = Self {
        env: Some(SHELL_DEADLINE_ENV),
        secs: Some(SHELL_DEADLINE_SECS),
    };

    /// Override environment variable name for this deadline, when bounded.
    pub(super) const fn env(self) -> Option<&'static str> {
        self.env
    }

    /// Default deadline in seconds, when bounded.
    pub(super) const fn default_secs(self) -> Option<u64> {
        self.secs
    }

    fn of(config: &'static Config, class: Option<&'static str>) -> Self {
        let Some(class) = class else {
            return Self::NONE;
        };
        if let Some((_, env, secs)) = config::BUILTIN_DEADLINES
            .iter()
            .find(|(name, _, _)| *name == class)
        {
            return Self {
                env: Some(env),
                secs: Some(*secs),
            };
        }
        config.deadline.get(class).map_or(Self::NONE, |def| Self {
            env: Some(def.env.as_str()),
            secs: Some(def.secs),
        })
    }
}

/// Whether a PR step runs in `check pr --rules`, which compiles nothing and runs no test.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Rules {
    /// Use the step's usual runner.
    Include,
    /// Run its validator directly instead of calling `cargo xtask` again.
    InProcess(InProcess),
    /// Omit this step in rules mode.
    Skip,
}

/// In-process step implementation executed directly by `xtask` without spawning a subprocess.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum InProcess {
    /// `fuzz-all` smoke over the entire inventory.
    FuzzAll,
    /// Single `fuzz` target smoke.
    Fuzz,
    /// Third-party notices comparison.
    Notices,
    /// Whitespace check against the merge base.
    DiffCheck,
    /// Time budget check on the workspace or one experiment's nextest `JUnit` report.
    TestBudget,
    /// The heavy-tier report on the `heavy` nextest `JUnit` report.
    HeavyReport,
    /// The check that every `--test-name` test is in the `named` report.
    NamedReport,
    /// The generated command table check.
    CommandTable,
    /// The docs link anchor check.
    DocLinks,
    /// The report of the changed tests on the merge base.
    BaseRed,
    /// The dependency advisory check.
    Advisories,
    /// The changed-heavy report on the `heavy` nextest `JUnit` report.
    HeavyChangedReport,
    /// The pinned build's clean-tree plans against the parity goldens.
    XtaskParity,
}

impl InProcess {
    /// Stable identifiers in batch command evidence, independent of Rust variant spelling.
    pub(super) const fn id(self) -> &'static str {
        match self {
            Self::FuzzAll => "fuzz-all",
            Self::Fuzz => "fuzz",
            Self::Notices => "notices",
            Self::DiffCheck => "diff-check",
            Self::TestBudget => "test-budget",
            Self::HeavyReport => "heavy-report",
            Self::NamedReport => "test-named-report",
            Self::CommandTable => "command-table",
            Self::DocLinks => "doc-links",
            Self::BaseRed => "base-red",
            Self::Advisories => "advisories",
            Self::HeavyChangedReport => "heavy-changed-report",
            Self::XtaskParity => config::PARITY_STEP,
        }
    }

    /// Runs the in-process step against `root`, writing diagnostics to `diagnostics`.
    ///
    /// # Errors
    ///
    /// Returns a setup error message when the underlying check fails to read inputs or write output.
    pub(super) fn run(
        self,
        root: &Path,
        step: &Step,
        diagnostics: &mut dyn Write,
    ) -> Result<bool, String> {
        match self {
            Self::FuzzAll => crate::fuzz_inventory::smoke(root).map(|()| true),
            Self::Fuzz => Ok(match crate::fuzz_inventory::run_target(root, step) {
                Ok(()) => true,
                Err(message) => {
                    writeln!(diagnostics, "step {}: {message}", step.name)
                        .map_err(|e| e.to_string())?;
                    false
                }
            }),
            Self::Notices => {
                report_problems(step.name, &crate::notices::run(root, true)?, diagnostics)
            }
            Self::DiffCheck => {
                let base = step.args.first().ok_or("diff-check requires a base")?;
                super::runner::diff_check(root, base, diagnostics)
            }
            Self::TestBudget => match step.args.first() {
                Some(arg) if arg == crate::test_budget::TOUCHED => {
                    crate::test_budget::check_touched(root, diagnostics)
                }
                Some(folder) => {
                    let experiments = crate::experiments::dir();
                    let name = Path::new(folder)
                        .strip_prefix(experiments)
                        .ok()
                        .and_then(Path::to_str)
                        .unwrap_or(folder);
                    crate::test_budget::check_experiment(root, name, diagnostics)
                }
                None => crate::test_budget::check(root, diagnostics),
            },
            Self::HeavyReport => crate::test_budget::heavy_report(root, diagnostics),
            Self::NamedReport => super::narrow::check_named_report(root, &step.args, diagnostics),
            Self::CommandTable => crate::command_table::check_step(root, diagnostics),
            Self::DocLinks => crate::doc_links::check_step(root, diagnostics),
            Self::BaseRed => Ok(super::base_red::run_step(root, step, diagnostics)),
            Self::Advisories => super::advisories::run_step(root, step, diagnostics),
            Self::HeavyChangedReport => {
                crate::test_budget::changed_report(root, &step.args, diagnostics)
            }
            Self::XtaskParity => super::parity::run(root, step, diagnostics),
        }
    }

    const fn of(role: Role) -> Option<Self> {
        Some(match role {
            Role::FuzzAll => Self::FuzzAll,
            Role::Fuzz => Self::Fuzz,
            Role::DiffCheck => Self::DiffCheck,
            Role::TestBudget | Role::ExperimentsTestBudget => Self::TestBudget,
            Role::HeavyReport => Self::HeavyReport,
            Role::NamedReport => Self::NamedReport,
            Role::CommandTable => Self::CommandTable,
            Role::DocLinks => Self::DocLinks,
            Role::BaseRed => Self::BaseRed,
            Role::Advisories => Self::Advisories,
            Role::HeavyChangedReport => Self::HeavyChangedReport,
            Role::XtaskParity => Self::XtaskParity,
            Role::Notices
            | Role::Lint
            | Role::FeatureMatrix
            | Role::ReleaseCheck
            | Role::BuildCompile
            | Role::TestCompile
            | Role::Doc
            | Role::DocDefault
            | Role::TestDoc
            | Role::Tests
            | Role::Doctests
            | Role::CompanionTests
            | Role::NamedTests
            | Role::InventoryTests
            | Role::ProductBuild
            | Role::Experiments
            | Role::ExperimentsTest
            | Role::ExperimentsArchive
            | Role::Miri
            | Role::Simd
            | Role::HeavyTests
            | Role::HeavyChanged
            | Role::Run
            | Role::RunPrebuild
            | Role::IgnoredPrebuild => return None,
        })
    }
}

fn report_problems(
    name: &str,
    problems: &[String],
    diagnostics: &mut dyn Write,
) -> Result<bool, String> {
    for problem in problems {
        writeln!(diagnostics, "{name}: {problem}").map_err(|e| e.to_string())?;
    }
    Ok(problems.is_empty())
}

/// Metadata for one gate step name across `check pr`, `precheck`, `check heavy` and `check batch`.
#[derive(Debug, Clone)]
pub(crate) struct StepSpec {
    /// Step name printed in `step <name> ...`.
    pub(super) name: &'static str,
    /// Execution lane.
    pub(super) lane: Lane,
    /// Deadline (env var and default seconds, or none).
    pub(super) deadline: Deadline,
    /// Expected libtest passed count for `-- --ignored` batch steps.
    pub(super) expected_passes: Option<u64>,
    /// Whether `check pr --rules` selects this step.
    pub(super) rules: Rules,
    /// In-process runner when the step does not spawn a subprocess.
    pub(super) in_process: Option<InProcess>,
    /// Failure note prepended in parentheses when the step exits non-zero.
    pub(super) fail_note: Option<&'static str>,
    /// The detached or beside step this step follows: when both are planned, the driver starts
    /// this step only once that one has ended, so its deadline covers its own work.
    pub(super) after: Option<&'static str>,
    /// A bounded sequential background group this step belongs to: members run one at a time on
    /// one thread and join the chain at the group's barrier before a named downstream step.
    pub(super) group: Option<&'static str>,
    /// This step waits for each started evidence producer before its clock and deadline start.
    pub(super) reads: Vec<&'static str>,
    /// Whether the runner writes this step's captured stdout as batch evidence when it passes.
    pub(super) evidence: bool,
    /// What xtask builds for the step, when it plans it itself.
    pub(super) role: Option<Role>,
    /// The manifest entry it comes from.
    pub(super) def: &'static StepDef,
    /// Its target directory below the gate's, when it has one of its own.
    pub(super) target_dir: Option<&'static str>,
    /// Cargo jobs when the caller sets none.
    pub(super) jobs: Option<u32>,
}

impl StepSpec {
    /// Matches the dispatch in `runner::run_step_detailed_within`. A rules validator replaces a
    /// Cargo invocation only after rules selection clears the command.
    pub(super) fn implementation(&self, step: &Step) -> Option<InProcess> {
        self.in_process.or_else(|| match self.rules {
            Rules::InProcess(check) if step.program.is_none() && step.args.is_empty() => {
                Some(check)
            }
            Rules::Include | Rules::InProcess(_) | Rules::Skip => None,
        })
    }

    fn new(config: &'static Config, def: &'static StepDef) -> Self {
        let in_process = def.role.and_then(InProcess::of);
        let rules = if !def.in_tier(Tier::Rules) {
            Rules::Skip
        } else if def.role == Some(Role::Notices) {
            Rules::InProcess(InProcess::Notices)
        } else {
            Rules::Include
        };
        Self {
            name: def.name.as_str(),
            lane: def.lane,
            deadline: Deadline::of(config, def.deadline.as_deref()),
            expected_passes: def.passes,
            rules,
            in_process,
            fail_note: def.fail_note.as_deref(),
            after: def.after.as_deref(),
            group: def.group.as_deref(),
            reads: def.reads.iter().map(String::as_str).collect(),
            evidence: def.evidence,
            role: def.role,
            def,
            target_dir: def.target_dir.as_deref(),
            jobs: def.jobs,
        }
    }
}

/// The catalog of `config`: one row per `[[step]]`, a feature matrix expanded to one row per set.
fn build(config: &'static Config) -> Vec<StepSpec> {
    let mut specs = Vec::new();
    for def in &config.steps {
        let matrix = def
            .matrix
            .as_ref()
            .and_then(|m| config.feature_matrix.get(m))
            .filter(|_| def.role == Some(Role::FeatureMatrix));
        let Some(matrix) = matrix else {
            specs.push(StepSpec::new(config, def));
            continue;
        };
        for name in config.matrix_names(def) {
            let mut spec = StepSpec::new(config, def);
            spec.name = name;
            spec.group = Some(matrix.group.as_str());
            spec.jobs = Some(matrix.jobs);
            spec.target_dir = Some(matrix.group.as_str());
            specs.push(spec);
        }
    }
    // The pin parity step is built in unless the manifest declares its own.
    if !specs
        .iter()
        .any(|spec| spec.role == Some(Role::XtaskParity))
    {
        specs.push(StepSpec::new(config, super::parity::builtin()));
    }
    specs
}

/// Every gate step the manifest declares, in plan order.
pub(super) fn specs() -> &'static [StepSpec] {
    let config = config::active();
    config.derived.specs.get_or_init(|| build(config))
}

/// Looks up the [`StepSpec`] row for `name`, returning `None` for synthetic or unregistered names.
pub(super) fn lookup(name: &str) -> Option<&'static StepSpec> {
    specs().iter().find(|spec| spec.name == name)
}

/// Returns the [`StepSpec`] row for `name`, or an error naming the unregistered step.
///
/// # Errors
///
/// Returns an error naming `name` when no row matches.
pub(super) fn require(name: &str) -> Result<&'static StepSpec, String> {
    lookup(name).ok_or_else(|| {
        format!(
            "unknown gate step `{name}`: add a [[step]] to {}",
            config::FILE
        )
    })
}

/// Whether `name` is a step the manifest gives `role`.
pub(super) fn is(name: &str, role: Role) -> bool {
    lookup(name).is_some_and(|spec| spec.role == Some(role))
}

/// The name of the first step with `role`, if the manifest declares one.
pub(super) fn name_of(role: Role) -> Option<&'static str> {
    specs()
        .iter()
        .find(|spec| spec.role == Some(role))
        .map(|spec| spec.name)
}

/// Whether `step` belongs to a feature matrix's background group.
pub(super) fn is_matrix(step: &str) -> bool {
    is(step, Role::FeatureMatrix)
}

/// Whether the driver joins the background group `group` before `step` starts.
pub(super) fn joins_group_before(group: &str, step: &str) -> bool {
    config::active()
        .feature_matrix
        .values()
        .any(|matrix| matrix.group == group && matrix.joins_before.iter().any(|s| s == step))
}

/// Live experiments share one ordered worker. Archive checks belong to the batch chain.
pub(super) fn experiment_member(name: &str) -> bool {
    lookup(name).is_some_and(|spec| {
        matches!(
            spec.role,
            Some(Role::Experiments | Role::ExperimentsTest | Role::ExperimentsTestBudget)
        )
    })
}

/// Whether `name` is a run of the forwarded binary.
pub(super) fn is_run(name: &str) -> bool {
    is(name, Role::Run)
}

/// Whether `name` is one of the docs steps the batch may move beside the chain.
pub(super) fn is_doc(name: &str) -> bool {
    lookup(name).is_some_and(|spec| {
        matches!(
            spec.role,
            Some(Role::Doc | Role::DocDefault | Role::TestDoc)
        )
    })
}

/// The batch steps with an expected libtest pass count, by name.
pub(super) fn counted() -> Vec<(&'static str, u64)> {
    specs()
        .iter()
        .filter_map(|spec| Some((spec.name, spec.expected_passes?)))
        .collect()
}

/// Shared development suites whose only required output is the test result: an ignored step
/// the manifest marks reusable, with its pass count.
pub(super) fn reusable_ignored(name: &str) -> Option<u64> {
    let spec = lookup(name)?;
    let ignored = spec.def.ignored.as_ref()?;
    if ignored.reusable && matches!(ignored.build, IgnoredBuild::Shared(_)) {
        spec.expected_passes
    } else {
        None
    }
}

/// The tools the gate cannot pass without (#6163): nextest runs every test step. A step whose
/// required tool is missing fails and blocks the later steps. A step whose other tool is missing
/// is skipped with the install command.
pub const REQUIRED_TOOLS: &[&str] = &["cargo-nextest"];

/// The tool `step` runs beyond cargo itself: its manifest entry's `tool` (an entry with a
/// `target` matches only that target), else the tool its role always runs. No version is pinned:
/// any installed one runs (#6163). The nightly toolchain is asked of rustup instead.
pub(super) fn step_tool(step: &Step) -> Option<&'static str> {
    let config = config::active();
    let def = config.steps.iter().find(|def| {
        def.name == step.name
            && def
                .target
                .as_deref()
                .is_none_or(|t| step.target.as_deref() == Some(t))
    });
    if let Some(tool) = def.and_then(|def| def.tool.as_deref()) {
        return Some(tool);
    }
    let role = lookup(step.name)?.role?;
    if role == Role::HeavyTests {
        Some("cargo-nextest")
    } else if matches!(role, Role::Fuzz | Role::FuzzAll) {
        Some("cargo-fuzz")
    } else if role == Role::Notices {
        Some("cargo-about")
    } else {
        None
    }
}

/// The command that installs `tool` at whatever version is current. A name that starts with
/// `nightly` is a toolchain, installed with the components the batch needs.
#[must_use]
pub fn install_command(tool: &str) -> String {
    if tool.starts_with("nightly") {
        format!(
            "rustup toolchain install {tool} --profile minimal --component miri --component rust-src --component llvm-tools"
        )
    } else if tool == "cargo-about" {
        crate::notices::install_hint()
    } else {
        format!("cargo install --locked {tool}")
    }
}

#[cfg(test)]
mod tests {
    use super::{Rules, specs};

    /// #6163: only nextest is required, and an optional tool names its install command.
    #[test]
    fn only_nextest_is_required() {
        assert_eq!(super::REQUIRED_TOOLS, ["cargo-nextest"]);
        assert_eq!(
            super::install_command("cargo-deny"),
            "cargo install --locked cargo-deny"
        );
        assert!(super::install_command("nightly").starts_with("rustup toolchain install nightly "));
    }
    use crate::config::Role;

    #[test]
    fn evidence_producers_cannot_reuse_a_cached_verdict() {
        for spec in specs().iter().filter(|spec| spec.evidence) {
            assert_eq!(super::reusable_ignored(spec.name), None, "{}", spec.name);
        }
        assert!(
            specs()
                .iter()
                .any(|spec| super::reusable_ignored(spec.name).is_some())
        );
    }

    #[test]
    fn rules_select_no_compile_or_test_step() {
        for spec in specs().iter().filter(|spec| spec.rules != Rules::Skip) {
            assert!(
                !matches!(
                    spec.role,
                    Some(Role::Tests | Role::Lint | Role::BuildCompile | Role::Doc)
                ),
                "{}",
                spec.name
            );
        }
    }

    /// A rules-tier step runs its in-process check only with no program and no
    /// args, so a cargo dispatch or an external program keeps a distinct batch evidence identity.
    #[test]
    fn batch_identity_distinguishes_rules_from_cargo_dispatch() {
        let config: &'static crate::config::Config = Box::leak(Box::new(
            crate::config::Config::parse(
                "schema = 1\n[[step]]\nname = \"notices\"\nrole = \"notices\"\n\
                 tier = [\"pr\", \"rules\"]\ncmd = [\"cargo\", \"xtask\", \"notices\", \"--check\"]\n",
            )
            .unwrap(),
        ));
        let spec = super::StepSpec::new(config, &config.steps[0]);
        assert_eq!(spec.rules, Rules::InProcess(super::InProcess::Notices));
        let mut step = super::Step {
            name: spec.name,
            args: vec!["xtask".into(), "notices".into(), "--check".into()],
            target: None,
            program: None,
            rustdocflags: false,
        };
        assert_eq!(spec.implementation(&step), None);
        step.args.clear();
        assert_eq!(
            spec.implementation(&step).map(super::InProcess::id),
            Some("notices")
        );
        step.program = Some("external");
        assert_eq!(spec.implementation(&step), None);
    }
}
