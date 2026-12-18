//! The dependency advisory step (`role = "advisories"`): refreshes the advisory database and
//! the locked dependencies once with `cargo deny --locked fetch db index`, then checks
//! advisories offline with `cargo deny --frozen check advisories` on the same tree, and prints
//! one `advisory:` line per finding so a merge refusal can repeat it.
//!
//! A finding line names the advisory, the crate, the locked version and the patched ranges the
//! advisory declares:
//!
//! ```text
//! advisory: RUSTSEC-2021-0003 smallvec 1.6.0: patched ranges >=0.6.14, <1.0.0 OR >=1.6.1
//! ```
//!
//! A refresh that fails, including one `cargo deny` reports only as an error log while exiting
//! 0, refuses at once: a stale database cannot prove the tree clean.
//!
//! For a crates.io crate the line also names the minimum fixed release and the `cargo update
//! --precise` command that takes it, only when that release is verified published, not yanked,
//! above the locked one and read from an index entry fetched in this run (#8,
//! [`super::fixed_release`]); otherwise it says why no release is named.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use gatekit::step::Step;
use serde_json::Value;

use super::fixed_release::{Index, SparseIndex, Verdict, is_crates_io, minimum_fixed};

/// The prefix of every line this step prints; the merge drivers repeat these lines.
pub const PREFIX: &str = "advisory: ";

/// The refresh, as words: the advisory database and every locked dependency, nothing resolved
/// anew.
const FETCH: &str = "--format json --locked fetch db index";

/// The offline check of the refreshed inputs, as words.
const CHECK: &str = "--format json --frozen check advisories";

/// The most lines of `cargo deny` output a failure without a finding repeats.
const CONTEXT_LINES: usize = 20;

/// One `cargo deny` run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Ran {
    /// Exit status 0.
    pub(crate) ok: bool,
    /// The step deadline passed and the process tree was killed.
    pub(crate) expired: bool,
    /// What it wrote to stderr, where `cargo deny` writes its logs and diagnostics.
    pub(crate) stderr: String,
}

/// Runs `cargo deny <args>` in the tree under check, within `limit`.
pub(crate) trait Deny {
    /// One run.
    ///
    /// # Errors
    /// Returns a message when the process cannot start or its output cannot be read.
    fn run(&mut self, args: &[&str], limit: Duration) -> Result<Ran, String>;
}

/// What the advisory part of a `cargo deny` diagnostic says the fix is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Patched {
    /// The ranges, in the advisory's order.
    Ranges(Vec<String>),
    /// The advisory declares no patched release.
    None,
    /// The diagnostic carries no solution this step can read.
    Unknown,
}

/// One error-severity advisory finding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Finding {
    /// The advisory id, such as `RUSTSEC-2021-0003`.
    pub(crate) id: String,
    /// The affected crate.
    pub(crate) krate: String,
    /// Its locked version, build metadata kept.
    pub(crate) version: String,
    /// The patched ranges.
    pub(crate) patched: Patched,
    /// The package source `cargo deny` names, such as the crates.io registry.
    pub(crate) source: Option<String>,
    /// The minimum fixed release lookup, once made.
    pub(crate) fixed: Option<Verdict>,
}

impl Finding {
    /// The `advisory:` line for this finding.
    pub(crate) fn line(&self) -> String {
        let fix = match &self.patched {
            Patched::Ranges(ranges) => format!("patched ranges {}", ranges.join(" OR ")),
            Patched::None => "no patched range declared".to_owned(),
            Patched::Unknown => "patched ranges unavailable".to_owned(),
        };
        let release = match &self.fixed {
            Some(Verdict::Fixed(release)) => format!(
                "; minimum fixed release {release} (cargo update -p {}@{} --precise {release})",
                self.krate, self.version
            ),
            Some(Verdict::Unverified(why)) => format!("; no fixed release named: {why}"),
            None => String::new(),
        };
        format!(
            "{PREFIX}{} {} {}: {fix}{release}",
            self.id, self.krate, self.version
        )
    }

    /// Looks up the minimum fixed release when the advisory declares patched ranges.
    fn verify(&mut self, index: &mut dyn Index, left: Duration) {
        let Patched::Ranges(ranges) = &self.patched else {
            return;
        };
        let verdict = match self.source.as_deref() {
            None => Verdict::Unverified("crate source unknown".to_owned()),
            Some(source) if !is_crates_io(source) => {
                Verdict::Unverified("not a crates.io crate".to_owned())
            }
            Some(_) if left.is_zero() => Verdict::Unverified("the step deadline passed".to_owned()),
            Some(_) => minimum_fixed(&self.version, ranges, index.entry(&self.krate, left)),
        };
        self.fixed = Some(verdict);
    }
}

/// What one `cargo deny --format json` run reported.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Report {
    /// Error-severity advisory findings, in output order.
    pub(crate) findings: Vec<Finding>,
    /// Other error-severity diagnostics (a denied yanked crate, an index load failure), as
    /// `advisory:` lines.
    pub(crate) other_errors: Vec<String>,
    /// The messages of error-level logs.
    pub(crate) error_logs: Vec<String>,
    /// Lines that were not JSON.
    pub(crate) unparsed: Vec<String>,
}

/// The first line of `text`, trimmed.
fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or_default().trim()
}

/// The patched ranges of a `Solution:` note, as `cargo deny` 0.20 writes it.
fn patched(notes: &[&str]) -> Patched {
    let Some(solution) = notes.iter().find_map(|n| n.strip_prefix("Solution: ")) else {
        return Patched::Unknown;
    };
    if solution.trim() == "No safe upgrade is available!" {
        return Patched::None;
    }
    let Some(ranges) = solution
        .strip_prefix("Upgrade to ")
        .and_then(|rest| rest.split_once(" (try `").map(|(ranges, _)| ranges))
    else {
        return Patched::Unknown;
    };
    let ranges: Vec<String> = ranges.split(" OR ").map(|r| r.trim().to_owned()).collect();
    if ranges.iter().any(String::is_empty) {
        Patched::Unknown
    } else {
        Patched::Ranges(ranges)
    }
}

/// The locked version of `name` in a diagnostic's dependency graphs: the root of a graph whose
/// root is that crate.
fn locked_version(fields: &Value, name: &str) -> Option<String> {
    let mut versions: Vec<&str> = fields
        .get("graphs")
        .and_then(Value::as_array)?
        .iter()
        .filter_map(|graph| graph.get("Krate"))
        .filter(|krate| krate.get("name").and_then(Value::as_str) == Some(name))
        .filter_map(|krate| krate.get("version").and_then(Value::as_str))
        .collect();
    versions.dedup();
    match versions.as_slice() {
        [one] => Some((*one).to_owned()),
        _ => None,
    }
}

/// The source of `name` `version` in a diagnostic's label span, `<name> <version> <source>`.
fn label_source(fields: &Value, name: &str, version: &str) -> Option<String> {
    let prefix = format!("{name} {version} ");
    fields
        .get("labels")
        .and_then(Value::as_array)?
        .iter()
        .filter_map(|label| label.get("span").and_then(Value::as_str))
        .find_map(|span| span.strip_prefix(&prefix))
        .map(|source| source.trim().to_owned())
        .filter(|source| !source.is_empty())
}

/// Reads the newline-delimited JSON `cargo deny --format json` writes.
pub(crate) fn parse(text: &str) -> Report {
    let mut report = Report::default();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            report.unparsed.push(line.trim().to_owned());
            continue;
        };
        let fields = value.get("fields").unwrap_or(&Value::Null);
        match value.get("type").and_then(Value::as_str) {
            Some("log") => {
                if fields.get("level").and_then(Value::as_str) == Some("ERROR") {
                    let message = fields.get("message").and_then(Value::as_str);
                    report
                        .error_logs
                        .push(first_line(message.unwrap_or("error log")).to_owned());
                }
            }
            Some("diagnostic") => {
                if fields.get("severity").and_then(Value::as_str) != Some("error") {
                    continue;
                }
                let notes: Vec<&str> = fields
                    .get("notes")
                    .and_then(Value::as_array)
                    .map_or_else(Vec::new, |n| n.iter().filter_map(Value::as_str).collect());
                let advisory = fields.get("advisory");
                let id = advisory.and_then(|a| a.get("id")).and_then(Value::as_str);
                let package = advisory
                    .and_then(|a| a.get("package"))
                    .and_then(Value::as_str);
                let message = first_line(
                    fields
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("error"),
                )
                .to_owned();
                if let (Some(id), Some(package)) = (id, package) {
                    let version = locked_version(fields, package)
                        .unwrap_or_else(|| "(locked version unknown)".to_owned());
                    report.findings.push(Finding {
                        id: id.to_owned(),
                        krate: package.to_owned(),
                        source: label_source(fields, package, &version),
                        version,
                        patched: patched(&notes),
                        fixed: None,
                    });
                } else {
                    let code = fields
                        .get("code")
                        .and_then(Value::as_str)
                        .unwrap_or("error");
                    report
                        .other_errors
                        .push(format!("{PREFIX}{code}: {message}"));
                }
            }
            _ => {}
        }
    }
    report
}

/// Runs the refresh and the offline check within `limit`, writing `advisory:` lines to `out`,
/// with the minimum fixed release `index` verifies for each finding.
/// True only when both commands succeed and no error-severity diagnostic remains.
///
/// # Errors
/// Returns a message when a command cannot start or `out` cannot be written.
pub(crate) fn check(
    deny: &mut dyn Deny,
    index: &mut dyn Index,
    limit: Duration,
    out: &mut dyn Write,
) -> Result<bool, String> {
    let start = Instant::now();
    let mut say = |line: String| writeln!(out, "{line}").map_err(|e| e.to_string());
    let fetch = deny.run(&FETCH.split(' ').collect::<Vec<_>>(), limit)?;
    let fetched = parse(&fetch.stderr);
    if fetch.expired {
        say(format!(
            "{PREFIX}refresh failed: the {} s step deadline passed",
            limit.as_secs()
        ))?;
        return Ok(false);
    }
    if !fetch.ok || !fetched.error_logs.is_empty() {
        let why = fetched
            .error_logs
            .first()
            .cloned()
            .or_else(|| fetched.unparsed.first().cloned())
            .unwrap_or_else(|| "cargo deny fetch exited nonzero".to_owned());
        say(format!("{PREFIX}refresh failed: {why}"))?;
        return Ok(false);
    }
    let left = limit.saturating_sub(start.elapsed());
    if left.is_zero() {
        say(format!(
            "{PREFIX}check not run: the {} s step deadline passed during the refresh",
            limit.as_secs()
        ))?;
        return Ok(false);
    }
    let checked = deny.run(&CHECK.split(' ').collect::<Vec<_>>(), left)?;
    if checked.expired {
        say(format!(
            "{PREFIX}check failed: the {} s step deadline passed",
            limit.as_secs()
        ))?;
        return Ok(false);
    }
    let mut report = parse(&checked.stderr);
    for finding in &mut report.findings {
        finding.verify(index, limit.saturating_sub(start.elapsed()));
        say(finding.line())?;
    }
    for line in &report.other_errors {
        say(line.clone())?;
    }
    let found = !report.findings.is_empty() || !report.other_errors.is_empty();
    if !checked.ok && !found {
        say(format!(
            "{PREFIX}check failed: cargo deny exited nonzero without a finding"
        ))?;
        for line in report
            .error_logs
            .iter()
            .chain(&report.unparsed)
            .take(CONTEXT_LINES)
        {
            say(format!("  {line}"))?;
        }
    }
    Ok(checked.ok && !found)
}

/// `cargo deny` in `root`, its stderr captured in a scratch file so a descendant that keeps the
/// descriptor open cannot hold the step past its deadline.
struct SystemDeny<'a> {
    root: &'a Path,
}

impl Deny for SystemDeny<'_> {
    #[expect(
        clippy::disallowed_methods,
        reason = "synchronous gate step polls one cargo deny child against its deadline"
    )]
    fn run(&mut self, args: &[&str], limit: Duration) -> Result<Ran, String> {
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
        let scratch = crate::tempdir::TempDir::with_prefix("xtask-advisories")
            .map_err(|e| format!("advisories scratch directory: {e}"))?;
        let path = scratch.path().join("stderr");
        let file = std::fs::File::create(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut child = Command::new(&cargo)
            .arg("deny")
            .args(args)
            .current_dir(self.root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(file)
            .spawn()
            .map_err(|e| format!("{cargo} deny: {e}"))?;
        let start = Instant::now();
        let (ok, expired) = loop {
            if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
                break (status.success(), false);
            }
            let left = limit.saturating_sub(start.elapsed());
            if left.is_zero() {
                super::runner::kill_step_tree(child.id());
                drop(child.wait());
                break (false, true);
            }
            std::thread::sleep(left.min(Duration::from_millis(20)));
        };
        let stderr = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(Ran {
            ok,
            expired,
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
        })
    }
}

/// The step: runs [`check`] on `root` within the step's deadline.
///
/// # Errors
/// As [`check`].
pub(super) fn run_step(
    root: &Path,
    step: &Step,
    diagnostics: &mut dyn Write,
) -> Result<bool, String> {
    let limit = super::deadline::step_deadline(step)
        .unwrap_or(Duration::from_secs(super::steps::SHELL_DEADLINE_SECS));
    check(
        &mut SystemDeny { root },
        &mut SparseIndex,
        limit,
        diagnostics,
    )
}

#[cfg(test)]
mod tests {
    use super::{CHECK, Deny, FETCH, Finding, Patched, Ran, check, parse};
    use crate::check::fixed_release::{Index, IndexEntry, Release};
    use std::time::Duration;

    /// Index entries by crate, and the crates asked for.
    #[derive(Default)]
    struct FakeIndex {
        entries: Vec<(&'static str, Result<IndexEntry, String>)>,
        asked: Vec<String>,
    }
    impl Index for FakeIndex {
        fn entry(&mut self, name: &str, _: Duration) -> Result<IndexEntry, String> {
            self.asked.push(name.to_owned());
            self.entries.iter().find(|(n, _)| *n == name).map_or_else(
                || Err("no entry in this test".to_owned()),
                |(_, e)| e.clone(),
            )
        }
    }

    fn smallvec(fresh: bool) -> FakeIndex {
        let releases = [
            ("0.6.14", false),
            ("1.6.0", false),
            ("1.6.1", true),
            ("1.6.2", false),
        ]
        .iter()
        .map(|(v, yanked)| Release {
            version: (*v).to_owned(),
            yanked: *yanked,
        })
        .collect();
        FakeIndex {
            entries: vec![("smallvec", Ok(IndexEntry { releases, fresh }))],
            asked: Vec::new(),
        }
    }

    /// A finding as `cargo deny` 0.20.2 writes it, trimmed to the fields this step reads.
    fn diagnostic(id: &str, package: &str, version: &str, solution: &str) -> String {
        serde_json::json!({
            "type": "diagnostic",
            "fields": {
                "severity": "error",
                "code": "vulnerability",
                "message": "Title",
                "advisory": {"id": id, "package": package},
                "graphs": [{"Krate": {"name": package, "version": version},
                            "parents": [{"Krate": {"name": "root", "version": "0.1.0"}}]}],
                "notes": [format!("ID: {id}"), solution],
            }
        })
        .to_string()
    }

    /// A recorded `cargo deny --format json --frozen check advisories` line from cargo-deny
    /// 0.20.2 on a lockfile pinning smallvec 1.6.0.
    const RECORDED: &str = r#"{"fields":{"advisory":{"aliases":["CVE-2021-25900","GHSA-43w2-9j62-hq99"],"categories":["memory-corruption"],"collection":"crates","date":"2021-01-08","id":"RUSTSEC-2021-0003","informational":null,"package":"smallvec","title":"Buffer overflow in SmallVec::insert_many","withdrawn":null},"code":"vulnerability","graphs":[{"Krate":{"name":"smallvec","version":"1.6.0"},"parents":[{"Krate":{"name":"denyfx","version":"0.1.0"}}]}],"labels":[{"column":1,"line":2,"message":"security vulnerability detected","span":"smallvec 1.6.0 registry+https://github.com/rust-lang/crates.io-index"}],"message":"Buffer overflow in SmallVec::insert_many","notes":["ID: RUSTSEC-2021-0003","Advisory: https://rustsec.org/advisories/RUSTSEC-2021-0003","Announcement: https://github.com/servo/rust-smallvec/issues/252","Solution: Upgrade to >=0.6.14, <1.0.0 OR >=1.6.1 (try `cargo update -p smallvec`)"],"severity":"error"},"type":"diagnostic"}
{"fields":{"advisories":{"errors":1,"helps":0,"notes":0,"warnings":0}},"type":"summary"}"#;

    /// Replays scripted runs and records each command and the limit it got.
    struct Script {
        runs: Vec<Ran>,
        calls: Vec<(Vec<String>, Duration)>,
    }
    impl Deny for Script {
        fn run(&mut self, args: &[&str], limit: Duration) -> Result<Ran, String> {
            self.calls
                .push((args.iter().map(|a| (*a).to_owned()).collect(), limit));
            if self.runs.is_empty() {
                return Err(format!("unexpected cargo deny {args:?}"));
            }
            Ok(self.runs.remove(0))
        }
    }

    fn ran(ok: bool, stderr: &str) -> Ran {
        Ran {
            ok,
            expired: false,
            stderr: stderr.to_owned(),
        }
    }

    fn run(runs: Vec<Ran>) -> (bool, Vec<String>, Script) {
        run_with(runs, &mut FakeIndex::default())
    }

    fn run_with(runs: Vec<Ran>, index: &mut FakeIndex) -> (bool, Vec<String>, Script) {
        let mut script = Script {
            runs,
            calls: Vec::new(),
        };
        let mut out = Vec::new();
        let green = check(&mut script, index, Duration::from_secs(600), &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        (green, text.lines().map(str::to_owned).collect(), script)
    }

    #[test]
    fn the_recorded_finding_names_id_crate_version_and_patched_ranges() {
        let report = parse(RECORDED);
        assert_eq!(
            report.findings,
            [Finding {
                id: "RUSTSEC-2021-0003".into(),
                krate: "smallvec".into(),
                version: "1.6.0".into(),
                patched: Patched::Ranges(vec![">=0.6.14, <1.0.0".into(), ">=1.6.1".into()]),
                source: Some("registry+https://github.com/rust-lang/crates.io-index".into()),
                fixed: None,
            }]
        );
        assert_eq!(
            report.findings[0].line(),
            "advisory: RUSTSEC-2021-0003 smallvec 1.6.0: patched ranges >=0.6.14, <1.0.0 OR >=1.6.1"
        );
    }

    #[test]
    fn fetches_once_then_checks_offline_and_refuses_a_finding() {
        let (green, lines, script) = run(vec![ran(true, ""), ran(false, RECORDED)]);
        assert!(!green);
        let calls: Vec<Vec<String>> = script.calls.iter().map(|(a, _)| a.clone()).collect();
        let expected: Vec<Vec<String>> = [FETCH, CHECK]
            .iter()
            .map(|args| args.split(' ').map(str::to_owned).collect())
            .collect();
        assert_eq!(calls, expected);
        assert!(
            script.calls[1].1 <= script.calls[0].1,
            "one shared deadline"
        );
        assert_eq!(
            lines,
            [
                "advisory: RUSTSEC-2021-0003 smallvec 1.6.0: patched ranges >=0.6.14, <1.0.0 OR >=1.6.1; no fixed release named: index entry unread (no entry in this test)"
            ]
        );
        for line in &lines {
            assert!(!line.contains("--precise") && !line.contains("cargo update"));
        }
    }

    /// #8: with a fresh index entry the refusal names the lowest published, non-yanked upgrade a
    /// patched range allows (1.6.1 is yanked here) and the command that takes it; with a warm
    /// stale entry it names the ranges, why, and no release or command.
    #[test]
    fn a_verified_minimum_fixed_release_is_named_only_from_a_fresh_entry() {
        let mut fresh = smallvec(true);
        let (green, lines, _) = run_with(vec![ran(true, ""), ran(false, RECORDED)], &mut fresh);
        assert!(!green);
        assert_eq!(fresh.asked, ["smallvec"]);
        assert_eq!(
            lines,
            [
                "advisory: RUSTSEC-2021-0003 smallvec 1.6.0: patched ranges >=0.6.14, <1.0.0 OR >=1.6.1; minimum fixed release 1.6.2 (cargo update -p smallvec@1.6.0 --precise 1.6.2)"
            ]
        );
        let mut stale = smallvec(false);
        let (_, lines, _) = run_with(vec![ran(true, ""), ran(false, RECORDED)], &mut stale);
        assert_eq!(
            lines,
            [
                "advisory: RUSTSEC-2021-0003 smallvec 1.6.0: patched ranges >=0.6.14, <1.0.0 OR >=1.6.1; no fixed release named: index entry not fetched in this run"
            ]
        );
        // Another registry's crate, or an advisory without patched ranges, is never looked up.
        let other = RECORDED.replace(
            "registry+https://github.com/rust-lang/crates.io-index",
            "registry+https://example.invalid/index",
        );
        let mut index = smallvec(true);
        let (_, lines, _) = run_with(vec![ran(true, ""), ran(false, &other)], &mut index);
        assert!(
            lines[0].ends_with("; no fixed release named: not a crates.io crate"),
            "{lines:?}"
        );
        let none = diagnostic(
            "RUSTSEC-1",
            "smallvec",
            "1.6.0",
            "Solution: No safe upgrade is available!",
        );
        let (_, lines, _) = run_with(vec![ran(true, ""), ran(false, &none)], &mut index);
        assert_eq!(
            lines,
            ["advisory: RUSTSEC-1 smallvec 1.6.0: no patched range declared"]
        );
        assert!(index.asked.is_empty(), "{:?}", index.asked);
    }

    #[test]
    fn a_clean_run_with_warnings_is_green() {
        let warning = serde_json::json!({"type": "diagnostic", "fields": {"severity": "warning",
            "code": "unmaintained", "message": "m",
            "advisory": {"id": "RUSTSEC-2000-0001", "package": "old"}}})
        .to_string();
        let ignored = serde_json::json!({"type": "diagnostic", "fields": {"severity": "note",
            "code": "advisory-ignored", "message": "m"}})
        .to_string();
        let summary = r#"{"fields":{"advisories":{"errors":0,"helps":0,"notes":1,"warnings":1}},"type":"summary"}"#;
        let (green, lines, _) = run(vec![
            ran(true, ""),
            ran(true, &format!("{warning}\n{ignored}\n{summary}\n")),
        ]);
        assert!(green, "{lines:?}");
        assert!(lines.is_empty(), "{lines:?}");
    }

    #[test]
    fn a_refresh_that_logs_an_error_or_exits_nonzero_stops_before_the_check() {
        // cargo deny 0.20.2 exits 0 when the database fetch fails and only logs the error.
        let logged = r#"{"fields":{"level":"ERROR","message":"failed to fetch database: timed out\nmore"},"type":"log"}"#;
        for fetch in [ran(true, logged), ran(false, "plain text error\n")] {
            let (green, lines, script) = run(vec![fetch]);
            assert!(!green);
            assert_eq!(script.calls.len(), 1, "no check after a failed refresh");
            assert_eq!(lines.len(), 1, "{lines:?}");
            assert!(
                lines[0].starts_with("advisory: refresh failed: "),
                "{lines:?}"
            );
        }
        let (_, lines, _) = run(vec![ran(true, logged)]);
        assert_eq!(
            lines,
            ["advisory: refresh failed: failed to fetch database: timed out"]
        );
    }

    #[test]
    fn an_expired_refresh_or_check_is_red_and_starts_nothing_more() {
        let expired = Ran {
            ok: false,
            expired: true,
            stderr: String::new(),
        };
        let (green, lines, script) = run(vec![expired.clone()]);
        assert!(!green);
        assert_eq!(script.calls.len(), 1);
        assert_eq!(
            lines,
            ["advisory: refresh failed: the 600 s step deadline passed"]
        );
        let (green, lines, script) = run(vec![ran(true, ""), expired]);
        assert!(!green);
        assert_eq!(script.calls.len(), 2);
        assert_eq!(
            lines,
            ["advisory: check failed: the 600 s step deadline passed"]
        );
    }

    #[test]
    fn a_failed_check_without_a_finding_is_red_with_context() {
        let (green, lines, _) = run(vec![ran(true, ""), ran(false, "something broke\n")]);
        assert!(!green);
        assert_eq!(
            lines,
            [
                "advisory: check failed: cargo deny exited nonzero without a finding",
                "  something broke"
            ]
        );
        // An error diagnostic is red even when the exit status says otherwise.
        let (green, _, _) = run(vec![
            ran(true, ""),
            ran(true, &diagnostic("RUSTSEC-1", "a", "1.0.0", "Solution: x")),
        ]);
        assert!(!green);
    }

    #[test]
    fn solutions_map_to_ranges_none_or_unknown_and_versions_keep_build_metadata() {
        let none = parse(&diagnostic(
            "RUSTSEC-1",
            "a",
            "1.0.0+build.5",
            "Solution: No safe upgrade is available!",
        ));
        assert_eq!(none.findings[0].patched, Patched::None);
        assert_eq!(
            none.findings[0].line(),
            "advisory: RUSTSEC-1 a 1.0.0+build.5: no patched range declared"
        );
        let unknown = parse(&diagnostic(
            "RUSTSEC-2",
            "b",
            "2.0.0",
            "Solution: reinstall",
        ));
        assert_eq!(unknown.findings[0].patched, Patched::Unknown);
        assert!(
            unknown.findings[0]
                .line()
                .ends_with(": patched ranges unavailable")
        );
        let one = parse(&diagnostic(
            "RUSTSEC-3",
            "c",
            "0.3.1",
            "Solution: Upgrade to ^0.3.2 (try `cargo update -p c`)",
        ));
        assert_eq!(
            one.findings[0].patched,
            Patched::Ranges(vec!["^0.3.2".into()])
        );
        // A yanked crate denied by policy is an error with no advisory.
        let yanked = serde_json::json!({"type": "diagnostic", "fields": {"severity": "error",
            "code": "yanked", "message": "detected yanked crate (try `cargo update -p d`)"}});
        let report = parse(&yanked.to_string());
        assert_eq!(
            report.other_errors,
            ["advisory: yanked: detected yanked crate (try `cargo update -p d`)"]
        );
    }
}
