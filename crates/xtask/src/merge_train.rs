//! Ordered squash merge trains. The single-PR flow remains in `merge`.
use crate::merge::{
    BatchLog, Build, Host, advisory_report, checked_gate, checked_remainder, flake_report,
};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;

type R<T> = Result<T, String>;
const USAGE: &str = "usage: cargo xtask merge --train <pr>... --subjects <file> [--merge [--heavy] [--batch-result <file> --batch-tree <tree>]] [--owner-approved <pr>[,<pr>...]] [--manifest <file>] (one line per PR, each ending in (#<pr>), matched by number; --owner-approved only when the PR carries a comment quoting the owner's approval; --batch-result and --batch-tree go together, need --merge and depth one, and name the queue's checked result and the 40-hex tree it checked; --manifest names the caller's checked batch as JSON (base, tree, and members with number, head and parents), runs at depth one and lists exactly the train's PRs; <PREFIX>_TRAIN_DEPTH=2 or 3 needs --merge, executable <PREFIX>_TRAIN_BURST and <PREFIX>_TRAIN_GATE other than local, with <PREFIX> the manifest's repo.env_prefix)";

/// The digits of the trailing `(#N)` of a subject line: no sign, no leading zero.
fn subject_digits(line: &str) -> Option<&str> {
    let digits = line.strip_suffix(')')?.rsplit_once("(#")?.1;
    let canonical = digits.bytes().all(|b| b.is_ascii_digit()) && !digits.starts_with('0');
    (canonical && !digits.is_empty()).then_some(digits)
}

/// A single PR or an ordered train with one subject per PR.
#[derive(Debug, PartialEq, Eq)]
pub enum Args {
    /// Existing single-PR arguments.
    Single(u64, Option<String>),
    /// PR numbers and subjects, whether to merge after gating, the PRs the owner approved to
    /// change `merge.rs` or `merge_train.rs` inside the train, and whether to run the heavy
    /// tier in the gate worktree after the merges, followed by the subjects path.
    Train(Vec<(u64, String)>, bool, Vec<u64>, bool, String),
    /// A merging train with the queue's batch result for its first group (#6063): PR numbers and
    /// subjects, the owner-approved PRs, `--heavy`, the subjects path and the batch input.
    BatchTrain(Vec<(u64, String)>, Vec<u64>, bool, String, BatchInput),
    /// A train or batch train (never `Single`) with the caller's checked batch manifest (#6):
    /// every member's checked head and every parent edge, kept through the whole run.
    Manifest(Box<Self>, BatchManifest),
}

/// The caller's immutable record of the batch it checked (#6): the main commit it built on, the
/// tree it checked, and each member's checked head and parents. The train refuses a member whose
/// live head moved, lands parents before children, and holds every descendant of a member it
/// excludes, through every split, conflict and ejection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchManifest {
    /// The main commit the batch was built on, 40 lowercase hex characters.
    pub base: String,
    /// The tree the caller checked, 40 lowercase hex characters.
    pub tree: String,
    /// The members in the caller's order.
    pub members: Vec<ManifestMember>,
}

/// One member of a [`BatchManifest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestMember {
    /// The PR number.
    pub number: u64,
    /// The head the caller checked, 40 lowercase hex characters.
    pub head: String,
    /// The members this one is stacked on; each lands before it.
    pub parents: Vec<u64>,
}

impl BatchManifest {
    /// Reads a manifest: JSON with `base`, `tree` and `members`, each member a `number`, a `head`
    /// and a `parents` list of other members' numbers. Every SHA is full, numbers are unique and
    /// positive, and the parent edges name members and form no cycle.
    ///
    /// # Errors
    /// Returns what is malformed.
    pub fn parse(text: &str) -> R<Self> {
        use serde_json::Value;
        let value: Value =
            serde_json::from_str(text).map_err(|e| format!("manifest is not JSON: {e}"))?;
        let full = |name: &str, value: Option<&Value>| -> R<String> {
            match value.and_then(Value::as_str) {
                Some(text) if sha(text) => Ok(text.to_owned()),
                Some(text) => Err(format!("manifest {name} {text} is not a full SHA")),
                None => Err(format!("manifest has no {name}")),
            }
        };
        let base = full("base", value.get("base"))?;
        let tree = full("tree", value.get("tree"))?;
        let list = value
            .get("members")
            .and_then(Value::as_array)
            .filter(|list| !list.is_empty())
            .ok_or("manifest has no members")?;
        let mut members: Vec<ManifestMember> = Vec::new();
        for member in list {
            let number = member
                .get("number")
                .and_then(Value::as_u64)
                .filter(|&n| n > 0)
                .ok_or_else(|| format!("manifest member without a number: {member}"))?;
            let head = full(&format!("head of #{number}"), member.get("head"))?;
            let parents = member
                .get("parents")
                .and_then(Value::as_array)
                .ok_or_else(|| format!("manifest member #{number} has no parents list"))?
                .iter()
                .map(|parent| {
                    parent
                        .as_u64()
                        .filter(|&n| n > 0)
                        .ok_or_else(|| format!("manifest member #{number}: bad parent {parent}"))
                })
                .collect::<R<Vec<u64>>>()?;
            if members.iter().any(|m| m.number == number) {
                return Err(format!("manifest lists #{number} twice"));
            }
            members.push(ManifestMember {
                number,
                head,
                parents,
            });
        }
        for member in &members {
            for parent in &member.parents {
                if *parent == member.number {
                    return Err(format!("manifest member #{parent} is its own parent"));
                }
                if !members.iter().any(|m| m.number == *parent) {
                    return Err(format!(
                        "manifest member #{} names parent #{parent}, which is not a member",
                        member.number
                    ));
                }
            }
        }
        let manifest = Self {
            base,
            tree,
            members,
        };
        let numbers: Vec<u64> = manifest.members.iter().map(|m| m.number).collect();
        manifest.parent_first(&numbers)?;
        Ok(manifest)
    }

    fn member(&self, number: u64) -> Option<&ManifestMember> {
        self.members.iter().find(|m| m.number == number)
    }

    /// `numbers` reordered so every parent comes before its children, keeping the given order
    /// wherever the edges allow it.
    fn parent_first(&self, numbers: &[u64]) -> R<Vec<u64>> {
        let mut placed: Vec<u64> = Vec::with_capacity(numbers.len());
        while placed.len() < numbers.len() {
            let next = numbers.iter().find(|n| {
                !placed.contains(n)
                    && self
                        .member(**n)
                        .is_none_or(|m| m.parents.iter().all(|p| placed.contains(p)))
            });
            let Some(next) = next else {
                return Err("manifest parent edges form a cycle".into());
            };
            placed.push(*next);
        }
        Ok(placed)
    }
}

/// The merge queue's completed batch check for the tree a merging train builds first (#6063).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchInput {
    /// The queue's JSON export of the check: `sha`, `base`, `verdict`, `rc`, `log` and the ordered
    /// `members` (`number` and `head`).
    pub result: String,
    /// The tree the queue checked, 40 lowercase hex characters.
    pub tree: String,
}

/// Parses the train form, delegating the single form to its existing parser.
///
/// # Errors
/// Returns an error for invalid arguments or an unreadable or mismatched subject file.
pub fn parse_args(args: &[String]) -> R<Args> {
    if args.first().map(String::as_str) != Some("--train") {
        return crate::merge::parse_args(args).map(|(pr, subject)| Args::Single(pr, subject));
    }
    let mut approved = Vec::new();
    let mut rest = Vec::new();
    let mut given = false;
    let mut heavy = false;
    let mut result: Option<String> = None;
    let mut tree: Option<String> = None;
    let mut manifest: Option<String> = None;
    let mut iter = args.iter().skip(1);
    while let Some(arg) = iter.next() {
        if arg == "--manifest" {
            let value = iter.next().filter(|_| manifest.is_none()).ok_or(USAGE)?;
            manifest = Some(value.clone());
            continue;
        }
        if arg == "--batch-result" || arg == "--batch-tree" {
            let slot = if arg == "--batch-result" {
                &mut result
            } else {
                &mut tree
            };
            let value = iter.next().filter(|_| slot.is_none()).ok_or(USAGE)?;
            *slot = Some(value.clone());
            continue;
        }
        if arg == "--heavy" {
            if heavy {
                return Err(USAGE.into());
            }
            heavy = true;
            continue;
        }
        if arg != "--owner-approved" {
            rest.push(arg.clone());
            continue;
        }
        let list = iter.next().filter(|_| !given).ok_or(USAGE)?;
        given = true;
        for word in list.split(',') {
            let pr = word
                .parse::<u64>()
                .ok()
                .filter(|&n| n > 0 && word.bytes().all(|b| b.is_ascii_digit()))
                .ok_or(USAGE)?;
            if approved.contains(&pr) {
                return Err("duplicate PR in --owner-approved".into());
            }
            approved.push(pr);
        }
    }
    let merge = rest.last().is_some_and(|a| a == "--merge");
    if heavy && !merge {
        return Err(format!("--heavy needs --merge; {USAGE}"));
    }
    let batch = match (result, tree) {
        (None, None) => None,
        (Some(result), Some(tree)) => {
            if !merge {
                return Err(format!("--batch-result needs --merge; {USAGE}"));
            }
            if !sha(&tree) {
                return Err(format!(
                    "--batch-tree must be 40 lowercase hex characters, not {tree}; {USAGE}"
                ));
            }
            Some(BatchInput { result, tree })
        }
        _ => {
            return Err(format!(
                "--batch-result and --batch-tree go together; {USAGE}"
            ));
        }
    };
    let words = rest.get(..rest.len() - usize::from(merge)).ok_or(USAGE)?;
    let at = words.iter().position(|a| a == "--subjects").ok_or(USAGE)?;
    if at == 0 || words.len() != at + 2 {
        return Err(USAGE.into());
    }
    let mut prs = Vec::new();
    for word in words.get(..at).ok_or(USAGE)? {
        let pr = word
            .parse::<u64>()
            .ok()
            .filter(|&n| n > 0 && word.bytes().all(|b| b.is_ascii_digit()))
            .ok_or(USAGE)?;
        if prs.contains(&pr) {
            return Err("duplicate PR in train".into());
        }
        prs.push(pr);
    }
    let subjects = words.get(at + 1).ok_or(USAGE)?;
    let text = std::fs::read_to_string(subjects).map_err(|e| format!("subjects: {e}"))?;
    let mut found: Vec<Option<&str>> = vec![None; prs.len()];
    for (index, line) in text.lines().enumerate() {
        let at_line = index + 1;
        if line.trim().is_empty() || line.contains('\r') {
            return Err(format!(
                "subjects: line {at_line} is empty or has a carriage return"
            ));
        }
        let digits = subject_digits(line)
            .ok_or_else(|| format!("subjects: line {at_line} does not end in (#<pr>): {line}"))?;
        // A number too large for u64 cannot be a PR in the train.
        let slot = digits
            .parse::<u64>()
            .ok()
            .and_then(|number| prs.iter().position(|&pr| pr == number))
            .ok_or_else(|| {
                format!(
                    "subjects: line {at_line} names #{digits}, which is not in the train: {line}"
                )
            })?;
        match found.get_mut(slot) {
            Some(Some(first)) => {
                return Err(format!(
                    "subjects: line {at_line} repeats #{digits}; already given by: {first}"
                ));
            }
            Some(entry) => *entry = Some(line),
            None => {}
        }
    }
    if let Some(pr) = approved.iter().find(|pr| !prs.contains(pr)) {
        return Err(format!("--owner-approved: #{pr} is not in the train"));
    }
    let mut train = Vec::new();
    for (pr, line) in prs.into_iter().zip(found) {
        let line = line.ok_or_else(|| format!("subjects: no line for #{pr}"))?;
        train.push((pr, line.to_owned()));
    }
    let manifest = match manifest {
        None => None,
        Some(path) => {
            let text =
                std::fs::read_to_string(&path).map_err(|e| format!("manifest {path}: {e}"))?;
            let manifest =
                BatchManifest::parse(&text).map_err(|e| format!("manifest {path}: {e}"))?;
            let listed: BTreeSet<u64> = manifest.members.iter().map(|m| m.number).collect();
            let given: BTreeSet<u64> = train.iter().map(|(pr, _)| *pr).collect();
            if listed != given {
                return Err(format!(
                    "manifest {path} lists {listed:?}, the train is {given:?}"
                ));
            }
            Some(manifest)
        }
    };
    let args = match batch {
        Some(batch) => Args::BatchTrain(train, approved, heavy, subjects.clone(), batch),
        None => Args::Train(train, merge, approved, heavy, subjects.clone()),
    };
    Ok(match manifest {
        Some(manifest) => Args::Manifest(Box::new(args), manifest),
        None => args,
    })
}

/// The queue's checked batch, read and verified once (#6063).
struct Accepted {
    /// The main commit the queue built the checked group on.
    base: String,
    /// The checked members in order, as `(PR number, head SHA)`.
    members: Vec<(u64, String)>,
    /// The checked tree.
    tree: String,
    batch: BatchLog,
}

/// The fields of the queue's result export a train needs, after the identity checks.
struct Checked {
    sha: String,
    base: String,
    log: String,
    members: Vec<(u64, String)>,
}

/// Reads the result export: a green verdict, exit zero, full SHAs and unique nonempty members.
fn parse_checked(text: &str) -> R<Checked> {
    use serde_json::Value;
    let value: Value =
        serde_json::from_str(text).map_err(|e| format!("result is not JSON: {e}"))?;
    let field = |name: &str| {
        value
            .get(name)
            .and_then(Value::as_str)
            .ok_or_else(|| format!("result has no {name}"))
    };
    let verdict = field("verdict")?;
    if verdict != "green" {
        return Err(format!("verdict {verdict}, not green"));
    }
    match value.get("rc").and_then(Value::as_i64) {
        Some(0) => {}
        Some(rc) => return Err(format!("rc {rc}, not 0")),
        None => return Err("result has no rc".into()),
    }
    let commit = |name: &str| {
        let text = field(name)?;
        if sha(text) {
            Ok(text.to_owned())
        } else {
            Err(format!("result {name} {text} is not a full SHA"))
        }
    };
    let (checked, base) = (commit("sha")?, commit("base")?);
    let log = field("log")?.to_owned();
    let list = value
        .get("members")
        .and_then(Value::as_array)
        .filter(|list| !list.is_empty())
        .ok_or("result has no members")?;
    let mut members: Vec<(u64, String)> = Vec::new();
    for member in list {
        let number = member
            .get("number")
            .and_then(Value::as_u64)
            .filter(|&n| n > 0);
        let head = member
            .get("head")
            .and_then(Value::as_str)
            .filter(|h| sha(h));
        let (Some(number), Some(head)) = (number, head) else {
            return Err(format!("incomplete member identity: {member}"));
        };
        if members.iter().any(|(n, h)| *n == number || h == head) {
            return Err(format!("member #{number} or head {head} listed twice"));
        }
        members.push((number, head.to_owned()));
    }
    Ok(Checked {
        sha: checked,
        base,
        log,
        members,
    })
}

/// Reads and verifies the batch evidence once, before any status, gate or merge. `Ok(Err(why))`
/// means the evidence proves nothing and the train gates as before; `Err` refuses a checked commit
/// whose tree is not `--batch-tree`.
fn accept(input: &BatchInput, host: &mut dyn Host) -> R<Result<Accepted, String>> {
    use sha2::{Digest as _, Sha256};
    let text = match std::fs::read_to_string(&input.result) {
        Ok(text) => text,
        Err(e) => return Ok(Err(format!("result {} unreadable: {e}", input.result))),
    };
    let checked = match parse_checked(&text) {
        Ok(checked) => checked,
        Err(why) => return Ok(Err(why)),
    };
    #[expect(
        clippy::disallowed_methods,
        reason = "synchronous xtask merge train reads one local batch log before any async work"
    )]
    let bytes = match std::fs::read(&checked.log) {
        Ok(bytes) => bytes,
        Err(e) => return Ok(Err(format!("batch log {} unreadable: {e}", checked.log))),
    };
    let mut digest = String::with_capacity(64);
    for byte in Sha256::digest(&bytes) {
        use std::fmt::Write as _;
        let _infallible = write!(digest, "{byte:02x}");
    }
    let coverage =
        match crate::check::batch_coverage(&String::from_utf8_lossy(&bytes), &checked.sha) {
            Ok(coverage) => coverage,
            Err(why) => return Ok(Err(format!("{why} (batch log {})", checked.log))),
        };
    let tree = match host.main_tree(&checked.sha) {
        Ok(tree) => tree,
        Err(e) => {
            return Ok(Err(format!(
                "checked commit {} unverifiable: {e}",
                checked.sha
            )));
        }
    };
    if tree != input.tree {
        return Err(format!(
            "batch result for another tree: checked commit {} has tree {tree}, --batch-tree is {}",
            checked.sha, input.tree
        ));
    }
    let count = checked.members.len();
    let below = match host.checked_base(&checked.sha, count) {
        Ok(below) => below,
        Err(e) => {
            return Ok(Err(format!(
                "checked commit {}~{count} unverifiable: {e}",
                checked.sha
            )));
        }
    };
    if below != checked.base {
        return Ok(Err(format!(
            "checked commit {}~{count} is {below}, not the base {} the queue built on",
            checked.sha, checked.base
        )));
    }
    Ok(Ok(Accepted {
        base: checked.base,
        members: checked.members,
        tree,
        batch: BatchLog {
            path: checked.log,
            digest,
            covered: coverage.covered,
        },
    }))
}

/// The first difference between the checked members and the built group's, in checked order.
fn member_change(checked: &[(u64, String)], built: &[(u64, String)]) -> String {
    for (number, head) in checked {
        match built.iter().find(|(n, _)| n == number) {
            None => return format!("#{number} is not in the built group"),
            Some((_, now)) if now != head => {
                return format!("#{number} head changed from {head} to {now}");
            }
            Some(_) => {}
        }
    }
    match built
        .iter()
        .find(|(n, _)| !checked.iter().any(|(c, _)| c == n))
    {
        Some((number, _)) => format!("#{number} was not in the checked batch"),
        None => "the members are in another order".to_owned(),
    }
}

struct Pr {
    number: u64,
    head: String,
    subject: String,
    base: String,
    /// This PR's entry in `Train::stack`.
    index: usize,
}
struct StackEntry {
    number: u64,
    /// The entries this one is stacked on: at most one inferred from the base branch, or every
    /// parent the manifest names.
    parents: Vec<usize>,
}
struct Group<'p> {
    prs: Vec<&'p Pr>,
    base_tree: String,
    tree: String,
    commit: String,
    prefixes: Vec<String>,
}
struct Train<'a> {
    host: &'a mut dyn Host,
    out: &'a mut dyn Write,
    base: String,
    merge: bool,
    unmerged_base: Option<String>,
    failed: bool,
    isolated_reds: BTreeSet<u64>,
    stack: Vec<StackEntry>,
    stopped: bool,
    /// Whether at least one squash merge landed; the only case where the train collects
    /// worktrees.
    merged_any: bool,
    gates: usize,
    /// The verified batch, consumed by the first group whatever its outcome (#6063).
    batch: Option<Accepted>,
    /// With a manifest (#6), the parent edges come from it and a member that was refused, dropped
    /// or isolated red holds every descendant; without one, only isolated reds hold, as before.
    graph: bool,
    /// Members the train will not land and why: `refused`, `dropped` or `red`.
    excluded: BTreeMap<u64, &'static str>,
    /// The manifest's checked base and tree, compared once by the first group (#6).
    checked: Option<(String, String)>,
}
fn sha(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}
impl Train<'_> {
    fn say(&mut self, text: &str) {
        drop(writeln!(self.out, "{text}"));
    }
    fn tip(&mut self) -> R<String> {
        let tip = self.host.base_tip(&self.base)?;
        if !sha(&tip) {
            return Err(format!("not a 40-hex base SHA: {tip}"));
        }
        Ok(tip)
    }
    fn build<'p>(&mut self, prs: &[&'p Pr], base: &str) -> R<Group<'p>> {
        let mut accumulated = base.to_owned();
        let mut tree = String::new();
        let mut clean = Vec::new();
        let mut prefixes = Vec::new();
        for &pr in prs {
            if self.graph && self.held(pr) {
                continue;
            }
            match self.host.build(pr.number, &pr.head, &accumulated)? {
                Build::Clean(next) => {
                    accumulated = self.host.commit_tree(&next, &[&accumulated])?;
                    self.host.checkout_gate(&accumulated)?;
                    prefixes.push(next.clone());
                    tree = next;
                    clean.push(pr);
                }
                Build::Conflict(files) => {
                    self.say(&format!(
                        "dropped #{}: conflict: {}",
                        pr.number,
                        files.join(" ")
                    ));
                    // A PR dropped on a rebuild after the base moved may still carry the `success` of the earlier
                    // gate; revoke it so no status claims a tree that no longer builds.
                    self.status(
                        &[pr],
                        "failure",
                        &format!("conflict,base:{accumulated:.12}"),
                    )?;
                    self.failed = true;
                    self.excluded.insert(pr.number, "dropped");
                }
            }
        }
        Ok(Group {
            prs: clean,
            // build fetched the pinned base if it was not already in this clone.
            base_tree: self.host.main_tree(base)?,
            tree,
            commit: accumulated,
            prefixes,
        })
    }
    fn status(&mut self, prs: &[&Pr], state: &str, note: &str) -> R<()> {
        for pr in prs {
            let post = format!(
                "api repos/{{repo}}/statuses/{} -f context=required -f state={state} -f description={note}",
                pr.head
            );
            let Self { host, out, .. } = self;
            crate::merge::gh_retry(*host, &post, "", None, &mut |line| {
                drop(writeln!(out, "{line}"));
            })?;
            self.say(&format!(
                "required: {state} on #{} ({:.12})",
                pr.number, pr.head
            ));
        }
        Ok(())
    }
    /// Records the group's entry trees and posts `pending` on every head, before its gate or its
    /// batch remainder.
    fn announce(&mut self, group: &Group<'_>, base: &str) -> R<()> {
        let Group {
            prs,
            base_tree,
            tree,
            prefixes,
            ..
        } = group;
        let mut previous = base_tree;
        self.gates += 1;
        let header = format!("gate {}: base={base} tree={tree}", self.gates);
        self.say(&header);
        let mut records = format!("{header}\n");
        for (pr, prefix) in prs.iter().zip(prefixes) {
            let line = format!("entry #{}: base_tree={previous} tree={prefix}", pr.number);
            self.say(&line);
            records.push_str(&line);
            records.push('\n');
            previous = prefix;
        }
        self.host.train_trees(&records)?;
        self.status(
            prs,
            "pending",
            &format!("train:{tree:.12},basetree:{base_tree:.12}"),
        )
    }
    /// Lands the verified batch's tree without a train gate (#6063): runs only the train steps
    /// outside the batch's coverage, then posts the status bound to the tree, the base tree and
    /// the batch log (no step left) or the remainder log.
    fn reuse(&mut self, group: &Group<'_>, base: &str, batch: &BatchLog) -> R<bool> {
        self.announce(group, base)?;
        let Group {
            prs,
            base_tree,
            tree,
            ..
        } = group;
        let first = prs.first().ok_or("empty train gate")?;
        self.say(&format!(
            "batch result used: {} covered steps; log: {} sha256:{}",
            batch.covered.len(),
            batch.path,
            batch.digest
        ));
        let remainder = checked_remainder(self.host, first.number, &first.head, base, batch)?;
        let ran = remainder.is_some();
        let (green, log, sum) =
            remainder.unwrap_or_else(|| (true, batch.path.clone(), batch.digest.clone()));
        if !ran {
            self.say("batch remainder: none");
        }
        self.say(&format!("train tree: {tree}, base: {base}, log: {log}"));
        // Only a remainder that ran wrote a report; a reused batch reads no train report.
        if ran {
            if !green {
                for line in advisory_report(&log) {
                    self.say(&line);
                }
            }
            for line in flake_report(self.host.gate_junit()) {
                self.say(&line);
            }
            if let Some(warning) = self.host.gate_junit_warning() {
                self.say(&warning);
            }
        }
        let state = if green { "success" } else { "failure" };
        let note = format!("train:{tree:.12},basetree:{base_tree:.12},log:sha256:{sum}");
        self.status(prs, state, &note)?;
        Ok(green)
    }
    fn gate(&mut self, group: &Group<'_>, base: &str) -> R<bool> {
        self.announce(group, base)?;
        let Group {
            prs,
            base_tree,
            tree,
            ..
        } = group;
        let first = prs.first().ok_or("empty train gate")?;
        let (green, log, sum) = checked_gate(self.host, first.number, &first.head, base)?;
        self.say(&format!("train tree: {tree}, base: {base}, log: {log}"));
        if !green {
            for line in advisory_report(&log) {
                self.say(&line);
            }
        }
        // A test that failed and passed on its retry did not fail the gate; print it so the
        // orchestrator files the flake ticket (#3119).
        for line in flake_report(self.host.gate_junit()) {
            self.say(&line);
        }
        if let Some(warning) = self.host.gate_junit_warning() {
            self.say(&warning);
        }
        let state = if green { "success" } else { "failure" };
        let note = format!("train:{tree:.12},basetree:{base_tree:.12},log:sha256:{sum}");
        self.status(prs, state, &note)?;
        Ok(green)
    }
    fn run(&mut self, prs: &[&Pr]) -> R<()> {
        if prs.is_empty() || self.stopped {
            return Ok(());
        }
        let mut kept = Vec::with_capacity(prs.len());
        if self.graph {
            for &pr in prs {
                if !self.held(pr) {
                    kept.push(pr);
                }
            }
        } else {
            kept.extend_from_slice(prs);
        }
        if !self.merge || self.isolated_reds.is_empty() {
            return self.run_group(&kept);
        }
        for pr in kept {
            if self.stopped {
                break;
            }
            if !self.held(pr) {
                self.run_group(&[pr])?;
            }
        }
        Ok(())
    }
    /// Whether `pr` is stacked on a member the train will not land; prints the hold. Without a
    /// manifest only an isolated red holds.
    fn held(&mut self, pr: &Pr) -> bool {
        let Some((ancestor, why)) = self.excluded_ancestor(pr.index) else {
            return false;
        };
        self.say(&format!(
            "held #{}: stacked on {why} #{ancestor}",
            pr.number
        ));
        true
    }
    /// The nearest ancestor of stack entry `index`, through every parent edge, that the train
    /// excluded, with why.
    fn excluded_ancestor(&self, index: usize) -> Option<(u64, &'static str)> {
        let mut queue: std::collections::VecDeque<usize> = self
            .stack
            .get(index)
            .map_or_else(Default::default, |entry| {
                entry.parents.iter().copied().collect()
            });
        let mut seen = BTreeSet::new();
        while let Some(at) = queue.pop_front() {
            let Some(entry) = self.stack.get(at) else {
                continue;
            };
            if !seen.insert(at) {
                continue;
            }
            if self.isolated_reds.contains(&entry.number) {
                return Some((entry.number, "red"));
            }
            if self.graph
                && let Some(why) = self.excluded.get(&entry.number)
            {
                return Some((entry.number, why));
            }
            queue.extend(entry.parents.iter().copied());
        }
        None
    }
    /// The batch when it was checked on `base` with exactly the group's members, heads and tree;
    /// otherwise prints why it is not used.
    fn matching(&mut self, batch: Accepted, group: &Group<'_>, base: &str) -> Option<BatchLog> {
        let built: Vec<(u64, String)> = group
            .prs
            .iter()
            .map(|pr| (pr.number, pr.head.clone()))
            .collect();
        let why = if base != batch.base {
            format!(
                "main moved: the group is built on {base}, the batch was checked on {}",
                batch.base
            )
        } else if built != batch.members {
            member_change(&batch.members, &built)
        } else if group.tree != batch.tree {
            format!(
                "the built tree {} is not the checked tree {}",
                group.tree, batch.tree
            )
        } else {
            return Some(batch.batch);
        };
        self.say(&format!("batch result not used: {why}"));
        None
    }
    fn run_group(&mut self, prs: &[&Pr]) -> R<()> {
        // Only the first group may use the batch; any later group, split or rebuild gates.
        let batch = self.batch.take();
        let base = match &self.unmerged_base {
            Some(base) => base.clone(),
            None => self.tip()?,
        };
        let group = self.build(prs, &base)?;
        if group.prs.is_empty() {
            return Ok(());
        }
        if let Some((checked_base, checked_tree)) = self.checked.take() {
            let whole = group.prs.len() == self.stack.len();
            if base == checked_base && whole && group.tree != checked_tree {
                // The live heads and base are the checked ones, so a different tree means the
                // build is not what the caller checked: land nothing.
                self.say(&format!(
                    "manifest refused: the built tree {} on the checked base {base} is not the checked tree {checked_tree}; stopping without merging",
                    group.tree
                ));
                self.failed = true;
                self.stopped = true;
                return Ok(());
            }
            if base != checked_base {
                self.say(&format!(
                    "manifest: main moved from the checked base {checked_base} to {base}; gating the rebuilt tree"
                ));
            }
        }
        let reused = batch.and_then(|batch| self.matching(batch, &group, &base));
        let green = match &reused {
            Some(batch) => self.reuse(&group, &base, batch)?,
            None => self.gate(&group, &base)?,
        };
        if !green {
            if let [pr] = group.prs.as_slice() {
                self.failed = true;
                self.isolated_reds.insert(pr.number);
                self.excluded.insert(pr.number, "red");
                self.say(&format!("red #{}", pr.number));
            } else {
                let (left, right) = group.prs.split_at(group.prs.len() / 2);
                self.run(left)?;
                self.run(right)?;
            }
            return Ok(());
        }
        let Group {
            prs: clean,
            base_tree,
            commit: accumulated,
            prefixes,
            ..
        } = group;
        if !self.merge {
            self.unmerged_base = Some(accumulated);
            return Ok(());
        }
        let tip = self.tip()?;
        if reused.is_some() && tip != base {
            // The batch covered its tree on that exact commit; an equal tree on another commit
            // is not the checked evidence.
            self.say(&format!(
                "batch result not used: main moved to {tip} before the first squash"
            ));
            return self.rebuild_and_stop(&clean, &tip);
        }
        if self.host.main_tree(&tip)? != base_tree
            || (tip != base && !self.matches_prefixes(&clean, &prefixes, &tip)?)
        {
            return self.rebuild_and_stop(&clean, &tip);
        }
        let mut previous: Option<String> = None;
        for (at, (pr, prefix)) in clean.iter().zip(&prefixes).enumerate() {
            let (_, remaining) = clean.split_at(at);
            let (_, remaining_prefixes) = prefixes.split_at(at);
            if let Some(expected) = &previous {
                let Some(tip) = self.checked_tip(expected)? else {
                    return Ok(());
                };
                if !self.matches_prefixes(remaining, remaining_prefixes, &tip)? {
                    return self.rebuild_and_stop(remaining, &tip);
                }
            }
            if pr.base != self.base {
                self.host.gh(
                    &format!("pr edit {} -R {{repo}} --base", pr.number),
                    &self.base,
                )?;
            }
            self.host.retarget_children(pr.number, &self.base)?;
            if !self.merge_pr(
                pr,
                &base,
                reused.is_some(),
                previous.as_deref(),
                remaining,
                remaining_prefixes,
            )? {
                return Ok(());
            }
            self.merged_any = true;
            self.say(&format!("merged #{}", pr.number));
            if self.checked_tip(prefix)?.is_none() {
                return Ok(());
            }
            previous = Some(prefix.clone());
        }
        Ok(())
    }
    fn rebuild_and_stop(&mut self, prs: &[&Pr], tip: &str) -> R<()> {
        self.say("base moved; rebuilding and gating once, then stopping without merging");
        let rebuilt = self.build(prs, tip)?;
        if !rebuilt.prs.is_empty() {
            self.gate(&rebuilt, tip)?;
        }
        self.failed = true;
        self.stopped = true;
        Ok(())
    }
    // An equal base tree can have a different merge base with a stacked head.
    // Check every remaining result before publishing any squash on that tip.
    fn matches_prefixes(&mut self, prs: &[&Pr], prefixes: &[String], tip: &str) -> R<bool> {
        let mut accumulated = tip.to_owned();
        for (at, (pr, expected)) in prs.iter().zip(prefixes).enumerate() {
            if self.host.check_build(pr.number, &pr.head, &accumulated)?
                != Build::Clean(expected.clone())
            {
                return Ok(false);
            }
            // The last entry's result needs no commit on top of it.
            if at + 1 < prs.len() {
                accumulated = self.host.commit_tree(expected, &[&accumulated])?;
                self.host.checkout_gate(&accumulated)?;
            }
        }
        Ok(true)
    }
    fn merge_pr(
        &mut self,
        pr: &Pr,
        base: &str,
        reused: bool,
        prefix: Option<&str>,
        remaining: &[&Pr],
        prefixes: &[String],
    ) -> R<bool> {
        let flags = "--squash --delete-branch --match-head-commit";
        let command = format!(
            "pr merge {} -R {{repo}} {flags} {} --subject",
            pr.number, pr.head
        );
        if let Err(error) = self.host.gh(&command, &pr.subject) {
            if !error.contains("Base branch was modified") {
                return Err(error);
            }
            let expected = match prefix {
                Some(tree) => tree.to_owned(),
                None => self.host.main_tree(base)?,
            };
            // Fetch once and reproduce every remaining prefix before this one retry.
            let tip = self.tip()?;
            if reused && prefix.is_none() && tip != base {
                self.say(&format!(
                    "batch result not used: main moved to {tip} before the first squash"
                ));
                self.rebuild_and_stop(remaining, &tip)?;
                return Ok(false);
            }
            if !self.check_tree(&tip, &expected)? {
                return Ok(false);
            }
            if !self.matches_prefixes(remaining, prefixes, &tip)? {
                self.rebuild_and_stop(remaining, &tip)?;
                return Ok(false);
            }
            self.say(&format!(
                "base-modified refusal for #{}; retrying once",
                pr.number
            ));
            self.host.gh(&command, &pr.subject)?;
        }
        Ok(true)
    }
    fn checked_tip(&mut self, tree: &str) -> R<Option<String>> {
        let tip = self.tip()?;
        Ok(self.check_tree(&tip, tree)?.then_some(tip))
    }
    fn check_tree(&mut self, tip: &str, tree: &str) -> R<bool> {
        let actual = self.host.main_tree(tip)?;
        self.say(&format!("main tree: {actual}; train tree: {tree}"));
        if actual != tree {
            self.say("tree mismatch; stopping");
            self.failed = true;
            self.stopped = true;
        }
        Ok(actual == tree)
    }
}

/// Gates an ordered train. At depth one, red groups split until a red PR is isolated.
/// With `merge`, each eligible PR after that red gates alone on the fetched destination tip.
/// The train holds descendants of isolated red PRs and accumulates green groups in gate-only mode.
/// A changed base tree or squash result gets one rebuild and gate, then stops. With `heavy`, a run
/// that merged at least one PR runs the heavy tier through the host. Returns 0 for green,
/// 1 for incomplete, or 3 when the heavy tier was red or could not run (3 wins over 1).
///
/// # Errors
/// Returns an error for invalid heads, unequal bases or a host setup failure.
pub fn run_train(
    prs: &[(u64, String)],
    merge: bool,
    heavy: bool,
    owner_approved: &[u64],
    host: &mut dyn Host,
    out: &mut dyn Write,
) -> R<u8> {
    run_train_with_env(prs, merge, heavy, owner_approved, host, out, &|name| {
        std::env::var_os(name)
    })
}

/// Runs a train with an injected environment reader, preserving serial dispatch at depth one.
///
/// # Errors
/// Returns setup errors for invalid depth or unavailable remote gating, and host failures.
pub fn run_train_with_env(
    prs: &[(u64, String)],
    merge: bool,
    heavy: bool,
    owner_approved: &[u64],
    host: &mut dyn Host,
    out: &mut dyn Write,
    env: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> R<u8> {
    let options = Options {
        merge,
        heavy,
        owner_approved,
        batch: None,
        manifest: None,
    };
    run_with(prs, &options, host, out, env)
}

/// Runs a merging train that may land its first group on the queue's batch result instead of a
/// train gate (#6063). The result is read and verified once, before any status, gate or merge:
/// evidence that proves nothing prints `batch result not used: <reason>` and the train gates as
/// before, and a checked commit whose tree is not `batch.tree` is refused. The first group uses it
/// only when it is built on the checked main commit with the checked members, heads and tree.
///
/// # Errors
///
/// Returns the refusal, a depth other than one, and the errors of [`run_train_with_env`].
pub fn run_batch_train_with_env(
    prs: &[(u64, String)],
    heavy: bool,
    owner_approved: &[u64],
    batch: &BatchInput,
    host: &mut dyn Host,
    out: &mut dyn Write,
    env: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> R<u8> {
    let options = Options {
        merge: true,
        heavy,
        owner_approved,
        batch: Some(batch),
        manifest: None,
    };
    run_with(prs, &options, host, out, env)
}

/// How a train runs: the flags of [`Args::Train`] and [`Args::BatchTrain`] and the manifest of
/// [`Args::Manifest`].
#[derive(Debug, Clone, Copy)]
pub struct Options<'a> {
    /// Merge after gating.
    pub merge: bool,
    /// Run the heavy tier after a run that merged.
    pub heavy: bool,
    /// The PRs the owner approved to change the merge sources.
    pub owner_approved: &'a [u64],
    /// The queue's batch result for the first group (#6063); needs `merge`.
    pub batch: Option<&'a BatchInput>,
    /// The caller's checked batch (#6).
    pub manifest: Option<&'a BatchManifest>,
}

/// Runs a train with every option, including the caller's checked batch manifest (#6). With a
/// manifest the train lands parents before children, refuses a member whose live head is not the
/// checked one before any gate or merge, and holds every descendant of a refused, dropped or red
/// member. Without one it runs exactly as [`run_train_with_env`] or [`run_batch_train_with_env`].
///
/// # Errors
/// Returns a manifest that does not list exactly the train's PRs, a manifest or batch at depth
/// above one, and the errors of [`run_train_with_env`].
pub fn run_with_options(
    prs: &[(u64, String)],
    options: &Options<'_>,
    host: &mut dyn Host,
    out: &mut dyn Write,
    env: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> R<u8> {
    if options.batch.is_some() && !options.merge {
        return Err(format!("--batch-result needs --merge; {USAGE}"));
    }
    run_with(prs, options, host, out, env)
}

fn run_with(
    prs: &[(u64, String)],
    options: &Options<'_>,
    host: &mut dyn Host,
    out: &mut dyn Write,
    env: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> R<u8> {
    let Options {
        merge,
        heavy,
        owner_approved,
        batch,
        manifest,
    } = *options;
    let depth_var = crate::config::env("TRAIN_DEPTH");
    if batch.is_some()
        && let Some(depth) = env(&depth_var).filter(|depth| depth != "1")
    {
        return Err(format!(
            "--batch-result runs only at depth one, not {depth_var}={}; {USAGE}",
            depth.to_string_lossy()
        ));
    }
    if manifest.is_some()
        && let Some(depth) = env(&depth_var).filter(|depth| depth != "1")
    {
        return Err(format!(
            "--manifest runs only at depth one, not {depth_var}={}; {USAGE}",
            depth.to_string_lossy()
        ));
    }
    let depth = train_depth(merge, env)?;
    if depth.get() > 1 {
        return crate::merge_spec::run_queue_at_depth(prs, heavy, owner_approved, host, out, depth);
    }
    if prs.is_empty() {
        return Err("empty train".into());
    }
    let ordered: Vec<(u64, String)> = match manifest {
        None => prs.to_vec(),
        Some(manifest) => {
            let given: BTreeSet<u64> = prs.iter().map(|(pr, _)| *pr).collect();
            let listed: BTreeSet<u64> = manifest.members.iter().map(|m| m.number).collect();
            if given != listed || given.len() != prs.len() {
                return Err(format!(
                    "manifest lists {listed:?}, the train is {:?}",
                    prs.iter().map(|(pr, _)| *pr).collect::<Vec<_>>()
                ));
            }
            let numbers: Vec<u64> = prs.iter().map(|(pr, _)| *pr).collect();
            let order = manifest.parent_first(&numbers)?;
            if order != numbers {
                let names: Vec<String> = order.iter().map(|n| format!("#{n}")).collect();
                drop(writeln!(
                    out,
                    "manifest order: {} (parents first)",
                    names.join(" ")
                ));
            }
            order
                .iter()
                .filter_map(|n| prs.iter().find(|(pr, _)| pr == n).cloned())
                .collect()
        }
    };
    let accepted = match batch {
        None => None,
        Some(input) => match accept(input, host)? {
            Ok(accepted) => Some(accepted),
            Err(why) => {
                drop(writeln!(out, "batch result not used: {why}"));
                None
            }
        },
    };
    let mut train = Train {
        host,
        out,
        base: String::new(),
        merge,
        unmerged_base: None,
        failed: false,
        isolated_reds: BTreeSet::new(),
        stack: Vec::new(),
        stopped: false,
        merged_any: false,
        gates: 0,
        batch: accepted,
        graph: manifest.is_some(),
        excluded: BTreeMap::new(),
        checked: manifest.map(|m| (m.base.clone(), m.tree.clone())),
    };
    let mut resolved = Vec::new();
    let mut branches = BTreeMap::new();
    let mut indices: BTreeMap<u64, usize> = BTreeMap::new();
    for (number, subject) in &ordered {
        let (head, base) = train.host.pr(*number)?;
        if !sha(&head) {
            return Err(format!("not a 40-hex head SHA: {head}"));
        }
        if train.base.is_empty() {
            train.base.clone_from(&base);
        }
        let parent = if base == train.base {
            None
        } else {
            Some(
                *branches
                    .get(&base)
                    .ok_or("train PRs have different bases")?,
            )
        };
        if let Some(branch) = train.host.head_branch(*number)? {
            branches.insert(branch, train.stack.len());
        }
        let index = train.stack.len();
        indices.insert(*number, index);
        let checked = manifest.and_then(|m| m.member(*number));
        let parents: Vec<usize> = match checked {
            // Every parent precedes its child in the parent-first order.
            Some(member) => member
                .parents
                .iter()
                .filter_map(|p| indices.get(p).copied())
                .collect(),
            None => parent.into_iter().collect(),
        };
        // A later entry can reach a red ancestor through a dropped PR.
        train.stack.push(StackEntry {
            number: *number,
            parents,
        });
        if let Some(member) = checked
            && member.head != head
        {
            // The caller checked another head: landing this one would land unchecked code.
            train.say(&format!(
                "refused #{number}: head moved from the checked {} to {head} after the manifest was written",
                member.head
            ));
            train.failed = true;
            train.excluded.insert(*number, "refused");
            continue;
        }
        if train.host.changes_merge(*number)? {
            if owner_approved.contains(number) {
                train.say(&format!(
                    "owner-approved #{number}: changes merge.rs or merge_train.rs; gated and merged by the train"
                ));
            } else {
                train.say(&format!(
                    "dropped #{number}: changes merge.rs or merge_train.rs; owner merge required (pass --owner-approved {number} only when the PR carries a comment quoting the owner's approval)"
                ));
                train.failed = true;
                train.excluded.insert(*number, "dropped");
                continue;
            }
        }
        resolved.push(Pr {
            number: *number,
            head,
            subject: subject.clone(),
            base,
            index,
        });
    }
    let result = train.run(&resolved.iter().collect::<Vec<_>>());
    // A later gate error cannot undo a landed prefix. Finalize it before returning the error.
    let mut code = u8::from(train.failed);
    // With `--heavy` (the factory train omits it, #3343) the tier covers main after merges, so it runs whenever this run merged anything,
    // even one that later stopped, and before the collection while the gate worktree is held.
    if heavy {
        if train.merged_any {
            let base = train.base.clone();
            match train.host.heavy(&base) {
                Ok((true, log, _)) => train.say(&format!("heavy: ok (log {log})")),
                Ok((false, log, _)) => {
                    train.say(&format!("heavy: red (log {log})"));
                    code = 3;
                }
                Err(reason) => {
                    train.say(&format!("heavy: not run ({reason})"));
                    code = 3;
                }
            }
        } else if result.is_ok() {
            train.say("heavy: skipped (nothing merged)");
        }
    }
    // One collection after the last merge, never inside the loop. A gate-only run, an empty run
    // and a run where nothing merged never touch worktrees, and a gc failure never changes the
    // merge result: the merges are irreversible, so the failure is a warning.
    if merge && train.merged_any {
        let collected = train.host.worktree_gc();
        match collected {
            Ok(text) => {
                drop(writeln!(train.out, "{}", text.trim_end()));
            }
            Err(cause) => {
                drop(writeln!(train.out, "warn: worktree gc failed: {cause}"));
            }
        }
    }
    result.map(|()| code)
}

/// Validates opt-in depth outside the speculative driver so serial dispatch never enters it.
///
/// # Errors
/// Returns an error for an invalid depth or an unavailable remote gate.
pub(crate) fn train_depth(
    merge: bool,
    env: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> R<std::num::NonZeroUsize> {
    let depth_var = crate::config::env("TRAIN_DEPTH");
    let value = env(&depth_var);
    let depth = match value.as_deref() {
        None => return Ok(std::num::NonZeroUsize::MIN),
        Some(value) if value == "1" => return Ok(std::num::NonZeroUsize::MIN),
        Some(value) if value == "2" => 2,
        Some(value) if value == "3" => 3,
        _ => return Err(format!("{depth_var} must be 1, 2 or 3")),
    };
    let forced_local =
        crate::merge::gate_forced_local(env(&crate::config::env("TRAIN_GATE")).as_deref())?;
    if !merge || forced_local {
        return Err("speculative depth needs --merge and a remote gate".into());
    }
    let burst_var = crate::config::env("TRAIN_BURST");
    let executable = env(&burst_var).is_some_and(|path| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::metadata(path)
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            false
        }
    });
    if !executable {
        return Err(format!("{burst_var} is not an executable file"));
    }
    std::num::NonZeroUsize::new(depth).ok_or_else(|| "zero queue depth".into())
}

#[cfg(test)]
mod tests {
    use super::run_train;
    use crate::merge::{Build, Host};
    use crate::test_budget::flake_line;

    type R<T> = Result<T, String>;
    const HEAD: &str = "1111111111111111111111111111111111111111";
    const TIP: &str = "2222222222222222222222222222222222222222";

    struct SharedOut(std::rc::Rc<std::cell::RefCell<Vec<u8>>>);
    impl std::io::Write for SharedOut {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// One PR, one gate whose log is `log`; `green` is what the gate reports.
    struct One {
        log: std::path::PathBuf,
        green: bool,
        junit: std::cell::RefCell<Option<Result<Option<String>, String>>>,
        calls: Vec<String>,
        errors: Vec<String>,
        out: Option<std::rc::Rc<std::cell::RefCell<Vec<u8>>>>,
        sleeps: Vec<(usize, String)>,
    }
    impl Host for One {
        fn pr(&mut self, _: u64) -> R<(String, String)> {
            Ok((HEAD.into(), "main".into()))
        }
        fn base_tip(&mut self, _: &str) -> R<String> {
            Ok(TIP.into())
        }
        fn build(&mut self, _: u64, _: &str, _: &str) -> R<Build> {
            Ok(Build::Clean("tree".into()))
        }
        fn gate(&mut self, _: u64, _: &str, _: &str) -> R<(bool, String, String)> {
            Ok((self.green, self.log.display().to_string(), "digest".into()))
        }
        fn gate_junit(&mut self) -> R<Option<String>> {
            self.junit.borrow_mut().take().unwrap_or(Ok(None))
        }
        fn changed_paths(&mut self, _: &str) -> R<String> {
            Ok(String::new())
        }
        fn commit_tree(&mut self, _: &str, _: &[&str]) -> R<String> {
            Ok("commit".into())
        }
        fn changes_merge(&mut self, _: u64) -> R<bool> {
            Ok(false)
        }
        fn retarget_children(&mut self, _: u64, _: &str) -> R<()> {
            Ok(())
        }
        fn main_tree(&mut self, _: &str) -> R<String> {
            Ok("tree".into())
        }
        fn gh(&mut self, line: &str, _: &str) -> R<()> {
            self.calls.push(line.to_owned());
            if self.errors.is_empty() {
                Ok(())
            } else {
                Err(self.errors.remove(0))
            }
        }
        fn sleep(&mut self, _: std::time::Duration) {
            if let Some(out) = &self.out {
                let (len, text) = {
                    let buf = out.borrow();
                    (buf.len(), String::from_utf8_lossy(&buf).into_owned())
                };
                self.sleeps.push((len, text));
            }
        }
    }

    /// Runs a one-PR merging train over a gate that wrote `log`.
    fn train(name: &str, log: &str, green: bool) -> (u8, String, Vec<String>) {
        train_with(name, log, green, Ok(None))
    }

    fn train_with(
        name: &str,
        log: &str,
        green: bool,
        junit: R<Option<String>>,
    ) -> (u8, String, Vec<String>) {
        let path = std::env::temp_dir().join(format!("train-{name}-{}.log", std::process::id()));
        std::io::Write::write_all(&mut std::fs::File::create(&path).unwrap(), log.as_bytes())
            .unwrap();
        let mut host = One {
            log: path.clone(),
            green,
            junit: std::cell::RefCell::new(Some(junit)),
            calls: Vec::new(),
            errors: Vec::new(),
            out: None,
            sleeps: Vec::new(),
        };
        let mut out = Vec::new();
        let code = run_train(
            &[(1, "subject (#1)".into())],
            true,
            false,
            &[],
            &mut host,
            &mut out,
        )
        .unwrap();
        std::fs::remove_file(&path).unwrap();
        (code, String::from_utf8(out).unwrap(), host.calls)
    }

    fn merged(calls: &[String]) -> bool {
        calls.iter().any(|c| c.starts_with("pr merge"))
    }

    #[test]
    fn flaky_pass_on_retry_merges_and_prints_flake_line() {
        let log = "step test: ok (9s)\ncheck-result: ok=9 failed=0 not_run=0 held=0\n";
        let xml = "<testsuite><testcase name=\"probe_mapili\" classname=\"nimbus::it\"><flakyFailure/></testcase></testsuite>";
        let (code, out, calls) = train_with("flaky", log, true, Ok(Some(xml.into())));
        assert_eq!(code, 0, "{out}");
        assert!(merged(&calls), "{calls:?}");
        let flakes: Vec<&str> = out.lines().filter(|l| l.starts_with("flake:")).collect();
        assert_eq!(flakes, [flake_line("nimbus::it", "probe_mapili")], "{out}");
    }

    #[test]
    fn fail_twice_is_still_red() {
        // A test that failed both runs gives a failed step, so the gate is red whatever else flaked.
        let log = "step test: FAIL (9s)\ncheck-result: ok=8 failed=1 not_run=1 held=0\n";
        assert!(!crate::merge::is_green(1, log));
        let xml = "<testsuite><testcase name=\"other\" classname=\"nimbus::it\"><failure/></testcase></testsuite>";
        let (code, out, calls) = train_with(
            "red",
            log,
            crate::merge::is_green(1, log),
            Ok(Some(xml.into())),
        );
        assert_eq!(code, 1, "{out}");
        assert!(!merged(&calls), "{calls:?}");
        assert!(out.contains("red #1"), "{out}");
    }

    /// #12: a red train gate repeats its log's `advisory:` lines in order, and a green one none.
    #[test]
    fn red_train_gate_prints_its_advisory_lines() {
        let log = concat!(
            "step deny-advisories: FAIL (3s)\n",
            "advisory: RUSTSEC-2021-0003 smallvec 1.6.0: patched ranges >=0.6.14, <1.0.0 OR >=1.6.1\n",
            "noise advisory: not at the start\n",
            "advisory: RUSTSEC-2099-0001 other 2.0.0: no patched range declared\n",
            "check-result: ok=8 failed=1 not_run=0 held=0\n",
        );
        let (code, out, calls) = train("advisory", log, false);
        assert_eq!(code, 1, "{out}");
        assert!(!merged(&calls), "{calls:?}");
        let lines: Vec<&str> = out
            .lines()
            .filter(|l| l.starts_with("advisory: "))
            .collect();
        assert_eq!(
            lines,
            [
                "advisory: RUSTSEC-2021-0003 smallvec 1.6.0: patched ranges >=0.6.14, <1.0.0 OR >=1.6.1",
                "advisory: RUSTSEC-2099-0001 other 2.0.0: no patched range declared",
            ],
            "{out}"
        );
        let (_, out, _) = train("advisory-green", log, true);
        assert!(!out.contains("advisory: "), "{out}");
    }

    #[test]
    fn a_flake_shaped_line_in_the_gate_log_is_not_reported() {
        let log = "flake: nimbus::it forged passed on retry\ncheck-result: ok=9 failed=0 not_run=0 held=0\n";
        let (_, out, _) = train("forged", log, true);
        assert!(!out.contains("flake:"), "{out}");
    }

    #[test]
    fn flakes_come_from_the_junit_report() {
        let log = "step test: ok (9s)\ncheck-result: ok=9 failed=0 not_run=0 held=0\n";
        let xml = concat!(
            "<testsuite>",
            "<testcase name=\"flaky\" classname=\"nimbus::it\"><flakyFailure/></testcase>",
            "<testcase name=\"twice\" classname=\"sprout\"><failure/></testcase>",
            "<testcase name=\"flaky\" classname=\"nimbus::it\"><flakyError/></testcase>",
            "</testsuite>",
        );
        let (_, out, _) = train_with("report", log, true, Ok(Some(xml.into())));
        let flakes: Vec<&str> = out.lines().filter(|l| l.starts_with("flake:")).collect();
        assert_eq!(flakes, [flake_line("nimbus::it", "flaky")], "{out}");
    }

    #[test]
    fn status_prints_retry_lines_before_sleeping() {
        let timeout = "gh api: net/http: TLS handshake timeout";
        let buf = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut host = One {
            log: std::path::PathBuf::new(),
            green: true,
            junit: std::cell::RefCell::new(None),
            calls: Vec::new(),
            errors: vec![timeout.into(), timeout.into()],
            out: Some(std::rc::Rc::clone(&buf)),
            sleeps: Vec::new(),
        };
        let mut out = SharedOut(std::rc::Rc::clone(&buf));
        let code = run_train(
            &[(1, "subject (#1)".into())],
            false,
            false,
            &[],
            &mut host,
            &mut out,
        )
        .unwrap();
        assert_eq!(code, 0);
        let [(first_len, first_text), (second_len, second_text)] = host.sleeps.as_slice() else {
            panic!("expected two sleeps, got {:?}", host.sleeps);
        };
        assert!(*first_len > 0, "retry 1 must reach out before sleep");
        assert!(
            first_text.contains("retry 1 of 4 in 2 s after:"),
            "{first_text}"
        );
        assert!(
            second_len > first_len,
            "retry 2 must reach out before sleep 2"
        );
        assert!(
            second_text.contains("retry 2 of 4 in 4 s after:"),
            "{second_text}"
        );
        let final_out = String::from_utf8_lossy(&buf.borrow()).into_owned();
        assert_eq!(
            final_out
                .lines()
                .filter(|l| l.starts_with("retry "))
                .count(),
            2,
            "{final_out}"
        );
        assert!(
            final_out.contains("required: pending on #1 (111111111111)"),
            "{final_out}"
        );
    }
}
