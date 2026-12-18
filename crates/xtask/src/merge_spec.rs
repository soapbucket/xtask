//! Single-threaded speculative queue effects. The planner owns ordering; this driver owns
//! prefix commits, slot evidence, held reds and parked capacity refusals (#3326, B2a).
use crate::merge::{Build, Gate, Host, advisory_report, checked_gate, flake_report, gh_retry};
use crate::merge_queue::{Action, EntryId, Event, GateId, Outcome, Queue};
use std::collections::{BTreeMap, VecDeque};
use std::io::Write;
use std::num::NonZeroUsize;
use std::time::Duration;

type R<T> = Result<T, String>;

#[derive(Clone)]
struct Pr {
    head: String,
    subject: String,
    base: String,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Running,
    Parked,
    Red,
    Green,
    Reported,
}
#[derive(Clone)]
struct Prepared {
    tree: String,
    commit: String,
}

#[derive(Clone)]
struct Attempt {
    gate: GateId,
    slot: usize,
    base: String,
    base_tree: String,
    prepared: Option<Prepared>,
    records: String,
    state: State,
    started: bool,
    evidence: Option<Gate>,
}
struct Driver<'a> {
    host: &'a mut dyn Host,
    out: &'a mut dyn Write,
    queue: Queue<String>,
    prs: BTreeMap<u64, Pr>,
    order: VecDeque<u64>,
    attempts: BTreeMap<u64, Attempt>,
    commits: BTreeMap<String, String>,
    base: String,
    depth: NonZeroUsize,
    failed: bool,
    stopped: bool,
    merged: bool,
    gates: usize,
    wasted: usize,
}

/// Runs with a depth already validated by train dispatch, allowing environment-free tests.
///
/// # Errors
/// Returns invalid queue configuration or a failed host operation.
pub(crate) fn run_queue_at_depth(
    prs: &[(u64, String)],
    heavy: bool,
    owner_approved: &[u64],
    host: &mut dyn Host,
    out: &mut dyn Write,
    depth: NonZeroUsize,
) -> R<u8> {
    if prs.is_empty() {
        return Err("empty train".into());
    }
    let mut entries = BTreeMap::new();
    let mut order = VecDeque::new();
    let mut branches = Vec::new();
    let mut destination = None;
    let mut failed = false;
    for (number, subject) in prs {
        let (head, base) = host.pr(*number)?;
        validate_sha(&head)?;
        let destination = destination.get_or_insert_with(|| base.clone());
        if base != *destination && !branches.contains(&base) {
            return Err("train PRs have different bases".into());
        }
        if let Some(branch) = host.head_branch(*number)? {
            branches.push(branch);
        }
        if host.changes_merge(*number)? {
            if !owner_approved.contains(number) {
                drop(writeln!(
                    out,
                    "dropped #{number}: changes merge code; owner merge required (pass --owner-approved {number} only when the PR carries a comment quoting the owner's approval)"
                ));
                failed = true;
                continue;
            }
            drop(writeln!(
                out,
                "owner-approved #{number}: changes merge code; gated and merged by the train"
            ));
        }
        order.push_back(*number);
        entries.insert(
            *number,
            Pr {
                head,
                subject: subject.clone(),
                base,
            },
        );
    }
    let base = destination.ok_or("empty train")?;
    let tip = host.base_tip(&base)?;
    validate_sha(&tip)?;
    let tree = host.main_tree(&tip)?;
    let ids: Vec<_> = order.iter().copied().map(EntryId).collect();
    let queue = Queue::new(&ids, tree.clone(), depth).map_err(|e| e.to_string())?;
    let mut driver = Driver {
        host,
        out,
        queue,
        prs: entries,
        order,
        attempts: BTreeMap::new(),
        commits: BTreeMap::from([(tree, tip)]),
        base,
        depth,
        failed,
        stopped: false,
        merged: false,
        gates: 0,
        wasted: 0,
    };
    let result = driver.run();
    // Even a status, poll or merge service failure must release every slot before returning.
    let mut cleanup_error = None;
    for attempt in driver.attempts.values() {
        if attempt.started {
            match driver.host.slot_cancel(attempt.slot) {
                Ok(()) => driver.wasted += 1,
                Err(error) => cleanup_error = Some(error),
            }
        }
    }
    let result = match (result, cleanup_error) {
        (Err(error), Some(cleanup)) => Err(format!("{error}; slot cleanup failed: {cleanup}")),
        (Err(error), None) | (Ok(()), Some(error)) => Err(error),
        (Ok(()), None) => Ok(u8::from(driver.failed)),
    };
    let result = driver.finish(result, heavy);
    driver.say(&format!(
        "queue: gates={} wasted={} rebuilds={} depth={}",
        driver.gates,
        driver.wasted,
        driver.queue.rebuilds(),
        depth
    ));
    result
}

fn validate_sha(sha: &str) -> R<()> {
    if sha.len() == 40 && sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        Ok(())
    } else {
        Err(format!("not a 40-hex SHA: {sha}"))
    }
}

impl Driver<'_> {
    fn say(&mut self, text: &str) {
        drop(writeln!(self.out, "{text}"));
    }
    fn pr(&self, gate: GateId) -> R<Pr> {
        self.prs
            .get(&gate.entry.0)
            .cloned()
            .ok_or_else(|| "unknown queue entry".into())
    }
    fn attempt(&self, gate: GateId) -> R<Attempt> {
        self.attempts
            .get(&gate.entry.0)
            .filter(|a| a.gate == gate)
            .cloned()
            .ok_or_else(|| "unknown queue attempt".into())
    }
    fn status(&mut self, gate: GateId, state: &str, note: &str) -> R<()> {
        let pr = self.pr(gate)?;
        let line = format!(
            "api repos/{{repo}}/statuses/{} -f context=required -f state={state} -f description={note}",
            pr.head
        );
        self.gh(&line, "", None)?;
        self.say(&format!(
            "required: {state} on #{} ({:.12})",
            gate.entry.0, pr.head
        ));
        Ok(())
    }
    fn gh(&mut self, line: &str, last: &str, merged: Option<(u64, &str)>) -> R<()> {
        let Self { host, out, .. } = self;
        gh_retry(*host, line, last, merged, &mut |line| {
            drop(writeln!(out, "{line}"));
        })
    }
    fn tip(&mut self) -> R<(String, String)> {
        let tip = self.host.base_tip(&self.base)?;
        validate_sha(&tip)?;
        let tree = self.host.main_tree(&tip)?;
        self.commits.insert(tree.clone(), tip.clone());
        Ok((tip, tree))
    }
    fn feed(&mut self, event: Event<String>, actions: &mut VecDeque<Action<String>>) {
        if let Event::Dropped { gate } | Event::MergeRefused { gate } | Event::Merged { gate, .. } =
            &event
        {
            self.order.retain(|id| *id != gate.entry.0);
        }
        actions.extend(self.queue.advance(event));
    }
    fn run(&mut self) -> R<()> {
        let mut actions = VecDeque::from(self.queue.advance(Event::Poll));
        let mut polled = false;
        loop {
            while let Some(action) = actions.pop_front() {
                self.act(action, &mut actions)?;
            }
            if self.stopped || self.queue.is_drained() {
                return Ok(());
            }
            if let Some(event) = self.ready()? {
                self.feed(event, &mut actions);
                continue;
            }
            if polled {
                self.host.sleep(Duration::from_secs(2));
            }
            polled = true;
            let running: Vec<_> = self
                .order
                .iter()
                .filter_map(|id| self.attempts.get(id))
                .filter(|a| a.state == State::Running)
                .map(|a| (a.gate, a.slot))
                .collect();
            for (gate, slot) in running {
                if let Some(end) = self.host.slot_poll(slot)? {
                    self.evidence(gate, end.gate, end.junit)?;
                    if let Some(warning) = self.host.gate_junit_warning() {
                        self.say(&warning);
                    }
                    let attempt = self
                        .attempts
                        .get_mut(&gate.entry.0)
                        .ok_or("missing polled attempt")?;
                    attempt.state = match end.code {
                        75 => State::Parked,
                        0 if attempt.evidence.as_ref().is_some_and(|g| g.0) => State::Green,
                        _ => State::Red,
                    };
                }
            }
            if let Some(event) = self.ready()? {
                self.feed(event, &mut actions);
            }
        }
    }
    fn evidence(&mut self, gate: GateId, evidence: Gate, junit: Option<String>) -> R<()> {
        self.say(&format!("log: {}", evidence.1));
        if !evidence.0 {
            for line in advisory_report(&evidence.1) {
                self.say(&line);
            }
        }
        for line in flake_report(Ok(junit)) {
            self.say(&line);
        }
        self.attempts
            .get_mut(&gate.entry.0)
            .ok_or("missing gate evidence owner")?
            .evidence = Some(evidence);
        Ok(())
    }
    fn ready(&mut self) -> R<Option<Event<String>>> {
        let mut predecessors_green = true;
        for id in self.order.clone() {
            let Some(attempt) = self.attempts.get(&id).cloned() else {
                break;
            };
            if attempt.state == State::Parked && self.order.front() == Some(&id) {
                self.fallback(&attempt)?;
                return self.ready();
            }
            let outcome = match attempt.state {
                State::Green => Some(Outcome::Green),
                State::Red if predecessors_green => Some(Outcome::Red),
                State::Running | State::Parked | State::Red | State::Reported => None,
            };
            if let Some(outcome) = outcome {
                if let Some(live) = self.attempts.get_mut(&id) {
                    live.state = State::Reported;
                }
                return Ok(Some(Event::Finished {
                    gate: attempt.gate,
                    outcome,
                }));
            }
            predecessors_green &= attempt.state == State::Reported;
        }
        Ok(None)
    }
    fn fallback(&mut self, attempt: &Attempt) -> R<()> {
        let pr = self.pr(attempt.gate)?;
        let build = self
            .host
            .build(attempt.gate.entry.0, &pr.head, &attempt.base)?;
        let prepared = attempt
            .prepared
            .as_ref()
            .filter(|prepared| matches!(&build, Build::Clean(tree) if tree == &prepared.tree));
        let green = if let Some(prepared) = prepared {
            // Build validates the tree and creates the scratch; gate the pinned attempt commit.
            self.host.checkout_gate(&prepared.commit)?;
            self.host.train_trees(&attempt.records)?;
            self.gates += 1;
            let evidence = checked_gate(self.host, attempt.gate.entry.0, &pr.head, &attempt.base)?;
            let green = evidence.0;
            let junit = self.host.gate_junit();
            for line in flake_report(junit) {
                self.say(&line);
            }
            if let Some(warning) = self.host.gate_junit_warning() {
                self.say(&warning);
            }
            self.evidence(attempt.gate, evidence, None)?;
            green
        } else {
            false
        };
        self.attempts
            .get_mut(&attempt.gate.entry.0)
            .ok_or("missing parked attempt")?
            .state = if green { State::Green } else { State::Red };
        Ok(())
    }
    fn start(
        &mut self,
        gate: GateId,
        base_tree: String,
        actions: &mut VecDeque<Action<String>>,
    ) -> R<()> {
        let pr = self.pr(gate)?;
        let base = self
            .commits
            .get(&base_tree)
            .cloned()
            .ok_or("missing prefix commit")?;
        let slot = (0..self.depth.get())
            .find(|slot| self.attempts.values().all(|a| a.slot != *slot))
            .ok_or("no free queue slot")?;
        let mut attempt = Attempt {
            gate,
            slot,
            base: base.clone(),
            base_tree,
            prepared: None,
            records: String::new(),
            state: State::Red,
            started: false,
            evidence: None,
        };
        let base_tree = &attempt.base_tree;
        match self.host.check_build(gate.entry.0, &pr.head, &base)? {
            Build::Clean(tree) => {
                let commit = self.host.commit_tree(&tree, &[&base])?;
                self.commits.insert(tree.clone(), commit.clone());
                attempt.records = format!(
                    "entry #{}: base_tree={base_tree} tree={tree}\n",
                    gate.entry.0
                );
                self.say(attempt.records.trim_end());
                attempt.prepared = Some(Prepared {
                    tree: tree.clone(),
                    commit: commit.clone(),
                });
                attempt.state = State::Running;
                // Prepared makes the next prefix available, but its actions wait for this launch.
                self.feed(
                    Event::Prepared {
                        gate,
                        tree: tree.clone(),
                    },
                    actions,
                );
                self.status(
                    gate,
                    "pending",
                    &format!("spec:{tree:.12},basetree:{base_tree:.12}"),
                )?;
                // Record ownership before launch so even a partially failed start is canceled.
                attempt.started = true;
                self.attempts.insert(gate.entry.0, attempt.clone());
                self.host.slot_start(
                    slot,
                    gate.entry.0,
                    &pr.head,
                    &commit,
                    &base,
                    &attempt.records,
                )?;
                self.gates += 1;
            }
            Build::Conflict(files) => {
                self.say(&format!("conflict #{}: {}", gate.entry.0, files.join(" ")));
                self.attempts.insert(gate.entry.0, attempt);
            }
        }
        Ok(())
    }
    fn act(&mut self, action: Action<String>, actions: &mut VecDeque<Action<String>>) -> R<()> {
        match action {
            Action::PostPending { gate } => self.status(gate, "pending", "spec:preparing")?,
            Action::Start { gate, base_tree } | Action::Restart { gate, base_tree } => {
                self.start(gate, base_tree, actions)?;
            }
            Action::Cancel { gate } => {
                if let Some(attempt) = self
                    .attempts
                    .get(&gate.entry.0)
                    .filter(|a| a.gate == gate)
                    .cloned()
                {
                    if attempt.started {
                        self.host.slot_cancel(attempt.slot)?;
                        self.wasted += 1;
                    }
                    self.attempts.remove(&gate.entry.0);
                }
            }
            Action::PostFailure { gate } => {
                let attempt = self.attempt(gate)?;
                let note = match (&attempt.prepared, &attempt.evidence) {
                    (Some(Prepared { tree, .. }), Some((_, _, sum))) => format!(
                        "train:{tree:.12},basetree:{:.12},log:sha256:{sum}",
                        attempt.base_tree
                    ),
                    _ => "spec:conflict".into(),
                };
                self.status(gate, "failure", &note)?;
                self.say(&format!("red #{}", gate.entry.0));
                self.failed = true;
                self.order.retain(|id| *id != gate.entry.0);
                self.attempts.remove(&gate.entry.0);
            }
            Action::Check { gate, .. } => {
                let pr = self.pr(gate)?;
                let checked = self.tip().and_then(|(tip, main_tree)| {
                    match self.host.check_build(gate.entry.0, &pr.head, &tip)? {
                        Build::Clean(rebuilt_tree) => Ok(Event::Checked {
                            gate,
                            main_tree,
                            rebuilt_tree,
                        }),
                        Build::Conflict(files) => Err(format!("conflict: {}", files.join(" "))),
                    }
                });
                let event = match checked {
                    Ok(event) => event,
                    Err(reason) => {
                        self.say(&format!("dropped #{}: {reason}", gate.entry.0));
                        self.failed = true;
                        Event::Dropped { gate }
                    }
                };
                self.feed(event, actions);
            }
            Action::PostSuccess {
                gate,
                base_tree,
                tree,
            } => {
                let attempt = self.attempt(gate)?;
                let (_, _, sum) = attempt.evidence.ok_or("success without gate evidence")?;
                self.status(
                    gate,
                    "success",
                    &format!("train:{tree:.12},basetree:{base_tree:.12},log:sha256:{sum}"),
                )?;
            }
            Action::Merge { gate } => self.merge(gate, actions)?,
            Action::Hold => {}
            Action::Stop { reason } => {
                self.say(&format!("queue stopped: {reason:?}"));
                self.stopped = true;
                self.failed = true;
            }
        }
        Ok(())
    }
    fn merge(&mut self, gate: GateId, actions: &mut VecDeque<Action<String>>) -> R<()> {
        let pr = self.pr(gate)?;
        let retargeted = if pr.base == self.base {
            Ok(())
        } else {
            self.host.gh(
                &format!("pr edit {} -R {{repo}} --base", gate.entry.0),
                &self.base,
            )
        }
        .and_then(|()| self.host.retarget_children(gate.entry.0, &self.base));
        if let Err(error) = retargeted {
            // Success is already posted: revoke it before the error stops the queue.
            self.status(gate, "pending", "spec:merge-error")?;
            return Err(error);
        }
        let line = format!(
            "pr merge {} -R {{repo}} --squash --delete-branch --match-head-commit {} --subject",
            gate.entry.0, pr.head
        );
        match self.gh(&line, &pr.subject, Some((gate.entry.0, &pr.head))) {
            Ok(()) => {
                self.merged = true;
                self.say(&format!("merged #{}", gate.entry.0));
                self.attempts.remove(&gate.entry.0);
                let (_, main_tree) = self.tip()?;
                self.feed(Event::Merged { gate, main_tree }, actions);
            }
            Err(error) if error.contains("Base branch was modified") => {
                self.say(&format!("dropped #{}: {error}", gate.entry.0));
                self.failed = true;
                self.feed(Event::MergeRefused { gate }, actions);
            }
            Err(error) => {
                self.status(gate, "pending", "spec:merge-error")?;
                return Err(error);
            }
        }
        Ok(())
    }
    fn finish(&mut self, result: R<u8>, heavy: bool) -> R<u8> {
        let mut result = result;
        if heavy {
            if self.merged {
                match self.host.heavy(&self.base) {
                    Ok((true, log, _)) => self.say(&format!("heavy: ok (log {log})")),
                    Ok((false, log, _)) => {
                        self.say(&format!("heavy: red (log {log})"));
                        result = Ok(3);
                    }
                    Err(reason) => {
                        self.say(&format!("heavy: not run ({reason})"));
                        result = Ok(3);
                    }
                }
            } else {
                self.say("heavy: skipped (nothing merged)");
            }
        }
        if self.merged {
            match self.host.worktree_gc() {
                Ok(text) => self.say(text.trim_end()),
                Err(error) => self.say(&format!("warn: worktree gc failed: {error}")),
            }
        }
        result
    }
}
