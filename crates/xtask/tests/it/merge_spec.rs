//! Speculative driver decisions with scripted, independently completing slots.
use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsString;
use std::time::Duration;
use xtask::merge::{Build, Host, SlotEnd};
use xtask::merge_train::run_train_with_env;

type R<T> = Result<T, String>;
type Script = VecDeque<Option<i32>>;
fn sha(n: u64) -> String {
    format!("{n:040x}")
}
fn tree(prs: &[u64]) -> String {
    format!("tree{prs:?}")
}

#[derive(Default)]
struct Stub {
    calls: Vec<String>,
    main: Vec<u64>,
    objects: BTreeMap<String, Vec<u64>>,
    current: Vec<u64>,
    scripts: BTreeMap<u64, VecDeque<Script>>,
    slots: BTreeMap<usize, (u64, Script)>,
    tips: VecDeque<Vec<u64>>,
    refuse: bool,
    conflict_once: Option<u64>,
    check_error: Option<u64>,
    heads: BTreeMap<u64, String>,
    bases: BTreeMap<u64, String>,
    branches: BTreeMap<u64, String>,
    merge_code: Vec<u64>,
    approved: Vec<u64>,
    red_verdict: Option<u64>,
    merge_error: Option<u64>,
    retarget_error: Option<u64>,
    edit_error: bool,
    checked_out: Vec<u64>,
    built: BTreeMap<u64, Vec<u64>>,
    started: BTreeMap<u64, String>,
}
impl Stub {
    fn count(&self, prefix: &str) -> usize {
        self.calls.iter().filter(|s| s.starts_with(prefix)).count()
    }
    fn script(&mut self, pr: u64, script: &[Option<i32>]) {
        self.scripts
            .entry(pr)
            .or_default()
            .push_back(script.iter().copied().collect());
    }
    fn status(&self, pr: u64, state: &str) -> Option<usize> {
        self.calls.iter().position(|s| {
            s.contains(&format!("statuses/{} ", sha(pr))) && s.contains(&format!("state={state}"))
        })
    }
    fn position(&self, prefix: &str) -> usize {
        self.calls
            .iter()
            .position(|s| s.starts_with(prefix))
            .unwrap()
    }
    fn construct(&mut self, pr: u64, base: &str) -> R<Build> {
        if self.conflict_once == Some(pr) {
            self.conflict_once = None;
            return Ok(Build::Conflict(vec!["conflict.rs".into()]));
        }
        self.current = self.objects.get(base).ok_or("unknown base commit")?.clone();
        self.current.push(pr);
        let next = tree(&self.current);
        self.objects.insert(next.clone(), self.current.clone());
        Ok(Build::Clean(next))
    }
}
impl Host for Stub {
    fn pr(&mut self, pr: u64) -> R<(String, String)> {
        let head = self.heads.get(&pr).cloned().unwrap_or_else(|| sha(pr));
        let base = self
            .bases
            .get(&pr)
            .cloned()
            .unwrap_or_else(|| "main".into());
        Ok((head, base))
    }
    fn head_branch(&mut self, pr: u64) -> R<Option<String>> {
        Ok(self.branches.get(&pr).cloned())
    }
    fn base_tip(&mut self, _: &str) -> R<String> {
        if let Some(next) = self.tips.pop_front() {
            self.main = next;
        }
        let tip = sha(100 + u64::try_from(self.objects.len()).map_err(|e| e.to_string())?);
        self.objects.insert(tip.clone(), self.main.clone());
        self.calls.push(format!("tip {tip}"));
        Ok(tip)
    }
    fn main_tree(&mut self, commit: &str) -> R<String> {
        Ok(tree(self.objects.get(commit).ok_or("unknown commit")?))
    }
    fn build(&mut self, pr: u64, _head: &str, base_tip: &str) -> R<Build> {
        self.calls.push(format!("build {pr} {base_tip}"));
        let built = self.construct(pr, base_tip)?;
        if matches!(built, Build::Clean(_)) {
            self.built.insert(pr, self.current.clone());
        }
        Ok(built)
    }
    fn check_build(&mut self, pr: u64, _head: &str, base_tip: &str) -> R<Build> {
        self.calls.push(format!("check {pr} {base_tip}"));
        if self.check_error == Some(pr) && self.count("poll ") > 0 {
            return Err("check failed".into());
        }
        self.construct(pr, base_tip)
    }
    fn commit_tree(&mut self, tree: &str, parents: &[&str]) -> R<String> {
        assert_eq!(parents.len(), 1);
        assert!(self.objects.contains_key(parents[0]));
        let commit = sha(1000 + u64::try_from(self.objects.len()).map_err(|e| e.to_string())?);
        let objects = self.objects.get(tree).ok_or("unknown tree")?.clone();
        self.objects.insert(commit.clone(), objects);
        Ok(commit)
    }
    fn checkout_gate(&mut self, commit: &str) -> R<()> {
        self.checked_out
            .clone_from(self.objects.get(commit).ok_or("unknown gate commit")?);
        self.calls.push(format!("checkout {commit}"));
        Ok(())
    }
    fn changes_merge(&mut self, pr: u64) -> R<bool> {
        Ok(self.merge_code.contains(&pr))
    }
    fn retarget_children(&mut self, pr: u64, base: &str) -> R<()> {
        self.calls.push(format!("retarget {pr} {base}"));
        if self.retarget_error == Some(pr) {
            return Err("retarget failed".into());
        }
        Ok(())
    }
    fn gate(&mut self, pr: u64, _: &str, _: &str) -> R<(bool, String, String)> {
        self.calls.push(format!("gate {pr}"));
        // A speculative fallback is green only when the checkout holds the tree last built for
        // this PR, as a real gate would see it. The serial train gates a group, so it is exempt.
        let speculative = self.count("start ") > 0;
        Ok((
            !speculative || self.built.get(&pr) == Some(&self.checked_out),
            "fallback.log".into(),
            "fallback-sum".into(),
        ))
    }
    fn gate_junit(&mut self) -> R<Option<String>> {
        Ok(None)
    }
    fn changed_paths(&mut self, _: &str) -> R<String> {
        Ok(String::new())
    }
    fn gh(&mut self, line: &str, last: &str) -> R<()> {
        self.calls.push(format!("{line} {last}"));
        if line.starts_with("pr edit ") && self.edit_error {
            return Err("edit failed".into());
        }
        if let Some(tail) = line.strip_prefix("pr merge ") {
            if self.refuse {
                self.refuse = false;
                return Err("Base branch was modified".into());
            }
            let pr = tail
                .split_whitespace()
                .next()
                .ok_or("pr merge without a number")?
                .parse()
                .map_err(|e: std::num::ParseIntError| e.to_string())?;
            if self.merge_error == Some(pr) {
                self.merge_error = None;
                return Err("Pull request is not mergeable".into());
            }
            assert!(line.contains("--squash --delete-branch --match-head-commit"));
            self.main.push(pr);
        }
        Ok(())
    }
    fn slot_start(
        &mut self,
        slot: usize,
        pr: u64,
        head: &str,
        commit: &str,
        base: &str,
        records: &str,
    ) -> R<()> {
        assert_eq!(head, sha(pr));
        assert!(self.objects.contains_key(commit));
        assert!(self.objects.contains_key(base));
        assert!(records.contains(&format!("entry #{pr}: base_tree=")));
        self.started.insert(pr, commit.to_owned());
        self.calls
            .push(format!("start {pr} base={base} slot={slot}"));
        assert!(!self.slots.contains_key(&slot));
        let script = self
            .scripts
            .get_mut(&pr)
            .and_then(VecDeque::pop_front)
            .unwrap_or_else(|| VecDeque::from([Some(0)]));
        self.slots.insert(slot, (pr, script));
        Ok(())
    }
    fn slot_poll(&mut self, slot: usize) -> R<Option<SlotEnd>> {
        let (pr, script) = self.slots.get_mut(&slot).unwrap();
        let code = script.pop_front().unwrap_or(Some(0));
        self.calls.push(format!("poll {pr} {code:?}"));
        let Some(code) = code else {
            return Ok(None);
        };
        let pr = *pr;
        self.slots.remove(&slot);
        Ok(Some(SlotEnd {
            code,
            gate: (
                matches!(code, 0 | 75 | 76) && self.red_verdict != Some(pr),
                format!("slot-{pr}.log"),
                format!("sum-{pr}"),
            ),
            junit: None,
        }))
    }
    fn slot_cancel(&mut self, slot: usize) -> R<()> {
        self.calls.push(format!("cancel {slot}"));
        self.slots.remove(&slot);
        Ok(())
    }
    fn sleep(&mut self, wait: Duration) {
        assert_eq!(wait, Duration::from_secs(2));
        self.calls.push("sleep".into());
    }
}

fn run(
    host: &mut Stub,
    depth: Option<&str>,
    merge: bool,
    burst: Option<&str>,
    gate: Option<&str>,
) -> (R<u8>, String) {
    let env = |name: &str| -> Option<OsString> {
        match name {
            "FIXTURE_TRAIN_DEPTH" => depth.map(Into::into),
            "FIXTURE_TRAIN_BURST" => burst.map(Into::into),
            "FIXTURE_TRAIN_GATE" => gate.map(Into::into),
            _ => None,
        }
    };
    let prs = (1..=3)
        .map(|n| (n, format!("change (#{n})")))
        .collect::<Vec<_>>();
    let mut out = Vec::new();
    let approved = host.approved.clone();
    let result = run_train_with_env(&prs, merge, false, &approved, host, &mut out, &env);
    (result, String::from_utf8(out).unwrap())
}
fn queue(host: &mut Stub) -> (u8, String) {
    let (result, text) = run(host, Some("3"), true, Some("/bin/sh"), None);
    (result.unwrap(), text)
}

#[test]
fn three_greens_start_three_slots_and_merge_in_order() {
    let mut host = Stub::default();
    let (code, text) = queue(&mut host);
    assert_eq!(code, 0);
    assert_eq!(host.count("start "), 3);
    assert_eq!(host.count("cancel "), 0);
    assert!(host.position("start 3 ") < host.position("pr merge 1 "));
    let merges: Vec<_> = host
        .calls
        .iter()
        .filter(|s| s.starts_with("pr merge "))
        .collect();
    assert_eq!(merges.len(), 3);
    for (line, n) in merges.iter().zip(1..=3) {
        assert!(line.starts_with(&format!("pr merge {n} ")));
    }
    assert!(text.ends_with("queue: gates=3 wasted=0 rebuilds=0 depth=3\n"));
    assert!(host.slots.is_empty());
}

#[test]
fn no_success_is_posted_before_the_predecessor_merged() {
    let mut host = Stub::default();
    host.script(1, &[None, Some(0)]);
    queue(&mut host);
    assert_eq!(host.count("sleep"), 1);
    for pr in 2..=3 {
        assert!(
            host.status(pr, "success").unwrap() > host.position(&format!("pr merge {} ", pr - 1))
        );
    }
    for pr in 1..=3 {
        let pending = &host.calls[host.status(pr, "pending").unwrap()];
        // The preparation update must bind the prefix before launch.
        assert!(
            host.calls[..host.position(&format!("start {pr} "))]
                .iter()
                .any(|s| s.contains(&format!("statuses/{} ", sha(pr)))
                    && s.contains("description=spec:")
                    && s.contains(",basetree:"))
        );
        assert!(pending.contains("state=pending"));
        let success = &host.calls[host.status(pr, "success").unwrap()];
        assert!(
            success.contains("description=train:")
                && success.contains(",basetree:")
                && success.contains(&format!(",log:sha256:sum-{pr}"))
        );
    }
}

#[test]
fn red_at_the_head_cancels_and_restarts_the_rest() {
    let mut host = Stub::default();
    host.script(1, &[Some(1)]);
    let (code, text) = queue(&mut host);
    assert_eq!(code, 1);
    assert_eq!(host.count("cancel "), 2);
    for pr in [2, 3] {
        let start = &host.calls[host.position(&format!("start {pr} "))];
        let slot = start.split_once("slot=").unwrap().1;
        assert!(host.calls.contains(&format!("cancel {slot}")));
    }
    assert_eq!(host.count("start 2 "), 2);
    assert_eq!(host.count("start 3 "), 2);
    assert!(host.status(1, "failure").is_some());
    assert!(host.status(2, "failure").is_none() && host.status(3, "failure").is_none());
    assert_eq!(host.main, [2, 3]);
    assert!(
        text.contains("red #1\n") && text.ends_with("queue: gates=5 wasted=2 rebuilds=0 depth=3\n")
    );
}

#[test]
fn a_speculative_red_is_held_until_its_predecessors_are_green() {
    for first in [0, 1] {
        let mut host = Stub::default();
        host.script(1, &[None, Some(first)]);
        host.script(2, &[Some(1)]);
        queue(&mut host);
        assert!(host.position("poll 2 Some(1)") < host.position(&format!("poll 1 Some({first})")));
        if first == 0 {
            assert!(host.status(2, "failure").unwrap() > host.position("poll 1 Some(0)"));
        } else {
            assert!(host.status(2, "failure").is_none());
            assert_eq!(host.count("start 2 "), 2);
        }
    }
}

#[test]
fn exit_75_parks_a_later_slot_and_gates_the_head_again_on_its_own_checkout() {
    for parked in [1, 2] {
        let mut host = Stub::default();
        host.script(1, &[None, Some(if parked == 1 { 75 } else { 0 })]);
        if parked == 2 {
            host.script(2, &[Some(75)]);
        }
        let (code, text) = queue(&mut host);
        assert_eq!(code, 0);
        assert_eq!(host.count("gate "), 1);
        let checkout = format!("checkout {}", host.started[&parked]);
        assert_eq!(host.count("checkout "), 1);
        assert!(host.position(&checkout) < host.position(&format!("gate {parked}")));
        // Three slot launches plus the local fallback gate.
        assert!(
            text.ends_with("queue: gates=4 wasted=0 rebuilds=0 depth=3\n"),
            "{text}"
        );
        assert!(
            host.position(&format!("build {parked} ")) < host.position(&format!("gate {parked}"))
        );
        if parked == 2 {
            assert!(host.position("gate 2") > host.position("pr merge 1 "));
        }
    }
    let mut host = Stub::default();
    host.script(1, &[None, Some(1)]);
    host.script(2, &[Some(75)]);
    queue(&mut host);
    assert_eq!(
        host.count("gate "),
        0,
        "a canceled parked result is forgotten"
    );
}

#[test]
fn exit_76_is_red_on_any_slot() {
    for red in 1..=3 {
        let mut host = Stub::default();
        host.script(red, &[Some(76)]);
        let (code, _) = queue(&mut host);
        assert_eq!(code, 1);
        assert!(host.status(red, "failure").is_some());
        assert_eq!(host.count("gate "), 0);
        assert_eq!(host.count(&format!("start {red} ")), 1);
        assert!(!host.main.contains(&red));
    }
}

#[test]
fn three_main_moves_before_first_merge_rebuild_and_merge() {
    for moves in [3, 2] {
        let mut host = Stub {
            tips: [vec![], vec![99], vec![], vec![98]]
                .into_iter()
                .take(moves + 1)
                .collect(),
            ..Stub::default()
        };
        let (code, text) = queue(&mut host);
        assert_eq!(code, 0, "{text}");
        assert_eq!(host.count("pr merge "), 3);
        assert!(host.main.ends_with(&[1, 2, 3]));
        assert!(host.slots.is_empty());
        let summary = format!(
            "queue: gates={} wasted={} rebuilds={moves} depth=3",
            3 * (moves + 1),
            3 * moves
        );
        assert_eq!(text.lines().last(), Some(summary.as_str()));
        eprintln!("{moves} main moves: exit={code}, {summary}");

        // The second move restores the initial tree on a new commit. Restart must use
        // the new commit even though the driver has already seen that tree.
        let tips: Vec<_> = host
            .calls
            .iter()
            .filter_map(|line| line.strip_prefix("tip "))
            .collect();
        assert_ne!(tips[0], tips[2]);
        let restart = format!("start 1 base={} ", tips[2]);
        assert_eq!(host.count(&restart), 1);
    }
}

#[test]
fn fourth_main_move_before_first_merge_stops_with_tree_mismatch() {
    let mut host = Stub {
        tips: VecDeque::from([vec![], vec![99], vec![98], vec![97], vec![96]]),
        ..Stub::default()
    };
    let (code, text) = queue(&mut host);
    assert_eq!(code, 1);
    assert_eq!(host.count("cancel "), 12);
    assert_eq!(host.count("pr merge "), 0);
    assert!(!host.calls.iter().any(|s| s.contains("state=success")));
    assert!(host.slots.is_empty());
    assert!(text.contains("queue stopped: TreeMismatch"));
    assert_eq!(
        text.lines().last(),
        Some("queue: gates=12 wasted=12 rebuilds=3 depth=3")
    );
}

#[test]
fn main_move_after_first_merge_stops_without_rebuilding() {
    for (tips, rebuilds) in [
        (VecDeque::from([vec![], vec![], vec![1], vec![1, 99]]), 0),
        (
            VecDeque::from([vec![], vec![99], vec![99], vec![99, 1], vec![99, 1, 98]]),
            1,
        ),
    ] {
        let mut host = Stub {
            tips,
            ..Stub::default()
        };
        let (code, text) = queue(&mut host);
        assert_eq!(code, 1);
        assert_eq!(host.count("pr merge "), 1);
        assert!(host.status(2, "success").is_none() && host.status(3, "success").is_none());
        assert_eq!(host.count("cancel "), 3 * rebuilds + 2);
        assert!(host.slots.is_empty());
        assert!(text.contains("queue stopped: TreeMismatch"));
        let summary = format!(
            "queue: gates={} wasted={} rebuilds={rebuilds} depth=3",
            3 * (rebuilds + 1),
            3 * rebuilds + 2
        );
        assert_eq!(text.lines().last(), Some(summary.as_str()));
    }
}

#[test]
fn a_refused_merge_revokes_success() {
    let mut host = Stub {
        refuse: true,
        ..Stub::default()
    };
    let (code, _) = queue(&mut host);
    assert_eq!(code, 1);
    let success = host.status(1, "success").unwrap();
    assert!(
        host.calls
            .iter()
            .skip(success + 1)
            .any(|s| s.contains(&format!("statuses/{} ", sha(1))) && s.contains("state=pending"))
    );
    assert_eq!(host.count("pr merge 1 "), 1);
    assert_eq!(host.main, [2, 3]);
}

#[test]
fn depth_values_outside_one_to_three_are_setup_errors() {
    for depth in [
        "",
        "0",
        "4",
        "-1",
        "01",
        " 2",
        "two",
        "999999999999999999999999",
    ] {
        let mut host = Stub::default();
        let (result, _) = run(&mut host, Some(depth), true, Some("/bin/sh"), None);
        assert!(result.is_err(), "{depth}");
        assert_eq!(host.calls, Vec::<String>::new());
    }
    let mut host = Stub::default();
    assert_eq!(
        run(&mut host, Some("2"), true, Some("/bin/sh"), None)
            .0
            .unwrap(),
        0
    );
}

#[test]
fn depth_above_one_needs_merge_and_a_remote_gate() {
    for depth in ["2", "3"] {
        for (merge, burst, gate) in [
            (false, Some("/bin/sh"), None),
            (true, None, None),
            (true, Some("/no/such/burst"), None),
            (true, Some("/bin/sh"), Some("local")),
            (true, Some("/bin/sh"), Some("LOCAL")),
            (true, Some("/bin/sh"), Some(" local ")),
            (true, Some("/bin/sh"), Some("bogus")),
            (true, Some("/"), None),
            (true, Some("Cargo.toml"), None),
        ] {
            let mut host = Stub::default();
            run(&mut host, Some(depth), merge, burst, gate)
                .0
                .unwrap_err();
            assert_eq!(host.calls, Vec::<String>::new());
        }
    }
}

#[test]
fn depth_above_one_names_the_refused_gate_setting() {
    let mut host = Stub::default();
    let (result, _) = run(&mut host, Some("2"), true, Some("/bin/sh"), Some("LOCAL"));
    assert_eq!(
        result.unwrap_err(),
        "speculative depth needs --merge and a remote gate"
    );
    let (result, _) = run(&mut host, Some("2"), true, Some("/bin/sh"), Some("bogus"));
    assert_eq!(
        result.unwrap_err(),
        "FIXTURE_TRAIN_GATE must be local or remote, got \"bogus\""
    );
    assert_eq!(host.calls, Vec::<String>::new());
}

#[test]
fn a_retarget_error_revokes_success_and_releases_the_slots() {
    for edit in [true, false] {
        let mut host = Stub {
            bases: BTreeMap::from([(2, "branch-1".to_owned())]),
            branches: BTreeMap::from([(1, "branch-1".to_owned())]),
            edit_error: edit,
            retarget_error: (!edit).then_some(1),
            ..Stub::default()
        };
        let (result, text) = run(&mut host, Some("3"), true, Some("/bin/sh"), None);
        result.unwrap_err();
        let failed = if edit { 2 } else { 1 };
        assert_eq!(host.count("pr merge "), usize::from(edit));
        let last = host
            .calls
            .iter()
            .rfind(|s| s.contains(&format!("statuses/{} ", sha(failed))))
            .unwrap();
        assert!(last.contains("state=pending"), "{last}");
        assert!(text.ends_with("depth=3\n"), "{text}");
        assert!(host.slots.is_empty());
    }
}

#[test]
fn depth_one_never_calls_a_slot_method() {
    let mut baseline = None;
    for depth in [None, Some("1")] {
        let mut host = Stub::default();
        let (result, text) = run(&mut host, depth, true, None, Some("local"));
        assert_eq!(result.unwrap(), 0);
        assert_eq!(
            host.count("start ") + host.count("poll ") + host.count("cancel "),
            0
        );
        assert_eq!(host.count("gate "), 1);
        assert!(!text.contains("queue:"));
        let observed = (host.calls, text);
        if let Some(previous) = &baseline {
            assert_eq!(&observed, previous);
        }
        baseline = Some(observed);
    }
}

#[test]
fn preparation_red_is_held_and_check_errors_drop_without_failure() {
    let mut host = Stub {
        conflict_once: Some(2),
        ..Stub::default()
    };
    host.script(1, &[None, Some(1)]);
    queue(&mut host);
    assert!(host.status(2, "failure").is_none());
    assert_eq!(host.main, [2, 3]);
    let mut host = Stub {
        check_error: Some(1),
        ..Stub::default()
    };
    let (code, text) = queue(&mut host);
    assert_eq!(code, 1);
    assert!(text.contains("dropped #1: check failed"));
    assert!(!host.calls.iter().any(|s| s.contains("state=failure")));
    assert_eq!(host.main, [2, 3]);
}

#[test]
fn exit_0_with_a_red_gate_verdict_is_red() {
    let mut host = Stub {
        red_verdict: Some(2),
        ..Stub::default()
    };
    let (code, text) = queue(&mut host);
    assert_eq!(code, 1);
    assert!(text.contains("red #2\n"), "{text}");
    assert_eq!(host.main, [1, 3]);
}

#[test]
fn a_merge_error_other_than_a_moved_base_fails_the_train_and_cancels_every_slot() {
    let mut host = Stub {
        merge_error: Some(2),
        ..Stub::default()
    };
    host.script(1, &[Some(1)]);
    let (result, text) = run(&mut host, Some("3"), true, Some("/bin/sh"), None);
    assert_eq!(result.unwrap_err(), "Pull request is not mergeable");
    assert_eq!(host.count("pr merge "), 1);
    assert!(
        host.calls
            .iter()
            .skip(host.position("pr merge 2 "))
            .any(|s| s.contains(&format!("statuses/{} ", sha(2)))
                && s.contains("description=spec:merge-error"))
    );
    assert_eq!(host.main, Vec::<u64>::new());
    // Two cancels after the red head, then cleanup releases the slots of #2 and #3.
    assert!(
        text.ends_with("queue: gates=5 wasted=4 rebuilds=0 depth=3\n"),
        "{text}"
    );
}

#[test]
fn a_stacked_pr_is_retargeted_before_its_merge_and_other_bases_are_refused() {
    let mut host = Stub {
        bases: BTreeMap::from([(2, "branch-1".to_owned())]),
        branches: BTreeMap::from([(1, "branch-1".to_owned())]),
        ..Stub::default()
    };
    let (code, _) = queue(&mut host);
    assert_eq!(code, 0);
    let edits: Vec<_> = host
        .calls
        .iter()
        .map(String::as_str)
        .filter(|s| s.starts_with("pr edit "))
        .collect();
    assert_eq!(edits, ["pr edit 2 -R {repo} --base main"]);
    assert_eq!(host.main, [1, 2, 3]);
    let mut host = Stub {
        bases: BTreeMap::from([(2, "other".to_owned())]),
        ..Stub::default()
    };
    let (result, _) = run(&mut host, Some("3"), true, Some("/bin/sh"), None);
    assert_eq!(result.unwrap_err(), "train PRs have different bases");
    assert_eq!(host.count("start "), 0);
}

#[test]
fn a_merge_code_change_is_dropped_unless_owner_approved() {
    for approved in [false, true] {
        let mut host = Stub {
            merge_code: vec![2],
            approved: if approved { vec![2] } else { Vec::new() },
            ..Stub::default()
        };
        let (code, text) = queue(&mut host);
        if approved {
            assert_eq!(code, 0);
            assert!(text.contains(
                "owner-approved #2: changes merge code; gated and merged by the train\n"
            ));
            assert_eq!(host.main, [1, 2, 3]);
        } else {
            assert_eq!(code, 1);
            assert!(text.contains("dropped #2: changes merge code; owner merge required"));
            assert_eq!(host.main, [1, 3]);
        }
    }
}

#[test]
fn a_short_or_non_hex_head_is_a_setup_error() {
    for head in ["abc".to_owned(), "g".repeat(40)] {
        let mut host = Stub {
            heads: BTreeMap::from([(1, head.clone())]),
            ..Stub::default()
        };
        let (result, _) = run(&mut host, Some("3"), true, Some("/bin/sh"), None);
        assert_eq!(result.unwrap_err(), format!("not a 40-hex SHA: {head}"));
        assert_eq!(host.count("start "), 0);
    }
}
