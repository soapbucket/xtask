//! Only complete inventories of first-attempt passes survive the invocation.
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::key::{REVISION, digest};

pub(super) type Cases = BTreeSet<(String, String)>;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Key {
    pub(super) digest: String,
    pub(super) package: String,
    pub(super) suite: String,
    pub(super) inventory: String,
    pub(super) expected: usize,
}

impl Key {
    pub(super) fn new(package: &str, suite: &str, inputs: &str, cases: &Cases) -> Self {
        let inventory = digest(cases);
        Self {
            digest: digest(&(package, suite, inputs, &inventory)),
            package: package.to_owned(),
            suite: suite.to_owned(),
            inventory,
            expected: cases.len(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum Outcome {
    #[serde(rename = "passed")]
    Passed,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Pass {
    binary: String,
    name: String,
    outcome: Outcome,
    seconds_bits: u64,
}

impl Pass {
    pub(super) fn new(binary: &str, name: &str, seconds: f64) -> Self {
        Self {
            binary: binary.to_owned(),
            name: name.to_owned(),
            outcome: Outcome::Passed,
            seconds_bits: seconds.to_bits(),
        }
    }
    pub(super) fn id(&self) -> (String, String) {
        (self.binary.clone(), self.name.clone())
    }
}

pub(super) fn covers(expected: &Cases, passes: &[Pass]) -> bool {
    !expected.is_empty()
        && passes.len() == expected.len()
        && passes.iter().map(Pass::id).collect::<Cases>() == *expected
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Record {
    pub(super) revision: u32,
    pub(super) key: Key,
    pub(super) head: String,
    pub(super) cases: Vec<Pass>,
    pub(super) observed: usize,
    pub(super) checksum: String,
}

pub(super) fn valid_head(head: &str) -> bool {
    matches!(head.len(), 40 | 64)
        && head
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

impl Record {
    pub(super) fn new(key: Key, head: &str, cases: Vec<Pass>) -> Self {
        let mut record = Self {
            revision: REVISION,
            key,
            head: head.to_owned(),
            observed: cases.len(),
            cases,
            checksum: String::new(),
        };
        record.checksum = record.check();
        record
    }
    fn check(&self) -> String {
        digest(&(
            self.revision,
            &self.key,
            &self.head,
            &self.cases,
            self.observed,
        ))
    }
    pub(super) fn valid(&self, key: &Key) -> bool {
        self.revision == REVISION
            && self.key == *key
            && valid_head(&self.head)
            && self.observed > 0
            && self.observed == self.cases.len()
            && self.observed == key.expected
            && self.cases.iter().all(|c| {
                let t = f64::from_bits(c.seconds_bits);
                !c.binary.is_empty() && !c.name.is_empty() && t.is_finite() && t >= 0.0
            })
            && digest(&self.cases.iter().map(Pass::id).collect::<Cases>()) == key.inventory
            && self.checksum == self.check()
    }
}

#[cfg(test)]
pub(super) fn fixture() -> Record {
    let case = Pass::new("fable", "one", 1.0);
    Record::new(
        Key::new("fable", "test", "inputs", &[case.id()].into()),
        &"1".repeat(40),
        vec![case],
    )
}

#[derive(Default)]
pub(super) struct Report {
    pub cases: Vec<Pass>,
    pub retry: bool,
    pub flakes: Vec<(String, String)>,
}

fn attributes(mut s: &str) -> Option<BTreeMap<&str, &str>> {
    let mut result = BTreeMap::new();
    while !s.trim().is_empty() {
        let (name, rest) = s.trim_start().split_once("=\"")?;
        let (value, tail) = rest.split_once('"')?;
        if name.is_empty()
            || name.contains(char::is_whitespace)
            || result.insert(name, value).is_some()
        {
            return None;
        }
        s = tail;
    }
    Some(result)
}

// Accept only the pinned reporter's shape. Ignore printed markup in CDATA,
// reject unknown outcomes and require balanced tags and both sets of totals.
pub(super) fn junit(mut xml: &str) -> Option<Report> {
    let mut report = Report::default();
    let mut stack = Vec::new();
    let mut seen = Cases::new();
    let mut total = None;
    let mut suite = None;
    let mut closed = false;
    while let Some((text, rest)) = xml.split_once('<') {
        if closed || (stack.is_empty() && !text.trim().is_empty()) {
            return None;
        }
        if let Some(data) = rest.strip_prefix("![CDATA[") {
            if stack.is_empty() {
                return None;
            }
            xml = data.split_once("]]>")?.1;
            continue;
        }
        let (tag, tail) = rest.split_once('>')?;
        xml = tail;
        if tag.starts_with("?xml ") && tag.ends_with('?') && total.is_none() {
            continue;
        }
        if let Some(end) = tag.strip_prefix('/') {
            if stack.pop()? != end {
                return None;
            }
            if end == "testsuite" && suite.take()? != report.cases.len() {
                return None;
            }
            if end == "testsuites" {
                closed = true;
            }
            continue;
        }
        let single = tag.ends_with('/');
        let tag = tag.trim_end_matches('/').trim();
        let (kind, fields) = tag.split_once(char::is_whitespace).unwrap_or((tag, ""));
        let attrs = attributes(fields)?;
        match kind {
            "testsuites" | "testsuite" => {
                if attrs.get("disabled").is_some_and(|n| *n != "0")
                    || attrs.get("errors")? != &"0"
                    || attrs.get("failures")? != &"0"
                    || attrs.get("skipped").is_some_and(|n| *n != "0")
                {
                    return None;
                }
                let count = attrs.get("tests")?.parse::<usize>().ok()?;
                if kind == "testsuites" {
                    if total.replace(count).is_some() || !stack.is_empty() || single {
                        return None;
                    }
                } else {
                    if stack.as_slice() != ["testsuites"] || single {
                        return None;
                    }
                    suite = Some(report.cases.len().checked_add(count)?);
                }
            }
            "testcase" => {
                if stack.last() != Some(&"testsuite")
                    || attrs.keys().any(|key| {
                        !matches!(
                            *key,
                            "name" | "classname" | "timestamp" | "time" | "assertions"
                        )
                    })
                {
                    return None;
                }
                let seconds = attrs.get("time")?.parse::<f64>().ok()?;
                let pass = Pass::new(attrs.get("classname")?, attrs.get("name")?, seconds);
                if pass.name.is_empty()
                    || pass.binary.is_empty()
                    || !seconds.is_finite()
                    || seconds < 0.0
                    || !seen.insert(pass.id())
                {
                    return None;
                }
                report.cases.push(pass);
            }
            "flakyFailure" | "flakyError" => {
                if stack.last() != Some(&"testcase") {
                    return None;
                }
                report.retry = true;
                report.flakes.push(report.cases.last()?.id());
            }
            "system-out" | "system-err" | "properties" | "property" | "stackTrace" | "stdout"
            | "stderr"
                if !stack.is_empty() => {}
            _ => return None,
        }
        if !single {
            stack.push(kind);
        }
    }
    (closed
        && xml.trim().is_empty()
        && stack.is_empty()
        && !seen.is_empty()
        && total? == seen.len())
    .then_some(report)
}

pub(super) fn libtest(text: &str, expected: &Cases, doc: bool) -> Option<Vec<Pass>> {
    let (passed, failed, ignored) = crate::libtest::parse_libtest_sum(text)?;
    if failed != 0 || (!doc && ignored != 0) || usize::try_from(passed).ok()? != expected.len() {
        return None;
    }
    let mut cases = Vec::new();
    for line in text.lines() {
        if let Some(name) = line
            .strip_prefix("test ")
            .and_then(|s| s.strip_suffix(" ... ok"))
        {
            // Libtest decorates rustdoc results with a mode absent from --list.
            let listed = if doc {
                [" - compile fail", " - compile", " - should panic"]
                    .into_iter()
                    .find_map(|suffix| name.strip_suffix(suffix))
                    .unwrap_or(name)
            } else {
                name
            };
            let (binary, case) = expected.iter().find(|(_, n)| n == listed)?;
            cases.push(Pass::new(binary, case, 0.0));
        }
    }
    covers(expected, &cases).then_some(cases)
}

fn combined(cached: &[Pass], live: &[Pass], flakes: &[(String, String)]) -> String {
    use std::fmt::Write as _;
    let mut xml = String::from("<testsuites><testsuite>");
    for pass in cached.iter().chain(live) {
        let retry = if flakes.contains(&pass.id()) {
            "<flakyFailure/>"
        } else {
            ""
        };
        let _written = write!(
            xml,
            r#"<testcase classname="{}" name="{}" time="{}">{retry}</testcase>"#,
            pass.binary,
            pass.name,
            f64::from_bits(pass.seconds_bits)
        );
    }
    xml.push_str("</testsuite></testsuites>");
    xml
}

// Give the ordinary budget reader its own view. The original JUnit file
// remains exclusively live evidence, including on a retry.
pub(super) fn budget(root: &Path, cached: &[Pass], live: &Report) -> Result<bool, String> {
    use crate::test_budget;
    use std::io::Write as _;
    let prepare = || -> std::io::Result<_> {
        let tmp = crate::tempdir::TempDir::with_prefix("xtask-budget")?;
        for name in [".config", "crates", "fuzz"] {
            std::os::unix::fs::symlink(root.join(name), tmp.path().join(name))?;
        }
        let path = test_budget::junit_path(tmp.path(), test_budget::PROFILE);
        std::fs::create_dir_all(
            path.parent()
                .ok_or_else(|| std::io::Error::other("missing JUnit parent"))?,
        )?;
        std::fs::File::create(path)?
            .write_all(combined(cached, &live.cases, &live.flakes).as_bytes())?;
        Ok(tmp)
    };
    let tmp = prepare().map_err(|e| format!("test-budget: {e}"))?;
    let mut diagnostics = crate::check::drive::step_output();
    writeln!(
        diagnostics,
        "test-budget: {} cached timings, {} live",
        cached.len(),
        live.cases.len()
    )
    .map_err(|e| e.to_string())?;
    test_budget::check(tmp.path(), &mut diagnostics)
}
#[cfg(test)]
mod tests {
    use super::super::{Session, store::Store};
    use super::*;

    #[test]
    fn publication_requires_the_final_green_verdict() {
        for cause in [
            "late failure",
            "canceled",
            "retry",
            "short",
            "drift",
            "state",
            "green",
        ] {
            let tmp = crate::tempdir::TempDir::with_prefix("verdict").unwrap();
            let session = Session::fixture(tmp.path()).unwrap();
            let record = fixture();
            session.pending.lock().unwrap().fresh.push(record.clone());
            if matches!(cause, "retry" | "short" | "drift") {
                session.reject();
            }
            session.finish(
                !matches!(cause, "late failure" | "canceled"),
                cause != "state",
            );
            assert_eq!(
                Store::fixture(tmp.path())
                    .unwrap()
                    .read(&record.key)
                    .is_some(),
                cause == "green",
                "{cause}"
            );
        }
    }

    #[test]
    fn live_evidence_and_input_drift_control_publication() {
        for cause in [
            "late failure",
            "canceled",
            "short",
            "drift",
            "drift with hit",
            "state",
            "green",
        ] {
            let tmp = crate::tempdir::TempDir::with_prefix("verdict").unwrap();
            let mut session = Session::fixture(tmp.path()).unwrap();
            let record = fixture();
            let step = crate::check::drive::cargo_step("test", &["nextest", "run"], None);
            assert_eq!(session.run(&step), Some(Ok(true)));
            if cause == "short" {
                let expected = record.cases.iter().map(Pass::id).collect();
                assert!(
                    session
                        .validate_live(junit("<testsuites>"), &expected)
                        .is_none()
                );
            }
            if cause.starts_with("drift") {
                session.scratch = Some(crate::tempdir::TempDir::with_prefix("drift").unwrap());
                let node = session.node().unwrap();
                drop(std::fs::File::create(&node).unwrap());
                session.pending.lock().unwrap().node_hash = super::super::key::executable(&node);
                if cause == "drift with hit" {
                    session
                        .pending
                        .lock()
                        .unwrap()
                        .hits
                        .insert(("other".into(), "test".into()), record.head.clone());
                }
                session.verify().unwrap();
                std::fs::remove_file(node).unwrap();
                assert_eq!(session.verify().is_err(), cause == "drift with hit");
            }
            session.finish(
                !matches!(cause, "late failure" | "canceled"),
                cause != "state",
            );
            assert_eq!(
                Store::fixture(tmp.path())
                    .unwrap()
                    .read(&record.key)
                    .is_some(),
                cause == "green",
                "{cause}"
            );
        }
    }

    #[test]
    fn mixed_evidence_preserves_budget_and_count_checks() {
        use std::io::Write as _;
        let live = r#"<testcase classname="fable" name="one" time="31"><system-out><![CDATA[<flakyFailure/><testcase/>]]></system-out></testcase>"#;
        let report = |body: &str| {
            format!(
                r#"<testsuites tests="1" failures="0" errors="0"><testsuite name="fable" tests="1" failures="0" errors="0">{body}</testsuite></testsuites>"#
            )
        };
        let parsed = junit(&report(live)).unwrap();
        assert!(!parsed.retry);
        assert!(
            junit(&report(
                &live.replace("<system-out>", "<flakyFailure/><system-out>")
            ))
            .unwrap()
            .retry
        );
        for bad in [
            live.repeat(2),
            String::new(),
            live.replace("31", "NaN"),
            live.replace("time=", r#"attempts="2" time="#),
            live.replace("<system-out>", "<failure/><system-out>"),
        ] {
            assert!(junit(&report(&bad)).is_none());
        }
        assert!(junit(&report(live).replace("</testsuites>", "")).is_none());
        let cached = vec![Pass::new("other", "two", 91.0)];
        for fresh in [Vec::new(), parsed.cases] {
            let xml = combined(&cached, &fresh, &[]);
            let cases = crate::test_budget::junit_cases(&xml).unwrap();
            assert_eq!(crate::test_budget::over_budget(&cases, &[], 90.0).len(), 1);
            assert_eq!(
                crate::test_budget::over_budget(&cases, &[], 30.0).len(),
                fresh.len() + 1
            );
        }
        let expected = [("fable".to_owned(), "one".to_owned())]
            .into_iter()
            .collect();
        assert!(!covers(&expected, &cached));
        let output = "test one ... ok\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n";
        assert!(libtest(output, &expected, false).is_some());
        assert!(libtest(&output.replace("1 passed", "0 passed"), &expected, false).is_none());
        assert!(libtest(&output.replace("0 failed", "1 failed"), &expected, false).is_none());
        assert!(libtest(&output.replace("one", "another"), &expected, false).is_none());
        let root = crate::tempdir::TempDir::with_prefix("train-budget").unwrap();
        let train = root.path().join("crates/train");
        std::fs::create_dir_all(&train).unwrap();
        std::fs::File::create(train.join("Cargo.toml"))
            .unwrap()
            .write_all(b"[package]\nname='train'\n[package.metadata.gate]\ntier='train'\n")
            .unwrap();
        let path = crate::test_budget::junit_path(root.path(), "pr");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let retry = Pass::new("fable", "live", 32.0);
        let xml = combined(
            &[
                Pass::new("train", "slow", 31.0),
                Pass::new("train", "flagged", 91.0),
            ],
            std::slice::from_ref(&retry),
            &[retry.id()],
        );
        std::fs::File::create(path)
            .unwrap()
            .write_all(xml.as_bytes())
            .unwrap();
        let mut log = Vec::new();
        assert!(crate::test_budget::check(root.path(), &mut log).unwrap());
        let log = String::from_utf8(log).unwrap();
        assert!(log.contains("flake: fable live passed on retry"));
        assert!(log.contains("warn fable live"));
        assert!(log.contains("flag train flagged"));
        assert!(!log.contains("warn train slow"));
        assert!(covers(&expected, &[Pass::new("fable", "one", 0.0)]));
        assert!(!covers(
            &expected,
            &[
                Pass::new("fable", "one", 0.0),
                Pass::new("fable", "one", 0.0)
            ]
        ));
    }

    #[test]
    fn doctest_modes_only_match_the_listed_case() {
        let expected = [("fable".to_owned(), "one".to_owned())]
            .into_iter()
            .collect();
        let output = "test one ... ok\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n";
        assert!(libtest(output, &expected, false).is_some());
        for mode in ["compile fail", "compile", "should panic"] {
            let decorated = output.replace("one", &format!("one - {mode}"));
            assert!(libtest(&decorated, &expected, true).is_some());
            assert!(libtest(&decorated, &expected, false).is_none());
        }
        assert!(libtest(&output.replace("one", "one - unknown"), &expected, true).is_none());
        assert!(
            libtest(
                &output.replace("one", "other - compile fail"),
                &expected,
                true
            )
            .is_none()
        );
    }
}
