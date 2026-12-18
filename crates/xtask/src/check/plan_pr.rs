//! Plan builders for `check pr`, `precheck` and the steps every tier shares: the step catalog in
//! the manifest (`crate::config`), expanded for one diff, scope and tier.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;

use std::path::{Component, Path, PathBuf};

use std::time::Instant;

use crate::config::{self, Role, StepDef, Tier as Gate};
use crate::run_log::{self, Verdict};
use crate::test_budget;

use super::cargo_scope::{BaseHead, CargoInputs, LOCK, MANIFEST, cargo_scope_line, is_cargo_input};
use super::graph::{DocReaders, WorkspaceGraph};

use super::narrow::{self, Tests};
use super::scope::{
    Scope, Tier, TierChoice, direct_crates, is_root_config, is_test_target, scope_for, tier_for,
};
use super::select::{self, Selection, step_label};
use super::steps as spec;
use super::{Runner, Step, USAGE, binary_package, pr_tested_train_packages, train_deferred_filter};

use super::drive::{Kind, Plan, Progress, drive_selected, needing, nightly_absent, required};

/// Leaks `text` for a step argument or target that must outlive the plan: the manifest is
/// read once per process, so the strings it expands to are too.
fn leak(text: String) -> &'static str {
    Box::leak(text.into_boxed_str())
}

/// What one tier's plan is built from: the diff, its scope and the flags of the run.
pub(super) struct Ctx<'a> {
    /// The tier being planned.
    pub(super) gate: Gate,
    /// The crates in scope.
    pub(super) scope: &'a Scope,
    /// The workspace graph.
    pub(super) graph: &'a WorkspaceGraph,
    /// The changed paths.
    pub(super) changed: &'a [PathBuf],
    /// `--all`: every path-triggered step that allows it runs as if every file changed.
    pub(super) all: bool,
    /// A merge gate (`--train --base <rev>`): every path-triggered step marked `with_merge` runs
    /// as if every file changed.
    pub(super) merge: bool,
    /// The light tier: only text, docs and script checks.
    pub(super) light: bool,
    /// The base the diff is from.
    pub(super) base: &'a str,
    /// The heavy tests `check pr` leaves out; `None` plans the full batch suite.
    pub(super) heavy: Option<&'a [test_budget::Heavy]>,
    /// The merge train's retry.
    pub(super) retry: bool,
    /// `--no-fail-fast`.
    pub(super) no_fail_fast: bool,
    /// Train-only packages linted but not tested.
    pub(super) clippy_only: &'a [&'a str],
    /// The directly touched crates, linted with clippy; the rest are checked.
    pub(super) direct: Option<&'a BTreeSet<String>>,
    /// `--base-red`.
    pub(super) base_red: bool,
    /// The batch's on-demand flags that were given.
    pub(super) demands: &'a BTreeSet<String>,
    /// The batch's seed count.
    pub(super) seeds: u64,
    /// The experiment inventory the caller already read; `None` reads it from the runner.
    pub(super) inventory: Option<&'a [crate::experiments::Experiment]>,
    /// The experiments whose build reads a changed file outside their own folder, each with the
    /// first such file (#6176); `None` reaches none.
    pub(super) reached: Option<&'a BTreeMap<String, PathBuf>>,
}

/// One expanded step: a step still to classify, a plan whose kind is already known, or a step
/// only the batch runner can expand.
pub(super) enum Out {
    /// Classified by the tier.
    Step(Step),
    /// Already classified (a skip, a missing tool, a readiness result).
    Plan(Plan),
    /// Expanded by the tier's runner in place (fuzz, Miri, ignored tests, archive checks, the
    /// heavy suite).
    Defer(&'static StepDef),
}

/// The manifest's workspace feature flags for `scope`: each feature matrix whose package is in
/// scope adds its `workspace` features.
pub(super) fn scope_features(scope: &Scope) -> Option<String> {
    let flags: Vec<&str> = config::active()
        .feature_matrix
        .iter()
        .filter(|(package, _)| in_scope(scope, package))
        .filter_map(|(_, matrix)| matrix.workspace.as_deref())
        .collect();
    (!flags.is_empty()).then(|| flags.join(","))
}

/// Whether `package` is in `scope`.
pub(super) fn in_scope(scope: &Scope, package: &str) -> bool {
    match scope {
        Scope::All => true,
        Scope::Crates(names) => names.iter().any(|name| name == package),
        Scope::None => false,
    }
}

/// Builds the step `def` runs with `args`, as cargo when its first word is `cargo`.
fn cmd_step(def: &'static StepDef, args: Vec<String>, target: Option<String>) -> Step {
    let mut words = args.into_iter();
    let first = words.next().unwrap_or_default();
    let (program, args): (Option<&'static str>, Vec<String>) = if first == "cargo" {
        (None, words.collect())
    } else {
        (Some(leak(first)), words.collect())
    };
    Step {
        name: def.name.as_str(),
        args,
        target: target.or_else(|| def.target.clone()),
        rustdocflags: def.rustdocflags,
        program,
    }
}

/// The placeholder `{name}` a manifest command may hold.
fn placeholder(name: &str) -> String {
    format!("{{{name}}}")
}

/// `def.cmd` with its placeholders expanded; `changed` is the `{changed}` list.
fn expand_args(def: &StepDef, ctx: &Ctx<'_>, changed: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for word in &def.cmd {
        match word.as_str() {
            word if word == placeholder("features") => {
                if let Some(features) = scope_features(ctx.scope) {
                    out.extend(["--features".to_owned(), features]);
                }
            }
            word if word == placeholder("changed") => out.extend(changed.iter().cloned()),
            word => out.push(
                word.replace(&placeholder("base"), ctx.base)
                    .replace(&placeholder("seeds"), &ctx.seeds.to_string())
                    .replace(&placeholder("inventory_filter"), &inventory_filter()),
            ),
        }
    }
    out
}

/// `test(=<path>) | ...` over the manifest's `packages.inventory_tests`.
fn inventory_filter() -> String {
    config::active()
        .packages
        .inventory_tests
        .iter()
        .map(|name| format!("test(={name})"))
        .collect::<Vec<_>>()
        .join(" | ")
}

/// Whether a changed path, or `--all` where the step allows it, triggers `def`.
fn triggered(def: &StepDef, ctx: &Ctx<'_>, runner: &mut dyn Runner) -> Result<bool, String> {
    if def.when.is_empty() && def.when_contains.is_empty() {
        return Ok(true);
    }
    if (ctx.all && def.with_all) || (ctx.merge && def.with_merge) {
        return Ok(true);
    }
    if ctx
        .changed
        .iter()
        .any(|path| config::any_match(&def.when, path))
    {
        return Ok(true);
    }
    if def.when_contains.is_empty() {
        return Ok(false);
    }
    for path in ctx.changed {
        if path.extension().is_some_and(|e| e == "rs") {
            // A removed source cannot be inspected, so it still triggers the step.
            let source = runner.read_file(&path.to_string_lossy())?;
            if source.is_none_or(|source| {
                def.when_contains
                    .iter()
                    .any(|needle| source.contains(needle.as_str()))
            }) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// The changed files that exist, relative to the root.
fn present(ctx: &Ctx<'_>, runner: &mut dyn Runner) -> Result<Vec<String>, String> {
    let mut present = Vec::new();
    for path in ctx.changed {
        let Some(name) = path.to_str() else { continue };
        if runner.exists(name)? {
            present.push(name.to_owned());
        }
    }
    Ok(present)
}

/// Expands one command step: its triggers, then its arguments.
fn expand_cmd(
    def: &'static StepDef,
    ctx: &Ctx<'_>,
    runner: &mut dyn Runner,
) -> Result<Option<Out>, String> {
    let skip = |reason: &str| {
        Some(Out::Plan(Plan {
            step: Step {
                name: def.name.as_str(),
                args: Vec::new(),
                target: def.target.clone(),
                rustdocflags: false,
                program: None,
            },
            kind: Kind::Skip(reason.to_owned()),
        }))
    };
    if ctx.gate == Gate::Batch
        && let Some(flag) = &def.demand
        && !ctx.demands.contains(flag)
    {
        return Ok(skip(&format!("on demand (--{flag})")));
    }
    if def.light_only && !ctx.light {
        return Ok(None);
    }
    if !def.when_crates.is_empty() && !def.when_crates.iter().any(|c| in_scope(ctx.scope, c)) {
        return Ok(None);
    }
    if !triggered(def, ctx, runner)? {
        return Ok(def.skip.as_deref().and_then(skip));
    }
    if let Some(file) = &def.requires
        && !runner.exists(file)?
    {
        return Ok(None);
    }
    let changed = match &def.changed {
        Some(args) => {
            let matching: Vec<String> = present(ctx, runner)?
                .into_iter()
                .filter(|p| config::any_match(&args.globs, Path::new(p)))
                .collect();
            if matching.is_empty() && !args.optional {
                return Ok(None);
            }
            matching
        }
        None => Vec::new(),
    };
    Ok(Some(Out::Step(cmd_step(
        def,
        expand_args(def, ctx, &changed),
        None,
    ))))
}

/// A step of a builtin role named by the manifest, with `args` built by xtask.
fn role_step(def: &'static StepDef, args: Vec<String>, target: Option<String>) -> Step {
    Step {
        name: def.name.as_str(),
        args,
        target,
        rustdocflags: def.rustdocflags,
        program: None,
    }
}

fn words(args: &[&str]) -> Vec<String> {
    args.iter().map(|a| (*a).to_owned()).collect()
}

/// The cargo arguments for a scoped step: `head`, the package selector, the feature flags of
/// the scope, then `tail`.
fn scoped_args(head: &[&str], selector: &[String], scope: &Scope, tail: &[&str]) -> Vec<String> {
    let mut args = words(head);
    args.extend(selector.iter().cloned());
    if let Some(features) = scope_features(scope) {
        args.extend(["--features".to_owned(), features]);
    }
    args.extend(words(tail));
    args
}

/// The package selector without clippy-only crates. Workspace commands retain `--workspace`
/// with explicit exclusions; an empty scoped selection produces no build, doc or test step.
pub(super) fn selector_without(scope: &Scope, excluded: &[&str]) -> Option<Vec<String>> {
    match scope {
        Scope::All => Some(
            std::iter::once("--workspace".to_owned())
                .chain(
                    excluded
                        .iter()
                        .flat_map(|n| ["--exclude".to_owned(), (*n).to_owned()]),
                )
                .collect(),
        ),
        Scope::None => Some(vec!["--workspace".to_owned()]),
        Scope::Crates(names) => {
            let kept: Vec<String> = names
                .iter()
                .filter(|n| !excluded.contains(&n.as_str()))
                .flat_map(|n| ["-p".to_owned(), n.clone()])
                .collect();
            (!kept.is_empty()).then_some(kept)
        }
    }
}

fn selector_for(scope: &Scope) -> Vec<String> {
    match scope {
        Scope::All | Scope::None => vec!["--workspace".to_owned()],
        Scope::Crates(names) => names
            .iter()
            .flat_map(|n| ["-p".to_owned(), n.clone()])
            .collect(),
    }
}

/// The names in `names` that are not in `drop`.
fn without<'a>(names: &[&'a str], drop: &[&str]) -> Vec<&'a str> {
    names
        .iter()
        .copied()
        .filter(|name| !drop.contains(name))
        .collect()
}

/// The packages in scope that the gate builds and tests, without the clippy-only ones.
fn packages<'a>(ctx: &'a Ctx<'a>) -> BTreeSet<&'a str> {
    let all: BTreeSet<&str> = match ctx.scope {
        Scope::All => ctx.graph.crates.iter().map(|c| c.name.as_str()).collect(),
        Scope::None => BTreeSet::new(),
        Scope::Crates(names) => names.iter().map(String::as_str).collect(),
    };
    all.into_iter()
        .filter(|name| !ctx.clippy_only.contains(name))
        .collect()
}

/// The packages that keep their own compile passes under `[gate] per_crate_compile =
/// "divergent"`: `lib` for `build-compile`, `tests` for `test-compile`.
#[derive(Default)]
struct Kept {
    lib: BTreeSet<String>,
    tests: BTreeSet<String>,
}

/// The skip reason of a per-crate pass the workspace lint already covers.
const SAME_FEATURES: &str = "features match the workspace lint, which checks this crate";

/// Which scoped packages keep their own passes under `[gate] per_crate_compile = "divergent"`:
/// those whose resolved features, alone, differ from the workspace lint's build. `None` keeps
/// every package: the key is unset, the tier plans no undeferred lint, or the lint's own
/// resolution cannot be read. A package whose resolution cannot be read keeps its passes.
fn per_crate_kept(ctx: &Ctx<'_>, runner: &mut dyn Runner) -> Option<Kept> {
    let config = config::active();
    if config.gate.per_crate_compile != Some(config::PerCrateCompile::Divergent) {
        return None;
    }
    config
        .role(Role::Lint)
        .filter(|lint| lint.in_tier(ctx.gate) && !lint.deferred)?;
    let names = packages(ctx);
    if names.is_empty() {
        return None;
    }
    // The selection and features `Role::Lint` builds with, all targets.
    let mut lint = selector_for(ctx.scope);
    if let Some(features) = scope_features(ctx.scope) {
        lint.extend(["--features".to_owned(), features]);
    }
    let unified = runner.resolved_features(&lint, true).ok()?;
    let mut kept = Kept::default();
    for name in names {
        let alone = ["-p".to_owned(), name.to_owned()];
        for (dev, set) in [(false, &mut kept.lib), (true, &mut kept.tests)] {
            if runner
                .resolved_features(&alone, dev)
                .map_or(true, |own| super::features::differs(&own, &unified))
            {
                set.insert(name.to_owned());
            }
        }
    }
    Some(kept)
}

/// `step` as planned, or skipped with [`SAME_FEATURES`] when `keep` is false.
fn kept_or_skipped(step: Step, keep: bool) -> Out {
    if keep {
        Out::Step(step)
    } else {
        Out::Plan(Plan {
            step,
            kind: Kind::Skip(SAME_FEATURES.to_owned()),
        })
    }
}

/// Lib clippy for the directly touched crates and `check` for their dependents (#3386), with
/// `check --tests` per crate; under `All` one workspace lint without the `testing` unifiers,
/// which get their own. With `kept`, a crate it does not name has its pass skipped.
fn compile_steps(
    def: &'static StepDef,
    ctx: &Ctx<'_>,
    selector: &[String],
    kept: Option<&Kept>,
) -> Vec<Out> {
    let config = config::active();
    let test_compile = spec::name_of(Role::TestCompile);
    let packages = packages(ctx);
    let mut plan = Vec::new();
    if *ctx.scope == Scope::All {
        let apart: Vec<&str> = config
            .packages
            .testing_unifiers
            .iter()
            .map(String::as_str)
            .filter(|n| packages.contains(n))
            .collect();
        let mut head = vec!["clippy".to_owned()];
        head.extend(selector.iter().cloned());
        head.extend(
            apart
                .iter()
                .flat_map(|n| ["--exclude".to_owned(), (*n).to_owned()]),
        );
        head.extend(words(&["--locked", "--", "-D", "warnings"]));
        plan.push(Out::Step(role_step(def, head, None)));
        for name in apart {
            plan.push(Out::Step(role_step(
                def,
                words(&["clippy", "--locked", "-p", name, "--", "-D", "warnings"]),
                Some(name.to_owned()),
            )));
        }
    }
    // With exactly one crate in scope and no feature flags, `clippy --all-targets` resolves
    // features as `check --tests -p` does and type-checks the same targets (#4928).
    let single = matches!(ctx.scope, Scope::Crates(names) if names.len() == 1)
        && scope_features(ctx.scope).is_none();
    // When the test step selects exactly one package, that package's test build reuses the test
    // step's own arguments, so its test targets compile once for the test profile.
    let test_step = planned_test_step(ctx);
    let merged_test_package = test_step
        .as_ref()
        .and_then(|step| single_test_package(&step.args));
    for name in &packages {
        if *ctx.scope != Scope::All {
            let args = if ctx.direct.is_none_or(|crates| crates.contains(*name)) {
                words(&["clippy", "--locked", "-p", name, "--", "-D", "warnings"])
            } else {
                words(&["check", "--locked", "-p", name])
            };
            let keep = kept.is_none_or(|kept| kept.lib.contains(*name));
            plan.push(kept_or_skipped(
                role_step(def, args, Some((*name).to_owned())),
                keep,
            ));
        }
        if !single && let Some(test_compile) = test_compile {
            let merged = test_step.is_some() && merged_test_package == Some(*name);
            let args = if let Some(test) = test_step.as_ref().filter(|_| merged) {
                // Same resolution and profile as the test step, so its nextest list finds the
                // binaries fresh; `--no-run` keeps it a build step (#1159, #4928).
                let mut args = test.args.clone();
                args.push("--no-run".to_owned());
                args
            } else {
                words(&["check", "--tests", "--locked", "-p", name])
            };
            // The merged build is the test step's own, so it always stays.
            let keep = merged || kept.is_none_or(|kept| kept.tests.contains(*name));
            plan.push(kept_or_skipped(
                Step {
                    name: test_compile,
                    args,
                    target: Some((*name).to_owned()),
                    rustdocflags: false,
                    program: None,
                },
                keep,
            ));
        }
    }
    plan
}

/// The first step of the test suite this gate plans for `ctx`, if any.
fn planned_test_step(ctx: &Ctx<'_>) -> Option<Step> {
    let name = spec::name_of(Role::Tests)?;
    let spec = spec::require(name).ok()?;
    if !spec.def.in_tier(ctx.gate) {
        return None;
    }
    test_steps(spec.def, ctx).into_iter().next()
}

/// The one package the test step selects when its cargo selection is exactly `-p X` and it
/// carries no build-affecting flag beyond `-p X`.
fn single_test_package(args: &[String]) -> Option<&str> {
    let mut selected = args
        .iter()
        .enumerate()
        .filter(|(_, arg)| arg.as_str() == "-p");
    let (at, _) = selected.next()?;
    if selected.next().is_some() {
        return None;
    }
    if args.iter().any(|arg| {
        matches!(
            arg.as_str(),
            "--features"
                | "--all-features"
                | "--no-default-features"
                | "--cargo-profile"
                | "--release"
                | "--target-dir"
                | "--workspace"
                | "--all"
                | "--exclude"
        )
    }) {
        return None;
    }
    args.get(at + 1).map(String::as_str)
}

/// Workspace rustdoc, then for each `testing` crate rustdoc with default features (how a
/// consumer builds it) and with `testing` on, right after. The default-features step is left out
/// when the workspace rustdoc already runs the exact same command.
fn doc_steps(def: &'static StepDef, ctx: &Ctx<'_>, selector: &[String]) -> Vec<Step> {
    let mut plan = vec![role_step(
        def,
        scoped_args(
            &["doc"],
            selector,
            ctx.scope,
            &["--no-deps", "--document-private-items", "--locked"],
        ),
        None,
    )];
    plan.last_mut()
        .into_iter()
        .for_each(|s| s.rustdocflags = true);
    let pairs = [
        (spec::name_of(Role::DocDefault), false),
        (spec::name_of(Role::TestDoc), true),
    ];
    for name in packages(ctx) {
        if !ctx.graph.crates.iter().any(|c| c.name == name && c.testing) {
            continue;
        }
        for (step, testing) in pairs {
            let Some(step) = step else { continue };
            let mut args = words(&[
                "doc",
                "-p",
                name,
                "--no-deps",
                "--document-private-items",
                "--locked",
            ]);
            if testing {
                args.extend(words(&["--features", "testing"]));
            } else if plan.first().is_some_and(|doc| doc.args == args) {
                continue;
            }
            plan.push(Step {
                name: step,
                args,
                target: Some(name.to_owned()),
                rustdocflags: true,
                program: None,
            });
        }
    }
    plan
}

/// Excludes heavy tests plus deferred tests from PR-tested train packages.
fn pr_test_filter(heavy: &[test_budget::Heavy], pr_train: &[&str]) -> Option<String> {
    match (test_budget::filter(heavy), train_deferred_filter(pr_train)) {
        (Some(heavy), Some(deferred)) => Some(format!("(not ({heavy})) & (not ({deferred}))")),
        (Some(filter), None) | (None, Some(filter)) => Some(format!("not ({filter})")),
        (None, None) => None,
    }
}

/// The nextest suite: under `check pr` the `pr` profile without the heavy tier, then its time
/// budget step; under `check batch` the whole suite with every failure listed and one retry.
fn test_steps(def: &'static StepDef, ctx: &Ctx<'_>) -> Vec<Step> {
    let selector = selector_without(ctx.scope, ctx.clippy_only);
    let pr_train = pr_tested_train_packages(ctx.clippy_only);
    let test_selector = selector_without(ctx.scope, &without(ctx.clippy_only, &pr_train));
    let Some(heavy) = ctx.heavy else {
        return selector
            .map(|selector| {
                role_step(
                    def,
                    scoped_args(
                        &["nextest", "run"],
                        &selector,
                        ctx.scope,
                        &[
                            "--locked",
                            "--profile",
                            test_budget::PROFILE,
                            "--no-fail-fast",
                            "--retries",
                            "1",
                        ],
                    ),
                    None,
                )
            })
            .into_iter()
            .collect();
    };
    let Some(selector) = test_selector.or(selector) else {
        return Vec::new();
    };
    let mut tail = vec!["--locked".to_owned()];
    if ctx.retry {
        tail.extend(["--retries".to_owned(), "1".to_owned()]);
    }
    if ctx.no_fail_fast {
        tail.push("--no-fail-fast".to_owned());
    }
    if let Some(filter) = pr_test_filter(heavy, &pr_train) {
        tail.extend(["-E".to_owned(), filter]);
    }
    let tail: Vec<&str> = tail.iter().map(String::as_str).collect();
    let head = ["nextest", "run", "--profile", test_budget::PROFILE];
    let mut plan = vec![role_step(
        def,
        scoped_args(&head, &selector, ctx.scope, &tail),
        None,
    )];
    if let Some(budget) = spec::name_of(Role::TestBudget) {
        plan.push(Step {
            name: budget,
            args: Vec::new(),
            target: None,
            rustdocflags: false,
            program: None,
        });
    }
    plan
}

/// Bind the two Cargo commands only once the selected experiment owns its scratch directory.
pub(super) fn bind_experiment_target(step: &Step, scratch: &Path) -> Result<Step, String> {
    let mut bound = step.clone();
    if spec::is(step.name, Role::Experiments) || spec::is(step.name, Role::ExperimentsTest) {
        let target = scratch.join("target");
        bound.args.push("--target-dir".to_owned());
        bound.args.push(
            target
                .to_str()
                .ok_or("non-UTF-8 experiment target")?
                .to_owned(),
        );
    }
    Ok(bound)
}

/// The step that builds one live experiment crate, tests and examples included (#2114, #4133).
/// `--locked` makes a stale `Cargo.lock` fail the step instead of rewriting a tracked file. The
/// target is the folder name, so a failure prints `step <name> <folder>: FAIL ...`.
pub(super) fn experiment_step(name: &str) -> Option<Step> {
    let step = spec::name_of(Role::Experiments)?;
    let manifest = format!("{}/{name}/Cargo.toml", crate::experiments::dir());
    Some(Step {
        name: step,
        args: words(&[
            "check",
            "--offline",
            "--locked",
            "--all-targets",
            "--manifest-path",
            &manifest,
        ]),
        target: Some(name.to_owned()),
        rustdocflags: false,
        program: None,
    })
}

fn experiment_test_steps(name: &str) -> Vec<Step> {
    let dir = crate::experiments::dir();
    let manifest = format!("{dir}/{name}/Cargo.toml");
    let mut plan = Vec::new();
    if let Some(test) = spec::name_of(Role::ExperimentsTest) {
        plan.push(Step {
            name: test,
            args: words(&[
                "nextest",
                "run",
                "--profile",
                test_budget::PROFILE,
                "--manifest-path",
                &manifest,
                "--offline",
                "--locked",
                "--config-file",
                &format!("target/xtask/experiments/{name}/nextest.toml"),
            ]),
            target: Some(name.to_owned()),
            rustdocflags: false,
            program: None,
        });
    }
    if let Some(budget) = spec::name_of(Role::ExperimentsTestBudget) {
        plan.push(Step {
            name: budget,
            args: vec![format!("{dir}/{name}")],
            target: Some(name.to_owned()),
            rustdocflags: false,
            program: None,
        });
    }
    plan
}

/// Whether a file under an experiment folder, `rest` relative to that folder, is one its Cargo
/// build reads: it matches the manifest's `paths.experiment_inputs`. Results, pinned data,
/// result manifests and docs plan no compile step.
fn feeds_build(rest: &Path) -> bool {
    config::any_match(&config::active().paths.experiment_inputs, rest)
}

/// Experiment folder names (`<experiments>/<name>/...`) whose build inputs `changed` touches.
fn touched_experiment_folders(changed: &[PathBuf]) -> BTreeSet<String> {
    let dir = crate::experiments::dir();
    let mut touched = BTreeSet::new();
    for path in changed {
        let Ok(rest) = path.strip_prefix(dir) else {
            continue;
        };
        let mut parts = rest.components();
        if let Some(Component::Normal(folder)) = parts.next()
            && feeds_build(parts.as_path())
            && let Some(name) = folder.to_str()
        {
            touched.insert(name.to_owned());
        }
    }
    touched
}

/// Live Rust experiment steps, in inventory order. A folder directly changed under the
/// experiments folder gets its build, test and budget steps, with no workspace trigger and no
/// sibling propagation (#4133). An experiment in `reached` ([`experiment_reach`]) gets its
/// build step alone (#6176). The inventory is read only when one of
/// the two applies.
fn pr_experiment_steps(
    runner: &mut dyn Runner,
    changed: &[PathBuf],
    inventory: Option<&[crate::experiments::Experiment]>,
    reached: Option<&BTreeMap<String, PathBuf>>,
) -> Result<Vec<Step>, String> {
    let touched = touched_experiment_folders(changed);
    let reached = reached.filter(|reached| !reached.is_empty());
    if touched.is_empty() && reached.is_none() {
        return Ok(Vec::new());
    }
    let entries;
    let inventory = if let Some(entries) = inventory {
        entries
    } else {
        entries = runner.experiment_inventory()?;
        &entries
    };
    let mut steps = Vec::new();
    let dir = Path::new(crate::experiments::dir());
    for entry in inventory.iter().filter(|entry| entry.live && !entry.python) {
        // A file in the experiment's own folder that its sources name is a build input too.
        let own = reached
            .and_then(|reached| reached.get(&entry.name))
            .is_some_and(|path| path.starts_with(dir.join(&entry.name)));
        if touched.contains(&entry.name) || own {
            steps.extend(experiment_step(&entry.name));
            steps.extend(experiment_test_steps(&entry.name));
        } else if reached.is_some_and(|reached| reached.contains_key(&entry.name)) {
            steps.extend(experiment_step(&entry.name));
        }
    }
    Ok(steps)
}

/// The experiments a changed file reaches outside their own folder and whose folder the diff
/// does not touch (#6176), each with the first such file in `changed` order. A PR gate takes
/// only the experiments a file reaches directly (`include!`, `include_str!`, `include_bytes!` or
/// `#[path]`); the batch (`batch`) adds those reached through cargo path dependencies, so a break
/// there fails the batch once instead of every PR (owner, Dec 18 2026). Empty when the manifest
/// plans no experiment step.
///
/// # Errors
///
/// Returns a message when the experiment files cannot be listed or read.
fn experiment_reach(
    runner: &mut dyn Runner,
    changed: &[PathBuf],
    batch: bool,
) -> Result<BTreeMap<String, PathBuf>, String> {
    if spec::name_of(Role::Experiments).is_none() || changed.is_empty() {
        return Ok(BTreeMap::new());
    }
    let touched = touched_experiment_folders(changed);
    let files = runner.experiment_files()?;
    let found =
        crate::experiments::reached(&files, changed, &mut |path: &str| runner.read_file(path))?;
    let mut reach: BTreeMap<String, PathBuf> = found.direct.into_iter().collect();
    if batch {
        for (name, input) in found.dependency {
            reach.entry(name).or_insert(input);
        }
    }
    reach.retain(|name, _| !touched.contains(name));
    Ok(reach)
}

/// Whether changed paths require the direct-architecture SIMD step.
///
/// # Errors
///
/// Returns a message when a changed Rust source cannot be read.
pub fn simd_changed(runner: &mut dyn Runner, changed: &[PathBuf]) -> Result<bool, String> {
    let Some(name) = spec::name_of(Role::Simd) else {
        return Ok(false);
    };
    let def = spec::require(name)?.def;
    let empty = BTreeSet::new();
    let scope = Scope::None;
    let graph = WorkspaceGraph { crates: Vec::new() };
    let ctx = Ctx {
        gate: Gate::Pr,
        scope: &scope,
        graph: &graph,
        changed,
        all: false,
        merge: false,
        light: false,
        base: "",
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
    triggered(def, &ctx, runner)
}

/// The SIMD step's two modes, `miri` (needs the nightly toolchain with Miri) and `native`.
fn simd_plans(
    def: &'static StepDef,
    ctx: &Ctx<'_>,
    runner: &mut dyn Runner,
) -> Result<Vec<Out>, String> {
    if !triggered(def, ctx, runner)? {
        let reason = def.skip.as_deref().unwrap_or("no change");
        return Ok(vec![Out::Plan(Plan {
            step: role_step(def, Vec::new(), None),
            kind: Kind::Skip(reason.to_owned()),
        })]);
    }
    let nightly_file = &config::active().paths.nightly;
    let nightly = required(runner, nightly_file)?.trim().to_owned();
    let ready = runner.simd_miri_ready(&nightly);
    Ok(["miri", "native"]
        .into_iter()
        .map(|mode| {
            let mut args = def.cmd.clone();
            args.push(mode.to_owned());
            let step = cmd_step(def, args, Some(mode.to_owned()));
            let kind = if mode == "miri" && !ready {
                nightly_absent(&nightly, true)
            } else if mode == "miri" && ctx.gate == Gate::Batch {
                Kind::Detached
            } else {
                Kind::Run
            };
            Out::Plan(Plan { step, kind })
        })
        .collect())
}

/// On a merge gate, the run of the heavy entries the change adds or changes and its report
/// (#13): the entries of the checked tree's heavy file that the merge base's lacks or declares
/// with another budget or reason, run once each with nextest's heavy profile, ignored tests
/// included and no retry, so a capped or failed first attempt cannot pass on a second. Nothing on
/// another tier, or when no entry changed.
///
/// # Errors
///
/// Returns a message when either heavy file cannot be read or parsed.
fn heavy_changed_steps(
    def: &'static StepDef,
    ctx: &Ctx<'_>,
    runner: &mut dyn Runner,
) -> Result<Vec<Step>, String> {
    if !ctx.merge {
        return Ok(Vec::new());
    }
    let file = &config::active().paths.heavy_tests;
    let Some(text) = runner.read_file(file)? else {
        return Ok(Vec::new());
    };
    let head = test_budget::parse_heavy(&text)?;
    if head.iter().all(|h| h.train) {
        return Ok(Vec::new());
    }
    let base = match runner
        .base_file(ctx.base, file)
        .map_err(|e| format!("{file} at the merge base: {e}"))?
    {
        Some(text) => test_budget::parse_heavy_base(&text)
            .map_err(|e| format!("{file} at the merge base: {e}"))?,
        None => Vec::new(),
    };
    let selected = test_budget::changed_heavy(&head, &base);
    let Some(filter) = test_budget::filter(&selected) else {
        return Ok(Vec::new());
    };
    let mut args = words(&[
        "nextest",
        "run",
        "--profile",
        test_budget::HEAVY_PROFILE,
        "--workspace",
    ]);
    if let Some(features) = scope_features(&Scope::All) {
        args.extend(["--features".to_owned(), features]);
    }
    args.extend(words(&[
        "--locked",
        "--no-fail-fast",
        "--retries",
        "0",
        "--run-ignored",
        "all",
        "--no-tests",
        "fail",
        "-E",
        &filter,
    ]));
    let mut steps = vec![role_step(def, args, None)];
    if let Some(report) = spec::name_of(Role::HeavyChangedReport) {
        steps.push(Step {
            name: report,
            args: selected.iter().map(test_budget::changed_arg).collect(),
            target: None,
            rustdocflags: false,
            program: None,
        });
    }
    Ok(steps)
}

/// The doctests over `selector`, the scoped packages. Under `[gate] doctests = "found"` only the
/// packages whose library may hold a doctest; with none, the step is skipped. A package whose
/// sources cannot be read keeps its doctests.
fn doctest_steps(
    def: &'static StepDef,
    ctx: &Ctx<'_>,
    runner: &mut dyn Runner,
    selector: Option<&[String]>,
) -> Vec<Out> {
    let step = |selector: &[String]| {
        role_step(
            def,
            scoped_args(&["test", "--doc"], selector, ctx.scope, &["--locked"]),
            None,
        )
    };
    let names = packages(ctx);
    if config::active().gate.doctests != Some(config::DoctestScope::Found) || names.is_empty() {
        return selector.map(|s| Out::Step(step(s))).into_iter().collect();
    }
    let mut excluded: Vec<&str> = ctx.clippy_only.to_vec();
    for name in names {
        let dir = ctx
            .graph
            .crates
            .iter()
            .find(|c| c.name == name)
            .map(|c| c.dir.as_str());
        if dir.is_some_and(|dir| !runner.may_hold_doctests(dir).unwrap_or(true)) {
            excluded.push(name);
        }
    }
    let kept = packages(ctx)
        .into_iter()
        .any(|name| !excluded.contains(&name));
    match selector_without(ctx.scope, &excluded).filter(|_| kept) {
        Some(selector) => vec![Out::Step(step(&selector))],
        None => vec![Out::Plan(Plan {
            step: role_step(def, Vec::new(), None),
            kind: Kind::Skip("no doctests in scope".to_owned()),
        })],
    }
}

/// Whether the diff has a Rust file: `base-red` is planned only then.
fn rust_changed(changed: &[PathBuf]) -> bool {
    changed
        .iter()
        .any(|p| p.extension().is_some_and(|e| e == "rs"))
}

/// Expands the manifest's steps for `ctx.gate`, in manifest order. Steps that build on one
/// another (the compile pair, the docs, the tests and their budget) are planned by the first
/// of them; the steps that need the batch runner (fuzz, Miri, ignored tests, the archive
/// checks, the heavy suite) come back as [`Out::Defer`] for the tier to expand in place.
pub(super) fn expand(ctx: &Ctx<'_>, runner: &mut dyn Runner) -> Result<Vec<Out>, String> {
    let config = config::active();
    let selector = selector_without(ctx.scope, ctx.clippy_only);
    let mut out: Vec<Out> = Vec::new();
    let mut readiness = BTreeMap::new();
    for def in config.steps.iter().filter(|def| def.in_tier(ctx.gate)) {
        if ctx.gate == Gate::Batch
            && def.unlisted
            && def
                .demand
                .as_ref()
                .is_some_and(|flag| !ctx.demands.contains(flag))
        {
            continue;
        }
        let items: Vec<Out> = if def.ignored.is_some() {
            vec![on_demand(def, ctx).unwrap_or(Out::Defer(def))]
        } else {
            match def.role {
                Some(Role::Lint) => vec![Out::Step(role_step(
                    def,
                    scoped_args(
                        &["clippy"],
                        &selector_for(ctx.scope),
                        ctx.scope,
                        &["--all-targets", "--locked", "--", "-D", "warnings"],
                    ),
                    None,
                ))],
                Some(Role::FeatureMatrix) => matrix_steps(def, ctx),
                Some(Role::ReleaseCheck) => vec![Out::Step(role_step(
                    def,
                    scoped_args(
                        &["check", "--release"],
                        &selector_for(ctx.scope),
                        ctx.scope,
                        &["--lib", "--bins", "--tests", "--locked"],
                    ),
                    None,
                ))],
                Some(Role::BuildCompile) => {
                    let kept = per_crate_kept(ctx, runner);
                    selector
                        .iter()
                        .flat_map(|s| compile_steps(def, ctx, s, kept.as_ref()))
                        .collect()
                }
                Some(Role::Doc) => selector
                    .iter()
                    .flat_map(|s| doc_steps(def, ctx, s))
                    .map(Out::Step)
                    .collect(),
                Some(Role::Tests) => test_steps(def, ctx).into_iter().map(Out::Step).collect(),
                Some(Role::Doctests) => doctest_steps(def, ctx, runner, selector.as_deref()),
                Some(Role::CompanionTests) => {
                    // It runs beside the main suite, so only when that suite is planned outside
                    // scope none, which holds the chain (#5840).
                    if test_steps_would_plan(ctx) && *ctx.scope != Scope::None {
                        expand_cmd(def, ctx, runner)?.into_iter().collect()
                    } else {
                        Vec::new()
                    }
                }
                Some(Role::Experiments) if ctx.gate == Gate::Pr => {
                    pr_experiment_steps(runner, ctx.changed, ctx.inventory, ctx.reached)?
                        .into_iter()
                        .map(Out::Step)
                        .collect()
                }
                Some(Role::BaseRed) => {
                    if ctx.base_red && rust_changed(ctx.changed) {
                        let test = out.iter().find_map(|o| match o {
                            Out::Step(s) if spec::is(s.name, Role::Tests) => {
                                Some(s.args.as_slice())
                            }
                            Out::Step(_) | Out::Plan(_) | Out::Defer(_) => None,
                        });
                        vec![Out::Step(super::base_red::step(ctx.base, test))]
                    } else {
                        Vec::new()
                    }
                }
                // The batch takes the SIMD plans of the train plan it holds (#5765), so the
                // readiness probe runs once.
                Some(Role::Simd) if ctx.gate == Gate::Batch && def.in_tier(Gate::Pr) => {
                    vec![Out::Defer(def)]
                }
                Some(Role::Simd) => simd_plans(def, ctx, runner)?,
                Some(Role::HeavyChanged) => heavy_changed_steps(def, ctx, runner)?
                    .into_iter()
                    .map(Out::Step)
                    .collect(),
                // The report is planned with the run it reports on, and the parity step by
                // `check pr` on a pin-only diff ([`super::parity`]).
                Some(Role::HeavyChangedReport | Role::XtaskParity) => Vec::new(),
                Some(Role::Advisories) => {
                    if triggered(def, ctx, runner)? {
                        vec![Out::Step(role_step(def, Vec::new(), None))]
                    } else {
                        Vec::new()
                    }
                }
                Some(Role::DiffCheck) => {
                    vec![Out::Step(role_step(def, vec![ctx.base.to_owned()], None))]
                }
                Some(
                    Role::CommandTable
                    | Role::DocLinks
                    | Role::HeavyReport
                    | Role::TestBudget
                    | Role::TestCompile
                    | Role::DocDefault
                    | Role::TestDoc
                    | Role::ProductBuild
                    | Role::ExperimentsTest
                    | Role::ExperimentsTestBudget
                    | Role::NamedTests
                    | Role::NamedReport,
                ) if def.cmd.is_empty() => {
                    if matches!(
                        def.role,
                        Some(Role::CommandTable | Role::DocLinks | Role::HeavyReport)
                    ) {
                        vec![Out::Step(role_step(def, Vec::new(), None))]
                    } else {
                        // Planned with the step it belongs to.
                        Vec::new()
                    }
                }
                Some(
                    Role::Experiments
                    | Role::ExperimentsArchive
                    | Role::Fuzz
                    | Role::FuzzAll
                    | Role::Miri
                    | Role::HeavyTests
                    | Role::IgnoredPrebuild,
                ) => vec![on_demand(def, ctx).unwrap_or(Out::Defer(def))],
                Some(Role::Run) if let Some(reason) = not_ready(def, runner, &mut readiness)? => {
                    vec![Out::Plan(Plan {
                        step: role_step(def, Vec::new(), None),
                        kind: Kind::Skip(reason),
                    })]
                }
                // The release build of a run that cannot run here is not planned either.
                // The full tier runs the inventory tests unless their package is in scope, when
                // its own suite runs them.
                Some(Role::InventoryTests) => {
                    let package = def
                        .cmd
                        .windows(2)
                        .find(|w| w.first().is_some_and(|f| f == "-p"))
                        .and_then(|w| w.get(1));
                    if ctx.gate == Gate::Pr
                        && !ctx.light
                        && package.is_some_and(|p| !in_scope(ctx.scope, p))
                    {
                        expand_cmd(def, ctx, runner)?.into_iter().collect()
                    } else {
                        Vec::new()
                    }
                }
                Some(Role::RunPrebuild)
                    if config
                        .steps
                        .iter()
                        .filter(|run| run.after.as_ref() == Some(&def.name))
                        .map(|run| not_ready(run, runner, &mut readiness))
                        .collect::<Result<Vec<_>, String>>()?
                        .iter()
                        .any(Option::is_some) =>
                {
                    Vec::new()
                }
                Some(
                    Role::Notices
                    | Role::Run
                    | Role::RunPrebuild
                    | Role::CommandTable
                    | Role::DocLinks
                    | Role::HeavyReport
                    | Role::TestBudget
                    | Role::TestCompile
                    | Role::DocDefault
                    | Role::TestDoc
                    | Role::ProductBuild
                    | Role::ExperimentsTest
                    | Role::ExperimentsTestBudget
                    | Role::NamedTests
                    | Role::NamedReport,
                )
                | None => expand_cmd(def, ctx, runner)?.into_iter().collect(),
            }
        };
        out.extend(items);
    }
    Ok(out)
}

/// Why the run `def` cannot run on this host, from its readiness query, asked once per step
/// and kept in `cache`; `None` when it has no query or runs.
fn not_ready(
    def: &StepDef,
    runner: &mut dyn Runner,
    cache: &mut BTreeMap<String, Option<String>>,
) -> Result<Option<String>, String> {
    let Some(query) = &def.readiness else {
        return Ok(None);
    };
    if let Some(reason) = cache.get(&def.name) {
        return Ok(reason.clone());
    }
    let file = runner.read_file(&query.file)?;
    let reason = runner.readiness(query, file.as_deref())?;
    cache.insert(def.name.clone(), reason.clone());
    Ok(reason)
}

/// Whether [`test_steps`] plans a suite for `ctx`.
fn test_steps_would_plan(ctx: &Ctx<'_>) -> bool {
    spec::name_of(Role::Tests).is_some_and(|name| {
        spec::require(name)
            .is_ok_and(|spec| spec.def.in_tier(ctx.gate) && !test_steps(spec.def, ctx).is_empty())
    })
}

/// One `clippy -p <package> --lib` step per isolated feature set, when the package is in scope.
fn matrix_steps(def: &'static StepDef, ctx: &Ctx<'_>) -> Vec<Out> {
    let config = config::active();
    let Some(package) = def.matrix.as_deref() else {
        return Vec::new();
    };
    let Some(matrix) = config.feature_matrix.get(package) else {
        return Vec::new();
    };
    if !in_scope(ctx.scope, package) {
        return Vec::new();
    }
    matrix
        .sets
        .iter()
        .zip(config.matrix_names(def))
        .map(|(set, name)| {
            let mut args = words(&[
                "clippy",
                "--locked",
                "-p",
                package,
                "--lib",
                "--no-default-features",
            ]);
            if let Some(features) = &set.features {
                args.extend(["--features".to_owned(), features.clone()]);
            }
            args.extend(words(&["--", "-D", "warnings"]));
            Out::Step(Step {
                name,
                args,
                target: None,
                rustdocflags: false,
                program: None,
            })
        })
        .collect()
}

/// The product build the end-to-end tests run, staged once before the first suite that reads it.
pub(super) fn product_build() -> Option<Step> {
    let config = config::active();
    let product = config.product.as_ref()?;
    let name = spec::name_of(Role::ProductBuild)?;
    Some(Step {
        name,
        args: vec![
            "build".to_owned(),
            "--locked".to_owned(),
            "-p".to_owned(),
            product.package.clone(),
            "--bin".to_owned(),
            product.bin.clone(),
            "--message-format=json-render-diagnostics".to_owned(),
        ],
        target: None,
        rustdocflags: false,
        program: None,
    })
}

/// The skip line of an on-demand batch step whose flag was not given.
fn on_demand(def: &'static StepDef, ctx: &Ctx<'_>) -> Option<Out> {
    let flag = def.demand.as_ref()?;
    (ctx.gate == Gate::Batch && !ctx.demands.contains(flag)).then(|| {
        Out::Plan(Plan {
            step: role_step(def, Vec::new(), None),
            kind: Kind::Skip(format!("on demand (--{flag})")),
        })
    })
}

/// The changed paths since `base` and the scope they select, printing the widened-scope notice
/// when the docs-reader scan fails. A caller that runs `--all` skips it.
///
/// # Errors
///
/// Returns a message when the runner cannot list changes or read the docs readers, or the
/// notice cannot be written.
fn diff_scope(
    base: &str,
    runner: &mut dyn Runner,
    graph: &WorkspaceGraph,
    out: &mut dyn Write,
) -> Result<(Vec<PathBuf>, Scope), String> {
    diff_scope_readers(base, runner, graph, out).map(|scoped| (scoped.changed, scoped.scope))
}

/// What [`diff_scope_readers`] found: the changed paths, their scope, the docs-reader table it
/// scanned (when it scanned one) and the root Cargo inputs it read.
struct DiffScope {
    changed: Vec<PathBuf>,
    scope: Scope,
    readers: Option<DocReaders>,
    cargo: CargoInputs,
}

/// The root `Cargo.toml` and `Cargo.lock` at the merge base with `base` and in the working tree.
fn read_cargo_inputs(base: &str, runner: &mut dyn Runner) -> Result<CargoInputs, String> {
    let mut read = |file: &str| -> Result<BaseHead, String> {
        Ok(BaseHead {
            base: runner.base_file(base, file)?,
            head: runner.read_file(file)?,
        })
    };
    Ok(CargoInputs::Read {
        manifest: read(MANIFEST)?,
        lock: read(LOCK)?,
    })
}

/// [`diff_scope`] plus the docs-reader table it scanned, when it scanned one, and the root Cargo
/// inputs, read once when the diff changes `Cargo.toml` or `Cargo.lock`. A read error prints
/// the widening notice and leaves them [`CargoInputs::Unread`], which selects the whole workspace.
/// When a root Cargo input changed, it prints the `cargo scope:` line.
fn diff_scope_readers(
    base: &str,
    runner: &mut dyn Runner,
    graph: &WorkspaceGraph,
    out: &mut dyn Write,
) -> Result<DiffScope, String> {
    let changed = runner.changed(base)?;
    scope_from_paths(base, changed, runner, graph, out)
}

/// [`diff_scope_readers`] on paths the caller already listed.
fn scope_from_paths(
    base: &str,
    changed: Vec<PathBuf>,
    runner: &mut dyn Runner,
    graph: &WorkspaceGraph,
    out: &mut dyn Write,
) -> Result<DiffScope, String> {
    let cargo = if changed.iter().any(|p| is_cargo_input(p)) {
        match read_cargo_inputs(base, runner) {
            Ok(inputs) => inputs,
            Err(why) => {
                writeln!(out, "cargo input read failed ({why}); scope widened to all")
                    .map_err(|e| e.to_string())?;
                CargoInputs::Unread
            }
        }
    } else {
        CargoInputs::Unread
    };
    if let Some(line) = cargo_scope_line(&changed, &cargo, graph) {
        writeln!(out, "{line}").map_err(|e| e.to_string())?;
    }
    // A test target another crate names (a `#[path]` module) selects that crate too.
    let read = |p: &PathBuf| {
        !p.starts_with("crates") || graph.crates.iter().any(|c| is_test_target(p, &c.dir))
    };
    let readers = if changed.iter().any(read) {
        match runner.doc_readers(graph) {
            Ok(readers) => Some(readers),
            Err(why) => {
                writeln!(out, "reader scan failed ({why}); scope widened to all")
                    .map_err(|e| e.to_string())?;
                None
            }
        }
    } else {
        Some(DocReaders::default())
    };
    // A bare marker entry (a path built at run time) could name any page, so it would put every
    // docs change in the full tier; only a path a crate names counts here.
    let readers = readers.map(|r| r.without_dynamic());
    let scope = readers
        .as_ref()
        .map_or(Scope::All, |r| scope_for(&changed, graph, r, &cargo));
    Ok(DiffScope {
        changed,
        scope,
        readers,
        cargo,
    })
}

/// Usage text printed with every `precheck` argument error.
pub const PRECHECK_USAGE: &str = "usage: cargo xtask precheck [--base <ref>]";

/// `cargo xtask precheck [--base <ref>]`: the quick half of `check pr`, the manifest's
/// `precheck` steps for the same diff, run one after another, stopping at the first failure: the
/// steps beside the chain first (fmt, hygiene, the generated pages and the fast path-triggered
/// steps under the same path rule), then the lint steps. It never builds docs or runs tests, so
/// an author can iterate before the full gate. Prints `scope: <label>` and one
/// `step <name>: ok` line per passed step as each finishes, then `precheck failed: <step>` for
/// the first failing step, or `precheck failed: <step>: <error>` when the runner itself errors
/// (a missing tool, say). Returns true when every step passed.
///
/// # Errors
///
/// Returns [`PRECHECK_USAGE`] for a bad argument, or a message when the runner cannot list
/// changes or read the graph, or the output cannot be written.
pub fn run_precheck(
    args: &[String],
    runner: &mut dyn Runner,
    out: &mut dyn Write,
) -> Result<bool, String> {
    let mut base = config::active().repo.main.clone();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--base" => base.clone_from(iter.next().ok_or(PRECHECK_USAGE)?),
            _ => return Err(PRECHECK_USAGE.to_owned()),
        }
    }
    let graph = runner.graph()?;
    let (changed, scope) = diff_scope(&base, runner, &graph, out)?;
    let label = match &scope {
        Scope::None => "none".to_owned(),
        Scope::All => "all".to_owned(),
        Scope::Crates(names) => names.join(","),
    };
    writeln!(out, "scope: {label}").map_err(|e| e.to_string())?;
    let empty = BTreeSet::new();
    let ctx = Ctx {
        gate: Gate::Precheck,
        scope: &scope,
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
        demands: &empty,
        seeds: 0,
        inventory: None,
        reached: None,
    };
    let (beside, chain): (Vec<Step>, Vec<Step>) = expand(&ctx, runner)?
        .into_iter()
        .filter_map(|item| match item {
            Out::Step(step) => Some(step),
            Out::Plan(_) | Out::Defer(_) => None,
        })
        .partition(|step| spec::lookup(step.name).is_some_and(|s| s.lane == spec::Lane::Detached));
    let lint_skipped = matches!(scope, Scope::None);
    let mut plan = beside;
    if lint_skipped {
        for step in &chain {
            run_log::step(&step_label(step), Verdict::Skipped, None, None);
        }
    } else {
        plan.extend(chain);
    }
    let mut steps = plan.iter();
    while let Some(step) = steps.next() {
        let started = Instant::now();
        let label = step_label(step);
        let failure = match runner.run(step) {
            Ok(true) => None,
            Ok(false) => Some(None),
            Err(why) => Some(Some(why)),
        };
        let seconds = started.elapsed().as_secs_f64();
        if let Some(why) = failure {
            run_log::step(&label, Verdict::Fail, Some(seconds), why.as_deref());
            for rest in steps {
                run_log::step(&step_label(rest), Verdict::NotRun, None, None);
            }
            let failed = precheck_name(step);
            match why {
                Some(why) => writeln!(out, "precheck failed: {failed}: {why}"),
                None => writeln!(out, "precheck failed: {failed}"),
            }
            .map_err(|e| e.to_string())?;
            return Ok(false);
        }
        run_log::step(&label, Verdict::Ok, Some(seconds), None);
        writeln!(out, "step {label}: ok ({seconds:.1}s)").map_err(|e| e.to_string())?;
    }
    if lint_skipped {
        let lint = spec::name_of(Role::Lint).unwrap_or("lint");
        writeln!(out, "{lint}: skipped (scope none)").map_err(|e| e.to_string())?;
    }
    Ok(true)
}

/// The `precheck failed:` name of a failed step: the tool of a program step that names one, the
/// lint step for its feature matrix, else the step.
fn precheck_name(step: &Step) -> &str {
    if spec::is_matrix(step.name) {
        return spec::name_of(Role::Lint).unwrap_or(step.name);
    }
    match (&step.program, &step.target) {
        (Some(_), Some(target)) => target,
        _ => step.name,
    }
}

/// Whether the diff requires every scoped train-only crate to run in full. A root config path,
/// a narrowed root Cargo input included, keeps train-only crates clippy-only.
fn full_train(
    changed: &[PathBuf],
    graph: &WorkspaceGraph,
    readers: Option<&DocReaders>,
    cargo: &CargoInputs,
) -> bool {
    let Some(readers) = readers else { return true };
    let paths = &config::active().paths;
    let heavy = Path::new(&paths.heavy_tests);
    changed.iter().any(|p| {
        p == heavy
            || config::any_match(&paths.full_train, p)
            // Check paths individually: a root config must not mask a later unknown path.
            || (!is_root_config(p)
                && scope_for(std::slice::from_ref(p), graph, readers, cargo) == Scope::All)
    })
}

/// Runs the gate for the arguments after `check pr`, printing the scope and one line per step.
/// Returns true when every step passed. `--rules`, `--only`, `--except` and `--from`
/// produce a partial gate result.
///
/// # Errors
///
/// Returns the usage text for a bad argument or a step name no planned step matches, or a
/// message when the runner cannot list changes or the graph, or the output cannot be written.
pub fn run_check(
    args: &[String],
    runner: &mut dyn Runner,
    out: &mut dyn Write,
) -> Result<bool, String> {
    let mut base: Option<String> = None;
    let mut all = false;
    let mut train = false;
    let mut no_fail_fast = false;
    let mut base_red = false;
    let mut rules = false;
    let mut plan_only = false;
    let mut selection = Selection::Every;
    let mut tests_touched = false;
    let mut named: Vec<String> = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--no-test-cache" => {}
            super::plan_only::FLAG => plan_only = true,
            "--tests" => {
                tests_touched = match iter.next().map(String::as_str) {
                    Some("touched") => true,
                    Some("scope") => false,
                    _ => return Err(format!("--tests takes touched or scope\n{USAGE}")),
                };
            }
            "--test-name" => {
                let name = iter.next().ok_or(USAGE)?;
                narrow::parse_test_name(name).map_err(|e| format!("{e}\n{USAGE}"))?;
                if !named.contains(name) {
                    named.push(name.clone());
                }
            }
            "--all" => all = true,
            "--train" => train = true,
            "--no-fail-fast" => no_fail_fast = true,
            "--base-red" => base_red = true,
            "--rules" => rules = true,
            "--base" => base = Some(iter.next().ok_or(USAGE)?.clone()),
            "--only" => selection.add_only(iter.next().ok_or(USAGE)?)?,
            "--except" => selection.add_except(iter.next().ok_or(USAGE)?)?,
            "--from" => selection.set_from(iter.next().ok_or(USAGE)?)?,
            _ => return Err(USAGE.to_owned()),
        }
    }
    if rules && (base_red || selection != Selection::Every) {
        return Err(format!(
            "--rules cannot be combined with --only, --except, --from or --base-red\n{USAGE}"
        ));
    }
    let options = PrOptions {
        base,
        all,
        train,
        no_fail_fast,
        base_red,
        rules,
        plan_only,
        selection: &selection,
        tests_touched,
        named: &named,
    };
    // The plan alone goes out as JSON lines: the planner's own lines go nowhere.
    let mut quiet = std::io::sink();
    let planner_out: &mut dyn Write = if plan_only { &mut quiet } else { out };
    let (plans, tier, deferred) = match plan_pr(options, runner, planner_out)? {
        PrPlan::Ruled(green) => return Ok(green),
        PrPlan::RulesPlan(plans) => {
            super::plan_only::write(&plans, &[], "rules", out)?;
            return Ok(true);
        }
        PrPlan::Plans(planned) => {
            let tier = if planned.light { "pr:light" } else { "pr:full" };
            (planned.plans, tier, planned.deferred)
        }
    };
    let (mut plans, mut partial) = selection.apply(plans)?;
    if insert_product_build(&mut plans)
        && let Some(partial) = &mut partial
    {
        partial.total += 1;
    }
    if plan_only {
        // A deferred step the selection would leave out anyway is not listed.
        let deferred: Vec<Step> = deferred
            .into_iter()
            .filter(|step| selection.lists_deferred(&step_label(step)))
            .collect();
        super::plan_only::write(&plans, &deferred, tier, out)?;
        // The planned steps as `pr-step:` and `pr-identity:` lines, the form a batch run prints.
        let full = super::plan_batch::plan_steps(&plans);
        for (state, label) in &full {
            writeln!(out, "pr-step: {state} {label}").map_err(|e| e.to_string())?;
        }
        let identities = super::plan_batch::identity_lines(
            "pr-identity",
            &plans,
            &full,
            &super::plan_batch::Originals::new(),
        )?;
        for line in identities {
            writeln!(out, "{line}").map_err(|e| e.to_string())?;
        }
        return Ok(true);
    }
    for note in partial.iter().flat_map(|p| &p.notes) {
        writeln!(out, "{note}").map_err(|e| e.to_string())?;
    }
    let cache = if partial.is_none() && !train && !base_red && !rules {
        super::test_cache::Session::open(runner, args, &plans, None)
    } else {
        None
    };
    let green = super::drive::drive_cached(
        plans,
        partial.as_ref(),
        Progress::Quiet,
        runner,
        out,
        cache.as_ref(),
    )?;
    if let Some(session) = cache {
        session.finish(green, true);
    }
    Ok(green)
}

/// The `check pr` arguments the planner reads.
#[expect(
    clippy::struct_excessive_bools,
    reason = "one field per `check pr` flag the planner reads"
)]
pub(super) struct PrOptions<'a> {
    pub(super) base: Option<String>,
    pub(super) all: bool,
    pub(super) train: bool,
    pub(super) no_fail_fast: bool,
    pub(super) base_red: bool,
    pub(super) rules: bool,
    /// `--plan-only`: a `--rules` plan comes back as [`PrPlan::RulesPlan`] instead of running.
    pub(super) plan_only: bool,
    /// The step selection, so a deferred step it names is still planned.
    pub(super) selection: &'a Selection,
    /// `--tests touched`.
    pub(super) tests_touched: bool,
    /// The `--test-name` tests.
    pub(super) named: &'a [String],
}

/// What [`plan_pr`] gives: the result of a `--rules` run, which drives its own static plan, or
/// the classified and validated plan before any step selection.
pub(super) enum PrPlan {
    Ruled(bool),
    /// The `--rules` plan of a `--plan-only` run, which nothing drives.
    RulesPlan(Vec<Plan>),
    Plans(PlannedPr),
}

/// The train plan with the coverage inputs from the same scan that produced it.
pub(super) struct PlannedPr {
    pub(super) plans: Vec<Plan>,
    graph: WorkspaceGraph,
    base: String,
    held_code: bool,
    /// Whether the planner chose the light tier.
    light: bool,
    /// The steps a plain `check pr` left to `check batch`, which `--plan-only` lists.
    deferred: Vec<Step>,
}

/// The `check pr` planner, shared by [`run_check`] and the merge train's batch remainder
/// ([`run_batch_remainder`], #6063): the scope, tier and every planned step, classified and
/// validated, printing the scope, tier and train lines.
///
/// # Errors
///
/// Returns a message when the runner cannot list changes, the graph or a pin file, or a step
/// is absent from the catalog.
pub(super) fn plan_pr(
    options: PrOptions<'_>,
    runner: &mut dyn Runner,
    out: &mut dyn Write,
) -> Result<PrPlan, String> {
    let PrOptions {
        base,
        all,
        train,
        no_fail_fast,
        base_red,
        rules,
        plan_only,
        selection,
        tests_touched,
        named,
    } = options;
    // The merge train (`--train --base <rev>`) and `--all` skip `base-red` so a gate that
    // blocks a merge never waits on it; a lane's `check pr --train` has no `--base` and keeps it (#3899).
    let merge_gate = train && base.is_some();
    let skip_base_red = all || merge_gate;
    let base = base.unwrap_or_else(|| config::active().repo.main.clone());
    let graph = runner.graph()?;
    let mut diff = if all {
        DiffScope {
            changed: Vec::new(),
            scope: Scope::All,
            readers: None,
            cargo: CargoInputs::Unread,
        }
    } else {
        diff_scope_readers(&base, runner, &graph, out)?
    };
    // A diff that changes only the xtask pin selects no crate: the new build plans the
    // clean-tree steps and its parity step checks its plans.
    let pin_only = !all && super::parity::pin_only(&diff.changed);
    if pin_only {
        diff.scope = Scope::None;
    }
    let mode = PrMode {
        all,
        pin_only,
        train,
        merge: merge_gate,
        no_fail_fast,
        base_red: base_red && !skip_base_red,
        rules,
        selection,
        tests_touched,
        named,
    };
    let classified = classified_plan(&base, mode, diff, &graph, runner, None, out)?;
    if let Some(partial) = classified.partial {
        if plan_only {
            return Ok(PrPlan::RulesPlan(classified.plans));
        }
        return drive_selected(
            classified.plans,
            Some(&partial),
            Progress::Quiet,
            runner,
            out,
        )
        .map(PrPlan::Ruled);
    }
    Ok(PrPlan::Plans(PlannedPr {
        plans: classified.plans,
        graph,
        base,
        held_code: classified.held_code,
        light: classified.light,
        deferred: classified.deferred,
    }))
}

/// The `check pr` flags the classified plan reads.
#[derive(Clone, Copy)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "one field per `check pr` flag the planner reads"
)]
struct PrMode<'a> {
    all: bool,
    /// The diff changes only the xtask pin ([`super::parity::pin_only`]).
    pin_only: bool,
    train: bool,
    /// An explicit-base merge train (`--train --base <rev>`): `with_merge` steps always run.
    merge: bool,
    no_fail_fast: bool,
    base_red: bool,
    rules: bool,
    selection: &'a Selection,
    tests_touched: bool,
    named: &'a [String],
}

/// What the batch already read, so its train plan reads neither again.
struct BatchInputs<'a> {
    inventory: &'a [crate::experiments::Experiment],
}

/// The explicit-base merge train (`check pr --train --base <base>`) on the batch's already
/// resolved diff, before any selection (#5765). The batch stages the product build once for
/// every reader after it combines the two plans.
///
/// # Errors
///
/// Returns the planner's errors.
pub(super) fn batch_train_plan(
    base: &str,
    changed: Vec<PathBuf>,
    graph: &WorkspaceGraph,
    runner: &mut dyn Runner,
    inventory: &[crate::experiments::Experiment],
) -> Result<Vec<Plan>, String> {
    let mut out = std::io::sink();
    let diff = scope_from_paths(base, changed, runner, graph, &mut out)?;
    let mode = PrMode {
        all: false,
        pin_only: false,
        train: true,
        // The batch is no merge: its own `deny` covers advisories and the heavy tier is the
        // heavy run's, so no `with_merge` step joins its union.
        merge: false,
        no_fail_fast: false,
        base_red: false,
        rules: false,
        selection: &Selection::Every,
        tests_touched: false,
        named: &[],
    };
    let inputs = BatchInputs { inventory };
    let classified = classified_plan(base, mode, diff, graph, runner, Some(&inputs), &mut out)?;
    Ok(classified.plans)
}

/// The classified plan before any selection, with the fact the merge train's coverage reads.
/// A `--rules` plan carries the partial record its run prints.
struct ClassifiedPlan {
    plans: Vec<Plan>,
    partial: Option<select::Partial>,
    held_code: bool,
    /// Whether the planner chose the light tier.
    light: bool,
    /// The steps a plain `check pr` left to `check batch`, in plan order.
    deferred: Vec<Step>,
}

fn classified_plan(
    base: &str,
    mode: PrMode<'_>,
    diff: DiffScope,
    graph: &WorkspaceGraph,
    runner: &mut dyn Runner,
    batch: Option<&BatchInputs<'_>>,
    out: &mut dyn Write,
) -> Result<ClassifiedPlan, String> {
    let PrMode {
        all,
        pin_only,
        train,
        merge: merge_gate,
        no_fail_fast,
        base_red,
        rules,
        selection,
        tests_touched,
        named,
    } = mode;
    let DiffScope {
        changed,
        scope,
        readers,
        cargo,
    } = diff;
    let direct = readers
        .as_ref()
        .map(|readers| direct_crates(&changed, graph, readers, &cargo));
    let include_train = train || all || full_train(&changed, graph, readers.as_ref(), &cargo);
    let clippy_only: Vec<&str> = graph
        .crates
        .iter()
        .filter(|c| {
            c.train_only
                && !include_train
                && !changed.iter().any(|p| p.starts_with(&c.dir))
                && in_scope(&scope, &c.name)
        })
        .map(|c| c.name.as_str())
        .collect();
    let label_for = |name: &str| {
        if clippy_only.contains(&name) {
            format!("{name}(clippy)")
        } else {
            name.to_owned()
        }
    };
    let mut label = match &scope {
        Scope::None => "none".to_owned(),
        Scope::All if clippy_only.is_empty() => "all".to_owned(),
        Scope::All => format!(
            "all; {}",
            clippy_only
                .iter()
                .map(|n| label_for(n))
                .collect::<Vec<_>>()
                .join(",")
        ),
        Scope::Crates(names) => names
            .iter()
            .map(|n| label_for(n))
            .collect::<Vec<_>>()
            .join(","),
    };
    let pr_train = pr_tested_train_packages(&clippy_only);
    if selector_without(&scope, &without(&clippy_only, &pr_train)).is_none() {
        label.push_str("; no test step");
    }
    writeln!(out, "scope: {label}").map_err(|e| e.to_string())?;
    for name in pr_train.into_iter().filter(|_| !rules) {
        let detail = match train_deferred_filter(&[name]) {
            Some(filter) => {
                let count = config::active()
                    .train_deferred
                    .iter()
                    .filter(|entry| binary_package(&entry.binary) == name)
                    .count();
                format!("deferring {count} over-budget tests: not ({filter})")
            }
            None => "0 deferred tests".to_owned(),
        };
        writeln!(
            out,
            "train pr tests: {name} runs non-heavy tests (in scope via dependency/reader graph; {detail})"
        )
        .map_err(|e| e.to_string())?;
    }
    let choice = if all {
        TierChoice {
            tier: Tier::Full,
            reason: "--all".to_owned(),
        }
    } else if pin_only {
        TierChoice {
            tier: Tier::Light,
            reason: format!(
                "xtask pin only: {}",
                changed
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    } else {
        match readers.as_ref() {
            Some(readers) => tier_for(&changed, graph, readers, &cargo),
            // The scan failed and the scope widened to all; the tier must say so.
            None => TierChoice {
                tier: Tier::Full,
                reason: "reader scan failed".to_owned(),
            },
        }
    };
    writeln!(
        out,
        "tier: {} ({})",
        if choice.tier == Tier::Light {
            "light"
        } else {
            "full"
        },
        choice.reason
    )
    .map_err(|e| e.to_string())?;
    let heavy_file = &config::active().paths.heavy_tests;
    let heavy = match runner.read_file(heavy_file)? {
        Some(text) => test_budget::parse_heavy(&text)?,
        None => Vec::new(),
    };
    test_budget::validate_train_rows(&heavy, graph)?;
    let excluded = test_budget::excluded(&heavy, include_train);
    let all_changed;
    let actual_changed = if all {
        all_changed = runner.changed(base)?;
        &all_changed
    } else {
        &changed
    };
    // `--rules` plans no experiment step, so it reads no experiment file.
    let reached = if rules {
        BTreeMap::new()
    } else {
        experiment_reach(runner, actual_changed, batch.is_some())?
    };
    let empty = BTreeSet::new();
    let ctx = Ctx {
        gate: if rules { Gate::Rules } else { Gate::Pr },
        scope: &scope,
        graph,
        changed: actual_changed,
        all,
        merge: merge_gate,
        light: rules || choice.tier == Tier::Light,
        base,
        heavy: Some(&excluded),
        retry: train,
        no_fail_fast,
        clippy_only: &clippy_only,
        direct: direct.as_ref(),
        base_red,
        demands: &empty,
        seeds: 0,
        inventory: batch.map(|b| b.inventory),
        reached: Some(&reached),
    };
    let expanded = expand(&ctx, runner)?;
    if rules {
        let mut steps = Vec::new();
        for item in expanded {
            if let Out::Step(step) = item {
                steps.push(step);
            }
        }
        let (steps, partial) = select::rules(steps)?;
        let plans = classify_pr_steps(steps.into_iter().map(Out::Step).collect(), &scope, runner)?;
        return Ok(ClassifiedPlan {
            plans,
            partial: Some(partial),
            held_code: false,
            light: choice.tier == Tier::Light,
            deferred: Vec::new(),
        });
    }
    let mut expanded = expanded;
    let deferred = defer_to_batch(&mut expanded, &changed, &scope, train || all, selection);
    for step in &deferred {
        writeln!(out, "deferred to batch: {}", step_label(step)).map_err(|e| e.to_string())?;
    }
    let line = if !tests_touched {
        "tests: scope".to_owned()
    } else if train || all {
        "tests: scope (--train and --all ignore --tests touched)".to_owned()
    } else {
        let diff = narrow::Diff {
            changed: &changed,
            graph,
            scope: &scope,
            readers: readers.as_ref(),
            cargo: &cargo,
        };
        let pr_train = pr_tested_train_packages(&clippy_only);
        narrow_tests(&mut expanded, runner, &diff, &excluded, &pr_train, base)
    };
    writeln!(out, "{line}").map_err(|e| e.to_string())?;
    for item in &expanded {
        if let Out::Step(step) = item
            && spec::is(step.name, Role::Experiments)
            && let Some(name) = &step.target
            && let Some(input) = reached.get(name)
        {
            writeln!(out, "experiment reach: {name} ({})", input.display())
                .map_err(|e| e.to_string())?;
        }
    }
    if pin_only
        && let Some(def) = spec::name_of(Role::XtaskParity)
            .and_then(spec::lookup)
            .map(|spec| spec.def)
            .filter(|def| def.in_tier(Gate::Pr))
    {
        expanded.push(super::parity::planned(def));
    }
    if !named.is_empty() {
        let at = expanded
            .iter()
            .position(|item| matches!(item, Out::Step(s) if spec::is(s.name, Role::TestBudget)))
            .map_or(expanded.len(), |i| i + 1);
        expanded.splice(at..at, narrow::named_steps(named)?.map(Out::Step));
    }
    // Each step's tool comes from its manifest entry, with no pin to read (#6163).
    let plans = classify_pr_steps(expanded, &scope, runner)?;
    validate_plans(&plans)?;
    let held_code = plans.iter().any(|p| matches!(p.kind, Kind::Held))
        && actual_changed
            .iter()
            .any(|path| crate::merge::code_path(&path.to_string_lossy()));
    Ok(ClassifiedPlan {
        plans,
        partial: None,
        held_code,
        light: choice.tier == Tier::Light,
        deferred,
    })
}

/// Leaves the manifest's `deferred` steps to `check batch` (#5840) and returns the steps it
/// left out, in plan order. Plain `check pr` defers them unless the diff touches a durability or format path;
/// `--train` and `--all` (`whole`) keep them. An `--only` or `--from` that names a deferred step
/// plans it as a full gate would, and `--from` then keeps every later one. A scope-none diff
/// holds the chain, so it defers nothing.
fn defer_to_batch(
    expanded: &mut Vec<Out>,
    changed: &[PathBuf],
    scope: &Scope,
    whole: bool,
    selection: &Selection,
) -> Vec<Step> {
    let durable = changed.iter().any(|p| narrow::durability_or_format(p));
    let defer = !(whole || durable || *scope == Scope::None);
    let step_of = |item: &Out| match item {
        Out::Step(step) | Out::Plan(Plan { step, .. }) => Some(step.clone()),
        Out::Defer(_) => None,
    };
    let deferrable = |step: &Step| spec::lookup(step.name).is_some_and(|s| s.def.deferred);
    let from_deferred = matches!(selection, Selection::From(_))
        && expanded
            .iter()
            .filter_map(step_of)
            .any(|step| deferrable(&step) && selection.picks(&step_label(&step)));
    let mut deferred = Vec::new();
    expanded.retain(|item| {
        let Some(step) = step_of(item) else {
            return true;
        };
        let kept =
            !defer || !deferrable(&step) || from_deferred || selection.picks(&step_label(&step));
        if !kept {
            deferred.push(step);
        }
        kept
    });
    deferred
}

/// `--tests touched` (#5840): replaces the test step with one over the modules `diff` touches,
/// points the test budget at the narrowed report and rebuilds `base-red` on the narrowed
/// selection, or keeps the test step. Returns the `tests:` line (and the `tests skipped:` line).
fn narrow_tests(
    expanded: &mut [Out],
    runner: &mut dyn Runner,
    diff: &narrow::Diff<'_>,
    heavy: &[test_budget::Heavy],
    pr_train: &[&str],
    base: &str,
) -> String {
    let Some(at) = expanded
        .iter()
        .position(|item| matches!(item, Out::Step(s) if spec::is(s.name, Role::Tests)))
    else {
        return "tests: scope (no test step)".to_owned();
    };
    let touched = match narrow::touched(runner, diff) {
        Tests::Scope(reason) => return format!("tests: scope ({reason})"),
        Tests::Touched(touched) => touched,
    };
    let Some(Out::Step(test)) = expanded.get_mut(at) else {
        return "tests: scope (no test step)".to_owned();
    };
    let no_fail_fast = test.args.iter().any(|a| a == "--no-fail-fast");
    test.args = touched_test_args(heavy, no_fail_fast, pr_train, &touched);
    let narrowed = test.args.clone();
    for item in expanded.iter_mut() {
        let Out::Step(step) = item else { continue };
        if spec::is(step.name, Role::TestBudget) {
            // A touched module may have no test, which must not fail the gate (#5840).
            step.args = vec![test_budget::TOUCHED.to_owned()];
        } else if spec::is(step.name, Role::BaseRed) {
            step.args = super::base_red::step(base, Some(&narrowed)).args;
        }
    }
    let selector = touched
        .packages
        .iter()
        .map(|name| format!("-p {name}"))
        .collect::<Vec<_>>()
        .join(" ");
    let skipped = if touched.skipped.is_empty() {
        "none".to_owned()
    } else {
        touched.skipped.join(", ")
    };
    format!(
        "tests: touched ({selector}; {})\ntests skipped: {skipped}",
        touched.filter
    )
}

/// The test step's arguments under `--tests touched`: nextest over the touched packages, the
/// heavy and train filter combined with `&` with the touched filter, and no failure when a
/// package selects no test.
fn touched_test_args(
    heavy: &[test_budget::Heavy],
    no_fail_fast: bool,
    pr_train: &[&str],
    touched: &narrow::Touched,
) -> Vec<String> {
    let mut args: Vec<String> = ["nextest", "run", "--profile", test_budget::PROFILE]
        .map(str::to_owned)
        .to_vec();
    for name in &touched.packages {
        args.extend(["-p".to_owned(), name.clone()]);
    }
    if let Some(features) = scope_features(&Scope::Crates(touched.packages.clone())) {
        args.extend(["--features".to_owned(), features]);
    }
    args.push("--locked".to_owned());
    if no_fail_fast {
        args.push("--no-fail-fast".to_owned());
    }
    let filter = match pr_test_filter(heavy, pr_train) {
        Some(existing) => format!("({existing}) & ({})", touched.filter),
        None => touched.filter.clone(),
    };
    args.extend([
        "--no-tests".to_owned(),
        "warn".to_owned(),
        "-E".to_owned(),
        filter,
    ]);
    args
}

/// Inserts the product prebuild before the first running step that reads it. True when it did.
pub(super) fn insert_product_build(plans: &mut Vec<Plan>) -> bool {
    let Some(index) = plans.iter().position(|plan| {
        matches!(plan.kind, Kind::Run | Kind::Beside)
            && super::runner::reads_test_dev_node(&plan.step)
    }) else {
        return false;
    };
    let Some(step) = product_build() else {
        return false;
    };
    plans.insert(
        index,
        Plan {
            step,
            kind: Kind::Run,
        },
    );
    true
}

/// The last line of a batch remainder run that had no step left to run (#6063).
pub const BATCH_REMAINDER_NONE: &str = "batch remainder: none";

/// The roles whose train step a whole-workspace batch step of the same label covers although
/// the train runs it on fewer crates: the batch plans them on [`Scope::All`], every crate
/// included. The SIMD step runs on the tree, and the batch plans it with the same function.
const WORKSPACE_COVERED: [Role; 5] = [
    Role::Lint,
    Role::ReleaseCheck,
    Role::Doc,
    Role::Doctests,
    Role::Simd,
];

/// The roles whose train step the batch union qualifies with a `train-<digest>` target when the
/// batch holds the same label with another command (`union` in `plan_batch`, #5765). Their target
/// only labels the step, so a second command under one label changes nothing it runs.
pub(super) const QUALIFIED_BY_UNION: [Role; 6] = [
    Role::Lint,
    Role::ReleaseCheck,
    Role::BuildCompile,
    Role::Doc,
    Role::Tests,
    Role::Doctests,
];

/// Whether the batch union qualifies `name` rather than refusing a second command under its label.
pub(super) fn qualified_by_union(name: &str) -> bool {
    QUALIFIED_BY_UNION.iter().any(|role| spec::is(name, *role))
}

/// The label and arguments of each step the batch gate plans on [`Scope::All`] with no changed
/// path: the whole-workspace steps, and the command steps that run on every batch. A step a
/// changed path triggers is absent, so the train keeps it.
pub(super) fn batch_workspace_steps(
    train: &PlannedPr,
    runner: &mut dyn Runner,
) -> Result<BTreeMap<String, Vec<String>>, String> {
    let empty = BTreeSet::new();
    let ctx = Ctx {
        gate: Gate::Batch,
        scope: &Scope::All,
        graph: &train.graph,
        changed: &[],
        all: false,
        merge: false,
        light: false,
        base: &train.base,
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
    Ok(expand(&ctx, runner)?
        .into_iter()
        .filter_map(|item| match item {
            Out::Step(step)
            | Out::Plan(Plan {
                step,
                kind: Kind::Run | Kind::Beside | Kind::Detached,
            }) => Some(step),
            Out::Plan(_) | Out::Defer(_) => None,
        })
        .map(|step| (step_label(&step), step.args))
        .collect())
}

/// The train plan steps a verified green batch at the same tree did not cover, in plan order with
/// their kinds and arguments (#6063). `covered` holds the labels of the batch plan's `run` steps
/// and `batch` the batch's own steps ([`batch_workspace_steps`]).
///
/// A step is covered when the batch ran its label with the same arguments, or when its role is
/// in [`WORKSPACE_COVERED`] and the batch ran its label. A scoped build-compile step for a crate
/// outside `packages.testing_unifiers` is in the batch's workspace lint (a unifier has its own
/// step, matched by label). The test budget reports on the workspace test step. Any other step
/// the union does not qualify ([`QUALIFIED_BY_UNION`]) is covered by its label alone: the batch
/// plan holds the train plan's own steps, and its union refuses two commands under one label. A
/// qualified step with other arguments stays in.
pub(super) fn steps_outside_batch(
    train: &PlannedPr,
    covered: &BTreeSet<String>,
    batch: &BTreeMap<String, Vec<String>>,
) -> Vec<Plan> {
    let ran = |label: &str| covered.contains(label);
    let tests = spec::name_of(Role::Tests);
    let workspace_test = tests.and_then(|name| batch.get(name)).is_some_and(|args| {
        args.iter().any(|a| a == "--workspace")
            && args
                .windows(2)
                .any(|pair| pair == ["--profile", test_budget::PROFILE])
            && !args.iter().any(|a| a == "-E" || a == "--exclude")
    });
    let unifiers = &config::active().packages.testing_unifiers;
    train
        .plans
        .iter()
        .filter(|plan| {
            let step = &plan.step;
            let label = step_label(step);
            let role = spec::require(step.name).ok().and_then(|spec| spec.def.role);
            let covers = match role {
                Some(Role::Tests | Role::TestBudget) => tests.is_some_and(&ran) && workspace_test,
                Some(Role::BuildCompile) => match step.target.as_deref() {
                    Some(name) if !unifiers.iter().any(|u| u == name) => ran(step.name),
                    _ => ran(&label),
                },
                Some(role) if WORKSPACE_COVERED.contains(&role) => ran(&label),
                _ if !qualified_by_union(step.name) => ran(&label),
                _ => ran(&label) && batch.get(&label) == Some(&step.args),
            };
            !covers
        })
        .cloned()
        .collect()
}

/// The train plan `check pr --train --base <base>` builds, before any selection (#6063).
///
/// # Errors
///
/// Returns the planner's errors.
pub(super) fn train_plan(
    base: &str,
    runner: &mut dyn Runner,
    out: &mut dyn Write,
) -> Result<PlannedPr, String> {
    let options = PrOptions {
        base: Some(base.to_owned()),
        all: false,
        train: true,
        no_fail_fast: false,
        base_red: false,
        rules: false,
        plan_only: false,
        selection: &Selection::Every,
        tests_touched: false,
        named: &[],
    };
    match plan_pr(options, runner, out)? {
        PrPlan::Plans(plans) => Ok(plans),
        PrPlan::Ruled(_) | PrPlan::RulesPlan(_) => {
            Err("the train plan is not a --rules run".to_owned())
        }
    }
}

/// The merge train's batch remainder (#6063): plans `check pr --train --base <base>` with the
/// shared planner, keeps the steps outside the verified batch coverage `covered`
/// (`steps_outside_batch`), adds the product prebuild they read and runs them. It prints one
/// `batch remainder step: <label>` line per kept step. When no kept step runs, it runs nothing
/// and prints [`BATCH_REMAINDER_NONE`] last.
///
/// # Errors
///
/// Returns the planner's errors, or a message when a step cannot start or the output fails.
pub fn run_batch_remainder(
    base: &str,
    covered: &BTreeSet<String>,
    runner: &mut dyn Runner,
    out: &mut dyn Write,
) -> Result<bool, String> {
    let train = train_plan(base, runner, out)?;
    // Filtering can remove every held step, including the only indication of a bad scope.
    if train.held_code {
        writeln!(out, "refused: held steps hide a code change").map_err(|e| e.to_string())?;
        return Ok(false);
    }
    let batch = batch_workspace_steps(&train, runner)?;
    let mut plans = steps_outside_batch(&train, covered, &batch);
    for plan in &plans {
        writeln!(out, "batch remainder step: {}", step_label(&plan.step))
            .map_err(|e| e.to_string())?;
    }
    if plans.iter().all(|plan| matches!(plan.kind, Kind::Skip(_))) {
        writeln!(out, "{BATCH_REMAINDER_NONE}").map_err(|e| e.to_string())?;
        return Ok(true);
    }
    insert_product_build(&mut plans);
    super::drive::drive_cached(plans, None, Progress::Quiet, runner, out, None)
}

/// Maps each `check pr` step through the catalog into its [`Plan`]: a detached step starts at
/// once, a beside step when the chain reaches it, and a chain step is held when no crate is in
/// scope. A step that is not held and runs a tool ([`spec::step_tool`]) is planned [`needing`]
/// it: a missing required tool fails, and a missing optional one skips the step (#6163).
///
/// # Errors
///
/// Returns an error naming any step absent from the catalog.
pub(super) fn classify_pr_steps(
    plan: Vec<Out>,
    scope: &Scope,
    runner: &mut dyn Runner,
) -> Result<Vec<Plan>, String> {
    let mut plans = Vec::with_capacity(plan.len());
    for item in plan {
        let step = match item {
            Out::Plan(plan) => {
                plans.push(plan);
                continue;
            }
            Out::Defer(_) => continue,
            Out::Step(step) => step,
        };
        let spec = spec::require(step.name)?;
        // An experiment's tests and the named tests run whatever the crate scope.
        let held = *scope == Scope::None
            && spec.lane == spec::Lane::Chain
            && !matches!(
                spec.role,
                Some(Role::ExperimentsTest | Role::NamedTests | Role::NamedReport)
            );
        if held {
            plans.push(Plan {
                step,
                kind: Kind::Held,
            });
            continue;
        }
        let kind = match spec.lane {
            spec::Lane::Detached => Kind::Detached,
            spec::Lane::Beside => Kind::Beside,
            spec::Lane::Chain if spec.role == Some(Role::ExperimentsTest) => Kind::Detached,
            spec::Lane::Chain => Kind::Run,
        };
        let mut plan = needing(runner, step);
        if matches!(plan.kind, Kind::Run) {
            plan.kind = kind;
        }
        plans.push(plan);
    }
    Ok(plans)
}

/// Verifies every step in `plans` has a row in the catalog.
pub(super) fn validate_plans(plans: &[Plan]) -> Result<(), String> {
    for plan in plans {
        spec::require(plan.step.name)?;
    }
    Ok(())
}

/// A runner with nothing changed and nothing to read, for plans built from the catalog alone.
#[cfg(test)]
struct NullRunner;

#[cfg(test)]
impl Runner for NullRunner {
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
    fn run(&mut self, _step: &Step) -> Result<bool, String> {
        Ok(true)
    }
    fn detached(&self) -> super::DetachedRun {
        std::sync::Arc::new(|_| Ok(true))
    }
}

/// The steps every tier shares for `scope`, with no path trigger: with `heavy` the `check pr`
/// suite and its budget, without it the batch suite.
#[cfg(test)]
pub(super) fn steps(
    scope: &Scope,
    graph: &WorkspaceGraph,
    heavy: Option<&[test_budget::Heavy]>,
    retry: bool,
    no_fail_fast: bool,
    include_train: bool,
) -> Vec<Step> {
    let excluded: Vec<&str> = graph
        .crates
        .iter()
        .filter(|c| !include_train && c.train_only)
        .map(|c| c.name.as_str())
        .collect();
    let empty = BTreeSet::new();
    let ctx = Ctx {
        gate: if heavy.is_some() {
            Gate::Pr
        } else {
            Gate::Batch
        },
        scope,
        graph,
        changed: &[],
        all: false,
        merge: false,
        light: false,
        base: "origin/main",
        heavy,
        retry,
        no_fail_fast,
        clippy_only: &excluded,
        direct: None,
        base_red: false,
        demands: &empty,
        seeds: 0,
        inventory: None,
        reached: None,
    };
    expand(&ctx, &mut NullRunner)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|item| match item {
            Out::Step(step) => Some(step),
            Out::Plan(_) | Out::Defer(_) => None,
        })
        .filter(|step| spec::require(step.name).is_ok_and(|s| s.def.in_tier(Gate::Pr)))
        .collect()
}

/// The feature matrix steps of the whole workspace.
#[cfg(test)]
pub(super) fn matrix_steps_all() -> Vec<Step> {
    let config = config::active();
    let graph = WorkspaceGraph { crates: Vec::new() };
    let empty = BTreeSet::new();
    let ctx = Ctx {
        gate: Gate::Pr,
        scope: &Scope::All,
        graph: &graph,
        changed: &[],
        all: false,
        merge: false,
        light: false,
        base: "origin/main",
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
    config
        .steps
        .iter()
        .filter(|def| def.role == Some(Role::FeatureMatrix))
        .flat_map(|def| matrix_steps(def, &ctx))
        .filter_map(|item| match item {
            Out::Step(step) => Some(step),
            Out::Plan(_) | Out::Defer(_) => None,
        })
        .collect()
}

/// A command step with its `{seeds}` expanded and no trigger, as the batch plans it.
#[cfg(test)]
pub(super) fn plain_step(def: &'static StepDef, seeds: u64) -> Step {
    let args = def
        .cmd
        .iter()
        .map(|w| w.replace(&placeholder("seeds"), &seeds.to_string()))
        .collect();
    cmd_step(def, args, None)
}
