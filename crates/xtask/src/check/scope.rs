//! Gate scope and tier: which crates a diff selects and how much of the gate it needs.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use super::cargo_scope::{CargoInputs, cargo_selection, is_cargo_input};
use super::graph::{DocReaders, WorkspaceGraph};

/// Files at the repository root, or directories, whose change forces the whole workspace, except
/// that a root `Cargo.toml` or `Cargo.lock` change with read inputs narrows (`cargo_scope`).
const ROOT_CONFIG: [&str; 5] = [
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain.toml",
    "clippy.toml",
    "rustfmt.toml",
];

/// Which crates a diff makes the gate cover.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    /// Only fmt runs: the diff holds docs, experiments or markdown.
    None,
    /// The touched crates and their reverse dependencies, plus the crates selected without them
    /// (readers and tests-only owners, D374), sorted.
    Crates(Vec<String>),
    /// The whole workspace.
    All,
}

pub(super) fn is_root_config(path: &Path) -> bool {
    let first = path
        .components()
        .next()
        .and_then(|c| c.as_os_str().to_str());
    (path.components().count() == 1 && first.is_some_and(|f| ROOT_CONFIG.contains(&f)))
        || first == Some(".cargo")
}

/// A path that selects no crate unless one reads it: the manifest's `paths.unscoped` globs,
/// plus the light tier's scripts.
fn is_unscoped_input(path: &Path) -> bool {
    let paths = &crate::config::active().paths;
    crate::config::any_match(&paths.unscoped, path)
        || crate::config::any_match(&paths.scripts, path)
}

/// Whether `path` is a Rust file under `crates/<c>/tests/` or `crates/<c>/benches/` of the crate
/// whose directory is `dir`: it builds only that crate's test targets, so its reverse
/// dependencies are not selected (D374 tests-only class). A fixture or golden file there stays a
/// code input, since other crates and the fuzz seeds read those by path.
pub(super) fn is_test_target(path: &Path, dir: &str) -> bool {
    path.extension().is_some_and(|e| e == "rs")
        && path
            .strip_prefix(dir)
            .is_ok_and(|rest| rest.starts_with("tests") || rest.starts_with("benches"))
}

/// The crates a diff selects: `owners` take their reverse dependencies, `own` do not.
#[derive(Default)]
struct Touched {
    owners: BTreeSet<String>,
    own: BTreeSet<String>,
}

fn propagate_dependents(graph: &WorkspaceGraph, touched: &mut BTreeSet<String>) {
    loop {
        let before = touched.len();
        for c in &graph.crates {
            if c.deps.iter().any(|d| touched.contains(d)) {
                touched.insert(c.name.clone());
            }
        }
        if touched.len() == before {
            return;
        }
    }
}

/// The direct selection before expanding reverse dependencies; `None` widens to all crates.
fn touched_crates(
    changed: &[PathBuf],
    graph: &WorkspaceGraph,
    readers: &DocReaders,
    cargo: &CargoInputs,
) -> Option<Touched> {
    // A root `Cargo.toml` or `Cargo.lock` change selects its owners, or the whole workspace when
    // it cannot be narrowed.
    let mut touched = Touched {
        owners: cargo_selection(changed, cargo, graph).ok()?,
        own: BTreeSet::new(),
    };
    for path in changed {
        if is_cargo_input(path) {
            touched.own.extend(readers.crates_reading(path));
            continue;
        }
        if is_root_config(path) {
            return None;
        }
        // The heavy tier selects every train-only crate. A crate that names the path (a docs page, a script, an `include_str!` target) reads
        // it and runs its own tests; its reverse dependencies do not (D374).
        if !path.starts_with("crates") {
            touched.own.extend(readers.crates_reading(path));
        }
        // A path the manifest names as a package's input (`packages.inputs`) selects that
        // package, and the crate whose directory holds it, as owners.
        let config = crate::config::active();
        let inputs: Vec<&String> = config
            .packages
            .inputs
            .iter()
            .filter(|(package, globs)| {
                crate::config::any_match(globs, path)
                    && graph.crates.iter().any(|c| &c.name == *package)
            })
            .map(|(package, _)| package)
            .collect();
        if !inputs.is_empty() {
            touched.owners.extend(inputs.into_iter().cloned());
            if path == Path::new(&config.paths.heavy_tests) {
                touched.owners.extend(
                    graph
                        .crates
                        .iter()
                        .filter(|c| c.train_only)
                        .map(|c| c.name.clone()),
                );
            }
            if let Some(owner) = graph.crates.iter().find(|c| path.starts_with(&c.dir)) {
                touched.owners.insert(owner.name.clone());
            }
            continue;
        }
        if path == Path::new(&config.paths.heavy_tests) {
            touched.owners.extend(
                graph
                    .crates
                    .iter()
                    .filter(|c| c.train_only)
                    .map(|c| c.name.clone()),
            );
            continue;
        }
        // A crate-local Markdown is a build input only when a crate reads it (an `include_str!`,
        // rustdoc inclusion or build script, D374 class 1): the readers run their own tests, and
        // an unread one selects no crate, so it never adds the owning crate.
        if path.extension().is_some_and(|ext| ext == "md")
            && graph.crates.iter().any(|c| path.starts_with(&c.dir))
        {
            touched.own.extend(readers.crates_reading(path));
            continue;
        }
        match graph.crates.iter().find(|c| path.starts_with(&c.dir)) {
            // A test target's crate and any crate that names it run their own tests.
            Some(owner) if is_test_target(path, &owner.dir) => {
                touched.own.insert(owner.name.clone());
                touched.own.extend(readers.crates_reading(path));
            }
            Some(owner) => {
                touched.owners.insert(owner.name.clone());
            }
            None if is_unscoped_input(path) => {}
            None => return None,
        }
    }
    Some(touched)
}

/// Returns directly touched owners and reader crates, before expanding reverse dependencies.
///
/// Includes the owner of a fuzz input. When an input forces
/// workspace scope, returns every crate so uncertain inputs cannot narrow lib clippy coverage.
#[must_use]
pub fn direct_crates(
    changed: &[PathBuf],
    graph: &WorkspaceGraph,
    readers: &DocReaders,
    cargo: &CargoInputs,
) -> BTreeSet<String> {
    touched_crates(changed, graph, readers, cargo).map_or_else(
        || graph.crates.iter().map(|c| c.name.clone()).collect(),
        |t| t.owners.union(&t.own).cloned().collect(),
    )
}

/// Decides the gate scope for the changed files (paths relative to the root).
///
/// A root `Cargo.toml` or `Cargo.lock` change selects, as owners, the crates `cargo` says it
/// affects (#4943): a changed workspace lock entry selects its crate, any other changed lock
/// entry or `[workspace.dependencies]` entry the crates that reach it in the lock, and a
/// `default-members` change its crate. [`CargoInputs::Unread`], a parse failure, an ambiguity, a
/// change anywhere else in the manifest, an added or removed `default-members` key or an empty
/// selection gives `All`. Other root config, or any other non-crate path outside the manifest's
/// `paths.unscoped` and `paths.scripts` globs, gives `All`. The heavy-tier file selects every
/// train-only crate. An unscoped path selects the crates in `readers` that name it, without their
/// reverse dependencies; one no crate names stays inert, since nothing says what it affects. A
/// Rust file under a crate's `tests/` or `benches/` selects that crate and its readers, without
/// reverse dependencies (D374). Otherwise the touched crates plus every crate that depends on
/// them, directly or not. A crate-local Markdown selects only the crates that read it, and no
/// crate when none does.
#[must_use]
pub fn scope_for(
    changed: &[PathBuf],
    graph: &WorkspaceGraph,
    readers: &DocReaders,
    cargo: &CargoInputs,
) -> Scope {
    let Some(Touched { mut owners, own }) = touched_crates(changed, graph, readers, cargo) else {
        return Scope::All;
    };
    if owners.is_empty() && own.is_empty() {
        return Scope::None;
    }
    propagate_dependents(graph, &mut owners);
    owners.extend(own);
    Scope::Crates(owners.into_iter().collect())
}

/// How much of the gate a diff needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    /// In practice docs, experiments and markdown: no crate reads a changed path, so only text,
    /// docs and spec checks run (plus the script checks for `scripts/` Python and shell).
    Light,
    /// A crate, a Cargo input or an unknown path changed: the scoped build and tests.
    Full,
}

/// The tier a diff selects and the reason the gate prints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TierChoice {
    /// The tier.
    pub tier: Tier,
    /// One line saying why.
    pub reason: String,
}

/// Picks the tier for the changed files. Light only when [`scope_for`] selects no crate, so a
/// non-Markdown crate path, a crate Markdown a crate reads, a Cargo input, a doc or script a
/// crate reads (including `include_str!` targets) and every unknown path keep the full tier; the
/// reason names the reading crates. An empty diff is light. Unread `clients/` inputs and unread
/// crate-local Markdown stay light, the latter named `markdown, no reader` in the reason. A root `Cargo.toml` or `Cargo.lock` change never
/// narrows to no crate, so it is always full.
#[must_use]
pub fn tier_for(
    changed: &[PathBuf],
    graph: &WorkspaceGraph,
    readers: &DocReaders,
    cargo: &CargoInputs,
) -> TierChoice {
    if changed.is_empty() {
        return TierChoice {
            tier: Tier::Light,
            reason: "empty diff".to_owned(),
        };
    }
    if scope_for(changed, graph, readers, cargo) == Scope::None {
        let unread = changed
            .iter()
            .filter(|p| {
                p.extension().is_some_and(|ext| ext == "md")
                    && graph.crates.iter().any(|c| p.starts_with(&c.dir))
            })
            .map(|p| format!("{}: markdown, no reader", p.display()))
            .collect::<Vec<_>>()
            .join(", ");
        let reason = format!(
            "{} changed paths, none a Rust or Cargo input",
            changed.len()
        );
        return TierChoice {
            tier: Tier::Light,
            reason: if unread.is_empty() {
                reason
            } else {
                format!("{reason}; {unread}")
            },
        };
    }
    let first = changed
        .iter()
        .find(|p| scope_for(std::slice::from_ref(*p), graph, readers, cargo) != Scope::None);
    TierChoice {
        tier: Tier::Full,
        reason: first.map_or_else(
            || "changed paths together select crates".to_owned(),
            |p| {
                let readers = readers.crates_reading(p);
                if readers.is_empty() {
                    format!("{} is a Rust or Cargo input or unknown", p.display())
                } else {
                    format!("{} is read by {}", p.display(), readers.join(", "))
                }
            },
        ),
    }
}
