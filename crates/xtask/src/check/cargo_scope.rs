//! Which crates a root `Cargo.toml` or `Cargo.lock` change selects (#4943).
//!
//! Both files are read as TOML at the merge base and in the working tree; no `cargo metadata`
//! call, since `Cargo.lock` already holds the full resolve (every package with its
//! `dependencies` list, every kind and target included). Anything this module cannot classify
//! returns the reason, and the caller widens to the whole workspace.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use super::graph::WorkspaceGraph;

/// The root manifest, relative to the workspace root.
pub(super) const MANIFEST: &str = "Cargo.toml";
/// The root lock file, relative to the workspace root.
pub(super) const LOCK: &str = "Cargo.lock";

/// The keys a `[[package]]` entry may carry; any other key widens to all.
const PACKAGE_KEYS: [&str; 5] = ["name", "version", "source", "checksum", "dependencies"];

/// One root Cargo file at the merge base and in the working tree; `None` on a side where it does
/// not exist.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BaseHead {
    /// The text at the merge base.
    pub base: Option<String>,
    /// The text in the working tree.
    pub head: Option<String>,
}

/// The root Cargo files a diff's Cargo inputs are judged on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum CargoInputs {
    /// Not read: a root `Cargo.toml` or `Cargo.lock` change selects the whole workspace (today's
    /// rule).
    #[default]
    Unread,
    /// Both files, read when the diff changes either.
    Read {
        /// The root `Cargo.toml`.
        manifest: BaseHead,
        /// The root `Cargo.lock`.
        lock: BaseHead,
    },
}

/// Whether `path` is the root `Cargo.toml` or `Cargo.lock`, the two files this module narrows.
pub(super) fn is_cargo_input(path: &Path) -> bool {
    path == Path::new(MANIFEST) || path == Path::new(LOCK)
}

/// A narrowed selection and the counts the `cargo scope:` line prints.
struct Selection {
    crates: BTreeSet<String>,
    lock_packages: usize,
    dependency_entries: usize,
}

/// The crates a root `Cargo.toml` and `Cargo.lock` change selects as owners, before reverse
/// dependents; empty when neither changed.
///
/// # Errors
///
/// Returns the reason the change selects the whole workspace (unread inputs, a parse failure,
/// an ambiguity, a change outside the narrowed sections, or an empty selection).
pub(super) fn cargo_selection(
    changed: &[PathBuf],
    inputs: &CargoInputs,
    graph: &WorkspaceGraph,
) -> Result<BTreeSet<String>, String> {
    select(changed, inputs, graph).map(|s| s.map_or_default(|s| s.crates))
}

/// The `cargo scope:` line for a diff that changes a root Cargo input; `None` otherwise.
pub(super) fn cargo_scope_line(
    changed: &[PathBuf],
    inputs: &CargoInputs,
    graph: &WorkspaceGraph,
) -> Option<String> {
    match select(changed, inputs, graph) {
        Ok(None) => None,
        Ok(Some(s)) => Some(format!(
            "cargo scope: {} ({} lock packages changed, {} workspace dependency entries)",
            s.crates.iter().cloned().collect::<Vec<_>>().join(","),
            s.lock_packages,
            s.dependency_entries
        )),
        Err(why) => Some(format!("cargo scope: all ({why})")),
    }
}

/// [`cargo_selection`] with its counts; `Ok(None)` when no root Cargo input changed.
fn select(
    changed: &[PathBuf],
    inputs: &CargoInputs,
    graph: &WorkspaceGraph,
) -> Result<Option<Selection>, String> {
    if !changed.iter().any(|p| is_cargo_input(p)) {
        return Ok(None);
    }
    let CargoInputs::Read { manifest, lock } = inputs else {
        return Err("cargo inputs unread".to_owned());
    };
    let base_lock = Lock::parse("base", lock.base.as_deref())?;
    let head_lock = Lock::parse("head", lock.head.as_deref())?;
    if base_lock.version != head_lock.version {
        return Err(format!("{LOCK} version changed"));
    }
    let base_members = base_lock.members(graph, false)?;
    let head_members = head_lock.members(graph, true)?;
    let mut crates = BTreeSet::new();

    // Lock rule: a changed workspace entry selects its crate; any other changed entry selects
    // the crates that reach it on the side or sides where it exists.
    let keys: BTreeSet<&Key> = base_lock
        .entries
        .keys()
        .chain(head_lock.entries.keys())
        .collect();
    let mut base_targets = BTreeSet::new();
    let mut head_targets = BTreeSet::new();
    let mut lock_packages = 0;
    for key in keys {
        let (before, after) = (base_lock.entries.get(key), head_lock.entries.get(key));
        if before == after {
            continue;
        }
        lock_packages += 1;
        if key.source.is_none() && graph.crates.iter().any(|c| c.name == key.name) {
            crates.insert(key.name.clone());
            continue;
        }
        if before.is_some() {
            base_targets.insert(key.clone());
        }
        if after.is_some() {
            head_targets.insert(key.clone());
        }
    }

    // Manifest rule: only `[workspace.dependencies]` and `default-members` may differ.
    let base_manifest = Manifest::parse("base", manifest.base.as_deref())?;
    let head_manifest = Manifest::parse("head", manifest.head.as_deref())?;
    if base_manifest.rest != head_manifest.rest {
        return Err(format!(
            "{MANIFEST} changed outside [workspace.dependencies] and default-members"
        ));
    }
    let names: BTreeSet<&String> = base_manifest
        .dependencies
        .keys()
        .chain(head_manifest.dependencies.keys())
        .collect();
    let mut dependency_entries = 0;
    for name in names {
        let (before, after) = (
            base_manifest.dependencies.get(name),
            head_manifest.dependencies.get(name),
        );
        if before == after {
            continue;
        }
        dependency_entries += 1;
        for value in [before, after].into_iter().flatten() {
            let package = dependency_package(name, value)?;
            base_targets.extend(base_lock.named(&package));
            head_targets.extend(head_lock.named(&package));
        }
    }
    // An absent `default-members` means every member, so only two lists compare entry by entry.
    match (
        &base_manifest.default_members,
        &head_manifest.default_members,
    ) {
        (None, None) => {}
        (Some(before), Some(after)) => {
            for entry in before.symmetric_difference(after) {
                let member = graph
                    .crates
                    .iter()
                    .find(|c| c.dir == *entry)
                    .ok_or_else(|| format!("default-members entry {entry} names no crate"))?;
                crates.insert(member.name.clone());
            }
        }
        (Some(_), None) | (None, Some(_)) => {
            return Err(format!("{MANIFEST} added or removed default-members"));
        }
    }

    crates.extend(base_lock.reaching(&base_members, &base_targets));
    crates.extend(head_lock.reaching(&head_members, &head_targets));
    // A Cargo input never narrows to nothing: a comment-only edit or an unused entry widens, so
    // every narrowed run still resolves the changed manifest and lock.
    if crates.is_empty() {
        return Err("no crate selected".to_owned());
    }
    Ok(Some(Selection {
        crates,
        lock_packages,
        dependency_entries,
    }))
}

/// The package a changed `[workspace.dependencies]` value names: its `package` key, else the
/// entry name.
///
/// # Errors
///
/// Returns the reason to widen for a `path` or `git` entry, or a form this module does not read.
fn dependency_package(name: &str, value: &toml::Value) -> Result<String, String> {
    match value {
        toml::Value::String(_) => Ok(name.to_owned()),
        toml::Value::Table(table) => {
            if table.contains_key("path") || table.contains_key("git") {
                return Err(format!(
                    "workspace dependency {name} has a path or git source"
                ));
            }
            match table.get("package") {
                None => Ok(name.to_owned()),
                Some(toml::Value::String(package)) => Ok(package.clone()),
                Some(other) => Err(format!(
                    "workspace dependency {name}: package must be a string, got {}",
                    other.type_str()
                )),
            }
        }
        other @ (toml::Value::Integer(_)
        | toml::Value::Float(_)
        | toml::Value::Boolean(_)
        | toml::Value::Datetime(_)
        | toml::Value::Array(_)) => Err(format!(
            "workspace dependency {name} must be a string or table, got {}",
            other.type_str()
        )),
    }
}

/// A lock entry's identity: `(name, version, source)`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    name: String,
    version: String,
    source: Option<String>,
}

/// One side's `Cargo.lock`: every entry whole, for comparison, and its resolved edges.
struct Lock {
    version: Option<toml::Value>,
    entries: BTreeMap<Key, toml::Table>,
    edges: BTreeMap<Key, Vec<Key>>,
}

/// A string field of a lock entry; `None` when absent.
fn lock_str<'a>(
    side: &str,
    entry: &'a toml::Table,
    field: &str,
) -> Result<Option<&'a str>, String> {
    match entry.get(field) {
        None => Ok(None),
        Some(toml::Value::String(s)) => Ok(Some(s)),
        Some(other) => Err(format!(
            "{side} {LOCK}: package {field} must be a string, got {}",
            other.type_str()
        )),
    }
}

impl Lock {
    /// Parses one side's lock text, refusing anything outside the narrowed shape.
    fn parse(side: &str, text: Option<&str>) -> Result<Self, String> {
        let text = text.ok_or_else(|| format!("{side} {LOCK} missing"))?;
        let table: toml::Table =
            toml::from_str(text).map_err(|e| format!("{side} {LOCK} does not parse: {e}"))?;
        if let Some(key) = table
            .keys()
            .find(|k| !matches!(k.as_str(), "version" | "package"))
        {
            return Err(format!("{side} {LOCK} has top-level {key}"));
        }
        let packages = match table.get("package") {
            None => &Vec::new(),
            Some(toml::Value::Array(packages)) => packages,
            Some(other) => {
                return Err(format!(
                    "{side} {LOCK}: package must be an array, got {}",
                    other.type_str()
                ));
            }
        };
        let mut entries = BTreeMap::new();
        let mut refs = Vec::new();
        for package in packages {
            let entry = package.as_table().ok_or_else(|| {
                format!(
                    "{side} {LOCK}: package entry must be a table, got {}",
                    package.type_str()
                )
            })?;
            if let Some(field) = entry.keys().find(|k| !PACKAGE_KEYS.contains(&k.as_str())) {
                return Err(format!("{side} {LOCK}: package has unread key {field}"));
            }
            let name = lock_str(side, entry, "name")?
                .ok_or_else(|| format!("{side} {LOCK}: package without a name"))?;
            let version = lock_str(side, entry, "version")?
                .ok_or_else(|| format!("{side} {LOCK}: package {name} without a version"))?;
            lock_str(side, entry, "checksum")?;
            let key = Key {
                name: name.to_owned(),
                version: version.to_owned(),
                source: lock_str(side, entry, "source")?.map(str::to_owned),
            };
            let deps = match entry.get("dependencies") {
                None => Vec::new(),
                Some(toml::Value::Array(deps)) => deps
                    .iter()
                    .map(|d| {
                        d.as_str().map(str::to_owned).ok_or_else(|| {
                            format!(
                                "{side} {LOCK}: dependency of {name} must be a string, got {}",
                                d.type_str()
                            )
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()?,
                Some(other) => {
                    return Err(format!(
                        "{side} {LOCK}: dependencies of {name} must be an array, got {}",
                        other.type_str()
                    ));
                }
            };
            if entries.insert(key.clone(), entry.clone()).is_some() {
                return Err(format!("{side} {LOCK}: package {name} {version} repeats"));
            }
            refs.push((key, deps));
        }
        let mut edges = BTreeMap::new();
        for (key, deps) in refs {
            let resolved = deps
                .iter()
                .map(|r| resolve(side, &entries, &key, r))
                .collect::<Result<Vec<_>, _>>()?;
            edges.insert(key, resolved);
        }
        Ok(Self {
            version: table.get("version").cloned(),
            entries,
            edges,
        })
    }

    /// Every entry named `name`, in any version or source.
    fn named(&self, name: &str) -> Vec<Key> {
        self.entries
            .keys()
            .filter(|k| k.name == name)
            .cloned()
            .collect()
    }

    /// Each graph crate's sourceless entry on this side. On the head side every graph crate must
    /// have exactly one; on the base side a new crate may have none.
    fn members(&self, graph: &WorkspaceGraph, head: bool) -> Result<Vec<(String, Key)>, String> {
        let side = if head { "head" } else { "base" };
        let mut members = Vec::new();
        for krate in &graph.crates {
            let found: Vec<&Key> = self
                .entries
                .keys()
                .filter(|k| k.source.is_none() && k.name == krate.name)
                .collect();
            match found.as_slice() {
                [key] => members.push((krate.name.clone(), (*key).clone())),
                [] if !head => {}
                [] => {
                    return Err(format!(
                        "{side} {LOCK} has no workspace entry for {}",
                        krate.name
                    ));
                }
                _ => {
                    return Err(format!(
                        "{side} {LOCK} has {} workspace entries for {}",
                        found.len(),
                        krate.name
                    ));
                }
            }
        }
        Ok(members)
    }

    /// The members that reach any of `targets` through this side's edges, directly or through
    /// other packages.
    fn reaching(&self, members: &[(String, Key)], targets: &BTreeSet<Key>) -> BTreeSet<String> {
        let mut found = BTreeSet::new();
        if targets.is_empty() {
            return found;
        }
        for (name, start) in members {
            let mut seen = BTreeSet::new();
            let mut stack: Vec<&Key> = self.edges.get(start).into_iter().flatten().collect();
            while let Some(key) = stack.pop() {
                if !seen.insert(key) {
                    continue;
                }
                if targets.contains(key) {
                    found.insert(name.clone());
                    break;
                }
                stack.extend(self.edges.get(key).into_iter().flatten());
            }
        }
        found
    }
}

/// Resolves one `dependencies` reference (`name`, `name version` or `name version (source)`) of
/// `from` to exactly one entry.
fn resolve(
    side: &str,
    entries: &BTreeMap<Key, toml::Table>,
    from: &Key,
    reference: &str,
) -> Result<Key, String> {
    let (name, rest) = reference
        .split_once(' ')
        .map_or((reference, None), |(n, r)| (n, Some(r)));
    let (version, source) = match rest {
        None => (None, None),
        Some(rest) => match rest.split_once(" (") {
            None => (Some(rest), None),
            Some((version, source)) => {
                let source = source.strip_suffix(')').ok_or_else(|| {
                    format!("{side} {LOCK}: unread dependency reference {reference}")
                })?;
                (Some(version), Some(source))
            }
        },
    };
    let matches: Vec<&Key> = entries
        .keys()
        .filter(|k| {
            k.name == name
                && version.is_none_or(|v| k.version == v)
                && source.is_none_or(|s| k.source.as_deref() == Some(s))
        })
        .collect();
    match matches.as_slice() {
        [key] => Ok((*key).clone()),
        _ => Err(format!(
            "{side} {LOCK}: dependency {reference} of {} {} matches {} packages",
            from.name,
            from.version,
            matches.len()
        )),
    }
}

/// One side's root manifest, split into the two narrowed sections and everything else.
struct Manifest {
    /// The table without `workspace.dependencies` and `workspace.default-members`.
    rest: toml::Table,
    dependencies: toml::Table,
    /// The `default-members` entries; `None` when the key is absent.
    default_members: Option<BTreeSet<String>>,
}

impl Manifest {
    fn parse(side: &str, text: Option<&str>) -> Result<Self, String> {
        let text = text.ok_or_else(|| format!("{side} {MANIFEST} missing"))?;
        let mut rest: toml::Table =
            toml::from_str(text).map_err(|e| format!("{side} {MANIFEST} does not parse: {e}"))?;
        let workspace = match rest.get_mut("workspace") {
            None => None,
            Some(toml::Value::Table(workspace)) => Some(workspace),
            Some(other) => {
                return Err(format!(
                    "{side} {MANIFEST}: workspace must be a table, got {}",
                    other.type_str()
                ));
            }
        };
        let (dependencies, members) = match workspace {
            None => (None, None),
            Some(w) => (w.remove("dependencies"), w.remove("default-members")),
        };
        let dependencies = match dependencies {
            None => toml::Table::new(),
            Some(toml::Value::Table(dependencies)) => dependencies,
            Some(other) => {
                return Err(format!(
                    "{side} {MANIFEST}: workspace.dependencies must be a table, got {}",
                    other.type_str()
                ));
            }
        };
        let default_members = match members {
            None => None,
            Some(toml::Value::Array(entries)) => Some(
                entries
                    .iter()
                    .map(|e| {
                        e.as_str().map(str::to_owned).ok_or_else(|| {
                            format!(
                                "{side} {MANIFEST}: default-members entry must be a string, got {}",
                                e.type_str()
                            )
                        })
                    })
                    .collect::<Result<_, _>>()?,
            ),
            Some(other) => {
                return Err(format!(
                    "{side} {MANIFEST}: default-members must be an array, got {}",
                    other.type_str()
                ));
            }
        };
        Ok(Self {
            rest,
            dependencies,
            default_members,
        })
    }
}
