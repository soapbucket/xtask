//! Inventory and exact miss selection without changing Cargo's build roots.
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use super::evidence::Cases;
use super::key::Snapshot;
use crate::check::{Step, binary_package, runner, steps};
use serde_json::Value;

pub(super) type Inventory = BTreeMap<String, Cases>;

pub(super) struct Execution<'a> {
    pub root: &'a Path,
    pub node: Option<&'a Path>,
    pub start: Instant,
    pub deadline: Option<Duration>,
}

impl Execution<'_> {
    pub(super) fn remaining(&self) -> Option<Duration> {
        self.deadline
            .map(|limit| limit.saturating_sub(self.start.elapsed()))
    }

    fn list(&self, step: &Step) -> Option<String> {
        let capture = runner::Capture {
            listing: true,
            expected: None,
            stdout: OnceLock::new(),
        };
        if !runner::supervised(self.root, step, self.remaining(), self.node, Some(&capture)).ok()? {
            return None;
        }
        String::from_utf8(capture.stdout.into_inner()?).ok()
    }

    pub(super) fn inventory(&self, step: &Step, snapshot: &Snapshot) -> Option<Inventory> {
        if step.name == "test" {
            let mut list = step.clone();
            let mut args = vec![
                "nextest".to_owned(),
                "list".to_owned(),
                "--message-format=json".to_owned(),
            ];
            let mut iter = step.args.iter().skip(2);
            while let Some(arg) = iter.next() {
                match arg.as_str() {
                    "--no-fail-fast" => {}
                    "--retries" => {
                        iter.next()?;
                    }
                    _ => args.push(arg.clone()),
                }
            }
            list.args = args;
            return nextest(&self.list(&list)?, snapshot, false);
        }
        let mut list = step.clone();
        if !list.args.iter().any(|a| a == "--") {
            list.args.push("--".into());
        }
        list.args.push("--list".into());
        let mut names = harness(&self.list(&list)?)?;
        let mut inventory = Inventory::new();
        if step.name == "test-doctests" {
            // Rustdoc lists ignored examples as tests, but they contribute
            // no live pass. Subtract them before computing the inventory.
            list.args.push("--ignored".to_owned());
            let ignored = harness(&self.list(&list)?)?;
            if !ignored.is_subset(&names) {
                return None;
            }
            names.retain(|name| !ignored.contains(name));
            for name in names {
                let path = Path::new(name.split_once(" - ")?.0);
                let path = path.strip_prefix(self.root).unwrap_or(path);
                let package = snapshot
                    .directories
                    .iter()
                    .find(|(dir, _)| path.starts_with(dir.as_path()))?
                    .1;
                inventory
                    .entry(package.clone())
                    .or_default()
                    .insert((format!("{package}::doc"), name));
            }
        } else {
            // The workspace libtest stdout has no package labels. Cross-check
            // each ignored name against the package-labelled binary inventory.
            let mut ignored = step.clone();
            ignored.args = vec![
                "nextest".into(),
                "list".into(),
                "--message-format=json".into(),
                "--run-ignored".into(),
                "ignored-only".into(),
                "--ignore-default-filter".into(),
            ];
            ignored.args.extend(
                step.args
                    .iter()
                    .skip(1)
                    .take_while(|a| a.as_str() != "--")
                    .cloned(),
            );
            let binaries = nextest(&self.list(&ignored)?, snapshot, true)?;
            for name in names {
                let mut matches = binaries
                    .iter()
                    .flat_map(|(pkg, set)| set.iter().map(move |case| (pkg, case)))
                    .filter(|(_, (_, n))| *n == name);
                let (pkg, case) = matches.next()?;
                if matches.next().is_some() {
                    return None;
                }
                inventory
                    .entry(pkg.clone())
                    .or_default()
                    .insert(case.clone());
            }
        }
        Some(inventory)
    }
}

fn harness(text: &str) -> Option<BTreeSet<String>> {
    let mut names = BTreeSet::new();
    let mut count = 0_usize;
    for line in text.lines().map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(name) = line.strip_suffix(": test") {
            if name.is_empty() || !names.insert(name.to_owned()) {
                return None;
            }
        } else {
            let (tests, benchmarks) = line.split_once(", ")?;
            if !matches!(benchmarks, "0 benchmarks" | "0 benchmark") {
                return None;
            }
            let (n, kind) = tests.split_once(' ')?;
            if !matches!(kind, "test" | "tests") {
                return None;
            }
            count = count.checked_add(n.parse().ok()?)?;
        }
    }
    (count == names.len()).then_some(names)
}

fn nextest(text: &str, snapshot: &Snapshot, ignored: bool) -> Option<Inventory> {
    let json: Value = serde_json::from_str(text).ok()?;
    let mut inventory = Inventory::new();
    for (binary, suite) in json.get("rust-suites")?.as_object()? {
        let package = snapshot.packages.get(suite.get("package-id")?.as_str()?)?;
        if binary_package(binary) != package || suite.get("binary-id")?.as_str()? != binary {
            return None;
        }
        for (name, case) in suite.get("testcases")?.as_object()? {
            match case.pointer("/filter-match/status")?.as_str()? {
                "matches" => {}
                "mismatch" => continue,
                _ => return None,
            }
            if case.get("ignored")?.as_bool()? != ignored {
                return None;
            }
            inventory
                .entry(package.clone())
                .or_default()
                .insert((binary.clone(), name.clone()));
        }
    }
    Some(inventory)
}

pub(super) fn eligible(step: &Step) -> bool {
    if step.program.is_some()
        || step.target.is_some()
        || step.args.iter().any(|s| {
            matches!(
                s.as_str(),
                "--release" | "--cargo-profile" | "--target-dir" | "--no-run"
            )
        })
    {
        return false;
    }
    match step.name {
        "test" => {
            step.args.get(..2).is_some_and(|a| a == ["nextest", "run"])
                && step.args.windows(2).any(|a| a == ["--profile", "pr"])
        }
        "test-doctests" => step.args.get(..2).is_some_and(|a| a == ["test", "--doc"]),
        name => {
            steps::reusable_ignored(name).is_some()
                && step
                    .args
                    .windows(4)
                    .any(|a| a == ["--test", "it", "--", "--ignored"])
        }
    }
}

pub(super) fn filter(step: &Step, full: &Inventory, misses: &Inventory) -> Option<Step> {
    if misses.is_empty() {
        return None;
    }
    let mut narrowed = step.clone();
    if misses == full {
        return Some(narrowed);
    }
    if step.name == "test" {
        if misses.keys().any(|name| {
            !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        }) {
            return None;
        }
        let packages = misses
            .keys()
            .map(|name| format!("package(={name})"))
            .collect::<Vec<_>>()
            .join(" | ");
        let args = &mut narrowed.args;
        if let Some(i) = args.iter().position(|a| a == "-E") {
            let old = args.get_mut(i + 1)?;
            *old = format!("({old}) & ({packages})");
        } else {
            args.extend(["-E".to_owned(), packages]);
        }
    } else if step.name == "test-doctests" {
        // Rustdoc splits test arguments on whitespace. A display name like
        // "src/lib.rs - example (line 1)" cannot survive as one exact filter.
        // Hits cover whole packages, so select each missed source once. The
        // caller re-lists and requires exact case equality before execution.
        if narrowed.args.iter().any(|arg| arg == "--") {
            return None;
        }
        let mut sources = BTreeSet::new();
        for (_, name) in misses.values().flatten() {
            let (source, _) = name.split_once(" - ")?;
            if source.is_empty() || source.starts_with('-') || source.contains(char::is_whitespace)
            {
                return None;
            }
            sources.insert(source);
        }
        narrowed.args.push("--".into());
        narrowed.args.extend(sources.into_iter().map(str::to_owned));
    } else {
        let unique = full
            .values()
            .flatten()
            .map(|(_, name)| name)
            .collect::<BTreeSet<_>>();
        if unique.len() != full.values().map(Cases::len).sum::<usize>() {
            return None;
        }
        let args = &mut narrowed.args;
        if let Some(i) = args.iter().position(|s| s == "--") {
            let flags = args
                .get(i + 1..)?
                .iter()
                .filter(|a| a.starts_with("--") && *a != "--exact")
                .cloned()
                .collect::<Vec<_>>();
            args.truncate(i + 1);
            args.extend(flags);
        } else {
            args.push("--".into());
        }
        args.push("--exact".into());
        for (_, name) in misses.values().flatten() {
            if name.starts_with('-') {
                return None;
            }
            args.push(name.clone());
        }
    }
    Some(narrowed)
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::check::drive::cargo_step;

    // Only the missed package may leave a marker. The unit names coincide
    // and the missed ignored name is a substring of the cached one.
    #[test]
    fn offline_workspace_filters_run_only_the_missed_package() {
        use super::super::{Session, key};
        use crate::check::{Runner as _, SystemRunner};
        use std::fs;
        use std::io::Write as _;
        let tmp = crate::tempdir::TempDir::with_prefix("xtask-filter").unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let write = |file: &str, text: &str| {
            let path = root.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::File::create(path)
                .unwrap()
                .write_all(text.as_bytes())
                .unwrap();
        };
        write(
            "Cargo.toml",
            "[workspace]\nresolver='3'\nmembers=['crates/a','crates/b']\n",
        );
        write(
            "Cargo.lock",
            "version = 4\n\n[[package]]\nname = \"a\"\nversion = \"0.1.0\"\n\n[[package]]\nname = \"b\"\nversion = \"0.1.0\"\n",
        );
        write(
            ".config/nextest.toml",
            "[sprout]\ndir='target/nextest'\n[profile.pr.junit]\npath='junit.xml'\n",
        );
        for pkg in ["a", "b"] {
            write(
                &format!("crates/{pkg}/Cargo.toml"),
                &format!("[package]\nname='{pkg}'\nversion='0.1.0'\nedition='2021'\n"),
            );
            write(
                &format!("crates/{pkg}/src/lib.rs"),
                r#"/// ```
/// std::fs::File::create("doc-ran").unwrap();
/// ```
/// ```compile_fail
/// let x: u8 = true;
/// ```
pub fn example() {}
#[test] fn same() {
    std::fs::File::create("unit-ran").unwrap();
    if std::path::Path::new("retry").exists() && !std::path::Path::new("retried").exists() {
        std::fs::File::create("retried").unwrap();
        panic!("fail on the first attempt");
    }
}
"#,
            );
            let ignored = if pkg == "a" {
                "boundary_extra"
            } else {
                "boundary"
            };
            write(
                &format!("crates/{pkg}/tests/it.rs"),
                &format!(
                    r#"#[test] #[ignore] fn {ignored}() {{
    std::fs::File::create("ignored-ran").unwrap();
}}
"#,
                ),
            );
        }
        let graph = SystemRunner { root: root.clone() }.graph().unwrap();
        let steps = vec![
            cargo_step(
                "test",
                &[
                    "nextest",
                    "run",
                    "--workspace",
                    "--profile",
                    "pr",
                    "--locked",
                    "--offline",
                ],
                None,
            ),
            cargo_step(
                "test-nimbus-max-write",
                &[
                    "test",
                    "--workspace",
                    "--locked",
                    "--offline",
                    "--test",
                    "it",
                    "--",
                    "--ignored",
                    "boundary",
                    "boundary_extra",
                    "--exact",
                    "--test-threads=1",
                ],
                None,
            ),
            cargo_step(
                "test-doctests",
                &["test", "--doc", "--workspace", "--locked", "--offline"],
                None,
            ),
        ];
        assert!(steps.iter().all(eligible));
        let cache = crate::tempdir::TempDir::with_prefix("xtask-local").unwrap();
        let new_session = || {
            let mut session = Session::fixture(cache.path()).unwrap();
            session.root.clone_from(&root);
            session.suites.clone_from(&steps);
            key::cargo_inputs(&root, &steps, "cargo", &graph, &mut session.snapshot).unwrap();
            let readers = crate::check::scan_doc_readers(&root, &graph).unwrap();
            session.snapshot.crates = key::sources(&root, &graph, &readers, "fixture").unwrap();
            session
        };
        for (pass, expected) in [(0, vec!["a", "b"]), (1, vec![]), (2, vec!["b"])] {
            if pass == 2 {
                let file = "crates/b/src/lib.rs";
                let source = fs::read_to_string(root.join(file)).unwrap();
                write(file, &format!("{source}\npub const EDIT: u8 = 1;\n"));
            }
            let session = new_session();
            for step in &steps {
                assert_eq!(session.run(step), Some(Ok(true)));
            }
            assert_eq!(
                session.pending.lock().unwrap().fresh.len(),
                expected.len() * steps.len()
            );
            session.finish(true, true);
            for pkg in ["a", "b"] {
                for marker in ["unit-ran", "ignored-ran", "doc-ran"] {
                    let path = root.join("crates").join(pkg).join(marker);
                    assert_eq!(
                        path.exists(),
                        expected.contains(&pkg),
                        "{pass} {pkg} {marker}"
                    );
                    if path.exists() {
                        fs::remove_file(path).unwrap();
                    }
                }
            }
        }
        // A real retry must veto even the fresh passes collected before it.
        write("crates/a/retry", "");
        let mut session = new_session();
        let mut retry = steps.first().unwrap().clone();
        retry.args.extend(["--retries".into(), "1".into()]);
        session.suites.push(retry.clone());
        assert_eq!(session.run(steps.last().unwrap()), Some(Ok(true)));
        assert_eq!(session.run(&retry), Some(Ok(true)));
        assert!(root.join("crates/a/retried").exists());
        let records = session.pending.lock().unwrap().fresh.clone();
        assert!(records.iter().any(|r| r.key.suite == "test-doctests"));
        assert!(records.iter().any(|r| r.key.suite == "test"));
        session.finish(true, true);
        let next = Session::fixture(cache.path()).unwrap();
        assert!(records.iter().all(|r| next.store.read(&r.key).is_none()));
    }

    #[test]
    fn mixed_doctests_select_each_missed_source_once() {
        let step = cargo_step(
            "test-doctests",
            &["test", "--doc", "--workspace", "--locked"],
            None,
        );
        let mut full = Inventory::from([
            (
                "a".into(),
                [(
                    "a::doc".into(),
                    "crates/a/src/lib.rs - example (line 1)".into(),
                )]
                .into(),
            ),
            (
                "b".into(),
                [
                    (
                        "b::doc".into(),
                        "crates/b/src/lib.rs - example (line 1)".into(),
                    ),
                    (
                        "b::doc".into(),
                        "crates/b/src/lib.rs - other (line 8)".into(),
                    ),
                    (
                        "b::doc".into(),
                        "crates/b/src/other.rs - example (line 1)".into(),
                    ),
                ]
                .into(),
            ),
        ]);
        let misses = Inventory::from([("b".into(), full["b"].clone())]);
        let selected = filter(&step, &full, &misses).unwrap();
        assert_eq!(
            selected.args,
            [
                "test",
                "--doc",
                "--workspace",
                "--locked",
                "--",
                "crates/b/src/lib.rs",
                "crates/b/src/other.rs"
            ]
        );
        full.insert(
            "c".into(),
            [(
                "c::doc".into(),
                "crates/c/src/with space.rs - example (line 1)".into(),
            )]
            .into(),
        );
        let ambiguous = Inventory::from([("c".into(), full["c"].clone())]);
        assert!(filter(&step, &full, &ambiguous).is_none());
    }

    #[test]
    fn cold_warm_and_mixed_runs_have_exact_coverage() {
        let step = cargo_step(
            "test",
            &[
                "nextest",
                "run",
                "--profile",
                "pr",
                "--workspace",
                "--features",
                "sprout/gcs,sprout/s3",
                "--locked",
                "--retries",
                "1",
                "-E",
                "not test(=heavy)",
            ],
            None,
        );
        let full = Inventory::from([
            ("a".into(), [("a::it".into(), "same".into())].into()),
            ("b".into(), [("b::it".into(), "same".into())].into()),
        ]);
        let mut calls = Vec::new();
        for hit in [0, 2, 1] {
            let misses = full
                .iter()
                .skip(hit)
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            if let Some(filtered) = filter(&step, &full, &misses) {
                calls.push(filtered);
            }
        }
        assert_eq!(calls.len(), 2);
        assert_eq!(calls.first(), Some(&step));
        let mixed = &calls.last().unwrap().args;
        let (_, prefix) = step.args.split_last().unwrap();
        assert!(mixed.starts_with(prefix));
        assert_eq!(mixed.last().unwrap(), "(not test(=heavy)) & (package(=b))");
        let ignored = cargo_step(
            "test-fable-max-row",
            &[
                "test",
                "--workspace",
                "--locked",
                "--test",
                "it",
                "--",
                "--ignored",
                "same",
                "--test-threads=1",
            ],
            None,
        );
        let misses = Inventory::from([("b".into(), full["b"].clone())]);
        assert!(filter(&ignored, &full, &misses).is_none());
    }
}
