//! The step-args layout of `.config/xtask.toml`: a manifest with no `schema` key that lists each
//! gate step with the argument rows it runs (`[[step.args]]`), a `[defer]` list and
//! `[deadlines.<class>]` tables. A workspace that wrote its manifest by copying its in-tree
//! gate's constants ships this layout; xtask reads it into the same [`Config`] schema 1 gives.
//!
//! The layout states each step's lane, deadline, rules inclusion, precheck inclusion, path
//! triggers and command, but not the tiers that plan it or the role xtask builds it for. The
//! loader derives both from the command shape and the placeholders it holds, the vocabulary the
//! layout defines: `{packages}` marks the lint, `{packages_tested}` the test suite,
//! `{shared_selection}` an ignored-test step of the batch, and so on (see `docs/manifest.md`,
//! "The step-args layout"). A step whose shape matches no rule is an error naming the step.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;

use crate::config::{
    ChangedArgs, Config, DeadlineDef, Durability, FeatureMatrix, FeatureSet, Forward,
    ForwardCommand, Fuzz, GateConfig, Ignored, IgnoredBuild, Lane, Packages, Paths, Product, Repo,
    ResultsConfig, Role, SharedBuild, StepDef, Tier, TrainDeferred,
};

/// The file name in messages.
const FILE: &str = crate::config::FILE;

/// Whether manifest text with top-level `table` is in the step-args layout: no `schema` key and
/// a `[defer]`, a `[deadlines]` or a `[[step]]` with argument rows.
#[must_use]
pub fn detect(table: &toml::Table) -> bool {
    if table.contains_key("schema") {
        return false;
    }
    let rows = table
        .get("step")
        .and_then(toml::Value::as_array)
        .and_then(|steps| steps.first())
        .and_then(toml::Value::as_table)
        .is_some_and(|step| step.contains_key("args"));
    rows || table.contains_key("defer") || table.contains_key("deadlines")
}

/// The whole layout.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Layout {
    /// `[repo]` as written: the layout's own keys ([`LayoutRepo`]) and any schema 1 `[repo]` key.
    #[serde(default, rename = "repo")]
    raw_repo: toml::Table,
    /// `[paths]` as written: [`LayoutPaths`] keys and any schema 1 `[paths]` key.
    #[serde(default, rename = "paths")]
    raw_paths: toml::Table,
    /// `[packages]` as written: [`LayoutPackages`] keys and any schema 1 `[packages]` key.
    #[serde(default, rename = "packages")]
    raw_packages: toml::Table,
    /// The layout's own `[repo]` keys.
    #[serde(skip)]
    repo: LayoutRepo,
    /// The layout's own `[paths]` keys.
    #[serde(skip)]
    paths: LayoutPaths,
    /// The layout's own `[packages]` keys.
    #[serde(skip)]
    packages: LayoutPackages,
    /// The schema 1 `[repo]` keys.
    #[serde(skip)]
    schema_repo: Repo,
    /// The schema 1 `[paths]` keys.
    #[serde(skip)]
    schema_paths: Paths,
    /// The schema 1 `[packages]` keys.
    #[serde(skip)]
    schema_packages: Packages,
    /// Schema 1's `[gate]`, as is.
    gate: Option<GateConfig>,
    /// Schema 1's `[results]`, as is.
    results: Option<ResultsConfig>,
    /// Schema 1's `[forward]`, as is: when present it replaces the forwarding derived from
    /// `[e2e] forward` and `[checker] forward`, with each command's usage and summary.
    forward: Option<Forward>,
    checker: Option<Checker>,
    #[serde(default)]
    fuzz: LayoutFuzz,
    e2e: Option<LayoutForward>,
    #[serde(default)]
    defer: Defer,
    #[serde(default)]
    deadlines: BTreeMap<String, Deadline>,
    #[serde(default)]
    step: Vec<LayoutStep>,
}

/// `[repo]`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct LayoutRepo {
    default_base: Option<String>,
    nightly_toolchain: Option<String>,
    heavy_tests: Option<String>,
}

/// The field names of the struct `T` derives `Deserialize` for, read from the derive itself so
/// no second list can drift from the struct: a deserializer that records the names it is asked
/// for and stops.
fn keys<T: serde::de::DeserializeOwned>() -> &'static [&'static str] {
    struct Fields<'a>(&'a mut &'static [&'static str]);
    impl<'de> serde::Deserializer<'de> for Fields<'_> {
        type Error = serde::de::value::Error;
        fn deserialize_any<V: serde::de::Visitor<'de>>(
            self,
            _: V,
        ) -> Result<V::Value, Self::Error> {
            Err(serde::de::Error::custom("not a struct"))
        }
        fn deserialize_struct<V: serde::de::Visitor<'de>>(
            self,
            _: &'static str,
            fields: &'static [&'static str],
            _: V,
        ) -> Result<V::Value, Self::Error> {
            *self.0 = fields;
            Err(serde::de::Error::custom("fields read"))
        }
        serde::forward_to_deserialize_any! {
            bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes byte_buf
            option unit unit_struct newtype_struct seq tuple tuple_struct map enum identifier
            ignored_any
        }
    }
    let mut fields: &'static [&'static str] = &[];
    drop(T::deserialize(Fields(&mut fields)));
    fields
}

/// Every table the layout accepts and the keys it accepts there: each top-level table by its
/// name, `""` for the top level itself, `deadlines.*` for one deadline class and `step.args` for
/// one argument row. The names come from the derives, in the layout struct's field order.
#[must_use]
pub fn accepted_keys() -> BTreeMap<String, Vec<&'static str>> {
    let both = |a: &[&'static str], b: &[&'static str]| a.iter().chain(b).copied().collect();
    // One entry per field of `Layout` that serde reads, in declaration order.
    let tables: [Vec<&'static str>; 12] = [
        both(keys::<LayoutRepo>(), keys::<Repo>()),
        both(keys::<LayoutPaths>(), keys::<Paths>()),
        both(keys::<LayoutPackages>(), keys::<Packages>()),
        keys::<GateConfig>().to_vec(),
        keys::<ResultsConfig>().to_vec(),
        keys::<Forward>().to_vec(),
        keys::<Checker>().to_vec(),
        keys::<LayoutFuzz>().to_vec(),
        keys::<LayoutForward>().to_vec(),
        keys::<Defer>().to_vec(),
        keys::<Deadline>().to_vec(),
        keys::<LayoutStep>().to_vec(),
    ];
    let names = keys::<Layout>();
    let mut out: BTreeMap<String, Vec<&'static str>> = names
        .iter()
        .zip(tables)
        .map(|(name, keys)| ((*name).to_owned(), keys))
        .collect();
    if let Some(deadline) = out.remove("deadlines") {
        out.insert("deadlines.*".to_owned(), deadline);
    }
    out.insert("step.args".to_owned(), keys::<ArgsRow>().to_vec());
    out.insert(String::new(), names.to_vec());
    out
}

/// Splits the table `section` into the layout's own keys (`own`), read as `L`, and the rest,
/// read as the schema 1 table `S`, which rejects a key it does not know.
fn split<L: serde::de::DeserializeOwned, S: serde::de::DeserializeOwned>(
    section: &str,
    table: &toml::Table,
    own: &[&str],
) -> Result<(L, S), String> {
    let mut layout = toml::Table::new();
    let mut schema = toml::Table::new();
    for (key, value) in table {
        let side = if own.contains(&key.as_str()) {
            &mut layout
        } else {
            &mut schema
        };
        side.insert(key.clone(), value.clone());
    }
    let bad = |error: toml::de::Error| format!("{FILE}: [{section}]: {}", error.message().trim());
    Ok((
        toml::Value::Table(layout).try_into().map_err(bad)?,
        toml::Value::Table(schema).try_into().map_err(bad)?,
    ))
}

/// `[paths]`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct LayoutPaths {
    #[expect(
        dead_code,
        reason = "accepted for the layout; xtask derives this from the steps"
    )]
    #[serde(default)]
    root_config: Vec<String>,
    #[expect(
        dead_code,
        reason = "accepted for the layout; xtask derives this from the steps"
    )]
    #[serde(default)]
    api_files: Vec<String>,
    #[expect(
        dead_code,
        reason = "accepted for the layout; xtask derives this from the steps"
    )]
    #[serde(default)]
    notices_inputs: Vec<String>,
    #[serde(default)]
    durability_globs: Vec<String>,
    #[serde(default)]
    durability_tokens: Vec<String>,
    #[serde(default)]
    format_prefixes: Vec<String>,
    #[expect(
        dead_code,
        reason = "accepted for the layout; xtask derives this from the steps"
    )]
    review_pack: Option<String>,
}

/// `[packages]`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct LayoutPackages {
    /// The package whose feature matrix the `group` steps lint.
    store: Option<String>,
    /// The workspace feature flags that package adds when it is in scope.
    store_features: Option<String>,
    /// The fuzz package: the steps that name it run only when it is in scope.
    fuzz: Option<String>,
    product: Option<LayoutProduct>,
    feature_build: Option<PackageFeature>,
    #[serde(default)]
    train_deferred: Vec<TrainDeferred>,
}

/// `[packages] product`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LayoutProduct {
    package: String,
    bin: String,
}

/// A package and one of its features.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PackageFeature {
    package: String,
    feature: String,
}

/// `[checker]`: the workspace's own check binary and the pins file its `instr` query reads.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Checker {
    package: String,
    instr_pins: Option<String>,
    /// The `cargo xtask` commands that run this binary's command of the same name.
    #[serde(default)]
    forward: Vec<String>,
}

/// `[fuzz]`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct LayoutFuzz {
    memory_heavy: Option<Vec<String>>,
    #[serde(default)]
    delegated: Vec<String>,
}

/// `[e2e]`: the commands `cargo xtask` forwards to the run steps' package.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LayoutForward {
    #[serde(default)]
    forward: Vec<String>,
}

/// `[defer]`: the steps a plain `check pr` leaves to `check batch`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Defer {
    #[serde(default)]
    steps: Vec<String>,
}

/// `[deadlines.<class>]`. A class with no `secs` has no deadline.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Deadline {
    env: String,
    secs: Option<u64>,
}

/// One `[[step]]`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LayoutStep {
    name: String,
    lane: Lane,
    deadline: String,
    rules: String,
    in_process: Option<String>,
    group: Option<String>,
    fail_note: Option<String>,
    #[serde(default)]
    rustdocflags: bool,
    #[serde(default)]
    precheck: bool,
    #[serde(default)]
    triggers: Vec<String>,
    /// Whether `check pr --all` plans it as if every path had changed; by default a step with
    /// `triggers` does, except the per-mode SIMD step.
    with_all: Option<bool>,
    /// Text in a changed Rust source that plans the step too (schema 1's `when_contains`).
    #[serde(default)]
    when_contains: Vec<String>,
    /// Schema 1's `seeds`: the step gets the seed count in its environment.
    #[serde(default)]
    seeds: bool,
    passes: Option<u64>,
    #[serde(default)]
    evidence: bool,
    after: Option<String>,
    #[serde(default)]
    reads: Vec<String>,
    /// Schema 1's `target_dir`: a Cargo target directory of the step's own, so it can run
    /// beside the chain without waiting on the chain's build lock.
    target_dir: Option<String>,
    /// Schema 1's `jobs`: `CARGO_BUILD_JOBS` for a step with its own `target_dir`.
    jobs: Option<u32>,
    /// Schema 1's `fetch_results`: a gate fetches the covered result files before the step.
    #[serde(default)]
    fetch_results: bool,
    #[serde(default)]
    args: Vec<ArgsRow>,
}

/// One `[[step.args]]` row: a command shape, cargo unless `program` names another.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ArgsRow {
    when: Option<String>,
    program: Option<String>,
    args: Vec<String>,
}

impl ArgsRow {
    fn has(&self, word: &str) -> bool {
        self.args.iter().any(|a| a == word)
    }

    fn holds(&self, text: &str) -> bool {
        self.args.iter().any(|a| a.contains(text))
    }

    fn first(&self) -> &str {
        self.args.first().map_or("", String::as_str)
    }

    /// The value after `flag`.
    fn after(&self, flag: &str) -> Option<&str> {
        let at = self.args.iter().position(|a| a == flag)?;
        self.args.get(at + 1).map(String::as_str)
    }

    /// The command as schema 1 writes it: the program, or `cargo`, then the arguments.
    fn cmd(&self) -> Vec<String> {
        std::iter::once(self.program.clone().unwrap_or_else(|| "cargo".to_owned()))
            .chain(self.args.iter().cloned())
            .collect()
    }
}

/// The placeholder of the scoped package selector.
const PACKAGES: &str = concat!("{", "packages", "}");

/// The changed-file placeholders and the files each one lists.
const CHANGED: [(&str, &[&str]); 3] = [
    ("{changed_py}", &["scripts/**/*.py"]),
    ("{changed_sh}", &["scripts/**/*.sh"]),
    ("{changed_text}", &["**/*.md", "**/*.py", "**/*.sh"]),
];

/// The Rust source text that plans the per-mode SIMD script step beside its own paths.
const SIMD_TOKENS: [&str; 3] = ["arch::x86_64", "target_feature", "is_x86_feature_detected"];

const ALL_TIERS: [Tier; 4] = [Tier::Pr, Tier::Precheck, Tier::Rules, Tier::Batch];

fn tiers(list: &[Tier]) -> BTreeSet<Tier> {
    list.iter().copied().collect()
}

fn err(step: &LayoutStep, why: &str) -> String {
    format!("{FILE}: step `{}`: {why}", step.name)
}

/// A schema-1 step with the fields every layout step carries.
fn base_def(step: &LayoutStep, tier: &[Tier], role: Option<Role>) -> StepDef {
    StepDef {
        name: step.name.clone(),
        tier: tiers(tier),
        lane: step.lane,
        deadline: (step.deadline != "none").then(|| step.deadline.clone()),
        role,
        cmd: Vec::new(),
        target: None,
        ignored: None,
        passes: step.passes,
        when: step.triggers.clone(),
        deferred: false,
        when_crates: Vec::new(),
        when_contains: step.when_contains.clone(),
        skip: None,
        changed: None,
        requires: None,
        light_only: false,
        with_all: step.with_all.unwrap_or(!step.triggers.is_empty()),
        with_merge: false,
        after: step.after.clone(),
        reads: step.reads.clone(),
        evidence_args: Vec::new(),
        evidence: step.evidence,
        group: step.group.clone(),
        fail_note: step.fail_note.clone(),
        target_dir: step.target_dir.clone(),
        jobs: step.jobs,
        demand: None,
        tool: None,
        env: BTreeMap::new(),
        rustdocflags: step.rustdocflags,
        seeds: step.seeds,
        matrix: None,
        readiness: None,
        unlisted: false,
        fetch_results: step.fetch_results,
    }
}

/// The old name of `[checker]`, still read so an older manifest loads.
const OLD_CHECKER: &str = "enginecheck";
/// The old name of `[packages] feature_build`, still read so an older manifest loads.
const OLD_FEATURE_BUILD: &str = "hosted_drill";

/// The manifest as a table with the old `[checker]` name moved to the new one, or `None` when the
/// text does not use the old name (the caller then parses it with spans for its errors).
fn renamed(text: &str) -> Result<Option<toml::Table>, String> {
    if !text.contains(OLD_CHECKER) {
        return Ok(None);
    }
    let mut table: toml::Table =
        toml::from_str(text).map_err(|error| crate::toml_error(FILE, text, &error))?;
    if !table.contains_key(OLD_CHECKER) {
        return Ok(None);
    }
    rename(&mut table, "", OLD_CHECKER, "checker")?;
    Ok(Some(table))
}

/// Moves the key `old` of `table` (the table `section`) to `new`; both at once is an error.
fn rename(table: &mut toml::Table, section: &str, old: &str, new: &str) -> Result<(), String> {
    let Some(value) = table.remove(old) else {
        return Ok(());
    };
    if table.contains_key(new) {
        let at = if section.is_empty() {
            String::new()
        } else {
            format!("[{section}] ")
        };
        return Err(format!(
            "{FILE}: {at}sets both `{new}` and its old name `{old}`"
        ));
    }
    table.insert(new.to_owned(), value);
    Ok(())
}

/// Reads manifest text in the step-args layout into a [`Config`].
///
/// # Errors
///
/// Returns a message naming the manifest file and the key or step at fault.
pub fn parse(text: &str) -> Result<Config, String> {
    let mut layout: Layout = match renamed(text)? {
        Some(table) => toml::Value::Table(table)
            .try_into()
            .map_err(|error: toml::de::Error| format!("{FILE}: {}", error.message().trim()))?,
        None => toml::from_str(text).map_err(|error| crate::toml_error(FILE, text, &error))?,
    };
    rename(
        &mut layout.raw_packages,
        "packages",
        OLD_FEATURE_BUILD,
        "feature_build",
    )?;
    (layout.repo, layout.schema_repo) = split("repo", &layout.raw_repo, keys::<LayoutRepo>())?;
    (layout.paths, layout.schema_paths) = split("paths", &layout.raw_paths, keys::<LayoutPaths>())?;
    (layout.packages, layout.schema_packages) =
        split("packages", &layout.raw_packages, keys::<LayoutPackages>())?;
    Builder::new(&layout).build()
}

/// What one pass over the steps needs from the rest of the layout.
struct Builder<'a> {
    layout: &'a Layout,
    /// The forwarded command names.
    forward: BTreeSet<&'a str>,
    /// The package the run steps forward to, from the first run step.
    run_package: Option<String>,
    /// The steps some ignored-test step builds after.
    ignored_prebuilds: BTreeSet<&'a str>,
    /// The steps some run step starts after.
    run_prebuilds: BTreeSet<&'a str>,
    /// The index of the first chain step: a detached rules check before it runs in every tier.
    first_chain: usize,
}

impl<'a> Builder<'a> {
    fn new(layout: &'a Layout) -> Self {
        let forward: BTreeSet<&str> = layout
            .e2e
            .iter()
            .flat_map(|e| &e.forward)
            .map(String::as_str)
            .collect();
        let mut builder = Self {
            layout,
            forward,
            run_package: None,
            ignored_prebuilds: BTreeSet::new(),
            run_prebuilds: BTreeSet::new(),
            first_chain: layout
                .step
                .iter()
                .position(|s| s.lane == Lane::Chain)
                .unwrap_or(layout.step.len()),
        };
        for step in &layout.step {
            let Some(row) = step.args.first() else {
                continue;
            };
            if let Some(after) = &step.after {
                if builder.run_command(row).is_some() {
                    builder.run_prebuilds.insert(after.as_str());
                } else if row.has("--ignored") {
                    builder.ignored_prebuilds.insert(after.as_str());
                }
            }
            if builder.run_package.is_none() && builder.run_command(row).is_some() {
                builder.run_package = row.after("-p").map(str::to_owned);
            }
        }
        builder
    }

    /// The forwarded command a `cargo run -p <package> -- <command>` row runs.
    fn run_command<'r>(&self, row: &'r ArgsRow) -> Option<&'r str> {
        if row.program.is_some() || row.first() != "run" {
            return None;
        }
        let command = row.after("--")?;
        self.forward.contains(command).then_some(command)
    }

    fn build(&self) -> Result<Config, String> {
        let layout = self.layout;
        let mut config = Config {
            schema: crate::config::SCHEMA,
            repo: Repo {
                main: layout
                    .repo
                    .default_base
                    .clone()
                    .unwrap_or_else(|| layout.schema_repo.main.clone()),
                ..layout.schema_repo.clone()
            },
            paths: self.paths(),
            packages: layout.schema_packages.clone(),
            product: layout.packages.product.as_ref().map(|p| Product {
                package: p.package.clone(),
                dir: format!("crates/{}", p.package),
                bin: p.bin.clone(),
                test_package: None,
                test_env: None,
                run_readers: Vec::new(),
                heavy_readers: Vec::new(),
            }),
            forward: self.forward_table(),
            feature_matrix: BTreeMap::new(),
            train_deferred: layout.packages.train_deferred.clone(),
            fuzz: Some(Fuzz {
                delegated: layout.fuzz.delegated.clone(),
                memory_heavy: layout.fuzz.memory_heavy.clone(),
            }),
            durability: self.durability(),
            deadline: layout
                .deadlines
                .iter()
                .filter_map(|(class, d)| {
                    d.secs.map(|secs| {
                        (
                            class.clone(),
                            DeadlineDef {
                                env: d.env.clone(),
                                secs,
                            },
                        )
                    })
                })
                .collect(),
            gate: layout.gate.clone().unwrap_or_default(),
            results: layout.results.clone().unwrap_or_default(),
            steps: Vec::new(),
            derived: crate::config::Derived::default(),
        };
        let mut matrices: BTreeMap<String, usize> = BTreeMap::new();
        for (at, step) in layout.step.iter().enumerate() {
            for mut def in self.convert(at, step)? {
                // A class with no `secs` is no deadline.
                if def
                    .deadline
                    .as_ref()
                    .and_then(|class| layout.deadlines.get(class))
                    .is_some_and(|d| d.secs.is_none())
                {
                    def.deadline = None;
                }
                if def.role == Some(Role::FeatureMatrix) {
                    self.absorb_matrix(&mut config, &mut matrices, step, def)?;
                } else {
                    config.steps.push(def);
                }
            }
        }
        self.finish(&mut config);
        Ok(config)
    }

    /// `[forward]`: the run steps' commands in their package, then `[checker] forward` in
    /// the check package.
    fn forward_table(&self) -> Option<Forward> {
        if let Some(forward) = &self.layout.forward {
            return Some(forward.clone());
        }
        let command = |name: &str, package: &str, own: bool| ForwardCommand {
            usage: name.to_owned(),
            summary: format!("Runs `{name}` in the `{package}` binary"),
            package: own.then(|| package.to_owned()),
        };
        let checker = self.layout.checker.as_ref();
        let checks = checker.map_or(&[][..], |c| c.forward.as_slice());
        let package = self.run_package.clone().or_else(|| {
            (!checks.is_empty())
                .then(|| checker.map(|c| c.package.clone()))
                .flatten()
        })?;
        let mut commands: Vec<ForwardCommand> = self
            .forward
            .iter()
            .map(|name| command(name, &package, false))
            .collect();
        if let Some(checker) = checker {
            commands.extend(
                checks
                    .iter()
                    .map(|name| command(name, &checker.package, checker.package != package)),
            );
        }
        Some(Forward {
            package,
            commands,
            release: Vec::new(),
        })
    }

    fn paths(&self) -> Paths {
        let layout = self.layout;
        let mut paths = layout.schema_paths.clone();
        if let Some(nightly) = &layout.repo.nightly_toolchain {
            paths.nightly.clone_from(nightly);
        }
        if let Some(heavy) = &layout.repo.heavy_tests {
            paths.heavy_tests.clone_from(heavy);
        }
        // The experiment folder the per-experiment steps name, `<dir>/{target}/...`, unless
        // `paths.experiments` names it.
        if paths.experiments.is_some() {
            return paths;
        }
        paths.experiments = layout.step.iter().flat_map(|s| &s.args).find_map(|row| {
            row.args
                .iter()
                .find_map(|a| a.split_once("/{target}").map(|(dir, _)| dir))
                .filter(|dir| !dir.is_empty() && !dir.contains(['{', ':', '+']))
                .map(str::to_owned)
        });
        paths
    }

    /// The durability globs, each trailing `*` also matching below it, and the format prefixes.
    fn durability(&self) -> Durability {
        let paths = &self.layout.paths;
        let mut globs = Vec::new();
        for glob in &paths.durability_globs {
            globs.push(glob.clone());
            if glob.ends_with('*') {
                globs.push(format!("{glob}/**"));
            }
        }
        for prefix in &paths.format_prefixes {
            globs.push(format!("{}/**", prefix.trim_end_matches('/')));
        }
        Durability {
            globs,
            tokens: paths.durability_tokens.clone(),
        }
    }

    /// The schema-1 steps one layout step becomes: one per command shape for a step that runs
    /// several programs (each a target), else one.
    fn convert(&self, at: usize, step: &LayoutStep) -> Result<Vec<StepDef>, String> {
        let deferred = self.layout.defer.steps.contains(&step.name);
        let mut defs = match self.role(step)? {
            Shape::Role(role, tier) => vec![self.role_def(step, role, tier)?],
            Shape::Ignored(build) => vec![Self::ignored_def(step, build)?],
            Shape::Command => self.command_defs(at, step)?,
        };
        for def in &mut defs {
            def.deferred = deferred;
        }
        Ok(defs)
    }

    /// The role and tiers of a step, from its in-process runner or its command shape.
    fn role(&self, step: &LayoutStep) -> Result<Shape, String> {
        let row = step
            .args
            .first()
            .ok_or_else(|| err(step, "has no args row"))?;
        let rules_in_process = step.rules.strip_prefix("in_process:");
        if let Some(kind) = step.in_process.as_deref().or(rules_in_process) {
            let (role, tier): (Role, &[Tier]) = match kind {
                "command-table" => (Role::CommandTable, &ALL_TIERS),
                "doc-links" => (Role::DocLinks, &ALL_TIERS),
                "test-budget" if row.holds("{target}") => {
                    (Role::ExperimentsTestBudget, &[Tier::Pr])
                }
                "test-budget" => (Role::TestBudget, &[Tier::Pr]),
                "test-named-report" => (Role::NamedReport, &[Tier::Pr]),
                "base-red" => (Role::BaseRed, &[Tier::Pr]),
                "diff-check" => (Role::DiffCheck, &[Tier::Rules]),
                "heavy-report" => (Role::HeavyReport, &[Tier::Heavy]),
                "fuzz-all" => (Role::FuzzAll, &[Tier::Batch, Tier::Heavy]),
                "fuzz" => (Role::Fuzz, &[Tier::Batch]),
                "notices" => (Role::Notices, &[Tier::Pr, Tier::Precheck, Tier::Rules]),
                other => return Err(err(step, &format!("unknown in-process runner `{other}`"))),
            };
            return Ok(Shape::Role(role, tier));
        }
        let packages = &self.layout.packages;
        let cargo = row.program.is_none();
        let shape = if row.holds("{inventory_filter}") {
            Shape::Role(Role::InventoryTests, &[Tier::Pr])
        } else if row.has("{heavy_filter}") {
            Shape::Role(Role::HeavyTests, &[Tier::Heavy])
        } else if row.has("{named_filter}") {
            Shape::Role(Role::NamedTests, &[Tier::Pr])
        } else if row.has("{shared_selection}") {
            Shape::Ignored(None)
        } else if self.ignored_prebuilds.contains(step.name.as_str()) {
            Shape::Role(Role::IgnoredPrebuild, &[Tier::Batch])
        } else if row.has("--ignored") && step.after.is_some() {
            Shape::Ignored(step.after.clone())
        } else if step
            .args
            .iter()
            .any(|r| r.when.as_deref() == Some("scope_all"))
        {
            Shape::Role(Role::BuildCompile, &[Tier::Pr, Tier::Batch])
        } else if step
            .args
            .iter()
            .any(|r| r.when.as_deref() == Some("!single_test_package"))
        {
            Shape::Role(Role::TestCompile, &[Tier::Pr, Tier::Batch])
        } else if step.args.iter().any(|r| r.has("{packages_tested}")) {
            Shape::Role(Role::Tests, &[Tier::Pr, Tier::Batch])
        } else if cargo && row.first() == "clippy" && row.has(PACKAGES) {
            Shape::Role(Role::Lint, &[Tier::Pr, Tier::Precheck, Tier::Batch])
        } else if cargo && row.first() == "check" && row.has("--release") && row.has(PACKAGES) {
            Shape::Role(Role::ReleaseCheck, &[Tier::Pr, Tier::Batch])
        } else if cargo && row.first() == "doc" && row.has("{packages_built}") {
            Shape::Role(Role::Doc, &[Tier::Pr, Tier::Batch])
        } else if cargo && row.first() == "doc" && row.has("{target}") {
            let role = if row.has("--features") {
                Role::TestDoc
            } else {
                Role::DocDefault
            };
            Shape::Role(role, &[Tier::Pr, Tier::Batch])
        } else if cargo && row.first() == "test" && row.has("--doc") {
            Shape::Role(Role::Doctests, &[Tier::Pr, Tier::Batch])
        } else if cargo && row.has("miri") {
            Shape::Role(Role::Miri, &[Tier::Batch])
        } else if cargo && row.holds("/{target}/Cargo.toml") {
            let role = if row.first() == "nextest" {
                Role::ExperimentsTest
            } else {
                Role::Experiments
            };
            Shape::Role(role, &[Tier::Pr])
        } else if !cargo && row.holds("{sha}:") {
            Shape::Role(Role::ExperimentsArchive, &[Tier::Batch])
        } else if !cargo && row.args == ["{target}"] {
            Shape::Role(Role::Simd, &[Tier::Pr, Tier::Batch])
        } else if cargo
            && row.first() == "build"
            && packages.product.as_ref().is_some_and(|p| {
                row.after("-p") == Some(p.package.as_str()) && row.after("--bin") == Some(&p.bin)
            })
        {
            Shape::Role(Role::ProductBuild, &[Tier::Pr])
        } else if self.run_command(row).is_some() {
            Shape::Role(Role::Run, &[Tier::Batch])
        } else if self.run_prebuilds.contains(step.name.as_str()) {
            Shape::Role(Role::RunPrebuild, &[Tier::Batch])
        } else if cargo && row.first() == "nextest" {
            Shape::Role(Role::CompanionTests, &[Tier::Pr, Tier::Batch])
        } else if cargo
            && row.first() == "clippy"
            && step.group.is_some()
            && row
                .after("-p")
                .is_some_and(|p| packages.store.as_deref() == Some(p))
        {
            Shape::Role(
                Role::FeatureMatrix,
                &[Tier::Pr, Tier::Precheck, Tier::Batch],
            )
        } else {
            Shape::Command
        };
        Ok(shape)
    }

    /// A step xtask builds for `role`, with the command the role needs from the layout.
    fn role_def(&self, step: &LayoutStep, role: Role, tier: &[Tier]) -> Result<StepDef, String> {
        let mut def = base_def(step, tier, Some(role));
        let row = step
            .args
            .first()
            .ok_or_else(|| err(step, "has no args row"))?;
        match role {
            Role::Notices => def.cmd = row.cmd(),
            Role::CompanionTests => {
                def.cmd = expand_features(row.cmd());
                def.target_dir.get_or_insert_with(|| step.name.clone());
                def.tool = Some("cargo-nextest".to_owned());
            }
            Role::Run | Role::RunPrebuild => {
                def.cmd = row.cmd();
                if let Some(at) = def.cmd.iter().position(|a| a == "--evidence") {
                    def.evidence_args = vec!["--evidence".to_owned(), "{evidence}".to_owned()];
                    def.cmd.truncate(at);
                }
                if let Some(package) = &self.run_package {
                    def.target_dir
                        .get_or_insert_with(|| format!("{package}-beside"));
                }
                if role == Role::Run
                    && let Some(checker) = &self.layout.checker
                    && let Some(pins) = &checker.instr_pins
                    && self.run_command(row) == Some("instr")
                {
                    def.readiness = Some(crate::config::Readiness {
                        package: checker.package.clone(),
                        query: "instr-reason".to_owned(),
                        file: pins.clone(),
                    });
                }
            }
            Role::Simd => {
                def.cmd = vec![row.program.clone().unwrap_or_default()];
                if step.triggers.is_empty() {
                    def.when = def.cmd.clone();
                }
                if step.when_contains.is_empty() {
                    def.when_contains = SIMD_TOKENS.iter().map(|t| (*t).to_owned()).collect();
                }
                def.with_all = step.with_all.unwrap_or(false);
                def.skip = Some("no x86 SIMD change".to_owned());
            }
            Role::InventoryTests => {
                def.cmd = row.cmd();
                def.tool = Some("cargo-nextest".to_owned());
            }
            Role::Fuzz => def.demand = Some(step.name.clone()),
            Role::FuzzAll => {
                def.demand = Some(step.name.clone());
                def.unlisted = true;
            }
            Role::HeavyTests | Role::NamedTests | Role::Tests | Role::ExperimentsTest => {
                def.tool = Some("cargo-nextest".to_owned());
            }
            Role::Lint
            | Role::FeatureMatrix
            | Role::ReleaseCheck
            | Role::BuildCompile
            | Role::TestCompile
            | Role::Doc
            | Role::DocDefault
            | Role::TestDoc
            | Role::TestBudget
            | Role::Doctests
            | Role::NamedReport
            | Role::ProductBuild
            | Role::Advisories
            | Role::DiffCheck
            | Role::CommandTable
            | Role::DocLinks
            | Role::BaseRed
            | Role::Experiments
            | Role::ExperimentsTestBudget
            | Role::ExperimentsArchive
            | Role::Miri
            | Role::HeavyReport
            | Role::HeavyChanged
            | Role::HeavyChangedReport
            | Role::XtaskParity
            | Role::IgnoredPrebuild => {}
        }
        Ok(def)
    }

    /// An ignored-test step: `--test it -- --ignored <filters> <tail>` from the shared selection,
    /// or from its own release build that `prebuild` makes.
    fn ignored_def(step: &LayoutStep, prebuild: Option<String>) -> Result<StepDef, String> {
        let row = step
            .args
            .first()
            .ok_or_else(|| err(step, "has no args row"))?;
        let at = row
            .args
            .iter()
            .position(|a| a == "--ignored")
            .ok_or_else(|| err(step, "an ignored-test row needs `--ignored`"))?;
        let rest = row.args.get(at + 1..).unwrap_or_default();
        let (filters, tail): (Vec<String>, Vec<String>) =
            rest.iter().cloned().partition(|a| !a.starts_with("--"));
        let build = match prebuild {
            None => IgnoredBuild::Shared(SharedBuild::Shared),
            Some(prebuild) => IgnoredBuild::Release {
                package: row
                    .after("-p")
                    .ok_or_else(|| err(step, "a release ignored-test row needs `-p`"))?
                    .to_owned(),
                profile: row
                    .after("--profile")
                    .ok_or_else(|| err(step, "a release ignored-test row needs `--profile`"))?
                    .to_owned(),
                prebuild,
                target_dir: row
                    .after("--target-dir")
                    .ok_or_else(|| err(step, "a release ignored-test row needs `--target-dir`"))?
                    .to_owned(),
            },
        };
        // The batch's long suite is the one ignored step on the chain: it waits for its flag.
        let demand = (step.lane == Lane::Chain).then(|| "sustained".to_owned());
        let mut def = base_def(step, &[Tier::Batch], None);
        def.ignored = Some(Ignored {
            filters,
            tail,
            build,
            reusable: false,
        });
        def.demand = demand;
        Ok(def)
    }

    /// A step that runs its own commands: one per row, each a target named by its program when
    /// the rows run different programs.
    fn command_defs(&self, at: usize, step: &LayoutStep) -> Result<Vec<StepDef>, String> {
        let tier = self.command_tiers(at, step);
        let several = step.args.len() > 1;
        let mut defs = Vec::new();
        for row in &step.args {
            if row.when.is_some() {
                return Err(err(step, "a command row takes no `when`"));
            }
            let mut def = base_def(step, &tier, None);
            if several {
                def.target.clone_from(&row.program);
            }
            let mut cmd = expand_features(row.cmd());
            if let Some(fuzz) = &self.layout.packages.fuzz
                && row.after("-p") == Some(fuzz.as_str())
            {
                def.when_crates = vec![fuzz.clone()];
            }
            for (placeholder, globs) in CHANGED {
                if let Some(word) = cmd.iter_mut().find(|w| *w == placeholder) {
                    "{changed}".clone_into(word);
                    def.changed = Some(ChangedArgs {
                        globs: globs.iter().map(|g| (*g).to_owned()).collect(),
                        optional: false,
                    });
                    if placeholder == "{changed_text}" {
                        def.light_only = true;
                        def.requires = row
                            .args
                            .iter()
                            .find(|a| {
                                std::path::Path::new(a)
                                    .extension()
                                    .is_some_and(|e| e.eq_ignore_ascii_case("py"))
                                    && !a.starts_with('{')
                            })
                            .cloned();
                    }
                }
            }
            if let Some(word) = cmd.iter_mut().find(|w| *w == "{changed_readmes}") {
                "{changed}".clone_into(word);
                let dir = self.layout_experiments();
                def.changed = Some(ChangedArgs {
                    globs: vec![format!("{dir}/*/README.md")],
                    optional: true,
                });
            }
            // A script suite with no trigger runs when its own directory changes.
            if !step.triggers.is_empty() || def.changed.is_some() || tier.contains(&Tier::Batch) {
            } else if let Some(script) = row.program.as_ref().and_then(|_| row.args.first())
                && let Some((dir, _)) = script.rsplit_once('/')
                && tier == [Tier::Pr]
            {
                def.when = vec![format!("{dir}/**")];
            }
            def.cmd = cmd;
            defs.push(def);
        }
        Ok(defs)
    }

    fn layout_experiments(&self) -> String {
        self.paths()
            .experiments
            .unwrap_or_else(|| "experiments".to_owned())
    }

    /// The tiers of a step that runs its own command, from where and how the layout runs it.
    fn command_tiers(&self, at: usize, step: &LayoutStep) -> Vec<Tier> {
        let include = step.rules != "skip";
        let mut tier = Vec::new();
        let changed = step
            .args
            .iter()
            .any(|r| CHANGED.iter().any(|(p, _)| r.has(p)));
        if !step.triggers.is_empty() {
            tier.push(Tier::Pr);
            if step.precheck {
                tier.push(Tier::Precheck);
            }
            if include {
                tier.push(Tier::Rules);
            }
        } else if changed {
            tier.push(Tier::Pr);
            if include {
                tier.push(Tier::Rules);
            }
        } else if include && step.lane == Lane::Detached {
            // The checks before the first chain step run in every tier; the ones after it are
            // the rules checks a review needs.
            if at < self.first_chain {
                tier.extend(ALL_TIERS);
            } else {
                tier.push(Tier::Rules);
            }
        } else if step.args.iter().any(|r| r.program.is_some()) {
            tier.push(Tier::Pr);
        } else if self
            .layout
            .packages
            .fuzz
            .as_ref()
            .is_some_and(|f| step.args.iter().any(|r| r.after("-p") == Some(f.as_str())))
        {
            tier.extend([Tier::Pr, Tier::Precheck, Tier::Batch]);
        } else {
            tier.push(Tier::Batch);
        }
        tier
    }

    /// Folds one `clippy -p <package> --lib --no-default-features [--features F]` step into the
    /// feature matrix of its group: the first one names the matrix step.
    fn absorb_matrix(
        &self,
        config: &mut Config,
        matrices: &mut BTreeMap<String, usize>,
        step: &LayoutStep,
        def: StepDef,
    ) -> Result<(), String> {
        let row = step
            .args
            .first()
            .ok_or_else(|| err(step, "has no args row"))?;
        let group = step.group.clone().unwrap_or_default();
        let package = row.after("-p").unwrap_or_default().to_owned();
        let set = FeatureSet {
            name: step
                .name
                .strip_prefix(&format!("{group}-"))
                .ok_or_else(|| err(step, "a matrix step's name starts with its group"))?
                .to_owned(),
            features: row.after("--features").map(str::to_owned),
        };
        let matrix = config
            .feature_matrix
            .entry(package.clone())
            .or_insert_with(|| FeatureMatrix {
                group: group.clone(),
                jobs: 4,
                workspace: self.layout.packages.store_features.clone(),
                joins_before: Vec::new(),
                sets: Vec::new(),
            });
        matrix.sets.push(set);
        if !matrices.contains_key(&group) {
            matrices.insert(group.clone(), config.steps.len());
            let mut def = def;
            def.name = group;
            def.matrix = Some(package);
            config.steps.push(def);
        }
        Ok(())
    }

    /// What the steps imply for the rest of the manifest: the readers of the product build, the
    /// steps the feature matrix joins before, and the owner-run feature build's package.
    fn finish(&self, config: &mut Config) {
        let joins: Vec<String> = config
            .steps
            .iter()
            .filter(|s| {
                matches!(
                    s.role,
                    Some(Role::ProductBuild | Role::CompanionTests | Role::Tests)
                )
            })
            .map(|s| s.name.clone())
            .collect();
        for matrix in config.feature_matrix.values_mut() {
            matrix.joins_before.clone_from(&joins);
        }
        let runs: Vec<String> = config
            .steps
            .iter()
            .filter(|s| s.role == Some(Role::Run) && s.readiness.is_none())
            .map(|s| s.name.clone())
            .take(1)
            .collect();
        let unifier = self
            .layout
            .schema_packages
            .testing_unifiers
            .first()
            .cloned();
        if let Some(product) = &mut config.product {
            product.run_readers = runs;
            product.test_package = unifier;
        }
        // The batch plans in manifest order. The per-mode SIMD script runs with the other
        // toolchain probes, after Miri, and the owner-run feature build sits with the test
        // suite, before the doctests.
        let steps = &mut config.steps;
        if let Some(simd) = steps.iter().position(|s| s.role == Some(Role::Simd))
            && steps.iter().any(|s| s.role == Some(Role::Miri))
        {
            let def = steps.remove(simd);
            let miri = steps
                .iter()
                .position(|s| s.role == Some(Role::Miri))
                .map_or(steps.len(), |at| at + 1);
            steps.insert(miri, def);
        }
        if let Some(early) = &self.layout.packages.feature_build
            && let Some(build) = steps.iter().position(|s| {
                s.role.is_none()
                    && s.cmd
                        .windows(2)
                        .any(|w| w == ["-p", early.package.as_str()])
                    && s.cmd
                        .windows(2)
                        .any(|w| w == ["--features", early.feature.as_str()])
            })
        {
            let def = steps.remove(build);
            let doctests = steps
                .iter()
                .position(|s| s.role == Some(Role::Doctests))
                .unwrap_or(steps.len());
            steps.insert(doctests, def);
        }
    }
}

/// What a layout step is to the planner.
enum Shape {
    /// A step xtask builds for a role, in these tiers.
    Role(Role, &'static [Tier]),
    /// An ignored-test step; the name is its release prebuild, if it has one.
    Ignored(Option<String>),
    /// A step that runs its own commands.
    Command,
}

/// The command with `{store_features}` written as schema 1's `{features}`.
fn expand_features(cmd: Vec<String>) -> Vec<String> {
    cmd.into_iter()
        .map(|w| {
            if w == "{store_features}" {
                "{features}".to_owned()
            } else {
                w
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAYOUT: &str = r#"
[repo]
default_base = "origin/trunk"

[packages]
store = "sprout"
store_features = "sprout/s3"
testing_unifiers = ["ember"]
product = { package = "nimbus", bin = "serverd" }

[e2e]
forward = ["demo"]

[defer]
steps = ["release-check"]

[deadlines.shell]
env = "XTASK_SHELL_STEP_DEADLINE_SECS"
secs = 600

[[step]]
name = "fmt"
lane = "detached"
deadline = "none"
rules = "include"
[[step.args]]
args = ["fmt", "--all", "--check"]

[[step]]
name = "hygiene"
lane = "detached"
deadline = "shell"
rules = "include"
[[step.args]]
program = "taplo"
args = ["fmt", "--check"]
[[step.args]]
program = "typos"
args = []

[[step]]
name = "clippy"
lane = "chain"
deadline = "none"
rules = "skip"
[[step.args]]
args = ["clippy", "{packages}", "{store_features}", "--all-targets", "--locked", "--", "-D", "warnings"]

[[step]]
name = "clippy-sprout-s3-only"
lane = "beside"
deadline = "none"
rules = "skip"
group = "clippy-sprout"
[[step.args]]
args = ["clippy", "--locked", "-p", "sprout", "--lib", "--no-default-features", "--features", "s3", "--", "-D", "warnings"]

[[step]]
name = "release-check"
lane = "chain"
deadline = "none"
rules = "skip"
[[step.args]]
args = ["check", "--release", "{packages}", "--lib", "--locked"]

[[step]]
name = "deploy-test"
lane = "detached"
deadline = "shell"
rules = "skip"
triggers = ["deploy/**"]
[[step.args]]
program = "bash"
args = ["deploy/test.sh"]

[[step]]
name = "layout"
lane = "detached"
deadline = "none"
rules = "include"
[[step.args]]
args = ["run", "-q", "-p", "kit", "--", "layout"]

[[step]]
name = "demo-m2"
lane = "beside"
deadline = "none"
rules = "skip"
[[step.args]]
args = ["run", "--locked", "-p", "ember", "--", "demo", "m2"]
"#;

    fn step<'a>(config: &'a Config, name: &str) -> &'a StepDef {
        config
            .steps
            .iter()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("no step {name}"))
    }

    #[test]
    fn the_layout_reads_into_schema_one() {
        let config = Config::parse(LAYOUT).unwrap();
        assert_eq!(config.repo.main, "origin/trunk");
        assert_eq!(step(&config, "fmt").tier, tiers(&ALL_TIERS));
        let hygiene: Vec<_> = config
            .steps
            .iter()
            .filter(|s| s.name == "hygiene")
            .map(|s| s.target.as_deref())
            .collect();
        assert_eq!(hygiene, [Some("taplo"), Some("typos")]);
        assert_eq!(step(&config, "hygiene").deadline.as_deref(), Some("shell"));
        assert_eq!(step(&config, "clippy").role, Some(Role::Lint));
        let matrix = step(&config, "clippy-sprout");
        assert_eq!(matrix.role, Some(Role::FeatureMatrix));
        assert_eq!(
            config.matrix_names(matrix),
            ["clippy-sprout-s3-only"].as_slice()
        );
        let release = step(&config, "release-check");
        assert_eq!(release.role, Some(Role::ReleaseCheck));
        assert!(release.deferred);
        let deploy = step(&config, "deploy-test");
        assert_eq!(deploy.tier, tiers(&[Tier::Pr]));
        assert!(deploy.with_all);
        assert_eq!(deploy.when, ["deploy/**"]);
        assert_eq!(step(&config, "layout").tier, tiers(&[Tier::Rules]));
        let demo = step(&config, "demo-m2");
        assert_eq!(demo.role, Some(Role::Run));
        assert_eq!(config.forward.as_ref().unwrap().package, "ember");
        assert_eq!(config.product.as_ref().unwrap().dir, "crates/nimbus");
    }

    #[test]
    fn a_layout_step_runs_beside_in_a_target_dir_of_its_own() {
        let config = Config::parse(
            "[[step]]\nname = \"release-check\"\nlane = \"beside\"\ndeadline = \"none\"\n\
             rules = \"skip\"\ntarget_dir = \"release-beside\"\njobs = 6\n[[step.args]]\n\
             args = [\"check\", \"--release\", \"{packages}\", \"--lib\", \"--locked\"]\n",
        )
        .unwrap();
        let release = step(&config, "release-check");
        assert_eq!(release.role, Some(Role::ReleaseCheck));
        assert_eq!(release.lane, Lane::Beside);
        assert_eq!(release.target_dir.as_deref(), Some("release-beside"));
        assert_eq!(release.jobs, Some(6));
    }

    const PATH_RULES: &str = r#"
[repo]
seeds = { env = "FIXTURE_SEEDS", default = 7 }

[paths]
unscoped = ["docs/**"]
scripts = ["scripts/**/*.sh"]
full_train = ["crates/kit/**"]

[packages]
inputs = { kit = ["fuzz/**"] }
inventory_tests = ["a::b", "c::d"]

[checker]
package = "checks"
forward = ["page-check"]

[fuzz]
memory_heavy = ["frame"]

[[step]]
name = "suite"
lane = "detached"
deadline = "none"
rules = "skip"
triggers = ["scripts/kit/**", ".agent/**"]
with_all = false
[[step.args]]
program = "sh"
args = ["scripts/kit/run-tests.sh"]

[[step]]
name = "simd"
lane = "chain"
deadline = "none"
rules = "skip"
triggers = ["crates/lanes/**"]
when_contains = ["core::arch"]
[[step.args]]
program = "scripts/simd.sh"
args = ["{target}"]

[[step]]
name = "inventory"
lane = "chain"
deadline = "none"
rules = "skip"
[[step.args]]
args = ["nextest", "run", "-p", "kit", "-E", "binary_id(kit::it) & ({inventory_filter})"]

[[step]]
name = "many-seeds"
lane = "beside"
deadline = "none"
rules = "skip"
seeds = true
[[step.args]]
args = ["test", "{shared_selection}", "--test", "it", "--", "--ignored", "seeds::many", "--exact"]
"#;

    #[test]
    fn every_path_rule_is_a_layout_key() {
        let config = Config::parse(PATH_RULES).unwrap();
        assert_eq!(config.paths.unscoped, ["docs/**"]);
        assert_eq!(config.paths.scripts, ["scripts/**/*.sh"]);
        assert_eq!(config.paths.full_train, ["crates/kit/**"]);
        assert_eq!(config.packages.inputs["kit"], ["fuzz/**"]);
        assert_eq!(config.packages.inventory_tests, ["a::b", "c::d"]);
        assert_eq!(config.repo.seeds.as_ref().map(|s| s.default), Some(7));
        let fuzz = config.fuzz.as_ref().unwrap();
        assert_eq!(
            fuzz.memory_heavy.as_deref(),
            Some(&["frame".to_owned()][..])
        );
        let forward = config.forward.as_ref().unwrap();
        let check = forward.commands.iter().find(|c| c.name() == "page-check");
        assert_eq!(
            check.and_then(|c| c.package.as_deref()),
            None,
            "the only forwarding package needs no override"
        );
        assert_eq!(forward.package, "checks");
        let suite = step(&config, "suite");
        assert_eq!(suite.when, ["scripts/kit/**", ".agent/**"]);
        assert!(!suite.with_all);
        let simd = step(&config, "simd");
        assert_eq!(simd.role, Some(Role::Simd));
        assert_eq!(simd.when, ["crates/lanes/**"]);
        assert_eq!(simd.when_contains, ["core::arch"]);
        assert!(!simd.with_all);
        let inventory = step(&config, "inventory");
        assert_eq!(inventory.role, Some(Role::InventoryTests));
        assert_eq!(inventory.tier, tiers(&[Tier::Pr]));
        assert!(step(&config, "many-seeds").seeds);
    }

    #[test]
    fn old_table_and_key_names_still_load() {
        let early = "[packages]\nfeature_build = { package = \"kit\", feature = \"probe\" }\n";
        let new = PATH_RULES.replacen("[packages]\n", early, 1);
        let old = new.replacen("[checker]", "[enginecheck]", 1).replacen(
            "feature_build",
            "hosted_drill",
            1,
        );
        let names = |config: &Config| -> Vec<String> {
            config.steps.iter().map(|s| s.name.clone()).collect()
        };
        let (new, old) = (Config::parse(&new).unwrap(), Config::parse(&old).unwrap());
        assert_eq!(names(&new), names(&old));
        assert_eq!(
            old.forward.as_ref().map(|f| f.package.as_str()),
            Some("checks")
        );
        let both = PATH_RULES.replacen(
            "[checker]",
            "[enginecheck]\npackage = \"x\"\n\n[checker]",
            1,
        );
        let error = Config::parse(&both).unwrap_err();
        assert!(error.contains("sets both `checker`"), "{error}");
    }

    #[test]
    fn schema_one_keys_pass_through_the_layout_tables() {
        let config = Config::parse(
            "[repo]\ndefault_base = \"origin/trunk\"\nenv_prefix = \"KIT\"\n\
             [paths]\nroot_config = []\ncommand_page = \"docs/c.md\"\n\
             link_allowlist = \"docs/a.txt\"\nexperiments = \"labs\"\n\
             [packages]\nfuzz = \"f\"\ncache_sibling_walkers = [\"w\"]\n\
             [gate]\nlint_cache_gib = 4\n[defer]\nsteps = []\n",
        )
        .unwrap();
        assert_eq!(config.repo.main, "origin/trunk");
        assert_eq!(config.repo.env_prefix, "KIT");
        assert_eq!(config.paths.command_page.as_deref(), Some("docs/c.md"));
        assert_eq!(config.paths.link_allowlist.as_deref(), Some("docs/a.txt"));
        assert_eq!(config.paths.experiments.as_deref(), Some("labs"));
        assert_eq!(config.packages.cache_sibling_walkers, ["w"]);
        assert_eq!(config.gate.lint_cache_gib, Some(4));
        let typo =
            Config::parse("[paths]\ncomand_page = \"x\"\n[defer]\nsteps = []\n").unwrap_err();
        assert!(
            typo.contains("[paths]") && typo.contains("comand_page"),
            "{typo}"
        );
        assert!(keys::<LayoutRepo>().contains(&"default_base"));
        let forward = Config::parse(
            "[forward]\npackage = \"kit\"\nrelease = [\"probe\"]\n\
             commands = [{ usage = \"probe [--out FILE]\", summary = \"Probes\" }]\n\
             [defer]\nsteps = []\n",
        )
        .unwrap();
        let forward = forward.forward.unwrap();
        assert_eq!(forward.release, ["probe"]);
        assert_eq!(
            forward.commands.first().map(|c| c.summary.as_str()),
            Some("Probes")
        );
    }

    #[test]
    fn layout_errors_name_the_key_or_the_step() {
        let unknown = Config::parse("[defer]\nstep = []\n").unwrap_err();
        assert!(unknown.contains("step"), "{unknown}");
        let runner = Config::parse(
            "[[step]]\nname = \"x\"\nlane = \"chain\"\ndeadline = \"none\"\nrules = \"skip\"\n\
             in_process = \"nope\"\n[[step.args]]\nargs = []\n",
        )
        .unwrap_err();
        assert!(
            runner.contains("step `x`") && runner.contains("nope"),
            "{runner}"
        );
        assert!(!detect(&toml::from_str("schema = 1\n").unwrap()));
    }
}
