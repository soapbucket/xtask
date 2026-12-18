//! `check pr --tests touched` and `--test-name` (#5840): the nextest scope of the modules a diff
//! touches, the durability or format paths that keep the full scope, and the named tests that
//! run apart from it.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Component, Path, PathBuf};

use syn::visit::Visit;

use super::base_red::{Binary, PathDecl, Target, TargetKind, map_file, path_decls};
use super::cargo_scope::CargoInputs;
use super::graph::{DocReaders, WorkspaceGraph};
use super::scope::{Scope, scope_for};
use super::steps as spec;
use super::{Runner, Step, binary_package};
use crate::config::Role;
use crate::test_budget;

/// The nextest profile of the named-tests step: no `default-filter`, so a named heavy test runs,
/// and a `JUnit` report that the named-report step reads.
pub const NAMED_PROFILE: &str = "named";

fn tokens(lower: &str) -> impl Iterator<Item = &str> {
    lower.split(['/', '_', '.', '-']).filter(|t| !t.is_empty())
}

/// Whether `path` is a durability or format path: its lowercase form matches a
/// `[durability].globs` entry or holds a `[durability].tokens` entry as a whole token. Such a
/// path keeps the full test scope and the steps plain `check pr` otherwise defers to
/// `check batch`.
#[must_use]
pub fn durability_or_format(path: &Path) -> bool {
    let durability = &crate::config::active().durability;
    let lower = path.to_string_lossy().to_lowercase();
    crate::config::any_match(&durability.globs, Path::new(&lower))
        || tokens(&lower).any(|t| durability.tokens.iter().any(|d| d == t))
}

/// What `--tests touched` selected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Tests {
    /// The current test step, for the reason given.
    Scope(String),
    /// A narrowed test step.
    Touched(Touched),
}

/// The narrowed test step: its packages, its nextest filter and the in-scope binaries it skips.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Touched {
    pub(super) packages: Vec<String>,
    pub(super) filter: String,
    pub(super) skipped: Vec<String>,
}

/// One changed source module: its crate and module path inside the crate.
struct Module {
    krate: String,
    path: Vec<String>,
}

/// The diff, scope and reader table `--tests touched` maps.
pub(super) struct Diff<'a> {
    pub(super) changed: &'a [PathBuf],
    pub(super) graph: &'a WorkspaceGraph,
    pub(super) scope: &'a Scope,
    pub(super) readers: Option<&'a DocReaders>,
    pub(super) cargo: &'a CargoInputs,
}

fn parts(path: &Path) -> Option<Vec<&str>> {
    path.components()
        .map(|c| match c {
            Component::Normal(part) => part.to_str(),
            Component::Prefix(_)
            | Component::RootDir
            | Component::CurDir
            | Component::ParentDir => None,
        })
        .collect()
}

/// The module path of a source under `src/` (`parts` after `src`): `None` for a crate root
/// (`lib.rs`, `main.rs`, anything under `bin/`). A `mod.rs` names its directory and a
/// `<stem>_tests.rs` sibling names `<stem>`, whose tests it holds.
fn src_module(parts: &[&str]) -> Option<Vec<String>> {
    if matches!(parts, ["lib.rs" | "main.rs"] | ["bin", ..]) {
        return None;
    }
    module_of(parts, true)
}

/// Most siblings live under their stem or `<stem>_tests`. Follow explicit declarations too,
/// including a test file nested inside a second `#[path]` module.
pub(super) fn sibling_modules(
    runner: &mut dyn Runner,
    src: &Path,
    files: &[PathBuf],
) -> Result<BTreeMap<PathBuf, Vec<String>>, String> {
    let mut declarations = BTreeMap::new();
    for file in files {
        let text = runner
            .read_file(&file.to_string_lossy())?
            .ok_or_else(|| format!("{} not found", file.display()))?;
        if text.contains("#[path") {
            for (path, decl) in path_decls(file, &text)? {
                declarations.entry(path).or_insert_with(Vec::new).push(decl);
            }
        }
    }
    // Only the module path matters here. The nextest filter covers both lib and bin targets.
    let target = Target {
        package: String::new(),
        name: String::new(),
        kind: TargetKind::Lib,
        src: src.join("lib.rs"),
    };
    let mut siblings = BTreeMap::new();
    for file in files
        .iter()
        .filter(|p| p.to_string_lossy().ends_with("_tests.rs"))
    {
        let relative = file.strip_prefix(src).map_err(|e| e.to_string())?;
        let mut prefix = parts(relative)
            .and_then(|p| src_module(&p))
            .ok_or_else(|| format!("no source module for {}", file.display()))?;
        if declarations.contains_key(file) {
            let paths = map_file(std::slice::from_ref(&target), &declarations, file)?;
            let [(_, declared)] = paths.as_slice() else {
                return Err(format!("ambiguous module for {}", file.display()));
            };
            if !declared.starts_with(&prefix) {
                prefix.clone_from(declared);
            }
        }
        siblings.insert(file.clone(), prefix);
    }
    Ok(siblings)
}

fn module_of(parts: &[&str], sibling: bool) -> Option<Vec<String>> {
    let (last, dirs) = parts.split_last()?;
    let stem = last.strip_suffix(".rs")?;
    let mut path: Vec<String> = dirs.iter().map(|d| (*d).to_owned()).collect();
    if stem != "mod" {
        let stem = if sibling {
            stem.strip_suffix("_tests")
                .filter(|s| !s.is_empty())
                .unwrap_or(stem)
        } else {
            stem
        };
        path.push(stem.to_owned());
    }
    (!path.is_empty()).then_some(path)
}

/// The integration binary a file under `<crate>/tests/` belongs to and its module inside it
/// (`None` for the binary root or a single-file binary), or `None` when no binary holds it.
fn test_binary(
    rest: &[&str],
    binaries: &BTreeSet<String>,
) -> Option<(String, Option<Vec<String>>)> {
    match rest {
        [file] => Some((file.strip_suffix(".rs")?.to_owned(), None)),
        [dir, inner @ ..] if binaries.contains(*dir) => {
            let module = if matches!(inner, ["main.rs"]) {
                None
            } else {
                Some(module_of(inner, false)?)
            };
            Some(((*dir).to_owned(), module))
        }
        _ => None,
    }
}

/// The integration binaries of one crate's `tests/` listing: `tests/<x>.rs` and `tests/<x>/main.rs`.
fn binaries_of(dir: &str, files: &[PathBuf]) -> BTreeSet<String> {
    files
        .iter()
        .filter_map(|f| parts(f.strip_prefix(dir).ok()?))
        .filter_map(|p| match p.as_slice() {
            ["tests", file] => file.strip_suffix(".rs").map(str::to_owned),
            ["tests", bin, "main.rs"] => Some((*bin).to_owned()),
            _ => None,
        })
        .collect()
}

type IntegrationHome = (String, Option<Vec<String>>);

/// The binaries and modules of each integration test file a `#[path]` attribute declares, such
/// as `#[path = "records_fusi.rs"] mod documents;` in `tests/it/main.rs`: the file runs as
/// `documents::`, not under its stem. A module of `None` is the binary root. A declaration from a
/// file under no binary keeps the file's place under its binary.
fn integration_aliases(
    dir: &str,
    binaries: &BTreeSet<String>,
    texts: &BTreeMap<&PathBuf, String>,
) -> Result<BTreeMap<PathBuf, Vec<IntegrationHome>>, String> {
    let mut declarations: BTreeMap<PathBuf, Vec<PathDecl>> = BTreeMap::new();
    for (file, text) in texts.iter().filter(|(_, text)| text.contains("#[path")) {
        for (path, decl) in path_decls(file, text)? {
            declarations.entry(path).or_default().push(decl);
        }
    }
    let tests = Path::new(dir).join("tests");
    let targets: Vec<Target> = binaries
        .iter()
        .map(|binary| {
            let single = tests.join(format!("{binary}.rs"));
            Target {
                package: String::new(),
                name: binary.clone(),
                kind: TargetKind::Test,
                src: if texts.contains_key(&single) {
                    single
                } else {
                    tests.join(binary).join("main.rs")
                },
            }
        })
        .collect();
    let mut aliases = BTreeMap::new();
    for file in declarations.keys() {
        let Ok(mapped) = map_file(&targets, &declarations, file) else {
            continue;
        };
        let homes: Vec<IntegrationHome> = mapped
            .into_iter()
            .filter_map(|(binary, module)| match binary {
                Binary::Test(_, name) => Some((name, (!module.is_empty()).then_some(module))),
                Binary::Lib(_) => None,
            })
            .collect();
        if !homes.is_empty() {
            aliases.insert(file.clone(), homes);
        }
    }
    Ok(aliases)
}

/// The current test scope, for `reason`.
fn full(reason: String) -> Tests {
    Tests::Scope(reason)
}

fn integration_term(binary: &str, module: Option<&[String]>) -> String {
    module.map_or_else(
        || format!("binary_id(={binary})"),
        |m| format!("(binary_id(={binary}) & test(/^{}::/))", m.join("::")),
    )
}

/// `--tests touched`: the packages, filter and skipped binaries for the modules `diff` touches,
/// or the current scope and why. Every listing or read failure keeps the current scope.
pub(super) fn touched(runner: &mut dyn Runner, diff: &Diff<'_>) -> Tests {
    if let Some(p) = diff.changed.iter().find(|p| durability_or_format(p)) {
        return full(format!("durability or format path {}", p.display()));
    }
    let names = match diff.scope {
        Scope::Crates(names) => names,
        Scope::All => return full("scope all".to_owned()),
        Scope::None => return full("scope none".to_owned()),
    };
    let Some(readers) = diff.readers else {
        return full("reader scan failed".to_owned());
    };
    let mut modules: Vec<Module> = Vec::new();
    let mut siblings = BTreeMap::new();
    // Changed integration test files: crate, path under the crate.
    let mut tests: Vec<(String, Vec<String>)> = Vec::new();
    for p in diff.changed {
        let Some(owner) = diff.graph.crates.iter().find(|c| p.starts_with(&c.dir)) else {
            if scope_for(std::slice::from_ref(p), diff.graph, readers, diff.cargo) != Scope::None {
                return full(format!("{} selects crates by path", p.display()));
            }
            continue;
        };
        let read_by = readers.crates_reading(p);
        if !read_by.is_empty() {
            return full(format!("{} is read by {}", p.display(), read_by.join(",")));
        }
        let rest = p.strip_prefix(&owner.dir).ok().and_then(parts);
        let rest = rest.unwrap_or_default();
        if p.extension().is_some_and(|e| e == "md") {
            // An unread crate-local page selects no crate and runs no test.
            continue;
        }
        match rest.as_slice() {
            ["src", inner @ ..] if p.extension().is_some_and(|e| e == "rs") => {
                let path = if p.to_string_lossy().ends_with("_tests.rs") {
                    let paths = siblings
                        .entry(&owner.dir)
                        .or_insert_with(|| runner.sibling_modules(&owner.dir));
                    let paths = match paths {
                        Ok(paths) => paths,
                        Err(why) => return full(format!("{}: {why}", p.display())),
                    };
                    let Some(path) = paths.get(p) else {
                        return full(format!("no source module for {}", p.display()));
                    };
                    path.clone()
                } else if let Some(path) = src_module(inner) {
                    path
                } else {
                    return full(format!("crate root {}", p.display()));
                };
                modules.push(Module {
                    krate: owner.name.clone(),
                    path,
                });
            }
            ["tests", inner @ ..] if p.extension().is_some_and(|e| e == "rs") => {
                if matches!(inner, [_, "main.rs"]) {
                    return full(format!("crate root {}", p.display()));
                }
                tests.push((
                    owner.name.clone(),
                    inner.iter().map(|s| (*s).to_owned()).collect(),
                ));
            }
            _ => {
                return full(format!(
                    "{} is not a Rust source under src/ or tests/",
                    p.display()
                ));
            }
        }
    }
    let mut terms: BTreeSet<String> = BTreeSet::new();
    let mut packages: BTreeSet<String> = BTreeSet::new();
    let mut targeted: BTreeSet<String> = BTreeSet::new();
    for module in &modules {
        terms.insert(format!(
            "(package({}) & (kind(lib) | kind(bin)) & test(/^{}(_tests)?::/))",
            module.krate,
            module.path.join("::")
        ));
        packages.insert(module.krate.clone());
        targeted.insert(module.krate.clone());
    }
    let mut every: Vec<String> = Vec::new();
    for name in names {
        let Some(krate) = diff.graph.crates.iter().find(|c| &c.name == name) else {
            continue;
        };
        let files = match runner.test_sources(&krate.dir) {
            Ok(files) => files,
            Err(why) => return full(format!("test sources of {name} not listed ({why})")),
        };
        let binaries = binaries_of(&krate.dir, &files);
        every.push(name.clone());
        every.extend(binaries.iter().map(|b| format!("{name}::{b}")));
        let changed_here: Vec<&Vec<String>> = tests
            .iter()
            .filter(|(owner, _)| owner == name)
            .map(|(_, inner)| inner)
            .collect();
        if modules.is_empty() && changed_here.is_empty() {
            continue;
        }
        let mut texts: BTreeMap<&PathBuf, String> = BTreeMap::new();
        for file in &files {
            match runner.read_file(&file.to_string_lossy()) {
                Ok(Some(text)) => {
                    texts.insert(file, text);
                }
                Ok(None) => return full(format!("{} not found", file.display())),
                Err(why) => return full(format!("{} unreadable ({why})", file.display())),
            }
        }
        let aliases = match integration_aliases(&krate.dir, &binaries, &texts) {
            Ok(aliases) => aliases,
            Err(why) => return full(format!("test modules of {name} not mapped ({why})")),
        };
        // A path declaration can reach outside the binary directory, e.g. tests/support/.
        let homes = |file: &Path, inner: &[&str]| {
            aliases
                .get(file)
                .cloned()
                .or_else(|| test_binary(inner, &binaries).map(|home| vec![home]))
        };
        for inner in changed_here {
            let refs: Vec<&str> = inner.iter().map(String::as_str).collect();
            let file = Path::new(&krate.dir).join("tests").join(inner.join("/"));
            let Some(mapped) = homes(&file, &refs) else {
                return full(format!(
                    "{}/tests/{} is in no test binary",
                    krate.dir,
                    inner.join("/")
                ));
            };
            for (binary, module) in mapped {
                let id = format!("{name}::{binary}");
                terms.insert(integration_term(&id, module.as_deref()));
                packages.insert(name.clone());
                targeted.insert(id);
            }
        }
        if modules.is_empty() {
            continue;
        }
        for (file, text) in &texts {
            let Some(rest) = file
                .strip_prefix(&krate.dir)
                .ok()
                .and_then(parts)
                .and_then(|p| p.split_first().map(|(_, r)| r.to_vec()))
            else {
                continue;
            };
            let Some(mapped) = homes(file, &rest) else {
                continue;
            };
            if modules.iter().any(|m| references(text, &m.krate, &m.path)) {
                for (binary, module) in mapped {
                    let id = format!("{name}::{binary}");
                    terms.insert(integration_term(&id, module.as_deref()));
                    packages.insert(name.clone());
                    targeted.insert(id);
                }
            }
        }
    }
    if terms.is_empty() {
        return full("no test maps to the diff".to_owned());
    }
    Tests::Touched(Touched {
        packages: packages.into_iter().collect(),
        filter: terms.into_iter().collect::<Vec<_>>().join(" | "),
        skipped: every
            .into_iter()
            .filter(|b| !targeted.contains(b))
            .collect(),
    })
}

/// Whether the Rust source `text` references the module `path` of crate `krate`: its text holds
/// `krate::path`, or a `use` tree or path flattens to one starting with it. A source that does
/// not parse, or that globs or renames the crate itself, references every module.
#[must_use]
pub fn references(text: &str, krate: &str, path: &[String]) -> bool {
    let mut target = vec![krate.replace('-', "_")];
    target.extend(path.iter().cloned());
    if text.contains(&target.join("::")) {
        return true;
    }
    let Ok(file) = syn::parse_file(text) else {
        return true;
    };
    let mut finder = Finder {
        target: &target,
        found: false,
    };
    finder.visit_file(&file);
    finder.found
}

struct Finder<'a> {
    target: &'a [String],
    found: bool,
}

impl Finder<'_> {
    /// A flattened `use` path: it reaches the target when it starts with it, or when it is a
    /// module above the target inside the crate.
    fn check(&mut self, full: &[String]) {
        let len = full.len().min(self.target.len());
        if full.len() >= 2 && full.get(..len) == self.target.get(..len) {
            self.found = true;
        }
    }

    fn tree(&mut self, prefix: &mut Vec<String>, tree: &syn::UseTree) {
        match tree {
            syn::UseTree::Path(p) => {
                prefix.push(p.ident.to_string());
                self.tree(prefix, &p.tree);
                prefix.pop();
            }
            syn::UseTree::Name(n) => {
                prefix.push(n.ident.to_string());
                self.check(prefix);
                prefix.pop();
            }
            syn::UseTree::Rename(r) => {
                let ident = r.ident.to_string();
                let crate_itself = (prefix.is_empty() && self.target.first() == Some(&ident))
                    || (ident == "self"
                        && prefix.as_slice() == self.target.get(..1).unwrap_or(&[]));
                if crate_itself {
                    self.found = true;
                }
                prefix.push(ident);
                self.check(prefix);
                prefix.pop();
            }
            syn::UseTree::Glob(_) => {
                let len = prefix.len().min(self.target.len());
                if !prefix.is_empty() && prefix.get(..len) == self.target.get(..len) {
                    self.found = true;
                }
            }
            syn::UseTree::Group(g) => {
                for item in &g.items {
                    self.tree(prefix, item);
                }
            }
        }
    }
}

impl<'ast> Visit<'ast> for Finder<'_> {
    fn visit_item_use(&mut self, i: &'ast syn::ItemUse) {
        self.tree(&mut Vec::new(), &i.tree);
    }

    fn visit_path(&mut self, i: &'ast syn::Path) {
        let parts: Vec<String> = i.segments.iter().map(|s| s.ident.to_string()).collect();
        if parts.starts_with(self.target) {
            self.found = true;
        }
        syn::visit::visit_path(self, i);
    }
}

/// Splits a `--test-name` value into its crate and the test path inside it.
///
/// # Errors
///
/// Returns a usage message for a name with fewer than two `::` parts, an empty part or a
/// character a nextest name filter would need to quote.
pub fn parse_test_name(name: &str) -> Result<(String, String), String> {
    let plain = !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b':' | b'-'));
    match name.split_once("::") {
        Some((krate, path))
            if plain && !krate.is_empty() && path.split("::").all(|s| !s.is_empty()) =>
        {
            Ok((krate.to_owned(), path.to_owned()))
        }
        _ => Err(format!(
            "--test-name {name}: expected <crate>::<path>::<test>, at least two parts"
        )),
    }
}

/// The named-tests step and its named-report step for `names` (each already accepted by
/// [`parse_test_name`]): every name in one exact-name filter, ignored tests included.
///
/// # Errors
///
/// Returns a message when the manifest declares no step for either role.
pub(super) fn named_steps(names: &[String]) -> Result<[Step; 2], String> {
    let step = |role: Role, key: &str| {
        spec::name_of(role).ok_or_else(|| {
            format!(
                "--test-name needs a [[step]] with role = \"{key}\" in {}",
                crate::config::FILE
            )
        })
    };
    let tests = step(Role::NamedTests, "named-tests")?;
    let report = step(Role::NamedReport, "named-report")?;
    let mut packages: Vec<String> = Vec::new();
    let mut terms: Vec<String> = Vec::new();
    for name in names {
        if let Ok((krate, path)) = parse_test_name(name) {
            terms.push(format!("(package({krate}) & test(={path}))"));
            if !packages.contains(&krate) {
                packages.push(krate);
            }
        }
    }
    let mut args: Vec<String> = ["nextest", "run", "--locked"].map(str::to_owned).to_vec();
    for krate in packages {
        args.extend(["-p".to_owned(), krate]);
    }
    args.extend(
        [
            "--profile",
            NAMED_PROFILE,
            "--run-ignored",
            "all",
            "--no-tests",
            "fail",
            "-E",
        ]
        .map(str::to_owned),
    );
    args.push(terms.join(" | "));
    Ok([
        Step {
            name: tests,
            args,
            target: None,
            rustdocflags: false,
            program: None,
        },
        Step {
            name: report,
            args: names.to_vec(),
            target: None,
            rustdocflags: false,
            program: None,
        },
    ])
}

/// The names in `names` that no case of a `JUnit` report ran: a case matches a name when its
/// binary id belongs to the name's crate and its test name is the rest of the name.
#[must_use]
pub fn missing_named<'a>(cases: &[test_budget::Case], names: &'a [String]) -> Vec<&'a str> {
    names
        .iter()
        .filter(|name| {
            !parse_test_name(name).is_ok_and(|(krate, path)| {
                cases
                    .iter()
                    .any(|(binary, test, _)| binary_package(binary) == krate && *test == path)
            })
        })
        .map(String::as_str)
        .collect()
}

/// The `test-named-report` step: fails when the `named` report is missing or unreadable, or
/// lacks a named test.
///
/// # Errors
///
/// Returns a message when `diagnostics` cannot be written.
pub(super) fn check_named_report(
    root: &Path,
    names: &[String],
    diagnostics: &mut dyn Write,
) -> Result<bool, String> {
    let report = spec::name_of(Role::NamedReport).unwrap_or("named-report");
    let path = test_budget::junit_path(root, NAMED_PROFILE);
    let cases = std::fs::read_to_string(&path)
        .map_err(|e| e.to_string())
        .and_then(|xml| test_budget::junit_cases(&xml));
    let cases = match cases {
        Ok(cases) => cases,
        Err(why) => {
            writeln!(
                diagnostics,
                "{report}: cannot verify {} without a readable report at {} ({why})",
                names.join(", "),
                path.display(),
            )
            .map_err(|e| e.to_string())?;
            return Ok(false);
        }
    };
    let missing = missing_named(&cases, names);
    for name in &missing {
        writeln!(
            diagnostics,
            "{report}: {name} is not in {}; no test by that name ran",
            path.display()
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(missing.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn case(binary: &str, name: &str) -> test_budget::Case {
        (binary.to_owned(), name.to_owned(), 1.0)
    }

    #[test]
    fn missing_report_identifies_every_requested_test() {
        let root = crate::tempdir::TempDir::with_prefix("missing-named").unwrap();
        let names = ["nimbus::writes".to_owned(), "ember::reads".to_owned()];
        let mut log = Vec::new();
        assert!(!check_named_report(root.path(), &names, &mut log).unwrap());
        let log = String::from_utf8(log).unwrap();
        for name in names {
            assert!(log.contains(&name), "{log}");
        }
    }

    #[test]
    fn missing_named_lists_tests_absent_from_the_report() {
        let names = [
            "nimbus::api::json_parse::tests::gemoga_dopode_and_dusuve".to_owned(),
            "nimbus::lemma_model::lemma_basudo_model_sofifi_kuzavo".to_owned(),
            "ivy::quarry::latency::fatu_letobi_lugigo".to_owned(),
        ];
        let cases = [
            case("nimbus", "api::json_parse::tests::gemoga_dopode_and_dusuve"),
            case(
                "nimbus::it",
                "lemma_model::lemma_basudo_model_sofifi_kuzavo",
            ),
            case("ivy::it", "quarry::latency::fatu_letobi_lugigo"),
        ];
        assert_eq!(missing_named(&cases, &names), Vec::<&str>::new());
        // A case of another crate or another test name does not stand in for a named test.
        let others = [
            case("quarry", "api::json_parse::tests::gemoga_dopode_and_dusuve"),
            case("nimbus::it", "lemma_model::lemma_basudo_model_sofifi"),
            case("ivy::it", "quarry::latency::fatu_letobi_lugigo"),
        ];
        assert_eq!(
            missing_named(&others, &names),
            [names[0].as_str(), names[1].as_str()]
        );
        assert_eq!(missing_named(&[], &names).len(), 3);
    }
}
