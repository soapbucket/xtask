//! The per-test time budget of `check pr` (#2711, #3663). [`BUDGET_SECS`] is a single-slot budget:
//! a test over it run alone belongs in `.config/heavy-tests.toml` with a reason, and review
//! enforces it from the author's single-slot time. A gate's times are wall times under load, which
//! stretched tests 10x and more at load 100 (#2711), so `test-budget` never fails a gate: it
//! warns past [`BUDGET_SECS`] (30 s) and flags past [`GATE_FLAG_SECS`] (90 s, half the 3-minute
//! `pr` profile kill time). A wall-clock budget can fail a gate again only on a quiet runner, or
//! as a CPU-time measure. `check pr` leaves the listed tests out; `cargo xtask check heavy` runs
//! exactly them nightly on main and at epic close (#3343; docs/testing.md), and `check batch`
//! runs every test.
//!
//! The heavy-tier file has one section per nextest binary id and one `"test name" = "reason"`
//! line per test:
//!
//! ```toml
//! ["app::it"]
//! "lemma_model::lemma_basudo_model" = "exhaustive model check, 11,464 schedules"
//! ```

use crate::check::{Runner as _, SystemRunner, WorkspaceGraph};

/// Where the heavy tier is listed, relative to the workspace root.
pub const HEAVY_FILE: &str = ".config/heavy-tests.toml";

/// The per-test budget, in seconds, for a test run alone (one test slot): over it a test belongs
/// in the heavy tier. Review enforces it from the author's single-slot time (review-checklist
/// row 23); `check pr` only warns past it, because load stretches wall time.
pub const BUDGET_SECS: f64 = 30.0;

/// The rolling issue that lists the slow tests; the `flag` and `summary` lines name it.
const SLOW_TESTS_ISSUE: &str = "#4382";

/// `check pr` flags a test past this wall time (90 s, half the 3-minute `pr` profile kill time,
/// #3663), louder than the warning, but does not fail. At load 44 a gate stretched tests 4.7x
/// (#2749); at load 100 the #2707 merge gate ran the `mid_size_count_pins_*` tests for 479 to
/// 566 s and the `tour_m2` tests for 402 to 436 s, so failing on wall time turned green gates red
/// (#2711).
pub const GATE_FLAG_SECS: f64 = 90.0;

/// The nextest profile `check pr` runs; `.config/nextest.toml` gives it a `JUnit` report.
pub const PROFILE: &str = "pr";

/// The nextest profile `cargo xtask check heavy` runs, with its own `JUnit` report.
pub const HEAVY_PROFILE: &str = "heavy";

/// One test case of a report: nextest binary id, test name and seconds.
pub type Case = (String, String, f64);

/// The `JUnit` report of a nextest `profile`. nextest writes it under the workspace root
/// (`[store] dir` in `.config/nextest.toml`), not under `CARGO_TARGET_DIR`.
#[must_use]
pub fn junit_path(root: &std::path::Path, profile: &str) -> std::path::PathBuf {
    root.join("target/nextest").join(profile).join("junit.xml")
}

/// The isolated `JUnit` report path of an experiment's nextest run.
#[must_use]
pub fn experiment_junit_path(root: &std::path::Path, name: &str) -> std::path::PathBuf {
    root.join("target/experiments/nextest")
        .join(name)
        .join(PROFILE)
        .join("junit.xml")
}

/// The report a step will write, when the step is a nextest run under [`PROFILE`] or
/// [`HEAVY_PROFILE`]; the step runner removes it first, so a stale report is never read.
#[must_use]
pub fn report_of(root: &std::path::Path, args: &[String]) -> Option<std::path::PathBuf> {
    let at = args.iter().position(|a| a == "--profile")?;
    let profile = args.get(at + 1)?;
    if args.first().map(String::as_str) != Some("nextest") {
        return None;
    }
    if let Some(name) = args
        .iter()
        .position(|arg| arg == "--config-file")
        .and_then(|at| args.get(at + 1))
        .and_then(|config| config.strip_prefix("target/xtask/experiments/"))
        .and_then(|path| path.strip_suffix("/nextest.toml"))
    {
        return Some(experiment_junit_path(root, name));
    }
    (profile == PROFILE || profile == HEAVY_PROFILE).then(|| junit_path(root, profile))
}

/// One heavy-tier test: its nextest binary id, its name and why it may pass the budget.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Heavy {
    /// nextest binary id, such as `app` (unit tests) or `app::it` (an integration binary).
    pub binary: String,
    /// The test's full path inside the binary.
    pub name: String,
    /// Why it runs over budget, and where it runs instead, without the budget prefix.
    pub reason: String,
    /// Its declared time budget in seconds (#13), from the `budget_s=<seconds> | ` prefix of its
    /// reason. Every entry of the checked tree has one; `None` only in an old base's file.
    pub budget_s: Option<u64>,
    /// Listed under `[train."<binary>"]` (#3098): `check pr` leaves it out unless the diff
    /// touches `crates/xtask/` or the gate gets `--train`, and `check heavy` does not run it.
    pub train: bool,
}

/// The section prefix of the train tier: `[train."xtask::it"]` lists tests of binary `xtask::it`.
pub const TRAIN_PREFIX: &str = "train.";

/// The start of every heavy reason (#13): `budget_s=<seconds> | <reason>`.
pub const BUDGET_PREFIX: &str = "budget_s=";

/// The largest budget an entry may declare: one day.
pub const MAX_BUDGET_SECS: u64 = 86_400;

/// Splits `budget_s=<seconds> | <reason>` into the budget and the reason. `Ok(None)` when the
/// reason has no budget prefix.
fn split_budget(binary: &str, name: &str, reason: &str) -> Result<Option<(u64, String)>, String> {
    let Some(rest) = reason.strip_prefix(BUDGET_PREFIX) else {
        return Ok(None);
    };
    let bad = || {
        format!(
            "{HEAVY_FILE}: {binary} {name}: the budget must be `{BUDGET_PREFIX}<seconds> | <reason>` with 1 to {MAX_BUDGET_SECS} whole seconds and a reason"
        )
    };
    let (secs, text) = rest.split_once(" | ").ok_or_else(bad)?;
    let secs = Some(secs)
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|s| (1..=MAX_BUDGET_SECS).contains(s))
        .ok_or_else(bad)?;
    let text = text.trim();
    if text.is_empty() {
        return Err(bad());
    }
    Ok(Some((secs, text.to_owned())))
}

/// Characters a binary id or test name may hold: the filter quotes nothing.
fn plain(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b':' | b'-'))
}

/// Parses the heavy-tier file: heavy sections (`["app::it"]`) and train sections
/// (`[train."xtask::it"]`, #3098).
///
/// # Errors
///
/// Names the line's test when a reason is empty, a name or binary id holds a character other
/// than letters, digits, `_`, `-` and `:`, an entry sits outside a section, or a test repeats,
/// and, when the manifest plans the changed-heavy run, when an entry has no time budget.
pub fn parse_heavy(text: &str) -> Result<Vec<Heavy>, String> {
    // Only the changed-heavy run reads the budgets, so a workspace without one needs none.
    let budgets = crate::config::active()
        .role(crate::config::Role::HeavyChanged)
        .is_some();
    parse_heavy_with(text, budgets)
}

/// [`parse_heavy`] for the comparison base's file, which may predate the budget prefix (#13): an
/// entry without one reads with no budget.
///
/// # Errors
///
/// As [`parse_heavy`], except that a missing budget is no error.
pub fn parse_heavy_base(text: &str) -> Result<Vec<Heavy>, String> {
    parse_heavy_with(text, false)
}

fn parse_heavy_with(text: &str, budgets: bool) -> Result<Vec<Heavy>, String> {
    let table: toml::Table = toml::from_str(text).map_err(|error| {
        duplicate(text, &error).unwrap_or_else(|| crate::toml_error(HEAVY_FILE, text, &error))
    })?;
    let mut heavy: Vec<Heavy> = Vec::new();
    for (key, value) in &table {
        if key == "train" {
            let Some(train) = value.as_table() else {
                return Err(format!(
                    "{HEAVY_FILE}: train must be a table of binaries, got {}",
                    value.type_str()
                ));
            };
            for (binary, tests) in train {
                let section = tests.as_table().ok_or_else(|| {
                    format!(
                        "{HEAVY_FILE}: train.{binary} must be a table of test reasons, got {}",
                        tests.type_str()
                    )
                })?;
                push_tests(&mut heavy, binary, section, true, budgets)?;
            }
            continue;
        }
        let Some(section) = value.as_table() else {
            return Err(format!(
                "{HEAVY_FILE}: {key} is not a nextest binary id and test name"
            ));
        };
        push_tests(&mut heavy, key, section, false, budgets)?;
    }
    Ok(heavy)
}

/// Appends the `test = "reason"` lines of one `[binary]` (or `[train."binary"]`) section.
fn push_tests(
    heavy: &mut Vec<Heavy>,
    binary: &str,
    section: &toml::Table,
    train: bool,
    budgets: bool,
) -> Result<(), String> {
    for (name, reason) in section {
        let Some(reason) = reason.as_str() else {
            return Err(format!(
                "{HEAVY_FILE}: {binary} {name} is not a string reason, got {}",
                reason.type_str()
            ));
        };
        let reason = reason.trim();
        if !plain(binary) || !plain(name) {
            return Err(format!(
                "{HEAVY_FILE}: `{binary}` `{name}` is not a nextest binary id and test name"
            ));
        }
        if reason.is_empty() {
            return Err(format!("{HEAVY_FILE}: {binary} {name} has no reason"));
        }
        if heavy.iter().any(|h| h.binary == binary && h.name == *name) {
            return Err(format!("{HEAVY_FILE}: {binary} {name} is listed twice"));
        }
        let (budget_s, reason) = match split_budget(binary, name, reason)? {
            Some((secs, reason)) => (Some(secs), reason),
            None if budgets => {
                return Err(format!(
                    "{HEAVY_FILE}: {binary} {name} has no time budget: start its reason with `{BUDGET_PREFIX}<seconds> | `"
                ));
            }
            None => (None, reason.to_owned()),
        };
        heavy.push(Heavy {
            binary: binary.to_owned(),
            name: name.clone(),
            reason,
            budget_s,
            train,
        });
    }
    Ok(())
}

/// The "listed twice" message for a duplicate, whose parser error names no key: the span points
/// at the repeated key, so the key is read back from the document with its section.
fn duplicate(text: &str, error: &toml::de::Error) -> Option<String> {
    if error.message() != "duplicate key" {
        return None;
    }
    let (section, key) = error
        .span()
        .and_then(|span| crate::toml_key_at(text, span.start))?;
    let binary = section
        .strip_prefix(TRAIN_PREFIX)
        .unwrap_or(&section)
        .trim_matches('"');
    Some(format!("{HEAVY_FILE}: {binary} {key} is listed twice"))
}

/// The heavy entries of `head` a merge must prove (#13): each one outside the train tier that
/// `base` lacks, or whose budget or reason changed. A removed entry selects nothing.
#[must_use]
pub fn changed_heavy(head: &[Heavy], base: &[Heavy]) -> Vec<Heavy> {
    head.iter()
        .filter(|h| !h.train)
        .filter(|h| {
            !base.iter().any(|b| {
                !b.train
                    && b.binary == h.binary
                    && b.name == h.name
                    && b.budget_s == h.budget_s
                    && b.reason == h.reason
            })
        })
        .cloned()
        .collect()
}

/// The argument that names one selected entry to the changed-heavy report: binary, test and
/// budget, tab-separated.
#[must_use]
pub fn changed_arg(heavy: &Heavy) -> String {
    format!(
        "{}\t{}\t{}",
        heavy.binary,
        heavy.name,
        heavy.budget_s.unwrap_or(0)
    )
}

/// The changed-heavy report (#13) on the [`HEAVY_PROFILE`] report: each entry `args` names (see
/// [`changed_arg`]) ran exactly once within its budget. Prints `heavy changed: <binary> <test>
/// <seconds>s of <budget>s` per entry and a refusal line for each one that did not run, ran more
/// than once or ran over its budget.
///
/// # Errors
///
/// Returns a message when an argument is malformed or the report cannot be read.
pub fn changed_report(
    root: &std::path::Path,
    args: &[String],
    out: &mut dyn std::io::Write,
) -> Result<bool, String> {
    let cases = read_report(&junit_path(root, HEAVY_PROFILE))?;
    let mut ok = true;
    for arg in args {
        let mut fields = arg.split('\t');
        let (Some(binary), Some(name), Some(budget), None) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            return Err(format!("heavy changed: malformed entry {arg:?}"));
        };
        // A budget is at most MAX_BUDGET_SECS, so it fits u32 and converts to f64 exactly.
        let budget: u32 = budget
            .parse()
            .ok()
            .filter(|b| *b > 0)
            .ok_or_else(|| format!("heavy changed: {binary} {name} has no budget"))?;
        let runs: Vec<f64> = cases
            .iter()
            .filter(|(b, n, _)| b == binary && n == name)
            .map(|(_, _, secs)| *secs)
            .collect();
        let line = match runs.as_slice() {
            [] => format!("heavy changed: {binary} {name} did not run; the merge needs it"),
            [secs] if secs.is_finite() && *secs >= 0.0 && *secs <= f64::from(budget) => {
                writeln!(
                    out,
                    "heavy changed: {binary} {name} {secs:.1}s of {budget}s"
                )
                .map_err(|e| e.to_string())?;
                continue;
            }
            [secs] => {
                format!("heavy changed: {binary} {name} took {secs:.1}s, over its {budget}s budget")
            }
            many => format!(
                "heavy changed: {binary} {name} ran {} times; it must run once",
                many.len()
            ),
        };
        ok = false;
        writeln!(out, "{line}").map_err(|e| e.to_string())?;
    }
    Ok(ok)
}

/// The nextest filter that matches exactly the listed tests, or `None` for an empty list.
#[must_use]
pub fn filter(heavy: &[Heavy]) -> Option<String> {
    let terms: Vec<String> = heavy
        .iter()
        .map(|h| format!("(binary_id(={}) & test(={}))", h.binary, h.name))
        .collect();
    (!terms.is_empty()).then(|| terms.join(" | "))
}

/// Reads one attribute of an XML start tag; nextest escapes nothing in the attributes read here.
fn attribute<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let start = tag.find(&format!(" {name}=\""))? + name.len() + 3;
    let rest = tag.get(start..)?;
    rest.get(..rest.find('"')?)
}

/// Every `<testcase>` of a nextest `JUnit` report: (binary id, test name, seconds).
///
/// # Errors
///
/// Returns a message when a test case lacks its name, binary id or a numeric time.
pub fn junit_cases(xml: &str) -> Result<Vec<(String, String, f64)>, String> {
    let mut cases = Vec::new();
    for chunk in xml.split("<testcase").skip(1) {
        let tag = chunk.split('>').next().unwrap_or_default();
        let field = |name| attribute(tag, name).ok_or_else(|| format!("testcase without {name}"));
        let time = field("time")?;
        let seconds = time
            .parse::<f64>()
            .map_err(|e| format!("testcase time {time}: {e}"))?;
        cases.push((
            field("classname")?.to_owned(),
            field("name")?.to_owned(),
            seconds,
        ));
    }
    Ok(cases)
}

/// The tests of a nextest `JUnit` report that failed and then passed on a retry (a
/// `<flakyFailure>` or `<flakyError>` inside the `<testcase>`): (binary id, test name).
#[must_use]
pub fn junit_flakes(xml: &str) -> Vec<(String, String)> {
    let mut flakes = Vec::new();
    // Test output sits in CDATA sections; cut them so printed markup cannot forge a case.
    let xml = without_cdata(xml);
    for chunk in xml.split("<testcase").skip(1) {
        let tag = chunk.split('>').next().unwrap_or_default();
        // A self-closing case has no children, so it cannot hold a flaky element.
        let body = chunk.split("</testcase>").next().unwrap_or_default();
        let flaky =
            !tag.ends_with('/') && (body.contains("<flakyFailure") || body.contains("<flakyError"));
        if let (true, Some(binary), Some(name)) =
            (flaky, attribute(tag, "classname"), attribute(tag, "name"))
        {
            flakes.push((binary.to_owned(), name.to_owned()));
        }
    }
    flakes
}

/// `xml` without its `<![CDATA[...]]>` sections (an unterminated one runs to the end).
fn without_cdata(xml: &str) -> String {
    let mut parts = xml.split("<![CDATA[");
    let mut out = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        if let Some((_, after)) = part.split_once("]]>") {
            out.push_str(after);
        }
    }
    out
}

/// Prints one `flake:` line per flaky test of the report text `xml`.
///
/// # Errors
///
/// Returns a message when `out` cannot be written.
pub fn write_flakes(xml: &str, out: &mut dyn std::io::Write) -> Result<(), String> {
    for (binary, name) in junit_flakes(xml) {
        writeln!(out, "{}", flake_line(&binary, &name)).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// The flake lines of a `pr` report for a test step that failed, so `test-budget`, which does
/// not run after a failed step, is not the only place they print (#3119). A report that is
/// missing or unreadable prints nothing: the step already failed.
pub fn write_flakes_of_failed_run(root: &std::path::Path, out: &mut dyn std::io::Write) {
    if let Ok(xml) = std::fs::read_to_string(junit_path(root, PROFILE)) {
        drop(write_flakes(&xml, out));
    }
}

/// The line a gate prints for a test that passed on its retry; the merge train reads it back.
#[must_use]
pub fn flake_line(binary: &str, name: &str) -> String {
    format!("flake: {binary} {name} passed on retry")
}

/// The cases over `budget` seconds that the heavy tier does not list, slowest first.
#[must_use]
pub fn over_budget_cases(cases: &[Case], heavy: &[Heavy], budget: f64) -> Vec<Case> {
    let mut over: Vec<Case> = cases
        .iter()
        .filter(|(binary, name, seconds)| {
            *seconds > budget && !heavy.iter().any(|h| &h.binary == binary && &h.name == name)
        })
        .cloned()
        .collect();
    over.sort_by(|a, b| b.2.total_cmp(&a.2));
    over
}

/// The tests over `budget` seconds that the heavy tier does not list, slowest first, one line
/// each: `<binary> <test> <seconds>s`.
#[must_use]
pub fn over_budget(cases: &[Case], heavy: &[Heavy], budget: f64) -> Vec<String> {
    over_budget_cases(cases, heavy, budget)
        .iter()
        .map(|(binary, name, seconds)| format!("{binary} {name} {seconds:.1}s"))
        .collect()
}

fn read_report(path: &std::path::Path) -> Result<Vec<Case>, String> {
    let xml = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    junit_cases(&xml)
}

/// The tests `check pr` leaves out of the `test` step: the heavy tier, and the train tier unless
/// `include_train`.
#[must_use]
pub fn excluded(heavy: &[Heavy], include_train: bool) -> Vec<Heavy> {
    heavy
        .iter()
        .filter(|h| !(h.train && include_train))
        .cloned()
        .collect()
}

/// How many train-tier tests `check pr` leaves out when `include_train` is false.
#[must_use]
pub fn train_excluded(heavy: &[Heavy], include_train: bool) -> usize {
    if include_train {
        0
    } else {
        heavy.iter().filter(|h| h.train).count()
    }
}

fn train_binary(graph: &WorkspaceGraph, binary: &str) -> bool {
    let package = binary
        .split_once("::")
        .map_or(binary, |(package, _)| package);
    graph
        .crates
        .iter()
        .any(|c| c.train_only && c.name == package)
}

/// Refuse redundant per-test train exclusions for packages already in the train tier.
pub(crate) fn validate_train_rows(heavy: &[Heavy], graph: &WorkspaceGraph) -> Result<(), String> {
    if let Some(row) = heavy
        .iter()
        .find(|h| h.train && train_binary(graph, &h.binary))
    {
        return Err(format!(
            "{HEAVY_FILE}: train.\"{}\" is redundant with package.metadata.gate.tier = \"train\"",
            row.binary
        ));
    }
    Ok(())
}

fn read_heavy(root: &std::path::Path) -> Result<Vec<Heavy>, String> {
    match std::fs::read_to_string(root.join(HEAVY_FILE)) {
        Ok(text) => parse_heavy(&text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!("{HEAVY_FILE}: {e}")),
    }
}

fn read_budget_report(
    report: &std::path::Path,
    out: &mut dyn std::io::Write,
) -> Result<Option<(String, Vec<Case>)>, String> {
    let xml = std::fs::read_to_string(report).map_err(|e| format!("{}: {e}", report.display()))?;
    let cases = junit_cases(&xml)?;
    if cases.is_empty() {
        writeln!(
            out,
            "test-budget: {} lists no test; the test step ran nothing or did not finish its report",
            report.display()
        )
        .map_err(|e| e.to_string())?;
        return Ok(None);
    }
    Ok(Some((xml, cases)))
}

/// The `test-budget` argument of a `check pr --tests touched` gate (#5840). Its test step passes
/// `--no-tests warn`, so a touched module with no test leaves a report with no case in it.
pub const TOUCHED: &str = "--tests-touched";

/// The `test-budget` step of a `--tests touched` gate: [`check`], except that an absent report or
/// a report with no test passes with a note, so the chain still reaches the named tests. The
/// runner removes the report before the test step starts, so neither case can be an earlier
/// run's report.
///
/// # Errors
///
/// Returns what [`check`] returns, or a message when the report cannot be read.
pub fn check_touched(root: &std::path::Path, out: &mut dyn std::io::Write) -> Result<bool, String> {
    let report = junit_path(root, PROFILE);
    let empty = match std::fs::read_to_string(&report) {
        Ok(xml) => junit_cases(&xml)?.is_empty(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Err(e) => return Err(format!("{}: {e}", report.display())),
    };
    if empty {
        writeln!(
            out,
            "test-budget: {} lists no test; the touched filter selected none",
            report.display()
        )
        .map_err(|e| e.to_string())?;
        return Ok(true);
    }
    check(root, out)
}

/// The `test-budget` step: reads the [`PROFILE`] report under `root` and the heavy tier, warns
/// once per unlisted test over [`BUDGET_SECS`], and flags once per unlisted test over
/// [`GATE_FLAG_SECS`]. Load sets a gate's wall times, so it never fails on them; it fails only
/// on a report with no test in it. Train-only packages skip the 30 s warning, but keep the
/// 90 s flag; their tier comes from the workspace graph.
///
/// # Errors
///
/// Returns a message when the report or the heavy-tier file cannot be read or parsed.
pub fn check(root: &std::path::Path, out: &mut dyn std::io::Write) -> Result<bool, String> {
    let heavy = read_heavy(root)?;
    let report = junit_path(root, PROFILE);
    let Some((xml, cases)) = read_budget_report(&report, out)? else {
        return Ok(false);
    };
    // A `--train` gate runs with `--retries 1` (#3119); an author's run has none, so none print.
    write_flakes(&xml, out)?;
    let graph = SystemRunner {
        root: root.to_owned(),
    }
    .graph()?;
    validate_train_rows(&heavy, &graph)?;
    let ordinary: Vec<Case> = cases
        .iter()
        .filter(|(binary, _, _)| !train_binary(&graph, binary))
        .cloned()
        .collect();
    let flagged = over_budget(&cases, &heavy, GATE_FLAG_SECS);
    let mut warned = 0_usize;
    for line in over_budget(&ordinary, &heavy, BUDGET_SECS) {
        if !flagged.contains(&line) {
            warned += 1;
            writeln!(
                out,
                "test-budget: warn {line} is over {BUDGET_SECS} s in this run; if it is over {BUDGET_SECS} s alone, list it in {HEAVY_FILE}"
            )
            .map_err(|e| e.to_string())?;
        }
    }
    for line in &flagged {
        writeln!(
            out,
            "test-budget: flag {line} is over {GATE_FLAG_SECS} s in this run; if it is over {BUDGET_SECS} s alone, make it faster or list it with a reason in {HEAVY_FILE} (the open slow-test list is {SLOW_TESTS_ISSUE})"
        )
        .map_err(|e| e.to_string())?;
    }
    if warned + flagged.len() > 0 {
        // One count line for a reader who skips the rows; its text never starts `warn` or `flag`,
        // so the factory's `slow_tests.py` row reader does not count it as a test.
        writeln!(
            out,
            "test-budget: summary: {warned} warn, {} flag ({SLOW_TESTS_ISSUE} lists the slow tests; a test over {BUDGET_SECS} s alone is made faster or listed in {HEAVY_FILE})",
            flagged.len()
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(true)
}

/// Checks one experiment's isolated nextest report against the PR test-time budgets.
///
/// # Errors
///
/// Returns a message when the report cannot be read or parsed.
pub fn check_experiment(
    root: &std::path::Path,
    name: &str,
    out: &mut dyn std::io::Write,
) -> Result<bool, String> {
    let report = experiment_junit_path(root, name);
    let Some((_xml, cases)) = read_budget_report(&report, out)? else {
        return Ok(false);
    };
    let flagged = over_budget(&cases, &[], GATE_FLAG_SECS);
    let mut warned = 0_usize;
    for line in over_budget(&cases, &[], BUDGET_SECS) {
        if flagged.contains(&line) {
            continue;
        }
        warned += 1;
        writeln!(
            out,
            "test-budget: warn {line} is over {BUDGET_SECS} s in this run; if it is over {BUDGET_SECS} s alone, make it faster"
        )
        .map_err(|e| e.to_string())?;
    }
    for line in over_budget(&cases, &[], GATE_FLAG_SECS) {
        writeln!(
            out,
            "test-budget: flag {line} is over {GATE_FLAG_SECS} s in this run; make it faster"
        )
        .map_err(|e| e.to_string())?;
    }
    if warned + flagged.len() > 0 {
        writeln!(
            out,
            "test-budget: summary: {warned} warn, {} flag",
            flagged.len()
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(true)
}

/// The `heavy-report` step of `cargo xtask check heavy`: reads the [`HEAVY_PROFILE`] report,
/// prints `heavy: <binary> <test> <seconds>s` for each test, slowest first, and fails once per
/// heavy entry that matched no test (`heavy tier: <binary> <test> matched no test; remove its
/// entry`), so a renamed or deleted test cannot leave a dead entry behind.
///
/// # Errors
///
/// Returns a message when the report or the heavy-tier file cannot be read or parsed.
pub fn heavy_report(root: &std::path::Path, out: &mut dyn std::io::Write) -> Result<bool, String> {
    // The train tier runs in the merge train's gate, not in this profile.
    let mut heavy = read_heavy(root)?;
    heavy.retain(|h| !h.train);
    let mut cases = read_report(&junit_path(root, HEAVY_PROFILE))?;
    cases.sort_by(|a, b| b.2.total_cmp(&a.2));
    for (binary, name, seconds) in &cases {
        writeln!(out, "heavy: {binary} {name} {seconds:.1}s").map_err(|e| e.to_string())?;
    }
    let mut ok = true;
    for h in &heavy {
        if !cases.iter().any(|(b, n, _)| b == &h.binary && n == &h.name) {
            ok = false;
            writeln!(
                out,
                "heavy tier: {} {} matched no test; remove its entry",
                h.binary, h.name
            )
            .map_err(|e| e.to_string())?;
        }
    }
    Ok(ok)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_non_string_reason_is_refused_naming_the_test() {
        let error = parse_heavy("[\"a\"]\n\"t\" = 3\n").unwrap_err();
        assert!(error.contains("a t "), "{error}");
        assert!(error.contains(HEAVY_FILE), "{error}");
    }

    #[test]
    fn a_line_that_is_not_a_key_value_pair_is_refused_naming_the_file() {
        let error = parse_heavy("[\"a\"]\nnot a line\n").unwrap_err();
        assert!(error.contains(HEAVY_FILE), "{error}");
    }
}
