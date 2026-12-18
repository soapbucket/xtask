//! Ordered train decisions, with all git and service calls recorded by the host.
use std::collections::{BTreeMap, VecDeque};
use std::io::Write as _;

use xtask::merge::{BatchLog, Build, Host};
use xtask::merge_train::{
    Args, BatchInput, BatchManifest, Options, parse_args, run_batch_train_with_env, run_train,
    run_with_options,
};

type R<T> = Result<T, String>;
fn sha(n: u64) -> String {
    format!("{n:040x}")
}

#[derive(Default)]
struct Stub {
    calls: Vec<String>,
    tips: VecDeque<String>,
    bases: BTreeMap<u64, String>,
    head_branches: BTreeMap<u64, (String, bool)>,
    trees: BTreeMap<String, Vec<u64>>,
    current: Vec<u64>,
    main: Vec<u64>,
    merges: Vec<u64>,
    refusals: VecDeque<(u64, String, bool)>,
    conflict: Option<u64>,
    red: Option<u64>,
    changes_merge: Option<u64>,
    mismatch: bool,
    move_after_merge: bool,
    move_on_gate: Option<usize>,
    machine_stop_on_gate: Option<usize>,
    interaction: bool,
    repaired_prefix: bool,
    red_base: Option<String>,
    changed_build: Option<u64>,
    changed_build_on_base: Option<(u64, String)>,
    changed_build_after_merge: Option<u64>,
    changed_build_on_refusal: Option<u64>,
    colliding_main_tree: bool,
    paths: String,
    held_log: Option<std::path::PathBuf>,
    gc_calls: usize,
    gc_error: Option<String>,
    heavy_red: bool,
    heavy_error: Option<String>,
    /// #6063: trees and squash commits are 40-hex ids of the PRs they hold, and the checked
    /// commit `sha(CHECKED)` is unknown unless `trees` holds it.
    hex_trees: bool,
    /// Heads other than `sha(pr)`.
    heads: BTreeMap<u64, String>,
    /// PRs whose head adds content (98) before their own, in every build and in its squash.
    changed: Vec<u64>,
    /// The checked batch's base; `None` reads `sha(100)`.
    checked_base: Option<String>,
    /// The tree the checked commit reads as, when it is not its content's.
    checked_tree: Option<String>,
    /// `None`: no step outside the batch; `Some(green)`: the remainder ran.
    remainder: Option<bool>,
    move_on_remainder: bool,
    /// The entry records the train wrote.
    records: String,
    junit_reads: usize,
}
impl Stub {
    /// A hex-tree host on which the queue checked #1, #2 and #3 as `sha(CHECKED)`.
    fn checked() -> Self {
        Self {
            hex_trees: true,
            trees: [(sha(CHECKED), vec![1, 2, 3])].into(),
            ..Self::default()
        }
    }
    fn calls_matching<'a>(&'a self, prefix: &'a str) -> impl Iterator<Item = &'a String> {
        self.calls.iter().filter(move |c| c.starts_with(prefix))
    }
    fn count(&self, prefix: &str) -> usize {
        self.calls_matching(prefix).count()
    }
    fn position(&self, what: impl Fn(&str) -> bool) -> Option<usize> {
        self.calls.iter().position(|c| what(c))
    }
    fn merged(&self) -> Vec<u64> {
        self.merges.clone()
    }
    fn head(&self, pr: u64) -> String {
        self.heads.get(&pr).cloned().unwrap_or_else(|| sha(pr))
    }
    fn tree_id(&self, content: &[u64]) -> String {
        if self.hex_trees {
            hex_tree(content)
        } else {
            format!("tree{content:?}")
        }
    }
}
impl Host for Stub {
    fn pr(&mut self, pr: u64) -> R<(String, String)> {
        Ok((
            self.head(pr),
            self.bases
                .get(&pr)
                .cloned()
                .unwrap_or_else(|| "main".into()),
        ))
    }
    fn head_branch(&mut self, pr: u64) -> R<Option<String>> {
        self.calls.push(format!("head branch {pr}"));
        let branch = self
            .head_branches
            .get(&pr)
            .and_then(|(name, same_repo)| same_repo.then(|| name.clone()));
        Ok(branch)
    }
    fn base_tip(&mut self, _: &str) -> R<String> {
        let tip = self
            .tips
            .pop_front()
            .unwrap_or_else(|| sha(100 + self.main.len() as u64));
        self.calls.push(format!("fetch {tip}"));
        self.trees.insert(tip.clone(), self.main.clone());
        Ok(tip)
    }
    fn build(&mut self, pr: u64, head: &str, base_tip: &str) -> R<Build> {
        assert_eq!(head, self.head(pr));
        self.calls.push(format!("build {pr} {base_tip}"));
        if self.conflict == Some(pr) {
            return Ok(Build::Conflict(vec!["conflict.rs".into()]));
        }
        self.current = self.trees.get(base_tip).cloned().unwrap_or_default();
        if self.changed.contains(&pr)
            || (self.changed_build == Some(pr) && self.count("gate ") > 0)
            || (self.changed_build_after_merge == Some(pr) && !self.merges.is_empty())
            || self
                .changed_build_on_base
                .as_ref()
                .is_some_and(|(changed, base)| *changed == pr && base == base_tip)
        {
            self.current.push(98);
        }
        self.current.push(pr);
        let tree = self.tree_id(&self.current);
        self.trees.insert(tree.clone(), self.current.clone());
        Ok(Build::Clean(tree))
    }
    fn commit_tree(&mut self, tree: &str, parents: &[&str]) -> R<String> {
        assert_eq!(parents.len(), 1, "squash commits have exactly one parent");
        self.calls.push(format!("commit {tree} {}", parents[0]));
        let commit = if self.hex_trees {
            format!("c{}", tree.get(1..).unwrap_or_default())
        } else {
            format!("commit{tree}")
        };
        let content = self.trees.get(tree).cloned().unwrap_or_default();
        self.trees.insert(commit.clone(), content);
        Ok(commit)
    }
    fn changes_merge(&mut self, pr: u64) -> R<bool> {
        Ok(self.changes_merge == Some(pr))
    }
    fn retarget_children(&mut self, pr: u64, base: &str) -> R<()> {
        self.calls.push(format!("retarget {pr} {base}"));
        let Some((head, true)) = self.head_branches.get(&pr) else {
            return Ok(());
        };
        for branch in self.bases.values_mut() {
            if branch == head {
                *branch = base.into();
            }
        }
        Ok(())
    }
    fn main_tree(&mut self, base: &str) -> R<String> {
        self.calls.push(format!("tree {base}"));
        if self.hex_trees && base == sha(CHECKED) {
            if let Some(tree) = &self.checked_tree {
                return Ok(tree.clone());
            }
            if !self.trees.contains_key(base) {
                return Err("unknown commit".into());
            }
        }
        Ok(if self.colliding_main_tree {
            let suffix = if base == "main" || base == sha(200) {
                "1"
            } else {
                "0"
            };
            format!("{}{suffix}", "0".repeat(39))
        } else if self.mismatch && !self.merges.is_empty() {
            "different".into()
        } else {
            self.tree_id(self.trees.get(base).unwrap_or(&self.main))
        })
    }
    fn checked_base(&mut self, commit: &str, members: usize) -> R<String> {
        self.calls.push(format!("checked base {commit} {members}"));
        Ok(self.checked_base.clone().unwrap_or_else(|| sha(100)))
    }
    fn batch_remainder(
        &mut self,
        _: u64,
        _: &str,
        base_tip: &str,
        batch: &BatchLog,
    ) -> R<Option<(bool, String, String)>> {
        self.calls
            .push(format!("remainder {base_tip} {}", batch.digest));
        if self.move_on_remainder {
            self.main.push(99);
        }
        Ok(self
            .remainder
            .map(|green| (green, "remainder.log".to_owned(), "rdigest".to_owned())))
    }
    fn train_trees(&mut self, records: &str) -> R<()> {
        self.records.push_str(records);
        Ok(())
    }
    fn gate(&mut self, _: u64, _: &str, base_tip: &str) -> R<(bool, String, String)> {
        self.calls
            .push(format!("gate {:?} {base_tip}", self.current));
        if self.machine_stop_on_gate == Some(self.count("gate ")) {
            return Err("machine failure after one retry (burst exit 77)".into());
        }
        if self.move_on_gate == Some(self.count("gate ")) {
            self.main.push(99);
        }
        let green = !(self.red_base.as_deref() == Some(base_tip)
            || self.red.is_some_and(|pr| self.current.contains(&pr))
            || self.interaction && self.current.contains(&1) && self.current.contains(&2)
            || self.repaired_prefix && self.current.contains(&3) && !self.current.contains(&4));
        let path = if let Some(log) = &self.held_log {
            let mut file = std::fs::File::create(log).map_err(|e| e.to_string())?;
            file.write_all(b"check-result: ok=4 failed=0 not_run=0 held=2\n")
                .map_err(|e| e.to_string())?;
            log.display().to_string()
        } else {
            "gate.log".into()
        };
        Ok((green, path, "digest".into()))
    }
    fn changed_paths(&mut self, base_tip: &str) -> R<String> {
        self.calls.push(format!("paths {base_tip}"));
        Ok(self.paths.clone())
    }
    fn gate_junit(&mut self) -> R<Option<String>> {
        self.junit_reads += 1;
        Ok(None)
    }
    fn heavy(&mut self, base: &str) -> R<(bool, String, String)> {
        self.calls.push(format!("heavy {base}"));
        match &self.heavy_error {
            Some(cause) => Err(cause.clone()),
            None => Ok((!self.heavy_red, "heavy.log".into(), "digest".into())),
        }
    }
    fn worktree_gc(&mut self) -> R<String> {
        self.gc_calls += 1;
        self.calls.push("worktree gc".to_owned());
        match &self.gc_error {
            Some(cause) => Err(cause.clone()),
            None => Ok("worktree gc: applied\n".to_owned()),
        }
    }

    fn gh(&mut self, line: &str, last: &str) -> R<()> {
        self.calls.push(format!("{line} {last}"));
        if let Some(pr) = line.strip_prefix("pr merge ") {
            let number = pr.split(' ').next().ok_or("missing PR")?;
            let number = number.parse::<u64>().map_err(|e| e.to_string())?;
            if self
                .refusals
                .front()
                .is_some_and(|(pr, _, _)| *pr == number)
            {
                let (_, error, moved) = self.refusals.pop_front().unwrap();
                if moved {
                    self.main.push(99);
                }
                if let Some(pr) = self.changed_build_on_refusal {
                    self.changed_build = Some(pr);
                }
                return Err(error);
            }
            if self.changed.contains(&number) {
                self.main.push(98);
            }
            self.main.push(number);
            self.merges.push(number);
            if self.move_after_merge {
                self.main.push(99);
            }
        }
        Ok(())
    }
}
fn run(stub: &mut Stub, prs: &[u64], merge: bool) -> (R<u8>, String) {
    run_approved(stub, prs, merge, &[])
}
fn run_approved(stub: &mut Stub, prs: &[u64], merge: bool, approved: &[u64]) -> (R<u8>, String) {
    let prs = prs
        .iter()
        .map(|&pr| (pr, format!("subject {pr}")))
        .collect::<Vec<_>>();
    let mut out = Vec::new();
    let code = run_train(&prs, merge, false, approved, stub, &mut out);
    (code, String::from_utf8(out).unwrap())
}
fn run_heavy(stub: &mut Stub, prs: &[u64], merge: bool) -> (R<u8>, String) {
    let prs = prs
        .iter()
        .map(|&pr| (pr, format!("subject {pr}")))
        .collect::<Vec<_>>();
    let mut out = Vec::new();
    let code = run_train(&prs, merge, true, &[], stub, &mut out);
    (code, String::from_utf8(out).unwrap())
}

#[test]
fn machine_stop_after_partial_merge_finalizes_once() {
    for heavy_red in [false, true] {
        let mut stub = Stub {
            red: Some(2),
            // Split twice, merge #1, then lose the gate for #2 before visiting #3 or #4.
            machine_stop_on_gate: Some(4),
            heavy_red,
            ..Stub::default()
        };
        let (result, out) = run_heavy(&mut stub, &[1, 2, 3, 4], true);
        assert_eq!(
            result.unwrap_err(),
            "machine failure after one retry (burst exit 77)"
        );
        assert_eq!(stub.merged(), [1]);
        assert_eq!(stub.count("gate "), 4);
        assert_eq!(stub.count("heavy "), 1);
        assert_eq!(stub.gc_calls, 1);
        let [status, gate, heavy, gc] = stub.calls.last_chunk::<4>().unwrap();
        assert!(status.contains(&format!("statuses/{}", sha(2))));
        assert!(status.contains("state=pending"));
        assert!(gate.starts_with("gate [1, 2] "));
        assert_eq!(heavy, "heavy main");
        assert_eq!(gc, "worktree gc");
        assert!(!out.contains("red #"), "{out}");
    }
}

#[test]
fn heavy_runs_once_after_the_last_merge_and_before_worktree_gc() {
    let mut stub = Stub::default();
    let (code, out) = run_heavy(&mut stub, &[1, 2], true);
    assert_eq!(code, Ok(0), "{out}");
    assert_eq!(stub.count("heavy "), 1, "{:?}", stub.calls);
    assert_eq!(stub.merged(), vec![1, 2]);
    let last_merge = stub
        .calls
        .iter()
        .rposition(|c| c.starts_with("pr merge "))
        .expect("a merge");
    let heavy = stub.calls.iter().position(|c| c == "heavy main");
    let gc = stub.calls.iter().position(|c| c == "worktree gc");
    assert!(
        heavy.is_some_and(|h| last_merge < h && gc.is_some_and(|g| h < g)),
        "{:?}",
        stub.calls
    );
    assert!(out.contains("heavy: ok (log heavy.log)"), "{out}");
}

#[test]
fn a_red_heavy_run_or_one_that_cannot_start_exits_3_and_keeps_the_merges() {
    let mut red = Stub {
        heavy_red: true,
        ..Stub::default()
    };
    let (code, out) = run_heavy(&mut red, &[1, 2], true);
    assert_eq!(code, Ok(3), "{out}");
    assert!(out.contains("heavy: red (log heavy.log)"), "{out}");
    assert_eq!(red.merged(), vec![1, 2]);
    assert_eq!(red.gc_calls, 1, "the collection still runs: {out}");

    let mut broken = Stub {
        heavy_error: Some("no gate worktree".into()),
        ..Stub::default()
    };
    let (code, out) = run_heavy(&mut broken, &[1], true);
    assert_eq!(code, Ok(3), "{out}");
    assert!(out.contains("heavy: not run (no gate worktree)"), "{out}");
    assert_eq!(broken.merged(), vec![1]);
}

#[test]
fn heavy_is_skipped_when_nothing_merged() {
    for mut stub in [
        Stub {
            conflict: Some(1),
            ..Stub::default()
        },
        Stub {
            red: Some(1),
            ..Stub::default()
        },
    ] {
        let (code, out) = run_heavy(&mut stub, &[1], true);
        assert_eq!(code, Ok(1), "{out}");
        assert_eq!(stub.count("heavy "), 0, "{:?}", stub.calls);
        assert!(out.contains("heavy: skipped (nothing merged)"), "{out}");
    }
    // A gate-only run never merges, so it never runs the heavy tier.
    let mut gate_only = Stub::default();
    let (code, out) = run_heavy(&mut gate_only, &[1], false);
    assert_eq!(code, Ok(0), "{out}");
    assert_eq!(gate_only.count("heavy "), 0, "{:?}", gate_only.calls);
}

#[test]
fn heavy_runs_after_a_partial_merge_that_stopped_on_a_moved_base() {
    // The pair is red on its first base and each PR is green alone: #1 merges, then the base
    // moves before #2 merges.
    let trained = |heavy_red: bool| {
        let mut stub = Stub {
            red_base: Some(sha(50)),
            heavy_red,
            tips: [sha(50), sha(100), sha(101), sha(200)].into(),
            move_on_gate: Some(3),
            ..Stub::default()
        };
        let (code, out) = run_heavy(&mut stub, &[1, 2], true);
        assert!(out.contains("base moved"), "{out}");
        assert_eq!(stub.merged(), vec![1], "{out}");
        assert_eq!(stub.count("heavy "), 1, "{:?}", stub.calls);
        code
    };
    assert_eq!(trained(false), Ok(1), "incomplete train, green heavy");
    assert_eq!(trained(true), Ok(3), "a red heavy wins over incomplete");
}

#[test]
fn worktree_gc_runs_once_after_a_landed_merge() {
    let mut stub = Stub::default();
    let (code, out) = run(&mut stub, &[1, 2], true);
    assert_eq!(code, Ok(0), "{out}");
    assert_eq!(stub.gc_calls, 1, "one collection per train: {out}");
    // The collection is after the last merge, never inside the loop.
    let at = |needle: &str| stub.calls.iter().position(|c| c == needle);
    let last_merge = stub
        .calls
        .iter()
        .rposition(|c| c.starts_with("pr merge "))
        .expect("a merge");
    let gc = at("worktree gc").expect("a gc call");
    assert!(last_merge < gc, "{:?}", stub.calls);
    assert!(out.contains("worktree gc: applied"), "{out}");
}

#[test]
fn worktree_gc_is_skipped_without_merge_or_when_nothing_landed() {
    let mut gate_only = Stub::default();
    assert_eq!(run(&mut gate_only, &[1], false).0, Ok(0));
    assert_eq!(
        gate_only.gc_calls, 0,
        "gate-only runs never touch worktrees"
    );

    let mut nothing = Stub {
        conflict: Some(1),
        ..Stub::default()
    };
    assert_eq!(run(&mut nothing, &[1], true).0, Ok(1));
    assert_eq!(nothing.gc_calls, 0, "a red train never touches worktrees");
}

#[test]
fn a_gc_error_is_a_warning_and_keeps_the_exit_code() {
    let mut stub = Stub {
        gc_error: Some("git worktree remove refused".to_owned()),
        ..Stub::default()
    };
    let (code, out) = run(&mut stub, &[1], true);
    assert_eq!(code, Ok(0), "a gc failure never changes the merge result");
    assert_eq!(stub.gc_calls, 1);
    assert!(
        out.contains("warn: worktree gc failed: git worktree remove refused"),
        "{out}"
    );
    assert!(stub.merged() == vec![1], "the merge still landed");
}

#[test]
fn three_clean_prs_gate_once_and_merge_in_order() {
    let mut stub = Stub::default();
    let (code, out) = run(&mut stub, &[1, 2, 3], true);
    assert_eq!(code, Ok(0), "{out}");
    assert_eq!(stub.merged(), [1, 2, 3]);
    assert_eq!(stub.count("gate "), 1);
    assert_eq!(stub.count("commit "), 4);
    assert!(stub.calls.iter().any(|c| c.starts_with("gate [1, 2, 3]")));
    for pr in [1, 2, 3] {
        let status = stub
            .calls
            .iter()
            .position(|c| {
                c.contains(&format!("statuses/{}", sha(pr))) && c.contains("state=success")
            })
            .unwrap();
        assert!(stub.calls[status].contains("state=success"));
        assert!(stub.calls[status].contains("description=train:"));
        assert!(stub.calls[status].contains("log:sha256:digest"));
        let merge = stub
            .calls
            .iter()
            .position(|c| c.starts_with(&format!("pr merge {pr} ")))
            .unwrap();
        assert!(status < merge);
        assert!(stub.calls[merge].ends_with(&format!(
            "--match-head-commit {} --subject subject {pr}",
            sha(pr)
        )));
    }
    assert!(out.contains("tree[1, 2, 3]"));
}
#[test]
fn each_later_squash_rechecks_the_remaining_builds_on_the_fetched_tip() {
    let mut stub = Stub::default();
    let (code, out) = run(&mut stub, &[1, 2, 3], true);
    assert_eq!(code, Ok(0), "{out}");
    assert_eq!(stub.merged(), [1, 2, 3]);
    assert_eq!(stub.count("gate "), 1);
    assert_eq!(stub.count("build "), 6);
    for (pr, tip, remaining) in [(2, sha(101), vec![2, 3]), (3, sha(102), vec![3])] {
        let previous_merge = stub
            .calls
            .iter()
            .position(|c| c.starts_with(&format!("pr merge {} ", pr - 1)))
            .unwrap();
        let next_merge = stub
            .calls
            .iter()
            .position(|c| c.starts_with(&format!("pr merge {pr} ")))
            .unwrap();
        let between = &stub.calls[previous_merge + 1..next_merge];
        assert!(between.contains(&format!("tree {tip}")), "{between:?}");
        assert!(
            between.contains(&format!("build {pr} {tip}")),
            "{between:?}"
        );
        let builds: Vec<_> = between
            .iter()
            .filter(|c| c.starts_with("build "))
            .map(|c| c.split_whitespace().nth(1).unwrap().parse::<u64>().unwrap())
            .collect();
        assert_eq!(builds, remaining);
    }
}

#[test]
fn a_changed_build_between_squashes_stops_before_the_next_merge() {
    let mut stub = Stub {
        changed_build_after_merge: Some(3),
        ..Stub::default()
    };
    let (code, out) = run(&mut stub, &[1, 2, 3], true);
    assert_eq!(stub.merged(), [1], "{out}");
    assert_eq!(code, Ok(1), "{out}");
    assert_eq!(stub.count("gate "), 2);
    assert!(out.contains("base moved; rebuilding"), "{out}");
    // Regating replaces only the unmerged entries' earlier success statuses.
    for (pr, count) in [(1, 1), (2, 2), (3, 2)] {
        let statuses: Vec<_> = stub
            .calls
            .iter()
            .filter(|c| c.contains(&format!("statuses/{}", sha(pr))) && c.contains("state=success"))
            .collect();
        assert_eq!(statuses.len(), count);
        if pr != 1 {
            assert!(
                statuses
                    .last()
                    .unwrap()
                    .contains("description=train:tree[1, 2, 9,basetree:tree[1]")
            );
        }
    }
}

#[test]
fn a_refused_merge_is_not_retried_when_a_later_build_changed() {
    let mut stub = Stub {
        refusals: VecDeque::from([(2, "Base branch was modified".into(), false)]),
        changed_build_on_refusal: Some(3),
        ..Stub::default()
    };
    let (code, out) = run(&mut stub, &[1, 2, 3], true);
    assert_eq!(stub.count("pr merge 2 "), 1, "{out}");
    assert_eq!(stub.merged(), [1]);
    assert_eq!(code, Ok(1), "{out}");
    assert_eq!(stub.count("gate "), 2);
    assert!(out.contains("base moved; rebuilding"), "{out}");
    assert!(!out.contains("retrying once"), "{out}");
}

#[test]
fn conflict_drops_one_and_merges_the_remaining_train() {
    let mut stub = Stub {
        conflict: Some(2),
        ..Stub::default()
    };
    let (code, out) = run(&mut stub, &[1, 2, 3], true);
    assert_eq!(code, Ok(1));
    assert!(out.contains("#2") && out.contains("conflict.rs"), "{out}");
    assert_eq!(stub.merged(), [1, 3]);
    assert_eq!(stub.count("gate "), 1);
    let dropped: Vec<_> = stub
        .calls
        .iter()
        .filter(|c| c.contains(&format!("statuses/{}", sha(2))))
        .collect();
    assert!(
        dropped.iter().all(|c| !c.contains("state=success")),
        "{dropped:?}"
    );
    assert!(
        dropped.last().unwrap().contains("state=failure"),
        "{dropped:?}"
    );
}
#[test]
fn middle_red_splits_then_gates_the_suffix_as_singletons() {
    let mut stub = Stub {
        red: Some(2),
        ..Stub::default()
    };
    let (code, out) = run(&mut stub, &[1, 2, 3, 4], true);
    assert_eq!(code, Ok(1), "{out}");
    assert_eq!(stub.merged(), [1, 3, 4], "{out}");
    let last = stub
        .calls
        .iter()
        .rev()
        .find(|c| c.contains(&format!("statuses/{}", sha(2))))
        .unwrap();
    assert!(last.contains("state=failure"));
    assert_eq!(stub.count("gate "), 6);
    assert!(out.contains("red #2"), "{out}");
}
#[test]
fn red_first_then_independent_greens_merge_on_live_main() {
    let mut stub = Stub {
        red: Some(1),
        ..Stub::default()
    };
    let (code, out) = run(&mut stub, &[1, 2, 3], true);
    assert_eq!(stub.merged(), [2, 3], "{out}");
    assert_eq!(code, Ok(1), "{out}");
    assert!(out.contains("red #1"), "{out}");
    let gates: Vec<_> = stub.calls_matching("gate ").collect();
    assert_eq!(
        gates,
        [
            &format!("gate [1, 2, 3] {}", sha(100)),
            &format!("gate [1] {}", sha(100)),
            &format!("gate [2] {}", sha(100)),
            &format!("gate [2, 3] {}", sha(101)),
        ]
    );
    let first_squash = stub
        .calls
        .iter()
        .position(|c| c.starts_with("pr merge 2 "))
        .unwrap();
    let second_build = stub
        .calls
        .iter()
        .position(|c| c == &format!("build 3 {}", sha(101)))
        .unwrap();
    let fetched = format!("fetch {}", sha(101));
    assert_eq!(
        stub.calls[first_squash + 1..second_build]
            .iter()
            .filter(|c| *c == &fetched)
            .count(),
        2,
        "check the landed tree, then fetch the next singleton's base"
    );
    assert_eq!(stub.main, [2, 3]);
}

#[test]
fn post_red_group_green_cannot_land_a_red_prefix() {
    let mut stub = Stub {
        repaired_prefix: true,
        ..Stub::default()
    };
    // X + A fails. Adding B repairs it, so the full group gate cannot justify squashing A.
    stub.current = vec![2, 3];
    assert!(!stub.gate(3, &sha(3), &sha(101)).unwrap().0);
    stub.current.push(4);
    assert!(stub.gate(3, &sha(3), &sha(101)).unwrap().0);

    stub.calls.clear();
    stub.red = Some(1);
    let (code, out) = run(&mut stub, &[1, 2, 3, 4], true);
    assert!(stub.merges.contains(&4), "{out}");
    assert_eq!(stub.main, [2, 4], "{out}");
    assert_eq!(stub.merged(), [2, 4], "{out}");
    assert_eq!(code, Ok(1));
    assert!(out.contains("red #3"), "{out}");
    assert!(stub.calls.contains(&format!("gate [2, 3] {}", sha(101))));
    assert!(stub.calls.contains(&format!("gate [2, 4] {}", sha(101))));

    let mut gate_only = Stub {
        red: Some(1),
        repaired_prefix: true,
        ..Stub::default()
    };
    assert_eq!(run(&mut gate_only, &[1, 2, 3, 4], false).0, Ok(1));
    assert!(
        gate_only
            .calls
            .iter()
            .any(|c| c == "gate [2, 3, 4] committree[2]")
    );
    assert_eq!(gate_only.merged(), Vec::<u64>::new());
}

#[test]
fn red_stack_descendants_are_held_without_retargeting() {
    for changes_merge in [None, Some(2)] {
        let bases = [(2, "red-head".to_owned()), (3, "child-head".to_owned())];
        let mut stub = Stub {
            red: Some(1),
            bases: bases.clone().into(),
            head_branches: [
                (1, ("red-head".to_owned(), true)),
                (2, ("child-head".to_owned(), true)),
            ]
            .into(),
            changes_merge,
            ..Stub::default()
        };
        let (code, out) = run(&mut stub, &[1, 2, 3, 4], true);
        assert_eq!(code, Ok(1), "{out}");
        for child in [2, 3] {
            if changes_merge == Some(child) {
                assert!(out.contains(&format!("dropped #{child}:")), "{out}");
            } else {
                assert!(
                    out.contains(&format!("held #{child}: stacked on red #1")),
                    "{out}"
                );
            }
        }
        let isolated = stub
            .calls
            .iter()
            .position(|c| c == &format!("gate [1] {}", sha(100)))
            .unwrap();
        let suffix = &stub.calls[isolated + 1..];
        assert!(
            !suffix
                .iter()
                .any(|c| c.starts_with("build 2 ") || c.starts_with("build 3 "))
        );
        assert_eq!(
            suffix
                .iter()
                .filter(|c| c.starts_with("gate "))
                .collect::<Vec<_>>(),
            [&format!("gate [4] {}", sha(100))]
        );
        assert!(!stub.calls.iter().any(|c| c.starts_with("pr edit ")
            || c.starts_with("retarget 2 ")
            || c.starts_with("retarget 3 ")));
        assert_eq!(stub.bases, bases.into());
        assert_eq!(stub.merged(), [4], "{out}");
        assert_eq!(stub.count("head branch "), 4);
    }

    // The red fork uses the same head name as #1. The Host only returns #1's upstream identity.
    let mut fork = Stub {
        red: Some(2),
        bases: [(3, "shared-head".to_owned())].into(),
        head_branches: [
            (1, ("shared-head".to_owned(), true)),
            (2, ("shared-head".to_owned(), false)),
        ]
        .into(),
        ..Stub::default()
    };
    let (code, out) = run(&mut fork, &[1, 2, 3], true);
    assert_eq!(code, Ok(1), "{out}");
    assert_eq!(fork.merged(), [1, 3], "{out}");
    assert!(!out.contains("held #"), "{out}");

    // A PR targeting the destination starts a new stack even if an earlier PR has that head.
    let mut destination = Stub {
        red: Some(2),
        bases: [(2, "green-head".to_owned())].into(),
        head_branches: [
            (1, ("green-head".to_owned(), true)),
            (2, ("main".to_owned(), true)),
        ]
        .into(),
        ..Stub::default()
    };
    let (code, out) = run(&mut destination, &[1, 2, 3], true);
    assert_eq!(code, Ok(1), "{out}");
    assert_eq!(destination.merged(), [1, 3], "{out}");
    assert!(!out.contains("held #"), "{out}");
}

#[test]
fn post_red_main_move_regates_once_and_stops() {
    let mut stub = Stub {
        red: Some(1),
        tips: [sha(100), sha(100), sha(100), sha(200)].into(),
        colliding_main_tree: true,
        ..Stub::default()
    };
    assert_post_red_move_stops(&mut stub, "gate [2]");
}

#[test]
fn post_red_equal_tree_changed_prefix_stops() {
    let mut stub = Stub {
        red: Some(1),
        tips: [sha(100), sha(100), sha(100), sha(200)].into(),
        changed_build_on_base: Some((2, sha(200))),
        ..Stub::default()
    };
    assert_post_red_move_stops(&mut stub, "gate [98, 2]");
}

fn assert_post_red_move_stops(stub: &mut Stub, rebuilt: &str) {
    let (code, out) = run(stub, &[1, 2, 3], true);
    assert_eq!(code, Ok(1), "{out}");
    assert!(out.contains("base moved; rebuilding"), "{out}");
    let gates: Vec<_> = stub.calls_matching("gate ").collect();
    assert_eq!(
        gates,
        [
            &format!("gate [1, 2, 3] {}", sha(100)),
            &format!("gate [1] {}", sha(100)),
            &format!("gate [2] {}", sha(100)),
            &format!("{rebuilt} {}", sha(200)),
        ]
    );
    let isolated = stub.calls.iter().position(|c| c == gates[1]).unwrap();
    assert!(
        !stub.calls[isolated + 1..]
            .iter()
            .any(|c| c.starts_with("build 3 "))
    );
    assert_eq!(stub.count("pr merge "), 0, "{out}");
    assert_eq!(stub.count("retarget "), 0, "{out}");
}

#[test]
fn partial_red_train_keeps_heavy_and_cleanup_outcomes() {
    for (heavy_red, heavy_error, expected, heavy_line) in [
        (false, None, 1, "heavy: ok (log heavy.log)"),
        (true, None, 3, "heavy: red (log heavy.log)"),
        (
            false,
            Some("unavailable"),
            3,
            "heavy: not run (unavailable)",
        ),
    ] {
        let mut stub = Stub {
            red: Some(1),
            heavy_red,
            heavy_error: heavy_error.map(str::to_owned),
            ..Stub::default()
        };
        let (code, out) = run_heavy(&mut stub, &[1, 2], true);
        assert_eq!(stub.merged(), [2], "{out}");
        assert_eq!(code, Ok(expected), "{out}");
        assert!(out.contains("red #1"), "{out}");
        assert!(out.contains("merged #2"), "{out}");
        assert!(out.contains(heavy_line), "{out}");
        assert_eq!(stub.count("heavy "), 1);
        assert_eq!(stub.gc_calls, 1);
        let squash = stub
            .calls
            .iter()
            .position(|c| c.starts_with("pr merge 2 "))
            .unwrap();
        let heavy = stub.calls.iter().position(|c| c == "heavy main").unwrap();
        let gc = stub.calls.iter().position(|c| c == "worktree gc").unwrap();
        assert!(squash < heavy && heavy < gc, "{:?}", stub.calls);
    }
}

#[test]
fn green_halves_are_regated_on_the_new_base() {
    let mut stub = Stub {
        interaction: true,
        ..Stub::default()
    };
    let (code, _) = run(&mut stub, &[1, 2], true);
    assert_eq!(code, Ok(1));
    assert_eq!(stub.merged(), [1]);
    assert!(
        stub.calls
            .iter()
            .any(|c| c == &format!("gate [1, 2] {}", sha(101)))
    );
}
#[test]
fn gate_only_red_pair_with_interaction_is_not_green() {
    let mut stub = Stub {
        interaction: true,
        ..Stub::default()
    };
    assert_eq!(run(&mut stub, &[1, 2], false).0, Ok(1));
    let statuses: Vec<_> = stub
        .calls
        .iter()
        .filter(|c| c.contains(&format!("statuses/{}", sha(2))))
        .collect();
    assert!(statuses.iter().any(|c| c.contains("state=failure")));
    assert!(!statuses.iter().any(|c| c.contains("state=success")));
    assert!(stub.calls.iter().any(|c| c == "gate [1, 2] committree[1]"));
    assert_eq!(stub.merged(), Vec::<u64>::new());
}
#[test]
fn moved_base_red_rebuild_revokes_success() {
    let mut stub = Stub {
        tips: [sha(100), sha(200)].into(),
        move_on_gate: Some(1),
        red_base: Some(sha(200)),
        ..Stub::default()
    };
    assert_eq!(run(&mut stub, &[1, 2, 3], true).0, Ok(1));
    for pr in [1, 2, 3] {
        let statuses: Vec<_> = stub
            .calls
            .iter()
            .filter(|c| c.contains(&format!("statuses/{}", sha(pr))))
            .collect();
        assert!(statuses.last().unwrap().contains("state=failure"));
        assert_eq!(
            statuses
                .iter()
                .filter(|c| c.contains("state=pending"))
                .count(),
            2
        );
    }
    for (index, _) in stub
        .calls
        .iter()
        .enumerate()
        .filter(|(_, c)| c.starts_with("gate "))
    {
        assert!(
            stub.calls[index - 3..index]
                .iter()
                .all(|c| c.contains("state=pending"))
        );
    }
    assert_eq!(stub.merged(), Vec::<u64>::new());
}
#[test]
fn base_moving_between_merges_stops_before_the_next_merge() {
    let mut stub = Stub {
        move_after_merge: true,
        ..Stub::default()
    };
    assert_eq!(run(&mut stub, &[1, 2, 3], true).0, Ok(1));
    assert_eq!(stub.merged(), [1]);
}
#[test]
fn moved_base_rebuilds_once_and_stops_even_if_it_settles() {
    let mut stub = Stub {
        tips: [sha(100), sha(200), sha(200)].into(),
        move_on_gate: Some(1),
        ..Stub::default()
    };
    let (code, out) = run(&mut stub, &[1, 2, 3], true);
    assert_eq!(code, Ok(1));
    assert_eq!(stub.count("gate "), 2);
    assert_eq!(stub.merged(), Vec::<u64>::new());
    assert!(
        stub.calls
            .iter()
            .any(|c| c == &format!("gate [99, 1, 2, 3] {}", sha(200)))
    );
    assert!(out.contains("base moved"), "{out}");
}
#[test]
fn equal_base_tree_with_a_changed_remaining_build_rebuilds_without_merging() {
    // The first entry still matches; the second must also be checked before any merge.
    for changed in [1, 2] {
        let mut stub = Stub {
            tips: [sha(100), sha(200), sha(200)].into(),
            changed_build: Some(changed),
            ..Stub::default()
        };
        let (code, out) = run(&mut stub, &[1, 2], true);
        assert_eq!(code, Ok(1), "{out}");
        assert!(stub.merged().is_empty(), "{out}");
        assert_eq!(stub.count("gate "), 2);
        assert!(out.contains("base moved; rebuilding"), "{out}");
    }
}

#[test]
fn review_equal_tree_move_merges_two_independent_prs() {
    let mut stub = Stub {
        tips: [sha(100), sha(200), sha(200)].into(),
        ..Stub::default()
    };
    let (code, out) = run(&mut stub, &[1, 2], true);
    assert_eq!(stub.merged(), [1, 2], "{out}");
    assert_eq!(code, Ok(0), "{out}");
    assert_eq!(stub.count("gate "), 1);
    assert!(!out.contains("base moved"), "{out}");
}

#[test]
fn moved_base_tree_with_the_same_twelve_character_prefix_rebuilds() {
    let mut stub = Stub {
        tips: [sha(100), sha(200), sha(200)].into(),
        colliding_main_tree: true,
        ..Stub::default()
    };
    let (code, out) = run(&mut stub, &[1], true);
    assert_eq!(code, Ok(1), "{out}");
    assert!(stub.merged().is_empty(), "{out}");
    assert_eq!(stub.count("gate "), 2);
    assert!(out.contains("base moved; rebuilding"), "{out}");
}

#[test]
fn children_are_retargeted_immediately_before_their_parent_merges() {
    let mut stub = Stub::default();
    assert_eq!(run(&mut stub, &[1, 2, 3], true).0, Ok(0));
    for pr in [1, 2] {
        let merge = stub
            .calls
            .iter()
            .position(|c| c.starts_with(&format!("pr merge {pr} ")))
            .unwrap();
        assert_eq!(stub.calls[merge - 1], format!("retarget {pr} main"));
    }
    assert_eq!(stub.merged(), [1, 2, 3]);
}
#[test]
fn self_change_is_dropped_and_different_bases_are_setup_errors() {
    let mut stub = Stub {
        changes_merge: Some(2),
        ..Stub::default()
    };
    let (code, out) = run(&mut stub, &[1, 2, 3], true);
    assert_eq!(code, Ok(1));
    assert_eq!(stub.merged(), [1, 3]);
    assert!(out.contains("#2") && out.contains("merge.rs"), "{out}");
    assert!(out.contains("--owner-approved 2"), "{out}");
    let mut stub = Stub {
        bases: [(2, "other".into())].into(),
        ..Stub::default()
    };
    assert_eq!(
        run(&mut stub, &[1, 2], true).0.unwrap_err(),
        "train PRs have different bases"
    );
    assert_eq!(stub.count("gate "), 0);
}
#[test]
fn tree_mismatch_is_failure_and_gate_only_does_not_merge() {
    let mut stub = Stub {
        mismatch: true,
        ..Stub::default()
    };
    let (code, out) = run(&mut stub, &[1], true);
    assert_eq!(code, Ok(1));
    assert!(
        out.contains("different") && out.contains("tree[1]"),
        "{out}"
    );
    let mut stub = Stub::default();
    assert_eq!(run(&mut stub, &[1, 2], false).0, Ok(0));
    assert_eq!(stub.count("gate "), 1);
    assert_eq!(stub.merged(), Vec::<u64>::new());
}
#[test]
fn owner_approved_pr_changing_merge_rs_is_gated_and_merged() {
    let mut stub = Stub {
        changes_merge: Some(2),
        ..Stub::default()
    };
    let (code, out) = run_approved(&mut stub, &[1, 2, 3], true, &[2]);
    assert_eq!(code, Ok(0), "{out}");
    assert_eq!(stub.merged(), [1, 2, 3]);
    assert!(
        out.contains(
            "owner-approved #2: changes merge.rs or merge_train.rs; gated and merged by the train"
        ),
        "{out}"
    );
    assert!(!out.contains("dropped"), "{out}");
    // Approval names one PR: another that changes merge.rs is still dropped.
    let mut stub = Stub {
        changes_merge: Some(3),
        ..Stub::default()
    };
    let (code, _) = run_approved(&mut stub, &[1, 2, 3], true, &[2]);
    assert_eq!(code, Ok(1));
    assert_eq!(stub.merged(), [1, 2]);
}

#[test]
fn train_parser_matches_subjects_by_number_and_refuses_bad_lines() {
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            drop(std::fs::remove_file(&self.0));
        }
    }
    let path = std::env::temp_dir().join(format!("merge-subjects-{}", std::process::id()));
    let _cleanup = Cleanup(path.clone());
    let parse = |args: &[&str]| parse_args(&args.iter().map(|s| (*s).into()).collect::<Vec<_>>());
    let file = path.to_str().unwrap();
    let write = |text: &str| {
        std::fs::File::create(&path)
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
    };
    write("one (#1)\ntwo (#2)\n");
    assert_eq!(
        parse(&["--train", "1", "2", "--subjects", file, "--merge"]),
        Ok(Args::Train(
            vec![(1, "one (#1)".into()), (2, "two (#2)".into())],
            true,
            vec![],
            false,
            file.into()
        ))
    );
    // A file in another order from --train pairs each PR with its own subject.
    write("two (#2)\nthree (#30)\none (#1)\n");
    assert_eq!(
        parse(&["--train", "1", "30", "2", "--subjects", file]),
        Ok(Args::Train(
            vec![
                (1, "one (#1)".into()),
                (30, "three (#30)".into()),
                (2, "two (#2)".into())
            ],
            false,
            vec![],
            false,
            file.into()
        ))
    );
    write("one (#1)\ntwo (#2)\n");
    assert_eq!(
        parse(&[
            "--train",
            "1",
            "2",
            "--owner-approved",
            "2",
            "--subjects",
            file,
            "--merge"
        ]),
        Ok(Args::Train(
            vec![(1, "one (#1)".into()), (2, "two (#2)".into())],
            true,
            vec![2],
            false,
            file.into()
        ))
    );
    assert_eq!(
        parse(&[
            "--train",
            "1",
            "2",
            "--subjects",
            file,
            "--merge",
            "--heavy"
        ]),
        Ok(Args::Train(
            vec![(1, "one (#1)".into()), (2, "two (#2)".into())],
            true,
            vec![],
            true,
            file.into()
        ))
    );
    assert_eq!(
        parse(&[
            "--train",
            "1",
            "2",
            "--heavy",
            "--subjects",
            file,
            "--merge"
        ]),
        Ok(Args::Train(
            vec![(1, "one (#1)".into()), (2, "two (#2)".into())],
            true,
            vec![],
            true,
            file.into()
        ))
    );
    let error = parse(&[
        "--train",
        "1",
        "2",
        "--owner-approved",
        "1,3",
        "--subjects",
        file,
    ])
    .unwrap_err();
    assert!(error.contains("#3 is not in the train"), "{error}");
    // --heavy without --merge is a usage error, before any host call.
    let error = parse(&["--train", "1", "2", "--subjects", file, "--heavy"]).unwrap_err();
    assert!(error.contains("--heavy needs --merge"), "{error}");
    let twice = [
        "--train",
        "1",
        "2",
        "--heavy",
        "--subjects",
        file,
        "--merge",
        "--heavy",
    ];
    assert!(parse(&twice).is_err(), "--heavy given twice");
    for args in [
        vec!["--train", "1", "2", "--subjects", file, "--owner-approved"],
        vec![
            "--train",
            "1",
            "2",
            "--owner-approved",
            "1,1",
            "--subjects",
            file,
        ],
        vec![
            "--train",
            "1",
            "2",
            "--owner-approved",
            "x",
            "--subjects",
            file,
        ],
        vec![
            "--train",
            "1",
            "2",
            "--owner-approved",
            "1",
            "--owner-approved",
            "2",
            "--subjects",
            file,
        ],
    ] {
        assert!(parse(&args).is_err(), "{args:?}");
    }
    for args in [
        vec!["--train", "--subjects", file],
        vec!["--train", "1", "1", "--subjects", file],
        vec!["--train", "0", "2", "--subjects", file],
        vec!["--train", "+1", "2", "--subjects", file],
        vec!["--train", "18446744073709551616", "2", "--subjects", file],
        vec!["--train", "1", "--subjects", file],
        vec!["--train", "1", "2"],
        vec!["--train", "1", "2", "--subjects", file, "--unknown"],
    ] {
        assert!(parse(&args).is_err(), "{args:?}");
    }
    let cases = [
        ("", "no line for #1"),
        ("one (#1)\n", "no line for #2"),
        ("one (#1)\n\n", "line 2 is empty"),
        ("one (#1)\n  \n", "line 2 is empty"),
        ("one (#1)\ntwo\n", "line 2 does not end in (#<pr>)"),
        ("one (#1)\ntwo (#x)\n", "line 2 does not end in (#<pr>)"),
        (
            "one (#1)\ntwo (#2) tail\n",
            "line 2 does not end in (#<pr>)",
        ),
        (
            "one (#1)\ntwo (#3)\n",
            "line 2 names #3, which is not in the train",
        ),
        ("one (#1)\ntwo (#1)\n", "line 2 repeats #1"),
        ("one (#1)\ntwo (#2)\nthree (#2)\n", "line 3 repeats #2"),
        (
            "one (#1)\ntwo (#99999999999999999999999)\n",
            "line 2 names #99999999999999999999999, which is not in the train",
        ),
        ("one (#1)\ntwo (#02)\n", "line 2 does not end in (#<pr>)"),
        ("one (#1)\ntwo (#0)\n", "line 2 does not end in (#<pr>)"),
    ];
    for (text, message) in cases {
        write(text);
        let error = parse(&["--train", "1", "2", "--subjects", file]).unwrap_err();
        assert!(error.contains(message), "{text:?}: {error}");
    }
}

#[test]
fn binary_train_gates_a_squash_chain_and_retargets_children_before_deletion() {
    binary_train(str::to_owned);
}

#[test]
fn binary_train_equal_tree_move_merges_without_regating() {
    binary_train(|script| {
        let script = sub(
            script,
            "echo 'check-result: ok=1 failed=0 not_run=0'",
            "git -C \"$TRAIN_ROOT\" commit --allow-empty -qm equal-tree\necho 'check-result: ok=1 failed=0 not_run=0'",
        );
        let script = sub(
            &script,
            "rev-list --count main)\" = 4",
            "rev-list --count main)\" = 5",
        );
        recorded_build_checks(&script, 9)
    });
}

#[test]
fn binary_train_equal_tree_move_merges_independent_prs_without_regating() {
    binary_train(|script| {
        let script = sub(
            script,
            "git checkout -qb \"branch$n\"",
            "git checkout -qb \"branch$n\" main",
        );
        let script = sub(
            &script,
            "if [ \"$n\" = 1 ]; then echo main; else echo \"branch$((n-1))\"; fi",
            "echo main",
        );
        let script = sub(
            &script,
            "git checkout -q main",
            "git checkout -qb equal-tree main\ngit commit --allow-empty -qm equal-tree\ngit checkout -q main",
        );
        let script = sub(
            &script,
            "echo 'check-result: ok=1 failed=0 not_run=0'",
            "git -C \"$TRAIN_ROOT\" merge -q --ff-only equal-tree\necho 'check-result: ok=1 failed=0 not_run=0'",
        );
        let script = sub(
            &script,
            "rev-list --count main)\" = 4",
            "rev-list --count main)\" = 5",
        );
        recorded_build_checks(&script, 9)
    });
}

#[test]
fn binary_single_equal_tree_move_merges_without_regating() {
    binary_train(|script| {
        let script = sub(
            script,
            "\"$XTASK_BIN\" merge --train 1 2 3 --subjects \"$case_dir/subjects\" --merge",
            "\"$XTASK_BIN\" merge 1 --merge --subject 'first (#1)'",
        );
        let script = sub(
            &script,
            "rev-list --count \"$6\"..HEAD)\" = 3",
            "rev-list --count \"$6\"..HEAD)\" = 2",
        );
        let script = sub(
            &script,
            "test -z \"$(git rev-list --min-parents=2 \"$6\"..HEAD)\"",
            ":",
        );
        let script = sub(&script, "for n in 1 2 3; do test", "for n in 1; do test");
        let script = sub(
            &script,
            "state=success' \"$TRAIN_RECORD\")\" = 3",
            "state=success' \"$TRAIN_RECORD\")\" = 1",
        );
        let script = sub(
            &script,
            "rev-list --count main)\" = 4",
            "rev-list --count main)\" = 3",
        );
        let script = sub(
            &script,
            "echo 'check-result: ok=1 failed=0 not_run=0'",
            "git -C \"$TRAIN_ROOT\" commit --allow-empty -qm equal-tree\necho 'check-result: ok=1 failed=0 not_run=0'",
        );
        recorded_build_checks(&script, 2)
    });
}

#[test]
fn binary_train_different_tree_rebuilds_once_without_merging() {
    binary_train(|script| {
        let script = sub(
            script,
            "echo 'check-result: ok=1 failed=0 not_run=0'",
            "if [ ! -f \"$TRAIN_ROOT/moved\" ]; then\n echo moved > \"$TRAIN_ROOT/moved\"\n git -C \"$TRAIN_ROOT\" add moved\n git -C \"$TRAIN_ROOT\" commit -qm moved\nfi\necho 'check-result: ok=1 failed=0 not_run=0'",
        );
        sub(
            &script,
            "--subjects \"$case_dir/subjects\" --merge",
            "--subjects \"$case_dir/subjects\" --merge && exit 2\ntest \"$?\" = 1\ntest \"$(grep -c '^gate ' \"$TRAIN_RECORD\")\" = 2\nif grep -q '^pr merge ' \"$TRAIN_RECORD\"; then exit 1; fi\nexit 0",
        )
    });
}

fn recorded_build_checks(script: &str, builds: usize) -> String {
    let script = with_git_stub(
        script,
        r#"
printf '%s\n' "$*" >> "$TRAIN_ROOT/../git-record"
exec "$TRAIN_GIT" "$@"
"#,
    );
    format!(
        r#"{script}
test "$(grep -c '^merge-tree --write-tree ' "$case_dir/git-record")" = {builds}
"#
    )
}

#[test]
fn binary_train_ancestor_revert_between_squashes_stops_after_the_first_merge() {
    binary_train(|script| {
        let script = sub(
            script,
            "git commit -qm base",
            "git commit -qm base
git checkout -qb side
echo inherited > inherited
git add inherited
git commit -qm side
git checkout -q main",
        );
        let script = sub(
            &script,
            "git commit -qm \"change$n\"",
            r#"git commit -qm "change$n"
    if [ "$n" = 3 ]; then git merge -q --no-ff side -m inherit; fi"#,
        );
        let script = sub(
            &script,
            "git branch -D \"branch$3\" >/dev/null ;;",
            r#"git branch -D "branch$3" >/dev/null
    if [ "$3" = 1 ]; then
        git merge -q --no-ff side -m landed-side
        git revert -m 1 --no-edit HEAD >/dev/null
    fi ;;"#,
        );
        let script = sub(
            &script,
            "test \"$(git rev-list --count \"$6\"..HEAD)\" = 3",
            "test \"$(git rev-list --count \"$6\"..HEAD)\" -ge 2",
        );
        sub(
            &script,
            "\"$XTASK_BIN\" merge --train 1 2 3 --subjects \"$case_dir/subjects\" --merge",
            r#"code=0
"$XTASK_BIN" merge --train 1 2 3 --subjects "$case_dir/subjects" --merge > "$case_dir/out" || code=$?
cat "$case_dir/out"
test "$(grep -c '^pr merge ' "$TRAIN_RECORD")" = 1
test "$code" = 1
test "$(grep -c '^gate ' "$TRAIN_RECORD")" = 2
grep -q 'base moved; rebuilding' "$case_dir/out"
test -f file1
test ! -e file2
test ! -e inherited
exit 0"#,
        )
    });
}

#[test]
fn binary_train_net_zero_commits_between_squashes_merge_everything() {
    binary_train(|script| {
        let script = sub(
            script,
            "git branch -D \"branch$3\" >/dev/null ;;",
            r#"git branch -D "branch$3" >/dev/null
    if [ "$3" = 1 ]; then
        echo unrelated > unrelated
        git add unrelated
        git commit -qm unrelated
        git revert --no-edit HEAD >/dev/null
    fi ;;"#,
        );
        let script = sub(
            &script,
            "rev-list --count main)\" = 4",
            "rev-list --count main)\" = 6",
        );
        let script = format!("{script}\ntest \"$(grep -c '^pr merge ' \"$TRAIN_RECORD\")\" = 3\n");
        recorded_build_checks(&script, 6)
    });
}

fn ancestor_revert_script(script: &str, single: bool) -> String {
    let script = sub(
        script,
        "git commit -qm base",
        "git commit -qm base\ngit checkout -qb parent\necho parent > inherited\ngit add inherited\ngit commit -qm parent",
    );
    let script = sub(
        &script,
        "test \"$(git rev-list --count \"$6\"..HEAD)\" = 3",
        ":",
    );
    let script = sub(
        &script,
        "test -z \"$(git rev-list --min-parents=2 \"$6\"..HEAD)\"",
        ":",
    );
    let script = sub(
        &script,
        "echo 'check-result: ok=1 failed=0 not_run=0'",
        r#"if [ "$(grep -c '^gate ' "$TRAIN_RECORD")" = 1 ]; then
    git -C "$TRAIN_ROOT" merge -q --ff-only parent
    git -C "$TRAIN_ROOT" revert --no-edit HEAD >/dev/null
fi
echo 'check-result: ok=1 failed=0 not_run=0'"#,
    );
    // The fake gh refuses to merge a PR whose branch is another PR's base; PR 1 merges alone here.
    let script = if single {
        sub(
            &script,
            "unset TESTSLOT",
            "unset TESTSLOT\necho main > \"$case_dir/base2\"",
        )
    } else {
        script
    };
    let command = if single {
        "merge 1 --merge --subject 'first (#1)'"
    } else {
        "merge --train 1 2 3 --subjects \"$case_dir/subjects\" --merge"
    };
    let assertions = if single {
        r#"test "$code" = 0
test "$(grep -c '^pr merge ' "$TRAIN_RECORD")" = 1
test ! -e "$TRAIN_ROOT/inherited"
test -f "$TRAIN_ROOT/file1""#
    } else {
        r#"test "$code" = 1
if grep -q '^pr merge ' "$TRAIN_RECORD"; then exit 1; fi
grep -q 'base moved' "$case_dir/out""#
    };
    sub(
        &script,
        "\"$XTASK_BIN\" merge --train 1 2 3 --subjects \"$case_dir/subjects\" --merge",
        &format!(
            r#"code=0
"$XTASK_BIN" {command} > "$case_dir/out" || code=$?
cat "$case_dir/out"
{assertions}
test "$(grep -c '^gate ' "$TRAIN_RECORD")" = 2
exit 0"#
        ),
    )
}

#[test]
fn binary_train_equal_tree_ancestor_revert_rebuilds_without_merging() {
    binary_train(|script| ancestor_revert_script(script, false));
}

#[test]
fn binary_single_equal_tree_ancestor_revert_merges_after_regating() {
    binary_train(|script| ancestor_revert_script(script, true));
}

#[test]
fn binary_red_split_records_a_header_for_each_gate() {
    binary_train(|script| {
        let script = sub(
            script,
            "test \"$(git rev-list --count \"$6\"..HEAD)\" = 3",
            ":",
        );
        let script = sub(
            &script,
            "echo 'check-result: ok=1 failed=0 not_run=0'",
            r#"if [ "$(grep -c '^gate ' "$TRAIN_RECORD")" = 1 ]; then
    echo 'check-result: ok=0 failed=1 not_run=0'
    exit 1
fi
echo 'check-result: ok=1 failed=0 not_run=0'"#,
        );
        sub(
            &script,
            "--subjects \"$case_dir/subjects\" --merge",
            r#"--subjects "$case_dir/subjects"
test "$(grep -c '^gate ' "$TRAIN_RECORD")" = 3
for n in 1 2 3; do
    header=$(grep "^gate $n: base=[0-9a-f]\{40\} tree=[0-9a-f]\{40\}$" "$case_dir/subjects.trees")
    test -n "$header"
    grep -Fxl "$header" "$TRAIN_ROOT"/target/xtask/merge/*.log >/dev/null
done
awk '/^gate / { gate=1; next } /^entry / { if (!gate) exit 1 }' "$case_dir/subjects.trees"
exit 0"#,
        )
    });
}

#[test]
fn binary_train_records_each_entry_tree_and_status_at_its_merge() {
    binary_train(|script| {
        let script = sub(
            script,
            "echo 'check-result: ok=1 failed=0 not_run=0'",
            "git rev-parse HEAD > \"$TRAIN_ROOT/../gated-commit\"\necho 'check-result: ok=1 failed=0 not_run=0'",
        );
        sub(
            &script,
            "git branch -D \"branch$3\" >/dev/null ;;",
            r#"git branch -D "branch$3" >/dev/null
    tree=$(git rev-parse 'HEAD^{tree}')
    base_tree=$(git rev-parse 'HEAD^1^{tree}')
    record="entry #$3: base_tree=$base_tree tree=$tree"
    grep -Fxq "$record" "$TRAIN_ROOT/../subjects.trees"
    grep -Fxl "$record" "$TRAIN_ROOT"/target/xtask/merge/*.log >/dev/null
    test "$(wc -l < "$TRAIN_ROOT/../subjects.trees" | tr -d ' ')" = 4
    printf 'first (#1)\nsecond (#2)\nthird (#3)\n' | cmp - "$TRAIN_ROOT/../subjects"
    gate=$(cat "$TRAIN_ROOT/../gated-commit")
    short_tree=$(git rev-parse "$gate^{tree}" | cut -c1-12)
    short_base=$(git rev-parse "$gate~3^{tree}" | cut -c1-12)
    sum=$(shasum -a 256 "$TRAIN_ROOT"/target/xtask/merge/*.log | cut -d ' ' -f 1)
    grep "statuses/$9 " "$TRAIN_RECORD" | grep 'state=success' | grep -Fq "description=train:$short_tree,basetree:$short_base,log:sha256:$sum" ;;
"#,
        )
    });
}

#[test]
#[expect(clippy::disallowed_methods, reason = "synchronous fixture setup")]
#[expect(
    clippy::literal_string_with_formatting_args,
    reason = "git revision syntax"
)]
fn gate_scope_depends_on_pinned_base_trees_not_commit_history() {
    use xtask::check::{Runner as _, SystemRunner};

    let dir = xtask::tempdir::TempDir::new().unwrap();
    let root = dir.path();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(root)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["config", "user.name", "test"]);
    git(&["config", "user.email", "test@localhost"]);
    std::fs::create_dir_all(root.join("crates/example/src")).unwrap();
    std::fs::write(
        root.join("crates/example/src/lib.rs"),
        "pub fn value() {}\n",
    )
    .unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "base"]);
    let base = git(&["rev-parse", "HEAD"]);
    git(&[
        "commit",
        "--allow-empty",
        "-qm",
        "same tree, different history",
    ]);
    let moved = git(&["rev-parse", "HEAD"]);
    assert_ne!(base, moved);
    assert_eq!(
        git(&["rev-parse", "HEAD^{tree}"]),
        git(&["rev-parse", "HEAD^1^{tree}"])
    );
    std::fs::write(
        root.join("crates/example/src/lib.rs"),
        "pub fn value() -> u8 { 1 }\n",
    )
    .unwrap();
    git(&["add", "."]);
    let tree = git(&["write-tree"]);
    let mut observations = Vec::new();
    for parent in [&base, &moved] {
        let commit = git(&["commit-tree", &tree, "-p", parent, "-m", "gate"]);
        git(&["reset", "--hard", &commit]);
        assert_eq!(git(&["merge-base", "HEAD", parent]), *parent);
        let mut runner = SystemRunner {
            root: root.to_owned(),
        };
        observations.push(runner.changed(parent).unwrap());
    }
    assert_eq!(observations[0], observations[1]);
    assert_eq!(
        observations[0],
        [std::path::PathBuf::from("crates/example/src/lib.rs")]
    );
}

#[test]
fn binary_train_merges_each_pr_under_its_own_subject_from_a_shuffled_file() {
    binary_train(|script| {
        let script = sub(
            script,
            "printf 'first (#1)\\nsecond (#2)\\nthird (#3)\\n'",
            "printf 'third (#3)\\nfirst (#1)\\nsecond (#2)\\n'",
        );
        sub(
            &script,
            "test \"$(git rev-list --count main)\" = 4\n",
            "test \"$(git rev-list --count main)\" = 4\n\
             test \"$(git log --format=%s -3 main | tr '\\n' '|')\" = 'third (#3)|second (#2)|first (#1)|'\n",
        )
    });
}

const TRAIN: &str = "--train 1 2 3 --subjects subjects";
const ONE: &str = "--train 1 --subjects subjects --merge";

/// Exercise the real driver against the binary fixture's local refs and scripted burst exits.
/// Speculative cases use one PR so process scheduling cannot reorder the script.
fn machine_run(args: &str, depth: u8, outcomes: &str, expected: i32) -> String {
    let fixture = binary_script();
    let (setup, _) = fixture.split_once(r#""$XTASK_BIN" merge"#).unwrap();
    let setup = sub(
        setup,
        "echo \"$n\" > \"file$n\"",
        "mkdir -p crates/kiln; echo \"$n\" > \"crates/kiln/file$n\"",
    );
    let setup = sub(
        &setup,
        "git add \"file$n\"",
        "git add \"crates/kiln/file$n\"",
    );
    let script = r#"
unset BURST_MACHINE_EXIT BURST_WARM_MAX FIXTURE_TRAIN_GATE
if [ '@ARGS@' = 1 ]; then export BURST_MACHINE_EXIT=1; fi
export FIXTURE_TRAIN_BURST="$case_dir/burst" FIXTURE_TRAIN_DEPTH=@DEPTH@
export CALLS="$case_dir/calls" OUTCOMES='@OUTCOMES@'
touch "$CALLS"
cat > "$FIXTURE_TRAIN_BURST" <<'SH'
#!/bin/sh
set -eu
printf 'burst-call %s %s %s %s %s %s %s %s\n' "${BURST_MACHINE_EXIT-unset}" "${BURST_WARM_MAX-unset}" \
    "$(git rev-parse HEAD)" "$(git rev-parse HEAD^{tree})" "$BURST_ARCH" "$PWD" "$CARGO_TARGET_DIR" "$*" >> "$CALLS"
set -- $OUTCOMES 0 0
shift $(($(wc -l < "$CALLS") - 1))
report="target/nextest/$BURST_COPYBACK_JUNIT/junit.xml"
test ! -e "$report" || exit 99
case "${1-0}" in
    77)
        mkdir -p "$(dirname "$report")"
        echo '<testsuite name="it"><testcase name="stale" classname="nimbus::it"><flakyFailure/></testcase></testsuite>' > "$report"
        echo 'check-result: ok=999 failed=0 not_run=0'
        exit 77 ;;
    bad) echo 'check-result: ok=1 failed=0'; exit 0 ;;
    held) echo 'check-result: ok=1 failed=0 not_run=0 held=1'; exit 0 ;;
esac
echo 'check-result: ok=1 failed=0 not_run=0'
exit "${1-0}"
SH
chmod +x "$FIXTURE_TRAIN_BURST"
head -n @COUNT@ "$case_dir/subjects" > subjects
rc=0
"$XTASK_BIN" merge @ARGS@ || rc=$?
cat "$CALLS" "$TRAIN_RECORD"
for log in "$(pwd -P)"/target/xtask/merge/*; do
    echo "evidence $log $(shasum -a 256 "$log" | cut -d ' ' -f 1)"
    cat "$log"
done
exit "$rc"
"#;
    let script = script
        .replace("@DEPTH@", &depth.to_string())
        .replace("@COUNT@", if args == ONE { "1" } else { "3" })
        .replace("@OUTCOMES@", outcomes)
        .replace("@ARGS@", args);
    let output = run_script(&format!("{setup}{script}"));
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.status.code(), Some(expected), "{text}");
    text
}

fn burst_calls(text: &str) -> Vec<&str> {
    text.lines()
        .filter(|line| line.starts_with("burst-call "))
        .collect()
}

#[test]
fn machine_exit_is_enabled_only_for_remote_trains() {
    let single = machine_run("1", 1, "77", 1);
    let calls = burst_calls(&single);
    assert_eq!(calls.len(), 1, "{single}");
    assert!(calls[0].starts_with("burst-call unset unset "));
    assert!(single.contains("state=failure"));
    for depth in [1, 2] {
        let train = machine_run(ONE, depth, "0", 0);
        let calls = burst_calls(&train);
        assert_eq!(calls.len(), 1, "{train}");
        assert!(calls[0].starts_with("burst-call 1 "));
        assert_eq!(calls[0].contains("xtask-merge-slot-"), depth == 2);
    }
}

#[test]
fn train_machine_failure_retries_identical_gate_once() {
    let text = machine_run(TRAIN, 1, "77 0", 0);
    let calls = burst_calls(&text);
    assert_eq!(calls.len(), 2, "{text}");
    let inputs = calls[0].strip_prefix("burst-call 1 unset ").unwrap();
    assert_eq!(calls[1].strip_prefix("burst-call 1 0 "), Some(inputs));
    assert!(inputs.contains(" x86_64 "));
    assert!(inputs.contains(" run -- cargo xtask check pr --train --base "));
    for pr in 1..=3 {
        for state in ["pending", "success"] {
            assert_eq!(
                text.matches(&format!("required: {state} on #{pr} "))
                    .count(),
                1,
                "{text}"
            );
        }
    }
    assert!(!text.contains("state=failure"));
}

#[test]
fn two_machine_failures_hold_the_train() {
    for (args, depth) in [
        (ONE, 1),
        ("--train 1 2 3 --subjects subjects --merge", 1),
        (ONE, 2),
    ] {
        let text = machine_run(args, depth, "77 77", 2);
        assert_eq!(burst_calls(&text).len(), 2, "{text}");
        assert!(text.contains("held #1: machine failure after one retry (burst exit 77)"));
        let logs: Vec<_> = text
            .lines()
            .filter_map(|line| line.strip_prefix("evidence ")?.split_whitespace().next())
            .collect();
        assert_eq!(logs.len(), 2, "{text}");
        let held = text
            .lines()
            .find(|line| line.starts_with("held #1:"))
            .unwrap();
        assert_eq!(logs[1], format!("{}.retry", logs[0]));
        assert!(
            held.ends_with(&format!("{} and {}", logs[0], logs[1])),
            "{held}"
        );
        assert!(text.contains("state=pending"));
        if depth == 1 {
            assert_eq!(
                text.matches("state=pending").count(),
                if args == ONE { 1 } else { 3 }
            );
        }
        for unexpected in [
            "state=success",
            "state=failure",
            "red #",
            "pr merge ",
            "gate: local",
            "flake:",
        ] {
            assert!(!text.contains(unexpected), "{text}");
        }
    }
}

#[test]
fn train_machine_retry_preserves_real_red() {
    for outcomes in ["1", "77 1", "77 bad", "77 held", "77 76"] {
        let text = machine_run(TRAIN, 1, outcomes, 0);
        assert_eq!(
            burst_calls(&text).len(),
            outcomes.split_whitespace().count() + 2,
            "{text}"
        );
        assert_eq!(text.matches("state=failure").count(), 3, "{text}");
        assert_eq!(text.matches("state=success").count(), 3, "{text}");
        assert!(!text.contains("gate: local"));
        if outcomes.ends_with("held") {
            assert!(text.contains("refused: held steps hide a code change"));
        }
    }
}

#[test]
fn machine_retry_refusal_keeps_exit_75_semantics() {
    for outcomes in ["75", "77 75"] {
        let text = machine_run(TRAIN, 1, outcomes, 0);
        assert_eq!(
            burst_calls(&text).len(),
            outcomes.split_whitespace().count()
        );
        assert!(text.contains("gate: local (burst exit 75)"), "{text}");
        assert!(text.lines().any(|line| {
            line.strip_suffix(".local")
                .is_some_and(|prefix| prefix.starts_with("train tree:"))
        }));
        assert_eq!(text.matches("state=success").count(), 3);
    }
    let fresh = machine_run(ONE, 2, "75 77 0", 0);
    assert_eq!(burst_calls(&fresh).len(), 3, "{fresh}");
    let spent = machine_run(ONE, 2, "77 75 77", 2);
    let calls = burst_calls(&spent);
    assert_eq!(calls.len(), 3, "{spent}");
    assert!(calls.iter().all(|call| call.starts_with("burst-call 1 ")));
    assert!(calls[1].contains("xtask-merge-slot-"));
    assert!(!calls[2].contains("xtask-merge-slot-"));
    assert_eq!(
        calls[1].split_whitespace().nth(3),
        calls[2].split_whitespace().nth(3)
    );
    assert!(spent.contains("held #1: machine failure"));
    assert!(!spent.contains("state=failure") && !spent.contains("state=success"));
}

#[test]
fn machine_retry_is_announced() {
    let text = machine_run(ONE, 1, "77 0", 0);
    assert!(
        text.contains("PR #1 remote gate machine failure (burst exit 77), starting one retry"),
        "{text}"
    );
}

#[test]
fn machine_retry_isolates_gate_evidence() {
    let text = machine_run(TRAIN, 1, "77 0", 0);
    assert!(text.contains("ok=999"));
    assert!(!text.contains("flake:"), "{text}");
    let retry = text
        .lines()
        .find(|line| line.starts_with("evidence ") && line.contains(".log.retry "))
        .unwrap();
    let digest = retry.split_whitespace().last().unwrap();
    assert_eq!(
        text.matches(&format!("log:sha256:{digest}")).count(),
        3,
        "{text}"
    );
    let (_, second) = text.split_once(retry).unwrap();
    assert!(second.contains("first log: "));
    assert!(!second.contains("ok=999"));
}

fn binary_train(transform: impl FnOnce(&str) -> String) {
    let output = run_script(&transform(&binary_script()));
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn binary_script() -> String {
    let script = r#"
set -eu
case_dir=$(mktemp -d "$TMPDIR/xtask-train-XXXXXX")
trap 'rm -rf "$case_dir"' EXIT
export TRAIN_ROOT="$case_dir/root" TRAIN_RECORD="$case_dir/record"
mkdir -p "$TRAIN_ROOT" "$case_dir/bin" "$case_dir/work"
cd "$TRAIN_ROOT"
git init -q -b main
git config user.name test
git config user.email test@localhost
echo base > base.txt
touch rust-toolchain.toml
git add base.txt rust-toolchain.toml
git commit -qm base
for n in 1 2 3; do
    git checkout -qb "branch$n"
    echo "$n" > "file$n"
    git add "file$n"
    git commit -qm "change$n"
    git update-ref "refs/pull/$n/head" HEAD
    if [ "$n" = 1 ]; then echo main; else echo "branch$((n-1))"; fi > "$case_dir/base$n"
done
git checkout -q main
printf 'first (#1)\nsecond (#2)\nthird (#3)\n' > "$case_dir/subjects"
cat > "$case_dir/bin/gh" <<'SH'
#!/bin/sh
set -eu
printf '%s\n' "$*" >> "$TRAIN_RECORD"
case "$1 $2" in
'repo view') echo owner/repo ;;
'pr view')
    case "$*" in
    *headRefName*) echo "branch$3" ;;
    *) printf '%s\t%s\n' "$(git -C "$TRAIN_ROOT" rev-parse "refs/pull/$3/head")" "$(cat "$TRAIN_ROOT/../base$3")" ;;
    esac ;;
'api repos/owner/repo/pulls/'*) n=${2#repos/owner/repo/pulls/}; echo "file${n%%/*}" ;;
'api --paginate')
    for arg in "$@"; do branch=${arg#base=}; done
    for n in 1 2 3; do
        if [ "$(cat "$TRAIN_ROOT/../base$n")" = "$branch" ]; then echo "$n"; fi
    done ;;
'pr edit') echo "$7" > "$TRAIN_ROOT/../base$3" ;;
'pr merge')
    test "$(cat "$TRAIN_ROOT/../base$3")" = main
    for n in 1 2 3; do test "$(cat "$TRAIN_ROOT/../base$n")" != "branch$3"; done
    cd "$TRAIN_ROOT"
    git merge --squash "$9" >/dev/null
    git commit -qm "${11}"
    git branch -D "branch$3" >/dev/null ;;
'api repos/owner/repo/statuses/'*) : ;;
*) echo "unexpected gh: $*" >&2; exit 2 ;;
esac
SH
cat > "$case_dir/bin/cargo" <<'SH'
#!/bin/sh
set -eu
test "$1 $2 $3 $4 $5" = 'xtask check pr --train --base'
test "$(git rev-list --count "$6"..HEAD)" = 3
test -z "$(git rev-list --min-parents=2 "$6"..HEAD)"
printf 'gate %s %s\n' "$PWD" "$CARGO_TARGET_DIR" >> "$TRAIN_RECORD"
echo 'check-result: ok=1 failed=0 not_run=0'
SH
chmod +x "$case_dir/bin/gh" "$case_dir/bin/cargo"
export PATH="$case_dir/bin:/usr/bin:/bin"
export CARGO_HOME="$case_dir/cargo-home" FIXTURE_MERGE_DIR="$case_dir/work"
export GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0="url.$TRAIN_ROOT.insteadOf" GIT_CONFIG_VALUE_0=https://github.com/owner/repo.git
unset TESTSLOT
"$XTASK_BIN" merge --train 1 2 3 --subjects "$case_dir/subjects" --merge
test "$(grep -c '^gate ' "$TRAIN_RECORD")" = 1
test "$(grep -c 'context=required -f state=success' "$TRAIN_RECORD")" = 3
test "$(git rev-list --count main)" = 4
# The driver's fixed gate worktree and its lock file stay for the next gate; nothing else is left (#2711).
test "$(ls -A "$case_dir/work" | grep -cvx 'xtask-gate-[0-9a-f]\{16\}\(\.lock\)\{0,1\}')" = 0
test "$(ls -A "$case_dir/work" | grep -c .)" = 2
test "$(find target/xtask/merge -type f | wc -l | tr -d ' ')" = 1
"#;
    script.to_owned()
}

#[test]
fn binary_train_cleans_gate_residue_but_preserves_target() {
    binary_train(|script| {
        script
            .replace(
                "test \"$(git rev-list --count \"$6\"..HEAD)\" = 3",
                "test \"$(git rev-list --count \"$6\"..HEAD)\" -ge 1",
            )
            .replace(
                "grep -c '^gate ' \"$TRAIN_RECORD\")\" = 1",
                "grep -c '^gate ' \"$TRAIN_RECORD\")\" = 3",
            )
            .replace(
                "echo 'check-result: ok=1 failed=0 not_run=0'",
                r#"
if [ "$(grep -c '^gate ' "$TRAIN_RECORD")" = 1 ]; then
    echo ignored > .gitignore
    touch ignored stale
    mkdir nested
    git -C nested init -q
    mkdir -p "$CARGO_TARGET_DIR/debug" "$CARGO_TARGET_DIR/nextest/pr"
    touch "$CARGO_TARGET_DIR/debug/keep" "$CARGO_TARGET_DIR/nextest/pr/junit.xml"
    echo 'check-result: ok=0 failed=1 not_run=0'
    exit 1
fi
for residue in .gitignore ignored stale nested; do
    if [ -e "$residue" ]; then echo "stale gate residue: $residue"; exit 1; fi
done
test -f "$CARGO_TARGET_DIR/debug/keep"
if [ -e "$CARGO_TARGET_DIR/nextest" ]; then echo "stale gate output: target/nextest"; exit 1; fi
echo 'check-result: ok=1 failed=0 not_run=0'
"#,
            )
            .replace("wc -l | tr -d ' ')\" = 1", "wc -l | tr -d ' ')\" = 3")
    });
}

#[test]
fn binary_gate_only_stacked_train_never_retargets() {
    binary_train(|script| {
        script
        .replace("--subjects \"$case_dir/subjects\" --merge", "--subjects \"$case_dir/subjects\"")
        .replace("test \"$(git rev-list --count main)\" = 4", "test \"$(git rev-list --count main)\" = 1\nif grep '^pr edit ' \"$TRAIN_RECORD\"; then exit 1; fi")
    });
}

#[test]
fn dropped_and_red_prs_never_retarget_children() {
    for (changes_merge, red) in [(Some(2), None), (None, Some(2))] {
        let mut stub = Stub {
            red,
            changes_merge,
            ..Stub::default()
        };
        assert_eq!(run(&mut stub, &[1, 2, 3], true).0, Ok(1));
        assert!(!stub.calls.iter().any(|c| c.starts_with("retarget 2 ")));
        assert_eq!(stub.count("retarget 3 "), 1);
    }
}

#[test]
fn binary_dropped_parent_preserves_destination_without_preparation_edits() {
    let fake = "if [ \"${n%%/*}\" = 1 ]; then echo crates/xtask/src/merge.rs; else echo \"file${n%%/*}\"; fi ;;";
    binary_train(|script| dropped_parent(script, fake));
}

/// The train script where PR 1 touches the merge command and is dropped; `fake` is the files reply.
fn dropped_parent(script: &str, fake: &str) -> String {
    let script = sub(script, "echo \"file${n%%/*}\" ;;", fake);
    let script = sub(
        &script,
        "'pr edit') echo",
        "'pr edit') grep -q '^gate ' \"$TRAIN_RECORD\"; echo",
    );
    let script = sub(
        &script,
        "test \"$(git rev-list --count \"$6\"..HEAD)\" = 3",
        "test \"$(git rev-list --count \"$6\"..HEAD)\" = 2",
    );
    let script = sub(
        &script,
        "\"$XTASK_BIN\" merge --train",
        "code=0\n\"$XTASK_BIN\" merge --train",
    );
    let script = sub(
        &script,
        "--subjects \"$case_dir/subjects\" --merge",
        "--subjects \"$case_dir/subjects\" --merge || code=$?\ntest \"$code\" = 1",
    );
    let script = sub(
        &script,
        "state=success' \"$TRAIN_RECORD\")\" = 3",
        "state=success' \"$TRAIN_RECORD\")\" = 2",
    );
    sub(
        &script,
        "test \"$(git rev-list --count main)\" = 4",
        "test \"$(git rev-list --count main)\" = 3\nif grep '^pr merge 1 ' \"$TRAIN_RECORD\"; then exit 1; fi",
    )
}

#[test]
fn merge_refusal_retries_once_only_on_unchanged_tree() {
    let transient = "Base branch was modified";
    for (pr, reasons, moved, code, merged, attempts) in [
        (1, vec![transient], false, 0, vec![1, 2], 3),
        (2, vec![transient], false, 0, vec![1, 2], 3),
        (2, vec![transient, transient], false, 2, vec![1], 3),
        (2, vec!["Head branch was modified"], false, 2, vec![1], 2),
        (2, vec![transient], true, 1, vec![1], 2),
        (1, vec![transient], true, 1, vec![], 1),
    ] {
        let mut stub = Stub {
            refusals: reasons
                .into_iter()
                .map(|reason| (pr, reason.into(), moved))
                .collect(),
            ..Stub::default()
        };
        let (result, out) = run(&mut stub, &[1, 2], true);
        assert_eq!(result.unwrap_or(2), code, "pr={pr} moved={moved}: {out}");
        assert_eq!(stub.merged(), merged);
        assert_eq!(stub.count("pr merge "), attempts);
        let calls: Vec<_> = stub
            .calls
            .iter()
            .enumerate()
            .filter(|(_, c)| c.starts_with(&format!("pr merge {pr} ")))
            .collect();
        if calls.len() == 2 {
            assert!(
                stub.calls[calls[0].0 + 1..calls[1].0]
                    .contains(&format!("tree {}", sha(100 + pr - 1)))
            );
            assert_eq!(
                calls[0].1, calls[1].1,
                "retry must preserve head and subject"
            );
        }
    }
}

#[test]
fn binary_train_retries_base_modified_refusal() {
    binary_train(|script| {
        script.replace(
            "'pr merge')",
            r#"'pr merge')
    if [ "$(grep -c '^pr merge ' "$TRAIN_RECORD")" = 1 ]; then
        echo 'Base branch was modified' >&2
        exit 1
    fi
"#,
        )
    });
}

fn with_git_stub(script: &str, body: &str) -> String {
    script.replace(
        "export PATH=",
        &format!(
            r#"
export TRAIN_GIT=$(command -v git)
cat > "$case_dir/bin/git" <<'SH'
#!/bin/sh
set -eu
{body}
SH
chmod +x "$case_dir/bin/git"
export PATH="#
        ),
    )
}

#[test]
fn binary_main_tree_ignores_concurrent_fetch_head() {
    binary_train(|script| {
        let script = with_git_stub(
            script,
            r#"
"$TRAIN_GIT" "$@"
if [ "$1" = fetch ]; then
    "$TRAIN_GIT" fetch -q "$TRAIN_ROOT" refs/pull/1/head
fi
"#,
        );
        format!("{script}\ntest -z \"$(git for-each-ref refs/xtask/)\"\n")
    });
}

#[test]
fn binary_fork_branch_collision_does_not_retarget_upstream_children() {
    binary_train(|script| {
        let script = script
            .replace("*headRefName*) echo \"branch$3\" ;;", r#"*headRefName*)
        if [ "$3" = 1 ] && echo "$*" | grep -q isCrossRepository; then :; else echo "branch$3"; fi ;;
"#)
            .replace("for n in 1 2 3; do\n        if", "if [ \"$branch\" = branch1 ]; then echo 99; fi\n    for n in 1 2 3; do\n        if")
            .replace("unset TESTSLOT", "unset TESTSLOT\necho main > \"$case_dir/base2\"");
        format!("{script}\nif grep '^pr edit 99 ' \"$TRAIN_RECORD\"; then exit 1; fi\n")
    });
}

#[test]
fn binary_train_checks_out_each_prefix_once() {
    binary_train(|script| {
        let script = with_git_stub(
            script,
            r#"
printf '%s\n' "$*" >> "$TRAIN_ROOT/../git-record"
exec "$TRAIN_GIT" "$@"
"#,
        );
        format!(
            "{script}\ntest \"$(grep -c '^reset --hard ' \"$case_dir/git-record\")\" = 4\ntest \"$(grep -c '^merge-tree --write-tree ' \"$case_dir/git-record\")\" = 6\ngrep 'worktree add ' \"$case_dir/git-record\" | grep -q -- '--no-checkout'\n"
        )
    });
}

#[test]
fn held_steps_with_a_code_diff_are_refused_through_the_train_host() -> R<()> {
    let dir = std::env::temp_dir().join(format!("xtask-train-held-{}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let log = dir.join("gate.log");
    let mut stub = Stub {
        paths: "crates/harbor/src/lib.rs".into(),
        held_log: Some(log.clone()),
        ..Stub::default()
    };
    let (code, out) = run(&mut stub, &[1, 2], true);
    assert_eq!(code, Ok(1), "{out}");
    assert_eq!(stub.merged(), Vec::<u64>::new());
    assert_eq!(
        stub.count("gate "),
        3,
        "combined gate and both singleton gates"
    );
    assert!(stub.calls.contains(&format!("paths {}", sha(100))));
    assert_eq!(
        stub.calls
            .iter()
            .filter(|c| c.contains("state=failure"))
            .count(),
        4
    );
    assert!(!stub.calls.iter().any(|c| c.contains("state=success")));
    let text = std::fs::read_to_string(log).map_err(|e| e.to_string())?;
    assert!(
        text.contains("refused: held steps hide a code change"),
        "{text}"
    );
    std::fs::remove_dir_all(dir).map_err(|e| e.to_string())
}

/// `script.replace`, failing when `from` is absent so a drifted script cannot pass vacuously.
fn sub(script: &str, from: &str, to: &str) -> String {
    assert!(script.contains(from), "script no longer contains {from:?}");
    script.replace(from, to)
}

/// Moves the fake PR files under `dir/` and makes the fake `cargo` log a held step.
fn held_train(dir: &str, script: &str) -> String {
    let script = sub(
        script,
        "echo \"$n\" > \"file$n\"",
        &format!("mkdir -p {dir}; echo \"$n\" > \"{dir}/file$n\""),
    );
    let script = sub(
        &script,
        "git add \"file$n\"",
        &format!("git add \"{dir}/file$n\""),
    );
    let script = sub(
        &script,
        "echo 'check-result: ok=1 failed=0 not_run=0'",
        "echo 'check-result: ok=1 failed=0 not_run=0 held=2'",
    );
    sub(
        &script,
        "echo \"file${n%%/*}\" ;;",
        &format!("echo \"{dir}/file${{n%%/*}}\" ;;"),
    )
}

fn run_script(script: &str) -> std::process::Output {
    std::process::Command::new("sh")
        .args(["-c", script])
        .env("XTASK_BIN", env!("CARGO_BIN_EXE_xtask"))
        .env("TMPDIR", std::env::temp_dir())
        .output()
        .unwrap()
}

/// Runs a held train whose merge must be refused: exit 1, failure status, nothing merged.
fn assert_held_refusal(script: &str) {
    let script = sub(
        script,
        "test \"$(grep -c '^gate ' \"$TRAIN_RECORD\")\" = 1",
        "test \"$(grep -c '^gate ' \"$TRAIN_RECORD\")\" -ge 1",
    );
    let script = sub(
        &script,
        "\"$XTASK_BIN\" merge --train",
        "code=0\n\"$XTASK_BIN\" merge --train",
    );
    let script = sub(
        &script,
        "--subjects \"$case_dir/subjects\" --merge",
        "--subjects \"$case_dir/subjects\" --merge || code=$?\ntest \"$code\" = 1\ngrep -q 'state=failure' \"$TRAIN_RECORD\"\n! grep -q '^pr merge ' \"$TRAIN_RECORD\"\n! grep -q 'state=success' \"$TRAIN_RECORD\"\nexit 0\n",
    );
    let output = run_script(&script);
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn binary_train_refuses_held_steps_hiding_a_code_change() {
    // The real SystemHost::changed_paths feeds the refusal: mutating it to an empty list merges.
    assert_held_refusal(&held_train("crates/x", &binary_script()));
}

#[test]
fn binary_train_sees_code_moved_into_docs_as_a_code_change() {
    // PR 1 renames crates/x/m to docs/m; without --no-renames only docs/m is listed.
    let script = held_train("docs", &binary_script());
    let script = sub(
        &script,
        "git add base.txt rust-toolchain.toml",
        "mkdir -p crates/x docs\nseq 1 50 > crates/x/m\ngit add base.txt rust-toolchain.toml crates/x/m",
    );
    let script = sub(
        &script,
        "git add \"docs/file$n\"",
        "git add \"docs/file$n\"\n    if [ \"$n\" = 1 ]; then git mv crates/x/m docs/m; fi",
    );
    assert_held_refusal(&script);
}

#[test]
fn binary_train_merges_held_steps_with_a_docs_only_change() {
    binary_train(|script| held_train("docs", script));
}

#[test]
fn binary_train_refuses_a_pr_at_the_files_api_limit() {
    binary_train(|script| {
        let script = sub(
            script,
            "echo \"file${n%%/*}\" ;;",
            "if [ \"${n%%/*}\" = 1 ]; then seq 1 3000; else echo \"file${n%%/*}\"; fi ;;",
        );
        let script = sub(
            &script,
            "\"$XTASK_BIN\" merge --train",
            "code=0\n\"$XTASK_BIN\" merge --train 2>\"$case_dir/err\"",
        );
        sub(
            &script,
            "--merge\ntest",
            "--merge || code=$?\ntest \"$code\" = 2\ngrep -q 'files API limit' \"$case_dir/err\"\n! grep -q '^pr merge ' \"$TRAIN_RECORD\"\nexit 0\ntest",
        )
    });
}

#[test]
fn binary_train_drops_a_pr_that_renames_the_merge_command_away() {
    // Like the dropped-parent test, but PR 1 renames merge.rs away: the files API reports the
    // old name only when the jq filter asks for previous_filename, as the real API does.
    binary_train(|script| {
        let fake = "if [ \"${n%%/*}\" = 1 ]; then echo crates/xtask/src/merge_old.rs; case \"$*\" in *previous_filename*) echo crates/xtask/src/merge.rs ;; esac; else echo \"file${n%%/*}\"; fi ;;";
        dropped_parent(script, fake)
    });
}

#[test]
fn file_lists_below_the_api_limit_decide_whether_the_merge_command_changed() {
    use xtask::merge::{FILES_API_LIMIT, touches_merge};
    assert_eq!(touches_merge(1, "a\ncrates/xtask/src/merge.rs\n"), Ok(true));
    assert_eq!(touches_merge(1, "a\nb\n"), Ok(false));
    // A rename away lists the old name too (previous_filename).
    assert_eq!(
        touches_merge(
            1,
            "crates/xtask/src/merge_old.rs\ncrates/xtask/src/merge.rs\n"
        ),
        Ok(true)
    );
    let full = "x\n".repeat(FILES_API_LIMIT);
    assert!(
        touches_merge(1, &full)
            .unwrap_err()
            .contains("files API limit")
    );
    let under = "x\n".repeat(FILES_API_LIMIT - 1);
    assert_eq!(touches_merge(1, &under), Ok(false));
}

// #6063: the train lands the tree the batch check passed, with no second gate.

/// The commit the queue checked in these tests: main `sha(100)` plus #1, #2 and #3.
const CHECKED: u64 = 900;

/// A 40-hex tree id naming the PR numbers a tree holds, in order.
fn hex_tree(content: &[u64]) -> String {
    use std::fmt::Write as _;
    let mut id = String::from("ee");
    for n in content {
        let _infallible = write!(id, "{n:02x}");
    }
    format!("{id:0<40}")
}

fn hex_sha256(bytes: &[u8]) -> String {
    use sha2::{Digest as _, Sha256};
    use std::fmt::Write as _;
    let mut hex = String::with_capacity(64);
    for byte in Sha256::digest(bytes) {
        let _infallible = write!(hex, "{byte:02x}");
    }
    hex
}

/// The batch plan rows the green fixture's log names.
const ROWS: [(&str, &str); 3] = [("run", "fmt"), ("skip", "mutants"), ("run", "test")];

/// A `check batch` log: the plan line, its step lines and `greens` `batch-green:` records.
fn batch_log(head: &str, base: &str, rows: &[(&str, &str)], greens: usize) -> String {
    let steps: String = rows
        .iter()
        .flat_map(|&(state, label)| ["batch-step: ", state, " ", label, "\n"])
        .collect();
    let plan = hex_sha256(steps.as_bytes());
    let fields = format!("head={head} base={base} plan={plan} steps={}", rows.len());
    let green = format!("batch-green: {fields}\n").repeat(greens);
    format!("scope: all\nbase: {base} (--base)\nbatch-plan: {fields}\n{steps}{green}")
}

/// The queue's export of the green check of #1, #2 and #3 on `sha(100)`.
fn result_json(log: &str) -> serde_json::Value {
    let members: Vec<serde_json::Value> = [1_u64, 2, 3]
        .iter()
        .map(|&n| serde_json::json!({"number": n, "head": sha(n)}))
        .collect();
    serde_json::json!({
        "sha": sha(CHECKED),
        "base": sha(100),
        "verdict": "green",
        "rc": 0,
        "log": log,
        "members": members,
    })
}

fn write_file(path: &std::path::Path, text: &str) {
    let mut file = std::fs::File::create(path).unwrap();
    file.write_all(text.as_bytes()).unwrap();
}

/// A batch result export and its log in a scratch directory.
struct Batch {
    _dir: xtask::tempdir::TempDir,
    input: BatchInput,
    log: String,
    digest: String,
}
impl Batch {
    fn new(log: &str, result: impl FnOnce(&str) -> serde_json::Value) -> Self {
        let dir = xtask::tempdir::TempDir::new().unwrap();
        let log_path = dir.path().join("batch.log");
        write_file(&log_path, log);
        let log_name = log_path.display().to_string();
        let result_path = dir.path().join("result.json");
        write_file(&result_path, &result(&log_name).to_string());
        Self {
            input: BatchInput {
                result: result_path.display().to_string(),
                tree: hex_tree(&[1, 2, 3]),
            },
            log: log_name,
            digest: hex_sha256(log.as_bytes()),
            _dir: dir,
        }
    }
    fn green() -> Self {
        // The batch diff can start before the main commit the queue built on.
        Self::new(&batch_log(&sha(CHECKED), &sha(80), &ROWS, 1), result_json)
    }
}

fn run_batch(queue: &mut Stub, batch: &Batch, prs: &[u64]) -> (R<u8>, String) {
    let prs: Vec<(u64, String)> = prs
        .iter()
        .map(|&pr| (pr, format!("subject {pr}")))
        .collect();
    let mut out = Vec::new();
    let code = run_batch_train_with_env(&prs, false, &[], &batch.input, queue, &mut out, &|_| None);
    (code, String::from_utf8(out).unwrap())
}

/// The group fell back to one ordinary gate, saying why, and landed after it.
fn assert_regated(queue: &Stub, code: &R<u8>, out: &str, why: &str) {
    let reasons: Vec<_> = out
        .lines()
        .filter_map(|line| line.strip_prefix("batch result not used: "))
        .collect();
    assert!(
        matches!(reasons.as_slice(), [reason] if reason.contains(why)),
        "{why}: {out}"
    );
    assert_eq!(queue.count("gate "), 1, "{why}: {:?}", queue.calls);
    assert_eq!(queue.count("remainder "), 0, "{why}: {:?}", queue.calls);
    assert_eq!(*code, Ok(0), "{why}: {out}");
}

/// C1: the queue-checked tree on the checked main lands in order with no train gate: the entry
/// records, `pending` and `success` statuses and the `train tree:` line stay, the status names
/// the batch log's digest, and no train report is read. The binary run then lands a queue-built
/// batch with no `check pr --train` and the same `.trees` entries.
#[test]
fn a_matching_green_batch_lands_without_a_train_gate() {
    let batch = Batch::green();
    let mut queue = Stub::checked();
    let (code, out) = run_batch(&mut queue, &batch, &[1, 2, 3]);
    assert_eq!(code, Ok(0), "{out}");
    assert_eq!(queue.merges, [1, 2, 3], "{out}");
    assert_eq!(queue.count("gate "), 0, "{:?}", queue.calls);
    assert_eq!(queue.count("remainder "), 1, "{:?}", queue.calls);
    assert_eq!(queue.junit_reads, 0, "{:?}", queue.calls);
    assert!(!out.contains("batch result not used"), "{out}");
    assert!(out.contains("batch remainder: none"), "{out}");
    let (t1, t12, t123) = (hex_tree(&[1]), hex_tree(&[1, 2]), hex_tree(&[1, 2, 3]));
    assert!(
        out.contains(&format!(
            "train tree: {t123}, base: {}, log: {}",
            sha(100),
            batch.log
        )),
        "{out}"
    );
    let records = format!(
        "gate 1: base={} tree={t123}\nentry #1: base_tree={} tree={t1}\nentry #2: base_tree={t1} tree={t12}\nentry #3: base_tree={t12} tree={t123}\n",
        sha(100),
        hex_tree(&[]),
    );
    assert_eq!(queue.records, records);
    let note = format!(
        "description=train:{:.12},basetree:{:.12},log:sha256:{}",
        t123,
        hex_tree(&[]),
        batch.digest
    );
    for pr in [1, 2, 3] {
        let status = |state: &str| {
            let state = format!("state={state}");
            let head = format!("statuses/{}", sha(pr));
            queue.position(|c| c.contains(&head) && c.contains(&state))
        };
        let (pending, success) = (status("pending").unwrap(), status("success").unwrap());
        let merge = queue
            .position(|c| c.starts_with(&format!("pr merge {pr} ")))
            .unwrap();
        assert!(pending < success && success < merge, "{:?}", queue.calls);
        assert!(
            queue.calls[success].contains(&note),
            "{}",
            queue.calls[success]
        );
    }
    binary_train(batch_binary_script);
}

/// The binary fixture with a queue-style batch: one-parent commits of each member on main, a
/// green log, the result export, and a fake `cargo` whose remainder worker has no step to run.
fn batch_binary_script(script: &str) -> String {
    let script = sub(
        script,
        "git checkout -qb \"branch$n\"",
        "git checkout -qb \"branch$n\" main",
    );
    let script = sub(
        &script,
        "if [ \"$n\" = 1 ]; then echo main; else echo \"branch$((n-1))\"; fi",
        "echo main",
    );
    let script = sub(
        &script,
        r#"test "$1 $2 $3 $4 $5" = 'xtask check pr --train --base'"#,
        r#"if [ "$2 $3" = 'merge --batch-remainder' ]; then
    printf 'remainder %s %s\n' "$4" "$(tr '\n' ' ' < "$5")" >> "$TRAIN_RECORD"
    echo 'batch remainder: none'
    exit 0
fi
test "$1 $2 $3 $4 $5" = 'xtask check pr --train --base'"#,
    );
    let (head, _) = script
        .split_once("\"$XTASK_BIN\" merge --train 1 2 3")
        .expect("the fixture runs the train");
    let tail = r#"base=$(git rev-parse main)
acc=$base
for n in 1 2 3; do
    tree=$(git merge-tree --write-tree "$acc" "refs/pull/$n/head")
    acc=$(git commit-tree "$tree" -p "$acc" -m "batch $n")
done
batch_tree=$(git rev-parse "$acc^{tree}")
printf 'batch-step: run fmt\n' > "$case_dir/steps"
plan=$(shasum -a 256 "$case_dir/steps" | cut -d ' ' -f 1)
{
    echo "batch-plan: head=$acc base=$base plan=$plan steps=1"
    cat "$case_dir/steps"
    echo "batch-green: head=$acc base=$base plan=$plan steps=1"
} > "$case_dir/batch.log"
sum=$(shasum -a 256 "$case_dir/batch.log" | cut -d ' ' -f 1)
members=""
for n in 1 2 3; do
    members="$members${members:+,}{\"number\":$n,\"head\":\"$(git rev-parse "refs/pull/$n/head")\"}"
done
printf '{"sha":"%s","base":"%s","verdict":"green","rc":0,"log":"%s","members":[%s]}\n' \
    "$acc" "$base" "$case_dir/batch.log" "$members" > "$case_dir/result.json"
other=$(git rev-parse "$base^{tree}")
rc=0
"$XTASK_BIN" merge --train 1 2 3 --subjects "$case_dir/subjects" --merge \
    --batch-result "$case_dir/result.json" --batch-tree "$other" 2>"$case_dir/error" || rc=$?
test "$rc" = 2
grep -Fq "$other" "$case_dir/error"
grep -Fq "$batch_tree" "$case_dir/error"
test ! -s "$TRAIN_RECORD"
"$XTASK_BIN" merge --train 1 2 3 --subjects "$case_dir/subjects" --merge \
    --batch-result "$case_dir/result.json" --batch-tree "$batch_tree"
test "$(grep -c '^gate ' "$TRAIN_RECORD" || true)" = 0
test "$(grep -c '^remainder ' "$TRAIN_RECORD")" = 1
grep -q "^remainder $base fmt $" "$TRAIN_RECORD"
test "$(grep -c 'context=required -f state=pending' "$TRAIN_RECORD")" = 3
test "$(grep 'context=required -f state=success' "$TRAIN_RECORD" | grep -c "log:sha256:$sum")" = 3
test "$(git rev-list --count main)" = 4
test "$(git rev-parse 'main^{tree}')" = "$batch_tree"
test "$(head -n 1 "$case_dir/subjects.trees")" = "gate 1: base=$base tree=$batch_tree"
test "$(grep -c '^entry #' "$case_dir/subjects.trees")" = 3
previous=$(git rev-parse "$base^{tree}")
n=0
for commit in $(git rev-list --reverse "$base..$acc"); do
    n=$((n + 1))
    tree=$(git rev-parse "$commit^{tree}")
    grep -Fxq "entry #$n: base_tree=$previous tree=$tree" "$case_dir/subjects.trees"
    previous=$tree
done
test "$n" = 3
"#;
    format!("{head}{tail}")
}

/// C2: a train built on another main commit, with an equal tree or not, gates and says why.
#[test]
fn a_moved_main_regates_and_says_why() {
    let equal = Stub {
        tips: [sha(200), sha(200)].into(),
        ..Stub::checked()
    };
    let other = Stub {
        main: vec![7],
        ..Stub::checked()
    };
    for mut queue in [equal, other] {
        let batch = Batch::green();
        let (code, out) = run_batch(&mut queue, &batch, &[1, 2, 3]);
        assert_regated(&queue, &code, &out, "main moved");
        assert_eq!(queue.merges, [1, 2, 3], "{out}");
    }
}

/// C2b: a message-only amend keeps the tree but not the checked head, so the train gates.
#[test]
fn a_changed_member_head_with_the_same_tree_regates() {
    let mut queue = Stub::checked();
    queue.heads.insert(2, sha(202));
    let batch = Batch::green();
    let (code, out) = run_batch(&mut queue, &batch, &[1, 2, 3]);
    let why = format!("#2 head changed from {} to {}", sha(2), sha(202));
    assert_regated(&queue, &code, &out, &why);
    assert!(
        queue
            .calls
            .iter()
            .any(|c| c.contains(&format!("--match-head-commit {}", sha(202)))),
        "{:?}",
        queue.calls
    );
}

/// A content-changing head, a dropped member and another order each gate and name the change.
#[test]
fn a_changed_member_head_regates_and_says_why() {
    let mut changed = Stub::checked();
    changed.heads.insert(3, sha(303));
    changed.changed.push(3);
    let dropped = Stub {
        changes_merge: Some(2),
        ..Stub::checked()
    };
    let different_tree = Stub {
        changed: vec![2],
        ..Stub::checked()
    };
    // Each case: the host, the train order, the reason, the PRs that land after the gate and the
    // exit code (the dropped PR fails the train).
    let cases = [
        (
            changed,
            vec![1, 2, 3],
            format!("#3 head changed from {} to {}", sha(3), sha(303)),
            vec![1, 2, 3],
            0,
        ),
        (
            dropped,
            vec![1, 2, 3],
            "#2 is not in the built group".to_owned(),
            vec![1, 3],
            1,
        ),
        (
            different_tree,
            vec![1, 2, 3],
            format!(
                "the built tree {} is not the checked tree {}",
                hex_tree(&[1, 98, 2, 3]),
                hex_tree(&[1, 2, 3])
            ),
            vec![1, 2, 3],
            0,
        ),
        (
            Stub::checked(),
            vec![1, 3, 2],
            "the members are in another order".to_owned(),
            vec![1, 3, 2],
            0,
        ),
    ];
    for (mut queue, prs, why, landed, exit) in cases {
        let batch = Batch::green();
        let (code, out) = run_batch(&mut queue, &batch, &prs);
        assert!(
            out.contains(&format!("batch result not used: {why}")),
            "{why}: {out}"
        );
        assert_eq!(queue.count("gate "), 1, "{why}: {:?}", queue.calls);
        assert_eq!(queue.count("remainder "), 0, "{why}: {:?}", queue.calls);
        assert_eq!(queue.merges, landed, "{why}: {out}");
        assert_eq!(code, Ok(exit), "{why}: {out}");
    }
}

/// C2c: evidence that proves nothing for the checked commit gates with its reason.
#[test]
fn a_batch_log_without_one_green_record_regates() {
    let (head, base) = (sha(CHECKED), sha(100));
    let good = batch_log(&head, &base, &ROWS, 1);
    let (plan, green) = good.split_at(good.find("batch-green: ").unwrap());
    let edit = |change: fn(&mut serde_json::Value)| {
        move |log: &str| {
            let mut value = result_json(log);
            change(&mut value);
            value
        }
    };
    let mut cases: Vec<(Batch, Stub, &str)> = vec![
        (
            Batch::new(&batch_log(&head, &base, &ROWS, 0), result_json),
            Stub::checked(),
            "0 batch-green records, not one",
        ),
        (
            Batch::new(&batch_log(&head, &base, &ROWS, 2), result_json),
            Stub::checked(),
            "2 batch-green records, not one",
        ),
        (
            Batch::new(&batch_log(&sha(901), &base, &ROWS, 1), result_json),
            Stub::checked(),
            "the batch-green record names head",
        ),
        (
            Batch::new(
                &good.replace("batch-step: run test\n", "batch-step: run tests\n"),
                result_json,
            ),
            Stub::checked(),
            "the batch-step lines do not hash to the record's plan digest",
        ),
        (
            Batch::new(&good.replace("batch-plan: ", "batch-plan: x"), result_json),
            Stub::checked(),
            "the batch-plan line is not",
        ),
        (
            Batch::new(&format!("{green}{plan}"), result_json),
            Stub::checked(),
            "must follow a nonempty plan",
        ),
        (
            Batch::new(&format!("{plan}batch-step: run doc\n{green}"), result_json),
            Stub::checked(),
            "expected exactly 3 batch-step lines",
        ),
        (
            Batch::new(
                &batch_log(&head, &base, &[("missing", "test")], 1),
                result_json,
            ),
            Stub::checked(),
            "batch-step: missing test",
        ),
        (
            Batch::green(),
            Stub {
                hex_trees: true,
                ..Stub::default()
            },
            "unverifiable: unknown commit",
        ),
        (
            Batch::new(&good, edit(|v| v["verdict"] = "red".into())),
            Stub::checked(),
            "verdict red, not green",
        ),
        (
            Batch::new(&good, edit(|v| v["rc"] = 1.into())),
            Stub::checked(),
            "rc 1, not 0",
        ),
        (
            Batch::new(
                &good,
                edit(|v| v["members"][1] = serde_json::json!({"number": 2})),
            ),
            Stub::checked(),
            "incomplete member identity",
        ),
        (
            Batch::new(
                &good,
                edit(|v| v["members"][2] = serde_json::json!({"number": 1, "head": sha(1)})),
            ),
            Stub::checked(),
            "listed twice",
        ),
        (
            Batch::new(&good, edit(|v| v["members"] = serde_json::json!([]))),
            Stub::checked(),
            "result has no members",
        ),
        (
            Batch::new(&good, edit(|v| v["sha"] = "short".into())),
            Stub::checked(),
            "result sha short is not a full SHA",
        ),
        (
            Batch::new(&good, edit(|v| v["log"] = "/nonexistent/batch.log".into())),
            Stub::checked(),
            "batch log /nonexistent/batch.log unreadable",
        ),
        (
            Batch::green(),
            Stub {
                checked_base: Some(sha(300)),
                ..Stub::checked()
            },
            "not the base",
        ),
    ];
    let mut missing = Batch::green();
    missing.input.result = "/nonexistent/result.json".to_owned();
    cases.push((
        missing,
        Stub::checked(),
        "result /nonexistent/result.json unreadable",
    ));
    for (batch, mut queue, why) in cases {
        let (code, out) = run_batch(&mut queue, &batch, &[1, 2, 3]);
        assert_regated(&queue, &code, &out, why);
        assert_eq!(queue.merges, [1, 2, 3], "{why}: {out}");
    }
}

/// C3: a checked commit whose tree is not `--batch-tree` is refused before any status, build,
/// gate or merge, naming both trees.
#[test]
fn a_batch_result_for_another_tree_is_refused() {
    let mut queue = Stub {
        checked_tree: Some(hex_tree(&[9])),
        ..Stub::checked()
    };
    let batch = Batch::green();
    let (code, out) = run_batch(&mut queue, &batch, &[1, 2, 3]);
    let error = code.unwrap_err();
    assert!(error.contains("batch result for another tree"), "{error}");
    assert!(error.contains(&hex_tree(&[9])), "{error}");
    assert!(error.contains(&hex_tree(&[1, 2, 3])), "{error}");
    for call in ["api ", "build ", "gate ", "remainder ", "pr merge "] {
        assert_eq!(queue.count(call), 0, "{call}: {:?} {out}", queue.calls);
    }
}

/// A `check pr` runner for a `scripts/cloud.sh` diff on a one-crate graph, recording the steps it
/// runs; `fail` names a step label that fails.
#[derive(Clone, Default)]
struct Planner {
    ran: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    fail: Option<&'static str>,
}
fn planner_ran(
    ran: &std::sync::Mutex<Vec<String>>,
    fail: Option<&str>,
    step: &xtask::check::Step,
) -> bool {
    if let Some(suite) = step.name.strip_prefix("terraform-") {
        assert_eq!(step.program, Some("bash"));
        assert_eq!(
            step.args,
            [format!("deploy/terraform/tests/{suite}_test.sh")]
        );
    } else if step.name == "shell-syntax" {
        assert_eq!(step.program, Some("sh"));
        assert_eq!(
            step.args.last().map(String::as_str),
            Some("scripts/cloud.sh")
        );
    }
    let label = match &step.target {
        Some(target) => format!("{} {target}", step.name),
        None => step.name.to_owned(),
    };
    let passed = fail != Some(label.as_str());
    ran.lock().unwrap().push(label);
    passed
}
impl xtask::check::Runner for Planner {
    fn changed(&mut self, _: &str) -> R<Vec<std::path::PathBuf>> {
        Ok(vec!["scripts/cloud.sh".into()])
    }
    fn graph(&mut self) -> R<xtask::check::WorkspaceGraph> {
        Ok(xtask::check::WorkspaceGraph {
            crates: vec![xtask::check::CrateNode {
                name: "fable".into(),
                dir: "crates/fable".into(),
                deps: Vec::new(),
                testing: false,
                train_only: false,
            }],
        })
    }
    fn read_file(&mut self, relative: &str) -> R<Option<String>> {
        Ok(match relative {
            "scripts/cloud.sh" => Some("#!/bin/sh\n".to_owned()),
            ".config/tools.toml" => Some("[batch]\ncargo-deny = \"0.20.2\"\n".to_owned()),
            _ => None,
        })
    }
    fn tool_version(&mut self, _: &str) -> Option<String> {
        Some("9.9.9".to_owned())
    }
    fn run(&mut self, step: &xtask::check::Step) -> R<bool> {
        Ok(planner_ran(&self.ran, self.fail, step))
    }
    fn detached(&self) -> xtask::check::DetachedRun {
        let (ran, fail) = (std::sync::Arc::clone(&self.ran), self.fail);
        std::sync::Arc::new(move |step| Ok(planner_ran(&ran, fail, step)))
    }
}

/// C4: with the batch's workspace steps covered, a `scripts/cloud.sh` train runs only the
/// Terraform suites and the shell syntax check, and their failure makes the remainder red. In the
/// train, a green remainder lands with its own log and no gate, and a red one posts `failure`
/// and takes the ordinary red split, whose groups gate.
#[test]
fn a_matching_green_batch_runs_only_steps_outside_the_batch() {
    let workspace = [
        "fmt",
        "hygiene taplo",
        "hygiene typos",
        "command-table",
        "doc-links",
        "clippy",
        "release-check",
        "build-compile",
        "doc",
        "test",
        "test-doctests",
    ];
    let rows: Vec<(&str, &str)> = workspace.iter().map(|label| ("run", *label)).collect();
    let log = batch_log(&sha(CHECKED), &sha(100), &rows, 1);
    let coverage = xtask::check::batch_coverage(&log, &sha(CHECKED)).unwrap();
    assert_eq!(coverage.steps, workspace.len());
    let mut want: Vec<String> = [
        "identity",
        "cloud",
        "sync",
        "bootstrap",
        "nimbus",
        "encryption",
        "arch",
        "bandwidth",
        "rehearsal",
    ]
    .iter()
    .map(|suite| format!("terraform-{suite}"))
    // #12: a merge gate checks advisories even when a green batch covered the tree.
    .chain(["shell-syntax".to_owned(), "deny-advisories".to_owned()])
    .collect();
    want.sort();
    for (fail, green) in [(None, true), (Some("terraform-cloud"), false)] {
        let mut planner = Planner {
            fail,
            ..Planner::default()
        };
        let mut out = Vec::new();
        let result =
            xtask::check::run_batch_remainder(&sha(100), &coverage.covered, &mut planner, &mut out);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(result, Ok(green), "{text}");
        let mut ran = planner.ran.lock().unwrap().clone();
        ran.sort();
        if green {
            assert_eq!(ran, want, "{text}");
        } else {
            // A failure may stop steps not yet started, but nothing outside the remainder runs.
            assert!(ran.iter().all(|label| want.contains(label)), "{ran:?}");
            assert!(
                ran.iter().any(|label| label == "terraform-cloud"),
                "{ran:?}"
            );
        }
        assert!(
            text.contains("batch remainder step: terraform-cloud"),
            "{text}"
        );
        assert!(!text.contains("batch remainder step: clippy"), "{text}");
        assert!(!text.contains(xtask::check::BATCH_REMAINDER_NONE), "{text}");
    }

    let batch = Batch::green();
    let mut queue = Stub {
        remainder: Some(true),
        ..Stub::checked()
    };
    let (code, out) = run_batch(&mut queue, &batch, &[1, 2, 3]);
    assert_eq!(code, Ok(0), "{out}");
    assert_eq!(queue.merges, [1, 2, 3], "{out}");
    assert_eq!(queue.count("gate "), 0, "{:?}", queue.calls);
    assert_eq!(queue.junit_reads, 1, "{:?}", queue.calls);
    assert!(out.contains("log: remainder.log"), "{out}");
    assert_eq!(
        queue
            .calls
            .iter()
            .filter(|c| c.contains("state=success") && c.contains("log:sha256:rdigest"))
            .count(),
        3,
        "{:?}",
        queue.calls
    );

    let mut red = Stub {
        remainder: Some(false),
        ..Stub::checked()
    };
    let (code, out) = run_batch(&mut red, &batch, &[1, 2, 3]);
    assert_eq!(code, Ok(0), "the split halves gate green: {out}");
    let failure = red
        .position(|c| c.contains("state=failure") && c.contains("log:sha256:rdigest"))
        .expect("the red remainder posts failure");
    let first_merge = red.position(|c| c.starts_with("pr merge ")).unwrap();
    assert!(failure < first_merge, "{:?}", red.calls);
    assert_eq!(red.count("remainder "), 1, "{:?}", red.calls);
    let gates: Vec<&String> = red
        .calls
        .iter()
        .filter(|c| c.starts_with("gate "))
        .collect();
    assert_eq!(
        gates,
        [
            &format!("gate [1] {}", sha(100)),
            &format!("gate [1, 2, 3] {}", sha(101)),
        ],
        "{:?}",
        red.calls
    );
}

/// C5: when main changes after the batch is used, the rebuild gates as before, and no later
/// group can use the batch again.
#[test]
fn a_rebuild_after_the_base_moves_gates_with_no_batch_result() {
    let mut queue = Stub {
        move_on_remainder: true,
        ..Stub::checked()
    };
    let batch = Batch::green();
    let (code, out) = run_batch(&mut queue, &batch, &[1, 2, 3]);
    assert_eq!(code, Ok(1), "{out}");
    assert!(queue.merges.is_empty(), "{out}");
    assert_eq!(queue.count("remainder "), 1, "{:?}", queue.calls);
    assert!(
        out.contains(&format!(
            "batch result not used: main moved to {} before the first squash",
            sha(101)
        )),
        "{out}"
    );
    assert!(out.contains("base moved; rebuilding"), "{out}");
    let gates: Vec<&String> = queue
        .calls
        .iter()
        .filter(|c| c.starts_with("gate "))
        .collect();
    assert_eq!(
        gates,
        [&format!("gate [99, 1, 2, 3] {}", sha(101))],
        "{:?}",
        queue.calls
    );
}

/// An equal-tree main advance between acceptance and the first squash is not the checked commit:
/// the train rebuilds and gates, where the tree and prefix checks alone would merge.
#[test]
fn a_same_tree_main_advance_after_batch_acceptance_regates() {
    let mut queue = Stub {
        tips: [sha(100), sha(500)].into(),
        ..Stub::checked()
    };
    let batch = Batch::green();
    let (code, out) = run_batch(&mut queue, &batch, &[1, 2, 3]);
    assert_eq!(code, Ok(1), "{out}");
    assert!(queue.merges.is_empty(), "{out}");
    assert!(
        out.contains(&format!(
            "batch result not used: main moved to {} before the first squash",
            sha(500)
        )),
        "{out}"
    );
    assert_eq!(queue.count("remainder "), 1, "{:?}", queue.calls);
    let gates: Vec<&String> = queue
        .calls
        .iter()
        .filter(|c| c.starts_with("gate "))
        .collect();
    assert_eq!(
        gates,
        [&format!("gate [1, 2, 3] {}", sha(500))],
        "{:?}",
        queue.calls
    );
}

/// An equal-tree main advance behind a refused first squash is not retried on the checked
/// evidence: the train rebuilds and gates on the new tip, then stops.
#[test]
fn a_same_tree_main_advance_on_first_squash_refusal_regates() {
    let mut queue = Stub {
        tips: [sha(100), sha(100), sha(500)].into(),
        refusals: [(1, "Base branch was modified".to_owned(), false)].into(),
        ..Stub::checked()
    };
    let batch = Batch::green();
    let (code, out) = run_batch(&mut queue, &batch, &[1, 2, 3]);
    assert_eq!(code, Ok(1), "{out}");
    assert!(queue.merges.is_empty(), "{out}");
    assert_eq!(queue.count("pr merge 1 "), 1, "{:?}", queue.calls);
    assert!(!out.contains("retrying once"), "{out}");
    assert!(
        out.contains(&format!(
            "batch result not used: main moved to {} before the first squash",
            sha(500)
        )),
        "{out}"
    );
    let gates: Vec<&String> = queue
        .calls
        .iter()
        .filter(|c| c.starts_with("gate "))
        .collect();
    assert_eq!(
        gates,
        [&format!("gate [1, 2, 3] {}", sha(500))],
        "{:?}",
        queue.calls
    );
}

#[test]
fn a_changed_tree_on_first_squash_refusal_regates_before_stopping() {
    let mut queue = Stub {
        refusals: [(1, "Base branch was modified".to_owned(), true)].into(),
        ..Stub::checked()
    };
    let (code, out) = run_batch(&mut queue, &Batch::green(), &[1, 2, 3]);
    assert_eq!(code, Ok(1), "{out}");
    assert!(out.contains("batch result not used: main moved"), "{out}");
    assert!(queue.merges.is_empty(), "{out}");
    assert_eq!(queue.count("pr merge 1 "), 1);
    assert_eq!(queue.count("remainder "), 1);
    assert_eq!(queue.count("gate "), 1);
    assert!(
        queue
            .calls
            .contains(&format!("gate [99, 1, 2, 3] {}", sha(101)))
    );
}

/// C6: the two flags go together, only with `--merge`, with a 40-hex tree, once each, and only at
/// depth one; the published usage lists them.
#[test]
fn batch_flags_parse_together_and_refuse_bad_combinations() {
    let dir = xtask::tempdir::TempDir::new().unwrap();
    let subjects = dir.path().join("subjects");
    write_file(&subjects, "one (#1)\ntwo (#2)\n");
    let file = subjects.to_str().unwrap();
    let owned = hex_tree(&[1, 2]);
    let tree = owned.as_str();
    let parse =
        |args: &[&str]| parse_args(&args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>());
    let want = || {
        Args::BatchTrain(
            vec![(1, "one (#1)".into()), (2, "two (#2)".into())],
            Vec::new(),
            false,
            file.to_owned(),
            BatchInput {
                result: "result.json".into(),
                tree: owned.clone(),
            },
        )
    };
    let after = [
        "--train",
        "1",
        "2",
        "--subjects",
        file,
        "--merge",
        "--batch-result",
        "result.json",
        "--batch-tree",
        tree,
    ];
    assert_eq!(parse(&after), Ok(want()));
    let before = [
        "--train",
        "1",
        "2",
        "--batch-tree",
        tree,
        "--batch-result",
        "result.json",
        "--subjects",
        file,
        "--merge",
    ];
    assert_eq!(parse(&before), Ok(want()));
    let upper = owned.to_uppercase();
    let upper = upper.as_str();
    let short = owned.get(..39).unwrap();
    for (args, message) in [
        (
            vec![
                "--train",
                "1",
                "2",
                "--subjects",
                file,
                "--merge",
                "--batch-result",
                "r",
            ],
            "go together",
        ),
        (
            vec![
                "--train",
                "1",
                "2",
                "--subjects",
                file,
                "--merge",
                "--batch-tree",
                tree,
            ],
            "go together",
        ),
        (
            vec![
                "--train",
                "1",
                "2",
                "--subjects",
                file,
                "--batch-result",
                "r",
                "--batch-tree",
                tree,
            ],
            "needs --merge",
        ),
        (
            vec![
                "--train",
                "1",
                "2",
                "--subjects",
                file,
                "--merge",
                "--batch-result",
                "r",
                "--batch-tree",
                upper,
            ],
            "40 lowercase hex",
        ),
        (
            vec![
                "--train",
                "1",
                "2",
                "--subjects",
                file,
                "--merge",
                "--batch-result",
                "r",
                "--batch-tree",
                short,
            ],
            "40 lowercase hex",
        ),
        (
            vec![
                "--train",
                "1",
                "2",
                "--subjects",
                file,
                "--merge",
                "--batch-result",
                "r",
                "--batch-result",
                "s",
                "--batch-tree",
                tree,
            ],
            "usage:",
        ),
        (
            vec![
                "--train",
                "1",
                "2",
                "--subjects",
                file,
                "--merge",
                "--batch-tree",
            ],
            "usage:",
        ),
    ] {
        let error = parse(&args).unwrap_err();
        assert!(error.contains(message), "{args:?}: {error}");
    }
    for depth in ["2", "3"] {
        let mut queue = Stub::checked();
        let batch = Batch::green();
        let mut out = Vec::new();
        let depth_var = xtask::config::env("TRAIN_DEPTH");
        let env = |name: &str| (name == depth_var).then(|| std::ffi::OsString::from(depth));
        let error = run_batch_train_with_env(
            &[(1, "one (#1)".into())],
            false,
            &[],
            &batch.input,
            &mut queue,
            &mut out,
            &env,
        )
        .unwrap_err();
        assert!(error.contains("depth one"), "{depth}: {error}");
        assert!(queue.calls.is_empty(), "{depth}: {:?}", queue.calls);
    }
    assert!(
        xtask::command_table::help().contains("--batch-result <file> --batch-tree <tree>"),
        "the published train usage lists the batch flags"
    );
}

// #6: the caller's checked batch manifest keeps checked heads and the parent graph.

/// A manifest of `members` as `(number, parents)`, each checked at head `sha(number)` on main
/// `sha(100)` with the tree of all members in parent-first order.
fn manifest(members: &[(u64, &[u64])], tree: &[u64]) -> BatchManifest {
    let members: Vec<serde_json::Value> = members
        .iter()
        .map(|(n, parents)| serde_json::json!({"number": n, "head": sha(*n), "parents": parents}))
        .collect();
    let text = serde_json::json!({"base": sha(100), "tree": hex_tree(tree), "members": members});
    BatchManifest::parse(&text.to_string()).unwrap()
}

fn run_manifest(stub: &mut Stub, prs: &[u64], manifest: &BatchManifest) -> (R<u8>, String) {
    let prs: Vec<(u64, String)> = prs
        .iter()
        .map(|&pr| (pr, format!("subject {pr}")))
        .collect();
    let options = Options {
        merge: true,
        heavy: false,
        owner_approved: &[],
        batch: None,
        manifest: Some(manifest),
    };
    let mut out = Vec::new();
    let code = run_with_options(&prs, &options, stub, &mut out, &|_| None);
    (code, String::from_utf8(out).unwrap())
}

/// C1: a member whose head moved after the manifest was written is refused, with the reason,
/// before any gate or merge; the rest of the train still lands.
#[test]
fn manifest_refuses_a_moved_head() {
    let checked = manifest(&[(1, &[]), (2, &[]), (3, &[])], &[1, 2, 3]);
    let mut stub = Stub {
        hex_trees: true,
        heads: [(2, sha(902))].into(),
        ..Stub::default()
    };
    let (code, out) = run_manifest(&mut stub, &[1, 2, 3], &checked);
    assert_eq!(code, Ok(1), "{out}");
    let refusal = format!(
        "refused #2: head moved from the checked {} to {} after the manifest was written",
        sha(2),
        sha(902)
    );
    let at = out.find(&refusal).unwrap_or_else(|| panic!("{out}"));
    assert!(at < out.find("gate 1:").unwrap(), "{out}");
    assert!(stub.count("build 2 ") == 0, "{:?}", stub.calls);
    assert!(
        !stub.calls.iter().any(|c| c.contains(&sha(902))),
        "{:?}",
        stub.calls
    );
    assert_eq!(stub.merged(), [1, 3], "{out}");

    // Without the manifest the moved head is gated and merged, as before.
    let mut stub = Stub {
        hex_trees: true,
        heads: [(2, sha(902))].into(),
        ..Stub::default()
    };
    assert_eq!(run(&mut stub, &[1, 2, 3], true).0, Ok(0));
    assert_eq!(stub.merged(), [1, 2, 3]);
}

/// C2: an ejected red parent holds its children and grandchildren, a conflicted parent holds its
/// child in the same build, and the independent members still land.
#[test]
fn ejected_parent_holds_its_children() {
    // #2 and #4 are stacked on #1 (directly and through #2), all targeting main.
    let graph: [(u64, &[u64]); 4] = [(1, &[]), (2, &[1]), (3, &[]), (4, &[2])];
    let checked = manifest(&graph, &[1, 2, 3, 4]);
    let mut red = Stub {
        hex_trees: true,
        red: Some(1),
        ..Stub::default()
    };
    let (code, out) = run_manifest(&mut red, &[1, 2, 3, 4], &checked);
    assert_eq!(code, Ok(1), "{out}");
    assert!(out.contains("red #1"), "{out}");
    assert!(out.contains("held #2: stacked on red #1"), "{out}");
    assert!(out.contains("held #4: stacked on red #1"), "{out}");
    assert_eq!(red.merged(), [3], "{out}");
    let isolated = red
        .position(|c| c == format!("gate [1] {}", sha(100)))
        .unwrap();
    assert!(
        !red.calls[isolated..]
            .iter()
            .any(|c| c.starts_with("build 2 ") || c.starts_with("build 4 ")),
        "{:?}",
        red.calls
    );

    let mut conflict = Stub {
        hex_trees: true,
        conflict: Some(1),
        ..Stub::default()
    };
    let (code, out) = run_manifest(&mut conflict, &[1, 2, 3, 4], &checked);
    assert_eq!(code, Ok(1), "{out}");
    assert!(out.contains("held #2: stacked on dropped #1"), "{out}");
    assert!(out.contains("held #4: stacked on dropped #1"), "{out}");
    assert_eq!(conflict.merged(), [3], "{out}");
    assert_eq!(conflict.count("build 2 ") + conflict.count("build 4 "), 0);

    // Without the manifest every PR targets main, so the children land without their parent.
    let mut legacy = Stub {
        hex_trees: true,
        red: Some(1),
        ..Stub::default()
    };
    assert_eq!(run(&mut legacy, &[1, 2, 3, 4], true).0, Ok(1));
    assert_eq!(legacy.merged(), [2, 3, 4]);
}

/// C3: a child with two parents lands only after both, parents first whatever the given order,
/// and is held when either parent is red.
#[test]
fn shared_child_waits_for_both_parents() {
    let graph: [(u64, &[u64]); 3] = [(3, &[1, 2]), (1, &[]), (2, &[])];
    let checked = manifest(&graph, &[1, 2, 3]);
    let mut stub = Stub {
        hex_trees: true,
        ..Stub::default()
    };
    let (code, out) = run_manifest(&mut stub, &[3, 1, 2], &checked);
    assert_eq!(code, Ok(0), "{out}");
    assert!(
        out.contains("manifest order: #1 #2 #3 (parents first)"),
        "{out}"
    );
    assert_eq!(stub.merged(), [1, 2, 3], "{out}");
    assert_eq!(stub.count("gate "), 1, "{:?}", stub.calls);

    let mut red = Stub {
        hex_trees: true,
        red: Some(2),
        ..Stub::default()
    };
    let (code, out) = run_manifest(&mut red, &[3, 1, 2], &checked);
    assert_eq!(code, Ok(1), "{out}");
    assert_eq!(red.merged(), [1], "{out}");
    assert!(out.contains("held #3: stacked on red #2"), "{out}");
}

/// The checked base with the checked heads must build the checked tree; otherwise nothing lands.
#[test]
fn manifest_refuses_a_tree_other_than_the_checked_one() {
    let checked = manifest(&[(1, &[]), (2, &[])], &[2, 1]);
    let mut stub = Stub {
        hex_trees: true,
        ..Stub::default()
    };
    let (code, out) = run_manifest(&mut stub, &[1, 2], &checked);
    assert_eq!(code, Ok(1), "{out}");
    assert!(out.contains("manifest refused: the built tree"), "{out}");
    assert_eq!(stub.count("gate "), 0, "{:?}", stub.calls);
    assert!(stub.merged().is_empty(), "{out}");

    // On a moved main the tree differs by design: the train says so and gates as usual.
    let mut moved = Stub {
        hex_trees: true,
        tips: [sha(150)].into(),
        ..Stub::default()
    };
    let (code, out) = run_manifest(&mut moved, &[1, 2], &checked);
    assert!(out.contains("main moved from the checked base"), "{out}");
    assert_eq!(moved.count("gate "), 1, "{out}");
    assert_eq!(code, Ok(0), "{out}");
}

#[test]
fn manifest_flag_parses_and_refuses_bad_manifests() {
    let dir = xtask::tempdir::TempDir::new().unwrap();
    let subjects = dir.path().join("subjects");
    write_file(&subjects, "one (#1)\ntwo (#2)\n");
    let path = dir.path().join("manifest.json");
    let file = path.display().to_string();
    let subjects = subjects.display().to_string();
    let parse = |args: &[&str]| parse_args(&args.iter().map(|s| (*s).into()).collect::<Vec<_>>());
    let good = serde_json::json!({
        "base": sha(100), "tree": hex_tree(&[1, 2]),
        "members": [{"number": 2, "head": sha(2), "parents": [1]}, {"number": 1, "head": sha(1), "parents": []}],
    });
    write_file(&path, &good.to_string());
    let args = [
        "--train",
        "1",
        "2",
        "--subjects",
        &subjects,
        "--manifest",
        &file,
        "--merge",
    ];
    match parse(&args) {
        Ok(Args::Manifest(inner, manifest)) => {
            assert!(matches!(*inner, Args::Train(_, true, _, false, _)));
            assert_eq!(manifest.members.len(), 2);
            assert_eq!(manifest.members[0].parents, [1]);
        }
        other => panic!("{other:?}"),
    }
    let member = |n: u64, parents: &[u64]| serde_json::json!({"number": n, "head": sha(n), "parents": parents});
    for (members, why) in [
        (vec![member(1, &[2]), member(2, &[1])], "cycle"),
        (
            vec![member(1, &[]), member(2, &[7])],
            "#7, which is not a member",
        ),
        (vec![member(1, &[1]), member(2, &[])], "its own parent"),
        (vec![member(1, &[]), member(1, &[])], "twice"),
        (vec![member(1, &[])], "the train is"),
        (
            vec![
                member(1, &[]),
                serde_json::json!({"number": 2, "head": "abc", "parents": []}),
            ],
            "not a full SHA",
        ),
        (
            vec![
                member(1, &[]),
                serde_json::json!({"number": 2, "head": sha(2)}),
            ],
            "no parents list",
        ),
    ] {
        let text =
            serde_json::json!({"base": sha(100), "tree": hex_tree(&[1, 2]), "members": members});
        write_file(&path, &text.to_string());
        let error = parse(&args).unwrap_err();
        assert!(error.contains(why), "{why}: {error}");
    }
    write_file(&path, &good.to_string());
    let twice = [
        "--train",
        "1",
        "2",
        "--subjects",
        &subjects,
        "--manifest",
        &file,
        "--manifest",
        &file,
    ];
    let error = parse(&twice).unwrap_err();
    assert!(error.starts_with("usage:"), "{error}");
}
