//! Tests for `worktree_gc`: a temp git repo with real worktrees and a stub for GitHub.
use crate::worktree_gc::{Decision, PrState, Probe, exit_code, lease_branches, plan_gc, run};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

#[derive(Default)]
struct Stub {
    leases: Option<Vec<String>>,
    prs: BTreeMap<String, Vec<PrState>>,
}

impl Stub {
    fn quiet() -> Self {
        Self {
            leases: Some(Vec::new()),
            ..Self::default()
        }
    }
}

impl Probe for Stub {
    fn live_lease_branches(&self) -> Result<Vec<String>, String> {
        self.leases.clone().ok_or_else(|| "offline".to_owned())
    }
    fn pr_states(&self, branch: &str) -> Result<Vec<PrState>, String> {
        self.prs
            .get(branch)
            .cloned()
            .ok_or_else(|| "offline".to_owned())
    }
}

fn pr(state: &str, head: &str) -> Vec<PrState> {
    vec![PrState {
        state: state.to_owned(),
        head: head.to_owned(),
    }]
}

struct Fixture {
    /// Owns the unique directory and removes it on drop, so no fixed path is reused and a
    /// `TMPDIR` with spaces works.
    _dir: crate::tempdir::TempDir,
    base: PathBuf,
    repo: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let dir = crate::tempdir::TempDir::with_prefix(&format!("wtgc-{tag}")).unwrap();
        let base = dir.path().to_path_buf();
        Self::rooted(dir, &base)
    }

    /// A fixture whose checkout sits under a directory whose name holds a space, so every git
    /// argument that names the path is quoted or passed as one argv entry.
    fn in_space(tag: &str) -> Self {
        let dir = crate::tempdir::TempDir::with_prefix(&format!("wtgc-{tag}")).unwrap();
        let base = dir.path().join("dir with space");
        std::fs::create_dir_all(&base).unwrap();
        Self::rooted(dir, &base)
    }

    fn rooted(dir: crate::tempdir::TempDir, base: &Path) -> Self {
        let base = base.canonicalize().unwrap();
        let repo = base.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "base"]);
        Self {
            _dir: dir,
            base,
            repo,
        }
    }

    fn add(&self, name: &str, branch: Option<&str>) -> PathBuf {
        let rel = format!("../{name}");
        match branch {
            Some(b) => git(&self.repo, &["worktree", "add", "-q", "-b", b, &rel]),
            None => git(&self.repo, &["worktree", "add", "-q", "--detach", &rel]),
        };
        self.base.join(name)
    }

    fn commit(&self, name: &str) -> String {
        let dir = self.base.join(name);
        git(&dir, &["commit", "-q", "--allow-empty", "-m", name]);
        git(&dir, &["rev-parse", "HEAD"])
    }

    fn age(&self, name: &str, hours: u64) {
        let dir = std::fs::File::open(self.base.join(name)).unwrap();
        dir.set_modified(SystemTime::now() - Duration::from_hours(hours))
            .unwrap();
    }

    fn plan(&self, cwd: &Path, probe: &Stub) -> Vec<(PathBuf, Decision)> {
        plan_gc(&self.repo, cwd, SystemTime::now(), 120, probe).unwrap()
    }

    fn decision(&self, name: &str, probe: &Stub) -> Decision {
        let plan = self.plan(&self.base, probe);
        plan.into_iter()
            .find(|(p, _)| p.ends_with(name))
            .map(|(_, d)| d)
            .unwrap()
    }

    fn names(&self) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(&self.base)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }
}

fn is_reap(d: &Decision) -> bool {
    matches!(d, Decision::Reap(_))
}

/// The ticket's four worktrees plus a young review checkout: dry run changes nothing, apply
/// removes exactly the clean merged branch and the clean old detached review.
#[test]
fn reaps_clean_merged_and_preserves_dirty_or_unpushed() {
    let fx = Fixture::new("main");
    fx.add("merged-old", Some("feat-merged"));
    fx.add("rev-old", None);
    fx.add("dirty-old", Some("feat-dirty"));
    std::fs::File::create(fx.base.join("dirty-old/scratch.txt")).unwrap();
    fx.add("ahead-old", Some("feat-ahead"));
    fx.commit("ahead-old");
    fx.add("rev-fresh", None);
    for old in ["merged-old", "rev-old", "dirty-old", "ahead-old"] {
        fx.age(old, 5);
    }
    let mut stub = Stub::quiet();
    stub.prs.insert("feat-ahead".to_owned(), Vec::new());
    let before = fx.names();
    let plan = fx.plan(&fx.base, &stub);
    let reaped: Vec<String> = plan
        .iter()
        .filter(|(_, d)| is_reap(d))
        .map(|(p, _)| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(plan.len(), 6);
    assert_eq!(reaped, ["merged-old", "rev-old"], "{plan:?}");
    let mut out = Vec::new();
    assert_eq!(
        run(&fx.repo, &fx.base, false, 120, &stub, &mut out).unwrap(),
        0
    );
    assert_eq!(fx.names(), before, "a dry run must not touch the disk");
    assert_eq!(
        run(&fx.repo, &fx.base, true, 120, &stub, &mut out).unwrap(),
        0
    );
    assert!(!fx.base.join("merged-old").exists() && !fx.base.join("rev-old").exists());
    for kept in ["repo", "dirty-old", "ahead-old", "rev-fresh"] {
        assert!(fx.base.join(kept).is_dir(), "{kept} was removed");
    }
}

#[test]
fn cwd_lock_missing_and_primary_guards_hold() {
    let fx = Fixture::new("guards");
    fx.add("rev-old", None);
    fx.add("merged-old", Some("feat-merged"));
    fx.add("ahead-old", Some("feat-ahead"));
    git(&fx.repo, &["worktree", "lock", "../rev-old"]);
    std::fs::remove_dir_all(fx.base.join("merged-old")).unwrap();
    fx.age("rev-old", 5);
    fx.age("ahead-old", 5);
    // A clean, old primary checkout on a merged feature branch must still be kept.
    git(&fx.repo, &["checkout", "-q", "-b", "feat-primary"]);
    fx.age("repo", 5);
    let plan = fx.plan(&fx.base.join("ahead-old"), &Stub::quiet());
    let get = |n: &str| {
        plan.iter()
            .find(|(p, _)| p.ends_with(n))
            .map(|(_, d)| d.clone())
            .unwrap()
    };
    assert_eq!(get("merged-old"), Decision::Prunable);
    assert_eq!(get("rev-old"), Decision::Keep("locked".to_owned()));
    assert_eq!(
        get("ahead-old"),
        Decision::Keep("current directory".to_owned())
    );
    assert_eq!(get("repo"), Decision::Keep("primary checkout".to_owned()));
}

#[test]
fn live_claim_or_unreadable_claims_keep_everything() {
    let fx = Fixture::new("lease");
    fx.add("rev-claimed", None);
    fx.add("feat-claimed-wt", Some("feat-claimed"));
    fx.add("rev-free", None);
    for n in ["rev-claimed", "feat-claimed-wt", "rev-free"] {
        fx.age(n, 5);
    }
    let live = Stub {
        leases: Some(vec!["feat-claimed".to_owned(), "rev-claimed".to_owned()]),
        ..Stub::default()
    };
    assert_eq!(
        fx.decision("rev-claimed", &live),
        Decision::Keep("live claim".to_owned())
    );
    assert_eq!(
        fx.decision("feat-claimed-wt", &live),
        Decision::Keep("live claim".to_owned())
    );
    assert!(is_reap(&fx.decision("rev-free", &live)));
    let offline = Stub::default();
    assert!(
        matches!(fx.decision("rev-free", &offline), Decision::Keep(why) if why.starts_with("claims unreadable"))
    );
}

#[test]
fn the_manifest_adds_throwaway_prefixes() {
    let extra = ["ws-".to_owned()];
    assert!(crate::worktree_gc::throwaway("ws-1", &extra));
    assert!(!crate::worktree_gc::throwaway("ws-1", &[]));
    assert!(crate::worktree_gc::throwaway("rev-1", &[]));
}

#[test]
fn detached_worktree_with_unpushed_commits_is_kept() {
    let fx = Fixture::new("detached");
    fx.add("rev-unpushed", None);
    fx.add("oc-leak", None);
    fx.add("scratch-old", None);
    fx.commit("rev-unpushed");
    for n in ["rev-unpushed", "oc-leak", "scratch-old"] {
        fx.age(n, 5);
    }
    let stub = Stub::quiet();
    assert!(
        matches!(fx.decision("rev-unpushed", &stub), Decision::Keep(why) if why.contains("no branch or remote"))
    );
    assert!(
        is_reap(&fx.decision("oc-leak", &stub)),
        "oc-* checkouts are throwaway"
    );
    assert!(
        matches!(fx.decision("scratch-old", &stub), Decision::Keep(_)),
        "unknown names stay"
    );
    // Once a branch holds the commit it is no longer lost by removing the worktree.
    git(
        &fx.repo,
        &[
            "branch",
            "saved",
            &git(&fx.base.join("rev-unpushed"), &["rev-parse", "HEAD"]),
        ],
    );
    assert!(is_reap(&fx.decision("rev-unpushed", &stub)));
}

#[test]
fn squash_merged_and_closed_branches_follow_their_pull_request() {
    let fx = Fixture::new("squash");
    for (dir, branch) in [
        ("sq-merged", "b-merged"),
        ("sq-closed", "b-closed"),
        ("sq-open", "b-open"),
        ("sq-extra", "b-extra"),
        ("sq-none", "b-none"),
        ("sq-err", "b-err"),
    ] {
        fx.add(dir, Some(branch));
        fx.commit(dir);
        fx.age(dir, 5);
    }
    // The base moved on without these commits, as after a squash merge.
    git(
        &fx.repo,
        &["commit", "-q", "--allow-empty", "-m", "squashed"],
    );
    let head = |d: &str| git(&fx.base.join(d), &["rev-parse", "HEAD"]);
    let mut stub = Stub::quiet();
    stub.prs
        .insert("b-merged".to_owned(), pr("MERGED", &head("sq-merged")));
    stub.prs
        .insert("b-closed".to_owned(), pr("CLOSED", &head("sq-closed")));
    // An earlier closed pull request ended on the same commit, but a newer one is open.
    let mut reopened = pr("CLOSED", &head("sq-open"));
    reopened.extend(pr("OPEN", &head("sq-open")));
    stub.prs.insert("b-open".to_owned(), reopened);
    stub.prs.insert(
        "b-extra".to_owned(),
        pr("MERGED", "0000000000000000000000000000000000000000"),
    );
    stub.prs.insert("b-none".to_owned(), Vec::new());
    assert!(is_reap(&fx.decision("sq-merged", &stub)));
    assert!(is_reap(&fx.decision("sq-closed", &stub)));
    for kept in ["sq-open", "sq-extra", "sq-none", "sq-err"] {
        assert!(
            matches!(fx.decision(kept, &stub), Decision::Keep(_)),
            "{kept} must stay"
        );
    }
}

#[test]
fn flags_are_validated() {
    let s = |a: &[&str]| a.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();
    assert_eq!(exit_code(&s(&["gc", "--dry-run", "--apply"])), 2);
    assert_eq!(exit_code(&s(&["gc", "--bogus"])), 2);
    assert_eq!(exit_code(&s(&["gc", "--max-age-mins"])), 2);
    assert_eq!(exit_code(&s(&["gc", "--max-age-mins", "x"])), 2);
    assert_eq!(exit_code(&s(&["nope"])), 2);
    assert_eq!(exit_code(&[]), 2);
}

/// A comment body built the way `lease.py` `body_for` builds it, including its `<`, `>` and `&`
/// escapes.
fn lease_comment(state: &str, branch: &str) -> serde_json::Value {
    let marker = format!(
        r#"{{"agent":"a","branch":"{branch}","branch_repo":"o/r","token":"0123456789abcdef","until":"u","beat":"b","state":"{state}"}}"#
    );
    let marker = marker
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026");
    serde_json::json!({ "body": format!("Lease: live until 10:00 UTC.\n<!-- lease:v1 {marker} -->") })
}

#[test]
fn lease_parser_reads_live_markers_and_fails_closed_on_a_full_comment_page() {
    let issue = |comments: Vec<serde_json::Value>| serde_json::json!({ "comments": comments });
    let issues = [
        issue(vec![
            lease_comment("live", "impl-1"),
            lease_comment("released", "impl-2"),
            lease_comment("live", "impl-<&>3"),
            serde_json::json!({ "body": "no marker here" }),
            serde_json::json!({ "body": "<!-- lease:v1 {not json -->" }),
            serde_json::json!({ "body": "<!-- lease:v1{\"state\":\"live\",\"branch\":\"nospace\"} -->" }),
            serde_json::json!({ "body": "<!-- lease:v1 {\"state\":\"live\",\"branch\":\"\"} -->" }),
            serde_json::json!({
                "body": format!(
                    "{}\n{}",
                    lease_comment("live", "twice-a")["body"].as_str().unwrap(),
                    lease_comment("live", "twice-b")["body"].as_str().unwrap()
                )
            }),
        ]),
        serde_json::json!({}),
    ];
    assert_eq!(
        lease_branches(&issues).unwrap(),
        ["impl-1", "impl-<&>3", "twice-a", "twice-b"]
    );
    let page = |n: usize| issue(vec![lease_comment("released", "x"); n]);
    assert_eq!(lease_branches(&[page(99)]).unwrap(), Vec::<String>::new());
    lease_branches(&[page(100)]).unwrap_err();
    lease_branches(&[issue(vec![]), page(100)]).unwrap_err();
}

/// A run from inside a worktree with `--apply` keeps that worktree and any worktree a live
/// claim names, while the clean old merged one goes.
#[test]
fn apply_keeps_the_current_worktree_and_a_live_claim() {
    let fx = Fixture::new("apply-guards");
    fx.add("merged-old", Some("feat-merged"));
    fx.add("rev-claimed", None);
    fx.add("rev-free", None);
    for n in ["merged-old", "rev-claimed", "rev-free"] {
        fx.age(n, 5);
    }
    let stub = Stub {
        leases: Some(vec!["rev-claimed".to_owned()]),
        ..Stub::default()
    };
    // The caller's current directory is `rev-free`, which is clean and old enough to reap on its
    // own: the current-worktree guard must still keep it.
    let mut out = Vec::new();
    assert_eq!(
        run(
            &fx.repo,
            &fx.base.join("rev-free"),
            true,
            120,
            &stub,
            &mut out
        )
        .unwrap(),
        0
    );
    assert!(!fx.base.join("merged-old").exists(), "the merged one goes");
    assert!(
        fx.base.join("rev-free").is_dir(),
        "the current worktree survives"
    );
    assert!(
        fx.base.join("rev-claimed").is_dir(),
        "the leased worktree survives"
    );
}

/// A `TMPDIR` (or parent) with a space in it must not break the walk or the removal.
#[test]
fn a_path_with_spaces_reaps_the_same_way() {
    let fx = Fixture::in_space("spaces");
    fx.add("merged-old", Some("feat-merged"));
    fx.add("dirty-old", Some("feat-dirty"));
    std::fs::File::create(fx.base.join("dirty-old/scratch.txt")).unwrap();
    for old in ["merged-old", "dirty-old"] {
        fx.age(old, 5);
    }
    let stub = Stub::quiet();
    assert!(is_reap(&fx.decision("merged-old", &stub)));
    let mut out = Vec::new();
    assert_eq!(
        run(&fx.repo, &fx.base, true, 120, &stub, &mut out).unwrap(),
        0
    );
    assert!(!fx.base.join("merged-old").exists());
    assert!(fx.base.join("dirty-old").is_dir());
}

/// A lease probe that fails (the `gh` call is unreadable) must make `--apply` remove nothing, even
/// for a worktree that is merged and old enough to reap: the merge train relies on this.
#[test]
fn apply_removes_nothing_when_the_lease_probe_fails() {
    let fx = Fixture::new("apply-probe-down");
    fx.add("merged-old", Some("feat-merged"));
    fx.age("merged-old", 5);
    let mut out = Vec::new();
    let code = run(&fx.repo, &fx.repo, true, 120, &Stub::default(), &mut out).unwrap();
    assert_eq!(code, 0);
    assert!(
        fx.base.join("merged-old").is_dir(),
        "kept while claims are unreadable"
    );
    assert!(String::from_utf8_lossy(&out).contains("claims unreadable"));
}

/// A pull-request lookup that fails for one branch keeps that worktree and does not stop the
/// others from being judged on their own.
#[test]
fn apply_keeps_a_worktree_whose_pull_request_lookup_fails() {
    let fx = Fixture::new("apply-pr-down");
    fx.add("feat-wt", Some("feat-unmerged"));
    fx.commit("feat-wt");
    fx.age("feat-wt", 5);
    let mut out = Vec::new();
    let code = run(&fx.repo, &fx.repo, true, 120, &Stub::quiet(), &mut out).unwrap();
    assert_eq!(code, 0);
    assert!(fx.base.join("feat-wt").is_dir());
    assert!(String::from_utf8_lossy(&out).contains("pull request lookup failed"));
}

/// A second train collecting after the first has nothing left to remove and exits clean, so two
/// trains in a row cannot turn a removal into a failure.
#[test]
fn a_second_apply_after_the_first_is_a_clean_no_op() {
    let fx = Fixture::new("apply-twice");
    fx.add("merged-old", Some("feat-merged"));
    fx.age("merged-old", 5);
    for _ in 0..2 {
        let mut out = Vec::new();
        assert_eq!(
            run(&fx.repo, &fx.repo, true, 120, &Stub::quiet(), &mut out).unwrap(),
            0
        );
    }
    assert!(!fx.base.join("merged-old").exists());
    assert!(fx.repo.is_dir());
}
