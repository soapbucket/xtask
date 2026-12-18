//! The batch state (#4991): each step's latest result for one head, base and plan, kept across
//! the runs that finish a batch, and the `batch-green:` record `check batch` prints once those
//! results cover the full plan. xtask alone decides that a batch is complete; `work.py done --to
//! green` only checks the record's head and base.
//!
//! The file is a key line, `batch-state v2 head=<sha> base=<sha> plan=<digest>`, then one line
//! per step that has a status, `start|ok|fail <label>`, sorted by label. A run marks a step
//! `start` before it runs and `ok` or `fail` as it ends, each time writing the whole file anew (a
//! temp file renamed over it, [`super::BatchRunner::state_writer`]), so a reader sees one whole
//! state or the one before it, and a step is `ok` only when its latest run passed and that
//! result reached the file. A file that is not exactly that shape is damaged and is never read in
//! part.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use sha2::{Digest as _, Sha256};

/// Where `check batch` keeps its state, relative to the root, beside `target/xtask/last-batch`.
pub const BATCH_STATE: &str = "target/xtask/batch-state";

/// The file a run locks for its whole length ([`super::BatchRunner::lock_state`]), relative to
/// the root. It is not the state file, which each write replaces with a new file.
pub const BATCH_LOCK: &str = "target/xtask/batch-state.lock";

/// What a run must share with the state to add its results to it: the commit tested, the commit
/// its diff is from, and the sha256 of the full plan's `batch-step:` lines.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Key {
    head: String,
    base: String,
    plan: String,
}

impl Key {
    /// The key of a run at `head` diffed from `base` with the full plan `steps` (state, label).
    pub(super) fn new(head: &str, base: &str, steps: &[(&str, String)]) -> Self {
        let mut lines = String::new();
        for line in step_lines(steps) {
            lines.push_str(&line);
            lines.push('\n');
        }
        Self {
            head: head.to_owned(),
            base: base.to_owned(),
            plan: sha256_hex(lines.as_bytes()),
        }
    }

    /// The digest of the full plan's `batch-step:` lines.
    pub(super) fn plan(&self) -> &str {
        &self.plan
    }

    /// The fields as printed: `head=<sha> base=<sha> plan=<digest>`.
    fn fields(&self) -> String {
        key_fields(&self.head, &self.base, &self.plan)
    }

    /// The first line of a state file.
    fn line(&self) -> String {
        format!("batch-state v2 {}", self.fields())
    }
}

/// The key fields as printed: `head=<sha> base=<sha> plan=<digest>`.
pub(super) fn key_fields(head: &str, base: &str, plan: &str) -> String {
    format!("head={head} base={base} plan={plan}")
}

/// The lowercase hex sha256 of `bytes`.
pub(super) fn sha256_hex(bytes: &[u8]) -> String {
    let mut hex = String::with_capacity(64);
    for byte in Sha256::digest(bytes) {
        let _infallible = write!(hex, "{byte:02x}");
    }
    hex
}

/// The `batch-step: <state> <label>` line of each step of the full plan.
pub(super) fn step_lines(steps: &[(&str, String)]) -> Vec<String> {
    steps
        .iter()
        .map(|(state, label)| format!("batch-step: {state} {label}"))
        .collect()
}

/// The `batch-plan:` line printed before the steps run.
pub(super) fn plan_line(key: &Key, steps: usize) -> String {
    format!("batch-plan: {} steps={steps}", key.fields())
}

/// The latest status of a step in the state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mark {
    /// The step is about to run, or ran and left no result: its earlier result no longer counts.
    Start,
    /// The step ran and passed.
    Pass,
    /// The step ran and failed, or could not run.
    Fail,
}

impl Mark {
    /// The word a state line carries for this mark.
    pub(super) fn word(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Pass => "ok",
            Self::Fail => "fail",
        }
    }

    /// The mark a state line's word names, if any.
    fn from_word(word: &str) -> Option<Self> {
        [Self::Start, Self::Pass, Self::Fail]
            .into_iter()
            .find(|mark| mark.word() == word)
    }
}

/// Each step's latest status, by label.
pub(super) type Found = BTreeMap<String, Mark>;

/// The whole state file for `key` holding `found`: the key line, then one line per step.
pub(super) fn render(key: &Key, found: &Found) -> String {
    let mut text = format!("{}\n", key.line());
    for (label, mark) in found {
        text.extend([mark.word(), " ", label.as_str(), "\n"]);
    }
    text
}

/// Each step's latest status in a state file at `key`, or why the file is not one: no key line,
/// another key, or damage (a last line with no newline, a line that is not `<mark> <label>`, or
/// a label given twice). The writer never leaves any of these, so a damaged file is refused
/// whole rather than read in part.
///
/// # Errors
///
/// Returns why the text is not a state at `key`.
pub(super) fn results(text: &str, key: &Key) -> Result<Found, String> {
    let first = text.split('\n').next().unwrap_or_default();
    if first != key.line() {
        return Err(format!(
            "{BATCH_STATE} is not this run's state (`{first}`, not `{}`)",
            key.line()
        ));
    }
    let Some(body) = text.strip_suffix('\n') else {
        return Err(format!(
            "{BATCH_STATE} is damaged: its last line has no newline"
        ));
    };
    let mut found = Found::new();
    for line in body.split('\n').skip(1) {
        let parsed = line
            .split_once(' ')
            .and_then(|(word, label)| Some((Mark::from_word(word)?, label)))
            .filter(|(_, label)| !label.is_empty());
        let Some((mark, label)) = parsed else {
            return Err(format!(
                "{BATCH_STATE} is damaged: not a step status: `{line}`"
            ));
        };
        if found.insert(label.to_owned(), mark).is_some() {
            return Err(format!(
                "{BATCH_STATE} is damaged: `{label}` has two statuses"
            ));
        }
    }
    Ok(found)
}

/// The `batch-green:` record when `found` covers the full plan `steps`: every step that runs has
/// `ok` as its latest status, and every other step is skipped. A missing tool or a held step
/// never covers. Otherwise the labels of the steps still without an `ok` status.
///
/// # Errors
///
/// Returns the labels still to pass.
pub(super) fn record(
    key: &Key,
    steps: &[(&str, String)],
    found: &Found,
) -> Result<String, Vec<String>> {
    let left: Vec<String> = steps
        .iter()
        .filter(|(state, label)| match *state {
            "skip" => false,
            "run" => found.get(label) != Some(&Mark::Pass),
            _ => true,
        })
        .map(|(_, label)| label.clone())
        .collect();
    if left.is_empty() {
        Ok(format!(
            "batch-green: {} steps={}",
            key.fields(),
            steps.len()
        ))
    } else {
        Err(left)
    }
}

/// What a resume log gives a run: the steps whose whole `ok` line at this head it holds, and the
/// labels of other `progress:` lines that seed nothing.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Resumed {
    /// The steps the log shows passed at this key.
    pub(super) passed: Vec<String>,
    /// Steps with a `progress:` line that is not a whole `ok` at this head (a failure, a line cut
    /// short when the host died, another head) and no whole `ok` line: they run again.
    pub(super) unfinished: Vec<String>,
}

/// The step label of a whole `progress: step <label>: ok (<secs>s) at <secs>s head=<sha>` line
/// whose head is `head`, or `None` for any other line. The `--hosts` join reads shard logs with it
/// too ([`super::split`]).
pub(super) fn ok_label<'a>(line: &'a str, head: &str) -> Option<&'a str> {
    let rest = line.strip_prefix("progress: step ")?;
    let (rest, line_head) = rest.rsplit_once(" head=")?;
    let (rest, at) = rest.rsplit_once(" at ")?;
    let secs_ok = |s: &str, tail: &str| {
        s.strip_suffix(tail)
            .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit() || c == '.'))
    };
    let (label, took) = rest.strip_suffix(')')?.rsplit_once(": ok (")?;
    (line_head == head && !label.is_empty() && secs_ok(at, "s") && secs_ok(took, "s"))
        .then_some(label)
}

/// What the captured output of an earlier `check batch` run, `log`, shows passed for a run at
/// `key` over the full plan `labels`. Only the lines after the last `batch-plan:` line count, and
/// that line's head, base and plan digest must equal `key`. A step passed only on a whole `ok`
/// progress line at the key's head; every other line is ignored.
///
/// # Errors
///
/// Returns why the log is not for this run: no plan line, another head, base or plan, or an `ok`
/// for a label that is not a step of the plan.
pub(super) fn resume(log: &str, key: &Key, labels: &[&str]) -> Result<Resumed, String> {
    let lines: Vec<&str> = log.lines().collect();
    let Some(at) = lines.iter().rposition(|l| l.starts_with("batch-plan: ")) else {
        return Err("the resume log has no batch-plan line".to_owned());
    };
    let plan = lines.get(at).copied().unwrap_or_default();
    let field = |name: &str| {
        plan.split(' ')
            .find_map(|w| w.strip_prefix(name))
            .unwrap_or_default()
    };
    for (name, mine) in [
        ("head=", &key.head),
        ("base=", &key.base),
        ("plan=", &key.plan),
    ] {
        if field(name) != mine {
            return Err(format!(
                "the resume log's {} differs: log `{}`, this run `{mine}`",
                name.trim_end_matches('='),
                field(name)
            ));
        }
    }
    let mut passed: Vec<String> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for line in lines.iter().skip(at + 1) {
        if let Some(label) = ok_label(line, &key.head) {
            if !labels.contains(&label) {
                return Err(format!(
                    "the resume log has an ok for `{label}`, which is not a step of this plan"
                ));
            }
            if !passed.iter().any(|p| p == label) {
                passed.push(label.to_owned());
            }
        } else if let Some(rest) = line.strip_prefix("progress: step ") {
            let label = rest.split(": ").next().unwrap_or(rest);
            if !seen.iter().any(|s| s == label) {
                seen.push(label.to_owned());
            }
        }
    }
    seen.retain(|label| !passed.contains(label));
    Ok(Resumed {
        passed,
        unfinished: seen,
    })
}

/// Refuses a plan in which two steps share a label: the state keys results by label.
///
/// # Errors
///
/// Returns the first label planned twice.
pub(super) fn unique_labels(steps: &[(&str, String)]) -> Result<(), String> {
    let mut seen = std::collections::BTreeSet::new();
    match steps.iter().find(|(_, label)| !seen.insert(label)) {
        Some((_, label)) => Err(format!(
            "check batch: two planned steps share the label `{label}`; the batch state keys its \
             results by label"
        )),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::{Found, Key, Mark, record, render, results, unique_labels};

    fn plan() -> Vec<(&'static str, String)> {
        vec![
            ("run", "fmt".to_owned()),
            ("skip", "mutants".to_owned()),
            ("run", "miri kiln".to_owned()),
        ]
    }

    fn key() -> Key {
        Key::new(&"1".repeat(40), &"2".repeat(40), &plan())
    }

    /// `found` with `label` set to `mark`, written out and read back, as a run's write is.
    fn set(key: &Key, found: &Found, label: &str, mark: Mark) -> Found {
        let mut next = found.clone();
        next.insert(label.to_owned(), mark);
        results(&render(key, &next), key).unwrap()
    }

    #[test]
    fn the_latest_status_of_each_step_decides_the_record() {
        let key = key();
        let found = set(&key, &Found::new(), "fmt", Mark::Pass);
        let found = set(&key, &found, "miri kiln", Mark::Fail);
        assert_eq!(
            record(&key, &plan(), &found),
            Err(vec!["miri kiln".to_owned()])
        );
        let found = set(&key, &found, "miri kiln", Mark::Pass);
        let line = record(&key, &plan(), &found).unwrap();
        assert!(
            line.starts_with(&format!(
                "batch-green: head={} base={} plan=",
                "1".repeat(40),
                "2".repeat(40)
            )),
            "{line}"
        );
        assert!(line.ends_with(" steps=3"), "{line}");
        // A pass followed by a failure is a failure.
        let found = set(&key, &found, "fmt", Mark::Fail);
        assert_eq!(record(&key, &plan(), &found), Err(vec!["fmt".to_owned()]));
    }

    /// The file is the key line and one `<mark> <label>` line per step, sorted by label, a label
    /// with a space kept whole.
    #[test]
    fn a_state_is_its_key_line_and_one_line_per_step() {
        let key = key();
        let found = set(&key, &Found::new(), "miri kiln", Mark::Start);
        let found = set(&key, &found, "fmt", Mark::Pass);
        assert_eq!(
            render(&key, &found),
            format!(
                "batch-state v2 head={} base={} plan={}\nok fmt\nstart miri kiln\n",
                key.head, key.base, key.plan
            )
        );
        assert_eq!(render(&key, &Found::new()), format!("{}\n", key.line()));
    }

    /// #4991 round 3: each step the work.py floor let a batch go green without, dropped alone
    /// from the results of a plan that runs it, keeps the record back. `build-instr-stage` and
    /// `instr` run only on a Linux host with Valgrind and pins, so no stub plan holds them; the
    /// integration test `a_state_without_any_one_planned_step_prints_no_record` drops the rest
    /// from a real batch plan.
    #[test]
    fn every_round_three_omission_alone_keeps_the_record_back() {
        let omissions = [
            "simd-x86 miri",
            "simd-x86 native",
            "build-compile",
            "build-compile ember",
            "hygiene typos",
            "test-compile kiln",
            "doc-default kiln",
            "test-doc kiln",
            "experiments-archive upkeep-lepo",
            "build-instr-stage",
            "instr",
            "fuzz frame",
        ];
        let mut steps = plan();
        steps.extend(omissions.iter().map(|label| ("run", (*label).to_owned())));
        let key = Key::new(&"1".repeat(40), &"2".repeat(40), &steps);
        let all = |skip: &str| {
            let found: Found = steps
                .iter()
                .filter(|(state, label)| *state == "run" && label != skip)
                .map(|(_, label)| (label.clone(), Mark::Pass))
                .collect();
            results(&render(&key, &found), &key).unwrap()
        };
        let line = record(&key, &steps, &all("")).unwrap();
        assert!(line.starts_with("batch-green: "), "{line}");
        for label in omissions {
            assert_eq!(
                record(&key, &steps, &all(label)),
                Err(vec![label.to_owned()]),
                "{label}"
            );
        }
    }

    #[test]
    fn a_missing_or_held_step_never_covers_the_plan() {
        for state in ["missing", "held"] {
            let mut steps = plan();
            steps.push((state, "deny".to_owned()));
            let key = Key::new(&"1".repeat(40), &"2".repeat(40), &steps);
            let found: Found = ["fmt", "miri kiln", "deny"]
                .into_iter()
                .map(|label| (label.to_owned(), Mark::Pass))
                .collect();
            assert_eq!(
                record(&key, &steps, &found),
                Err(vec!["deny".to_owned()]),
                "{state}"
            );
        }
    }

    #[test]
    fn a_state_at_another_key_is_refused() {
        let key = key();
        let mut other_plan = plan();
        other_plan.pop();
        for other in [
            Key::new(&"3".repeat(40), &"2".repeat(40), &plan()),
            Key::new(&"1".repeat(40), &"3".repeat(40), &plan()),
            Key::new(&"1".repeat(40), &"2".repeat(40), &other_plan),
        ] {
            let error = results(&render(&other, &Found::new()), &key).unwrap_err();
            assert!(error.contains("is not this run's state"), "{error}");
        }
        for text in ["", "batch-state v1 x\n"] {
            let error = results(text, &key).unwrap_err();
            assert!(error.contains("is not this run's state"), "{error}");
        }
        // The key line of the round 4 format, whose rows each carried the key, is another key.
        let v1 = render(&key, &Found::new()).replacen(" v2 ", " v1 ", 1);
        let error = results(&v1, &key).unwrap_err();
        assert!(error.contains("is not this run's state"), "{error}");
    }

    /// #4991 round 5: a file the writer never leaves (a last line with no newline, a line that is
    /// not `<mark> <label>`, a label twice, a stray carriage return) is refused whole, never read
    /// in part, so a torn line can neither hide a `start` nor join the line after it.
    #[test]
    fn a_damaged_state_is_never_read_in_part() {
        let key = key();
        let good = render(&key, &set(&key, &Found::new(), "fmt", Mark::Pass));
        assert_eq!(results(&good, &key).unwrap().get("fmt"), Some(&Mark::Pass));
        let header = render(&key, &Found::new());
        for (text, why) in [
            (good.trim_end().to_owned(), "its last line has no newline"),
            (format!("{good}start fmt"), "its last line has no newline"),
            (format!("{good}start demo-"), "its last line has no newline"),
            (header.trim_end().to_owned(), "its last line has no newline"),
            (
                format!("{header}passed fmt\n"),
                "not a step status: `passed fmt`",
            ),
            (format!("{header}ok\n"), "not a step status: `ok`"),
            (format!("{header}ok \n"), "not a step status: `ok `"),
            (format!("{header}\n"), "not a step status: ``"),
            (format!("{good}start fmt\n"), "`fmt` has two statuses"),
            (
                format!("{good}{} ok demo-m5\n", "1".repeat(40)),
                "not a step status",
            ),
            (header.replace('\n', "\r\n"), "is not this run's state"),
        ] {
            let error = results(&text, &key).unwrap_err();
            assert!(error.contains(why), "{text:?}: {error}");
        }
    }

    /// #4991 round 4: a `start` takes the step's earlier result out of force; only a later `ok`
    /// passes it again, so a run killed, or a result write lost, after the start leaves the step
    /// not ok.
    #[test]
    fn a_start_without_a_later_ok_is_not_ok() {
        let key = key();
        let mut found = Found::new();
        for (label, mark) in [
            ("fmt", Mark::Start),
            ("fmt", Mark::Pass),
            ("miri kiln", Mark::Start),
            ("miri kiln", Mark::Pass),
            ("fmt", Mark::Start),
        ] {
            found = set(&key, &found, label, mark);
        }
        assert_eq!(found.get("fmt"), Some(&Mark::Start));
        assert_eq!(found.get("miri kiln"), Some(&Mark::Pass));
        assert_eq!(record(&key, &plan(), &found), Err(vec!["fmt".to_owned()]));
        let found = set(&key, &found, "fmt", Mark::Pass);
        record(&key, &plan(), &found).unwrap();
    }

    #[test]
    fn the_plan_digest_covers_every_state_and_label() {
        let base = Key::new("h", "b", &plan());
        let mut skipped = plan();
        if let Some(step) = skipped.get_mut(2) {
            step.0 = "skip";
        }
        let mut renamed = plan();
        if let Some(step) = renamed.get_mut(2) {
            step.1 = "miri fable".to_owned();
        }
        assert_ne!(base, Key::new("h", "b", &skipped));
        assert_ne!(base, Key::new("h", "b", &renamed));
        assert_eq!(base, Key::new("h", "b", &plan()));
    }

    #[test]
    fn two_steps_with_one_label_are_refused() {
        assert_eq!(unique_labels(&plan()), Ok(()));
        let mut twice = plan();
        twice.push(("run", "fmt".to_owned()));
        let error = unique_labels(&twice).unwrap_err();
        assert!(error.contains("share the label `fmt`"), "{error}");
    }
}
