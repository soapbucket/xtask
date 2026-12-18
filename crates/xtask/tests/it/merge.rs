//! `cargo xtask merge`: the decision logic against a stub host, the real gate, merge-tree and
//! cleanup against temp repositories and scripts.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

use xtask::merge::{
    Build, Host, REMOTE_LOST_EXIT, Scratch, TARGET_CACHES, Warmth, gate_dir, heavy_resets,
    is_green, lock_gate, lock_holder, merge_tree, note_held_refusal, parse_args, ps_dead,
    reap_dead, reap_gates, reuse_worktree, run_gate, run_gate_in, run_merge, run_remote_gate_in,
    tidy_target,
};
use xtask::tempdir::TempDir;
use xtask::test_budget::flake_line;

const HEAD: &str = "1111111111111111111111111111111111111111";
const BASE: &str = "2222222222222222222222222222222222222222";
const MOVED: &str = "3333333333333333333333333333333333333333";

/// Records every call; `tips` is the base tip returned by each successive `base_tip` call.
struct Stub {
    tips: Vec<&'static str>,
    head: &'static str,
    conflict: bool,
    green: bool,
    changed: String,
    log: Option<PathBuf>,
    junit: Option<Result<Option<String>, String>>,
    junit_reads: usize,
    calls: Vec<String>,
    post_merge_tree: Option<&'static str>,
    equal_base_tree: bool,
    moved_build: Option<Build>,
    status: Result<Option<(String, String)>, String>,
    /// Scripted builds, taken in order before the `conflict` flag applies.
    builds: Vec<Build>,
}

impl Stub {
    fn new(tips: &[&'static str]) -> Self {
        let (head, conflict, green) = (HEAD, false, true);
        Self {
            tips: tips.to_vec(),
            head,
            conflict,
            green,
            changed: "docs/testing.md".into(),
            log: None,
            junit: None,
            junit_reads: 0,
            calls: Vec::new(),
            post_merge_tree: None,
            equal_base_tree: false,
            moved_build: None,
            status: Ok(None),
            builds: Vec::new(),
        }
    }
    fn count(&self, prefix: &str) -> usize {
        self.calls.iter().filter(|c| c.starts_with(prefix)).count()
    }
}

impl Host for Stub {
    fn main_tree(&mut self, base: &str) -> Result<String, String> {
        if base == "main" {
            if self.count("gh pr merge") > 0 {
                return Ok(self.post_merge_tree.unwrap_or("abcdef0123456789").into());
            }
            let tip = self.base_tip(base)?;
            return Ok(if self.equal_base_tree {
                BASE.into()
            } else {
                tip
            });
        }
        Ok(if self.equal_base_tree { BASE } else { base }.into())
    }
    fn pr(&mut self, _pr: u64) -> Result<(String, String), String> {
        Ok((self.head.to_owned(), "main".to_owned()))
    }
    fn base_tip(&mut self, _base_ref: &str) -> Result<String, String> {
        let first = self.tips.first().copied().unwrap_or(BASE);
        let tip = if self.tips.len() > 1 {
            self.tips.remove(0)
        } else {
            first
        };
        Ok(tip.to_owned())
    }
    fn build(&mut self, _pr: u64, head: &str, base_tip: &str) -> Result<Build, String> {
        self.calls.push(format!("build {head} {base_tip}"));
        if !self.builds.is_empty() {
            return Ok(self.builds.remove(0));
        }
        if base_tip == MOVED
            && let Some(build) = &self.moved_build
        {
            return Ok(build.clone());
        }
        Ok(if self.conflict {
            Build::Conflict(vec!["a.rs".to_owned()])
        } else {
            Build::Clean("abcdef0123456789".to_owned())
        })
    }
    fn gate(
        &mut self,
        _pr: u64,
        _head: &str,
        base_tip: &str,
    ) -> Result<(bool, String, String), String> {
        self.calls.push(format!("gate {base_tip}"));
        Ok((
            self.green,
            self.log
                .as_ref()
                .map_or_else(|| "log".into(), |p| p.display().to_string()),
            "feed".to_owned(),
        ))
    }
    fn changed_paths(&mut self, base_tip: &str) -> Result<String, String> {
        self.calls.push(format!("paths {base_tip}"));
        Ok(self.changed.clone())
    }
    fn gate_junit(&mut self) -> Result<Option<String>, String> {
        self.calls.push(format!("junit {}", self.calls.len()));
        self.junit_reads += 1;
        self.junit.take().unwrap_or(Ok(None))
    }
    fn gh(&mut self, line: &str, last: &str) -> Result<(), String> {
        self.calls.push(format!("gh {line} {last}"));
        Ok(())
    }
    fn required_status(&mut self, head: &str) -> Result<Option<(String, String)>, String> {
        self.calls.push(format!("status {head}"));
        self.status.clone()
    }
}

fn run(stub: &mut Stub, subject: Option<&str>) -> u8 {
    run_merge(7, subject, stub, &mut Vec::new()).unwrap_or(2)
}

#[test]
fn heavy_runs_in_place_on_an_equal_tree_and_resets_on_a_different_one() {
    assert!(
        !heavy_resets("tree-a", "tree-a"),
        "equal trees run in place"
    );
    assert!(
        heavy_resets("tree-a", "tree-b"),
        "a different tree resets first"
    );
}

#[test]
fn conflict_stops_before_the_gate() {
    let mut stub = Stub::new(&[BASE]);
    stub.conflict = true;
    assert_eq!(run(&mut stub, Some("S")), 1);
    assert_eq!((stub.count("gate"), stub.count("gh")), (0, 0));
}

#[test]
fn single_merge_refuses_an_unexpected_squash_tree() {
    let mut stub = Stub::new(&[BASE]);
    stub.post_merge_tree = Some("unexpected");
    let mut out = Vec::new();
    assert_eq!(run_merge(7, Some("S"), &mut stub, &mut out), Ok(1));
    assert_eq!(stub.count("gh pr merge"), 1);
    assert!(
        String::from_utf8(out)
            .unwrap()
            .contains("tree mismatch; stopping")
    );
}

#[test]
fn a_missing_report_prints_nothing_and_an_unreadable_one_warns() {
    let junit = |result| {
        let mut stub = Stub::new(&[BASE]);
        stub.junit = Some(result);
        let mut out = Vec::new();
        let code = run_merge(7, None, &mut stub, &mut out).unwrap();
        (code, String::from_utf8(out).unwrap(), stub.calls)
    };
    let xml = concat!(
        "<testsuite>",
        "<testcase name=\"b\" classname=\"nimbus::it\"><flakyFailure/></testcase>",
        "<testcase name=\"b\" classname=\"nimbus::it\"><flakyError/></testcase>",
        "</testsuite>",
    );
    let (code, text, _) = junit(Ok(Some(xml.into())));
    assert_eq!(code, 0);
    assert_eq!(
        text.matches(&flake_line("nimbus::it", "b")).count(),
        1,
        "{text}"
    );

    let (_, text, _) = junit(Ok(None));
    assert!(
        !text.contains("flake:") && !text.contains("warn:"),
        "{text}"
    );

    let (_, text, _) = junit(Err("boom".into()));
    assert_eq!(
        text.lines()
            .filter(|l| l.contains("unreadable"))
            .collect::<Vec<_>>(),
        ["warn: gate junit unreadable, flake lines not read: boom"],
        "{text}"
    );
    assert!(!text.contains("flake:"), "{text}");
}

#[test]
fn a_red_gate_keeps_its_result_whatever_the_report_says() {
    let mut stub = Stub::new(&[BASE]);
    stub.green = false;
    stub.junit = Some(Err("boom".into()));
    let mut out = Vec::new();
    assert_eq!(run_merge(7, Some("S"), &mut stub, &mut out).unwrap(), 1);
    assert_eq!(stub.count("gh pr merge"), 0);
    assert!(String::from_utf8(out).unwrap().contains("unreadable"));
}

#[test]
fn the_report_is_read_after_each_gate_before_the_next_one_starts() {
    let mut stub = Stub::new(&[BASE, MOVED, MOVED, MOVED]);
    stub.junit = Some(Ok(Some(
        "<testsuite><testcase name=\"first\" classname=\"nimbus::it\"><flakyFailure/></testcase></testsuite>"
            .to_owned(),
    )));
    let mut out = Vec::new();
    assert_eq!(run_merge(7, Some("S"), &mut stub, &mut out).unwrap(), 0);
    assert_eq!((stub.count("gate"), stub.count("junit")), (2, 2));
    let text = String::from_utf8(out).unwrap();
    assert_eq!(
        text.matches(&flake_line("nimbus::it", "first")).count(),
        1,
        "{text}"
    );
    let gate_first = stub.calls.iter().position(|c| c == &format!("gate {BASE}"));
    let junit_first = stub.calls.iter().position(|c| c.starts_with("junit"));
    let gate_second = stub
        .calls
        .iter()
        .position(|c| c == &format!("gate {MOVED}"));
    assert!(
        matches!((gate_first, junit_first, gate_second),
            (Some(g), Some(j), Some(g2)) if g < j && j < g2),
        "{:?}",
        stub.calls
    );
}

#[test]
fn red_gate_posts_failure_and_never_merges() {
    let mut stub = Stub::new(&[BASE]);
    stub.green = false;
    assert_eq!(run(&mut stub, Some("S")), 1);
    assert_eq!(stub.count("gh api"), 1);
    assert!(stub.calls.iter().any(|c| c.contains("state=failure")));
    assert_eq!(stub.count("gh pr merge"), 0);
}

#[test]
fn green_gate_posts_success_with_the_merged_tree_and_dry_run_never_merges() {
    let mut stub = Stub::new(&[BASE]);
    assert_eq!(run(&mut stub, None), 0);
    let note = "description=train:abcdef012345,basetree:222222222222,log:sha256:feed";
    let status = format!(
        "gh api repos/{{repo}}/statuses/{HEAD} -f context=required -f state=success -f {note} "
    );
    assert_eq!(
        stub.calls.iter().find(|c| c.starts_with("gh api")),
        Some(&status)
    );
    assert_eq!(stub.count("gh pr merge"), 0);
}

#[test]
fn merge_names_the_head_sha_and_the_repo() {
    let mut stub = Stub::new(&[BASE]);
    assert_eq!(run(&mut stub, Some("Subject Line")), 0);
    let flags = "--squash --delete-branch --match-head-commit";
    let want = format!("gh pr merge 7 -R {{repo}} {flags} {HEAD} --subject Subject Line");
    assert_eq!(stub.calls.last(), Some(&want));
}

#[test]
fn equal_base_tree_with_a_changed_build_merges_only_when_the_second_pass_is_steady() {
    for (last_tip, expected_code, merges, builds) in [(MOVED, 0, 1, 3), (BASE, 1, 0, 4)] {
        let mut stub = Stub::new(&[BASE, MOVED, MOVED, last_tip]);
        stub.equal_base_tree = true;
        stub.moved_build = Some(Build::Clean("changed".into()));
        stub.post_merge_tree = Some("changed");
        let mut out = Vec::new();
        assert_eq!(
            run_merge(7, Some("S"), &mut stub, &mut out),
            Ok(expected_code)
        );
        assert_eq!(stub.count("gh pr merge"), merges);
        assert_eq!(stub.count("gate"), 2);
        assert_eq!(stub.count("build"), builds);
        assert_eq!(
            String::from_utf8(out)
                .unwrap()
                .contains("base moved again; not merged"),
            expected_code == 1
        );
    }
}

#[test]
fn equal_base_tree_with_a_conflicting_build_stops_before_the_second_gate() {
    let mut stub = Stub::new(&[BASE, MOVED, MOVED]);
    stub.equal_base_tree = true;
    stub.moved_build = Some(Build::Conflict(vec!["a.rs".into()]));
    assert_eq!(run(&mut stub, Some("S")), 1);
    assert_eq!(stub.count("gh pr merge"), 0);
    assert_eq!(stub.count("gate"), 1);
}

#[test]
fn base_that_moves_reruns_once_then_merges_on_a_steady_base() {
    // Tips: first build, recheck (moved), second build, recheck (steady).
    let mut stub = Stub::new(&[BASE, MOVED, MOVED, MOVED]);
    assert_eq!(run(&mut stub, Some("S")), 0);
    assert_eq!((stub.count("gate"), stub.count("gh pr merge")), (2, 1));
    assert!(stub.calls.contains(&format!("gate {MOVED}")));
}

#[test]
fn base_that_moves_twice_stops_without_merging() {
    let mut stub = Stub::new(&[BASE, MOVED, MOVED, BASE]);
    assert_eq!(run(&mut stub, Some("S")), 1);
    assert_eq!((stub.count("gate"), stub.count("gh pr merge")), (2, 0));
}

#[test]
fn a_head_that_is_not_40_hex_is_refused_before_any_work() {
    for bad in ["main", "ABCDEF0123456789012345678901234567890123", "123"] {
        let mut stub = Stub::new(&[BASE]);
        stub.head = bad;
        assert!(
            run_merge(7, None, &mut stub, &mut Vec::new()).is_err(),
            "{bad}"
        );
        assert_eq!(stub.calls.len(), 0);
    }
}

#[test]
fn arguments_take_digits_and_one_subject() {
    let args = |a: &[&str]| parse_args(&a.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>());
    assert_eq!(args(&["7"]).ok(), Some((7, None)));
    assert_eq!(
        args(&["7", "--merge", "--subject", "S"]).ok(),
        Some((7, Some("S".to_owned())))
    );
    for bad in [
        &["7", "--merge"][..],
        &["+7"],
        &["7", "--subject", "a", "--subject", "b"],
        &["7", "8"],
        &["7", "--merge", "--subject", ""],
        &[],
    ] {
        assert!(args(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn green_needs_exit_zero_and_one_clean_result_line() {
    let ok = "check-result: ok=4 failed=0 not_run=0";
    assert!(is_green(0, ok) && is_green(0, &format!("{ok}\n\n  \n")));
    // Test output echoed into the log (xtask's own tests print `step ...` lines) cannot matter.
    let echoed = "scope: node\nstep w: expected 2 passed, libtest reported None\nstep x: FAIL (1s)\nstep y: not run\n";
    assert!(is_green(0, &format!("{echoed}{ok}")));
    assert!(!is_green(1, ok), "exit code");
    let red = [
        "",
        "scope: all\nstep fmt: ok (0.1s)",
        "check-result: ok=4 failed=1 not_run=0",
        "check-result: ok=4 failed=0 not_run=2",
        "check-result: ok=0 failed=0 not_run=0",
        "check-result: ok=x failed=0 not_run=0",
        "check-result: ok=4 failed=0",
        "check-result: failed=0 not_run=0",
        "check-result: ok=4 failed=-1 not_run=0",
        "xcheck-result: ok=4 failed=0 not_run=0",
        &format!("{ok}\nstep late: ok (1s)"),
        &format!("{ok}\n    Finished dev profile\nCheckingExtra output"),
        &format!("{ok}\n{ok}"),
        &format!("{ok}\n{ok}\nextra"),
        &format!("check-result: ok=1 failed=0 not_run=0\n{ok}"),
    ];
    for log in red {
        assert!(!is_green(0, log), "{log}");
    }
}

#[test]
fn green_allows_trailing_cargo_progress() {
    let log = concat!(
        "check-result: ok=16 failed=0 not_run=0 held=0\n",
        "    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.42s\n",
        "   Doc-tests xtask\n",
        "\n",
        "   Compiling xtask v0.0.0\n",
        "     Running unittests src/lib.rs\n",
        "    Checking xtask v0.0.0\n",
    );
    assert!(is_green(0, log), "{log}");
}

fn put(path: &Path, text: &str) -> Result<(), String> {
    let mut file = std::fs::File::create(path).map_err(|e| e.to_string())?;
    file.write_all(text.as_bytes()).map_err(|e| e.to_string())
}

fn tmp(name: &str) -> Result<PathBuf, String> {
    let dir = std::env::temp_dir().join(format!("xtask-test-{name}-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&dir));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir)
}

fn git(dir: &Path, args: &[&str]) -> Result<(), String> {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .map_err(|e| e.to_string())?;
    out.status
        .success()
        .then_some(())
        .ok_or_else(|| format!("git {args:?}: {out:?}"))
}

/// A repository with one commit on `main`.
fn repo(name: &str) -> Result<PathBuf, String> {
    let dir = tmp(name)?;
    git(&dir, &["init", "-q", "-b", "main"])?;
    commit(&dir, "a.txt", "base\n")?;
    Ok(dir)
}

fn commit(dir: &Path, file: &str, text: &str) -> Result<(), String> {
    put(&dir.join(file), text)?;
    git(dir, &["add", file])?;
    git(
        dir,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-q",
            "-m",
            "x",
        ],
    )
}

fn script(dir: &Path, body: &str) -> Result<Vec<String>, String> {
    let path = dir.join("fake.sh");
    put(&path, &format!("#!/bin/sh\n{body}\n"))?;
    Ok(vec!["sh".to_owned(), path.display().to_string()])
}

#[test]
fn the_real_gate_is_red_on_timeout_signal_and_unrun_step_and_green_on_success() -> Result<(), String>
{
    let dir = tmp("gate")?;
    let target = dir.join("target");
    let cases = [
        ("exit 124", false),
        ("kill -TERM $$", false),
        ("echo 'check-result: ok=1 failed=0 not_run=1'", false),
        (
            "echo 'step a: ok (1s)'; echo 'check-result: ok=1 failed=0 not_run=0'",
            true,
        ),
        ("exit 0", false),
        ("echo ok", false),
    ];
    for (n, (body, green)) in cases.into_iter().enumerate() {
        let log = dir.join(format!("{n}.log"));
        let (got, path, sha) = run_gate(&dir, &log, &script(&dir, body)?, &target)?;
        assert_eq!(
            (got, path.as_str()),
            (green, log.to_string_lossy().as_ref()),
            "{body}"
        );
        assert_eq!(sha.len(), 64);
    }
    // The child sees the shared target directory, outside any scratch worktree.
    let log = dir.join("env.log");
    run_gate(
        &dir,
        &log,
        &script(&dir, "echo $CARGO_TARGET_DIR")?,
        &target,
    )?;
    assert_eq!(
        std::fs::read_to_string(&log)
            .map_err(|e| e.to_string())?
            .trim(),
        target.to_string_lossy()
    );
    // A log that already exists is never reused, so a digest names a file only one run wrote.
    let again = run_gate(&dir, &log, &script(&dir, "echo second")?, &target);
    assert!(again.is_err_and(|e| e.contains("exists") || e.contains("File exists")));
    assert!(
        std::fs::read_to_string(&log)
            .map_err(|e| e.to_string())?
            .contains(target.to_string_lossy().as_ref())
    );
    drop(std::fs::remove_dir_all(&dir));
    Ok(())
}

#[test]
fn merge_tree_reports_clean_conflict_and_git_stderr() -> Result<(), String> {
    let dir = repo("mt")?;
    git(&dir, &["checkout", "-q", "-b", "left"])?;
    commit(&dir, "a.txt", "left\n")?;
    git(&dir, &["checkout", "-q", "-b", "right", "main"])?;
    commit(&dir, "a.txt", "right\n")?;
    git(&dir, &["checkout", "-q", "-b", "other", "main"])?;
    commit(&dir, "b.txt", "other\n")?;
    assert_eq!(
        merge_tree(&dir, "left", "right"),
        Ok(Build::Conflict(vec!["a.txt".to_owned()]))
    );
    assert!(matches!(
        merge_tree(&dir, "left", "other"),
        Ok(Build::Clean(_))
    ));
    let err = merge_tree(&dir, "nope", "right").err().unwrap_or_default();
    assert!(err.contains("nope"), "git's message is kept: {err}");
    drop(std::fs::remove_dir_all(&dir));
    Ok(())
}

#[test]
fn scratch_worktree_is_removed_on_drop_and_on_panic() -> Result<(), String> {
    let repo = repo("guard")?;
    for (n, panics) in [(1, false), (2, true)] {
        let dir = repo.join(format!("wt{n}"));
        git(
            &repo,
            &["worktree", "add", "-q", "--detach", &dir.to_string_lossy()],
        )?;
        let guard = Scratch(repo.clone(), dir.clone());
        if panics {
            let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                let _held = guard;
                std::panic::panic_any("gate failed");
            }));
            assert!(caught.is_err());
        } else {
            drop(guard);
        }
        assert!(!dir.exists(), "worktree {n} left behind");
    }
    drop(std::fs::remove_dir_all(&repo));
    Ok(())
}

fn modified(path: &Path) -> Result<std::time::SystemTime, String> {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .map_err(|e| e.to_string())
}

/// Ages `path` by 10 seconds so a later write is strictly newer. Two writes close together can
/// share one mtime tick on a fast host, which makes a strict `>` comparison flaky. Only the build
/// artifact is aged: `git checkout -f` (reset mode) rewrites tracked files that are stat-dirty
/// against the index, so an aged b.txt would be rewritten and its mtime would change.
fn age(path: &Path) -> Result<(), String> {
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .map_err(|e| e.to_string())?;
    let then = std::time::SystemTime::now() - std::time::Duration::from_secs(10);
    file.set_modified(then).map_err(|e| e.to_string())
}

fn common_dir(dir: &Path) -> Result<String, String> {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .output()
        .map_err(|e| e.to_string())?;
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// #2711: the next gate checks out its tree in the same worktree. Changed files get a new mtime,
/// later than anything the last gate built; unchanged files and `target/` stay, and untracked
/// files go. A directory that is not one of the driver's worktrees is replaced.
#[test]
fn reused_worktree_rewrites_only_changed_files_and_keeps_its_target() -> Result<(), String> {
    let repo = repo("reuse")?;
    commit(&repo, "a.txt", "original\n")?;
    commit(&repo, "b.txt", "same\n")?;
    let first = rev(&repo, "HEAD")?;
    commit(&repo, "a.txt", "changed\n")?;
    let second = rev(&repo, "HEAD")?;
    let work = tmp("reuse-work")?;
    let dir = gate_dir(&repo, &work);
    assert_eq!(dir, gate_dir(&repo, &work), "one fixed path per driver");
    assert_ne!(dir, gate_dir(&work, &work), "drivers do not share it");
    assert_eq!(reuse_worktree(&repo, &dir, &first, true)?, Warmth::Added);
    std::fs::create_dir_all(dir.join("target")).map_err(|e| e.to_string())?;
    put(&dir.join("target/built"), "artifact")?;
    put(&dir.join("stray.txt"), "untracked")?;
    age(&dir.join("target/built"))?;
    let (built, kept) = (
        modified(&dir.join("target/built"))?,
        modified(&dir.join("b.txt"))?,
    );
    assert_eq!(reuse_worktree(&repo, &dir, &second, true)?, Warmth::Reused);
    let read = |f: &str| std::fs::read_to_string(dir.join(f)).unwrap_or_default();
    assert_eq!(
        (read("a.txt"), read("target/built")),
        ("changed\n".into(), "artifact".into())
    );
    assert!(
        !dir.join("stray.txt").exists(),
        "git clean removes untracked files"
    );
    assert!(
        modified(&dir.join("a.txt"))? > built,
        "a changed file is newer than the build"
    );
    assert_eq!(
        modified(&dir.join("b.txt"))?,
        kept,
        "an unchanged file keeps its mtime"
    );
    // A worktree of another clone at the fixed path is replaced by one of the driver's own.
    std::fs::remove_dir_all(&dir).map_err(|e| e.to_string())?;
    git(&repo, &["worktree", "prune"])?;
    let other = tmp("reuse-other")?;
    git(&other, &["clone", "-q", &repo.to_string_lossy(), "."])?;
    git(
        &other,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            &dir.to_string_lossy(),
            &first,
        ],
    )?;
    let foreign = Warmth::Rebuilt("not a worktree of this checkout".into());
    assert_eq!(reuse_worktree(&repo, &dir, &second, true)?, foreign);
    assert_eq!(common_dir(&dir)?, common_dir(&repo)?);
    assert_eq!(read("a.txt"), "changed\n");
    // A plain directory there is replaced too, and the train mode adds it without a checkout.
    std::fs::remove_dir_all(&dir).map_err(|e| e.to_string())?;
    git(&repo, &["worktree", "prune"])?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    assert_eq!(reuse_worktree(&repo, &dir, &second, false)?, foreign);
    assert_eq!(common_dir(&dir)?, common_dir(&repo)?);
    assert!(
        !dir.join("a.txt").exists(),
        "the train resets to its own commit later"
    );
    for d in [&repo, &work, &other] {
        drop(std::fs::remove_dir_all(d));
    }
    Ok(())
}

/// Removes every scratch directory on return or on a failed assertion.
struct Cleanup(Vec<PathBuf>);
impl Drop for Cleanup {
    fn drop(&mut self) {
        for d in &self.0 {
            drop(std::fs::remove_dir_all(d));
        }
    }
}

#[test]
fn linked_worktrees_share_gate_dir_while_separate_clones_do_not() -> Result<(), String> {
    let main_repo = repo("gate-shared")?;
    let wt = tmp("gate-shared-wt")?;
    let other = tmp("gate-shared-other")?;
    let work = tmp("gate-shared-work")?;
    let _cleanup = Cleanup(vec![
        main_repo.clone(),
        wt.clone(),
        other.clone(),
        work.clone(),
    ]);
    git(
        &main_repo,
        &["worktree", "add", "-q", "--detach", &wt.to_string_lossy()],
    )?;
    git(&other, &["clone", "-q", &main_repo.to_string_lossy(), "."])?;
    let main_gate = gate_dir(&main_repo, &work);
    assert_eq!(
        main_gate,
        gate_dir(&wt, &work),
        "linked worktree shares gate"
    );
    assert_ne!(
        main_gate,
        gate_dir(&other, &work),
        "separate clone gets its own gate"
    );
    assert_ne!(
        main_gate,
        gate_dir(&work, &work),
        "non-repo directory does not share a repository's gate"
    );
    Ok(())
}

/// #2711 F3: a reused worktree whose checkout or clean fails is removed and added again with
/// its `target/` kept, so one broken tree neither blocks later gates nor costs the warm build.
#[test]
fn a_broken_reused_worktree_is_rebuilt_and_keeps_its_target() -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt as _;
    let repo = repo("rebuild")?;
    let first = rev(&repo, "HEAD")?;
    commit(&repo, "a.txt", "changed\n")?;
    let second = rev(&repo, "HEAD")?;
    let work = tmp("rebuild-work")?;
    let dir = gate_dir(&repo, &work);
    reuse_worktree(&repo, &dir, &first, true)?;
    std::fs::create_dir_all(dir.join("target")).map_err(|e| e.to_string())?;
    put(&dir.join("target/built"), "artifact")?;
    // A killed git left the worktree's index lock behind: the checkout fails.
    let out = Command::new("git")
        .current_dir(&dir)
        .args([
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "index.lock",
        ])
        .output()
        .map_err(|e| e.to_string())?;
    put(Path::new(String::from_utf8_lossy(&out.stdout).trim()), "")?;
    let rebuilt = reuse_worktree(&repo, &dir, &second, true)?;
    assert!(
        matches!(&rebuilt, Warmth::Rebuilt(why) if why.contains("git checkout")),
        "{rebuilt:?}"
    );
    let read = |f: &str| std::fs::read_to_string(dir.join(f)).unwrap_or_default();
    assert_eq!(
        (read("a.txt"), read("target/built")),
        ("changed\n".into(), "artifact".into())
    );
    assert_eq!(reuse_worktree(&repo, &dir, &first, true)?, Warmth::Reused);
    // An untracked read-only directory: the checkout works, the clean fails.
    std::fs::create_dir_all(dir.join("stuck")).map_err(|e| e.to_string())?;
    put(&dir.join("stuck/file"), "x")?;
    std::fs::set_permissions(dir.join("stuck"), std::fs::Permissions::from_mode(0o555))
        .map_err(|e| e.to_string())?;
    let rebuilt = reuse_worktree(&repo, &dir, &second, true)?;
    assert!(
        matches!(&rebuilt, Warmth::Rebuilt(why) if why.contains("git clean")),
        "{rebuilt:?}"
    );
    assert!(!dir.join("stuck").exists(), "the stray directory is gone");
    assert_eq!(
        (read("a.txt"), read("target/built")),
        ("changed\n".into(), "artifact".into())
    );
    assert!(!dir.with_extension("target-keep").exists());
    for d in [&repo, &work] {
        drop(std::fs::remove_dir_all(d));
    }
    Ok(())
}

/// #2711 F1: the gate lock is an OS lock. A second open of it is refused while the first lives,
/// in this process or another, and freed when the holder drops it or is killed.
#[test]
fn gate_lock_is_an_os_lock_freed_on_drop_and_on_death() -> Result<(), String> {
    use std::io::BufRead as _;
    let work = tmp("gate-lock")?;
    let dir = work.join("xtask-gate-0");
    let held = lock_gate(&dir)?.ok_or("first lock")?;
    assert_eq!(lock_holder(&dir), std::process::id().to_string());
    assert!(lock_gate(&dir)?.is_none(), "held by a live gate");
    drop(held);
    let again = lock_gate(&dir)?.ok_or("free after drop")?;
    drop(again);
    // Another process takes the lock and is killed with SIGKILL; the kernel frees it.
    let lock = dir.with_extension("lock");
    let mut holder = Command::new("perl")
        .args([
            "-e",
            "use Fcntl ':flock'; open my $f, '>>', $ARGV[0] or die; flock($f, LOCK_EX) or die; $| = 1; print \"locked\\n\"; sleep 600",
            &lock.to_string_lossy(),
        ])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let mut line = String::new();
    let stdout = holder.stdout.take().ok_or("no stdout")?;
    std::io::BufReader::new(stdout)
        .read_line(&mut line)
        .map_err(|e| e.to_string())?;
    assert_eq!(line, "locked\n");
    let refused = lock_gate(&dir);
    holder.kill().map_err(|e| e.to_string())?;
    holder.wait().map_err(|e| e.to_string())?;
    assert!(refused?.is_none(), "held by another process");
    assert!(lock_gate(&dir)?.is_some(), "freed when the holder died");
    drop(std::fs::remove_dir_all(&work));
    Ok(())
}

/// #2711 F1: of eight gates that race for one driver's worktree, exactly one gets it.
#[test]
fn eight_racing_gates_get_one_lock() -> Result<(), String> {
    let work = tmp("gate-race")?;
    let dir = work.join("xtask-gate-0");
    let start = std::sync::Barrier::new(8);
    let won = std::thread::scope(|scope| {
        let racers: Vec<_> = std::iter::repeat_with(|| {
            scope.spawn(|| {
                start.wait();
                lock_gate(&dir)
            })
        })
        .take(8)
        .collect();
        racers
            .into_iter()
            .map(|racer| {
                racer
                    .join()
                    .unwrap_or_else(|_| Err("racer panicked".into()))
            })
            .collect::<Result<Vec<_>, String>>()
    })?;
    assert_eq!(won.iter().filter(|guard| guard.is_some()).count(), 1);
    drop(won);
    drop(std::fs::remove_dir_all(&work));
    Ok(())
}

#[expect(
    clippy::disallowed_methods,
    reason = "a synchronous test polls a process it started"
)]
fn nap() {
    std::thread::sleep(std::time::Duration::from_millis(50));
}

/// Polls `done` for up to 60 s.
fn within(what: &str, mut done: impl FnMut() -> bool) -> Result<(), String> {
    for _ in 0..1200 {
        if done() {
            return Ok(());
        }
        nap();
    }
    Err(format!("timed out: {what}"))
}

/// A process this test started, killed when dropped so a failed assert never leaks it.
struct Helper(std::process::Child);

impl Drop for Helper {
    fn drop(&mut self) {
        drop(self.0.kill());
        drop(self.0.wait());
    }
}

impl Helper {
    fn gone(&mut self) -> bool {
        matches!(self.0.try_wait(), Ok(Some(_)))
    }
}

/// Stands in for the processes of a gate and its bystanders. The test binary re-runs itself
/// with `XTASK_TEST_HELPER` set (a binary that is not an Apple platform binary, so macOS
/// shows its environment to `ps -E`, as it does for cargo and nextest). Modes: `sleep`;
/// `term:<file>` (writes `<file>.ready`, then on SIGTERM writes `<file>` and exits); `chain`
/// (runs `lock:<dir>` as a child and exits with its status); `lock:<dir>` (takes the gate lock).
#[test]
#[expect(
    clippy::disallowed_methods,
    clippy::exit,
    clippy::string_add,
    reason = "a child process of the tests that sleeps, traps SIGTERM and exits with a code"
)]
fn helper_process() {
    let Ok(mode) = std::env::var("XTASK_TEST_HELPER") else {
        return;
    };
    if let Ok(pid_file) = std::env::var("XTASK_TEST_PID") {
        drop(std::fs::write(pid_file, std::process::id().to_string()));
    }
    let long = std::time::Duration::from_secs(120);
    match mode.split_once(':') {
        None if mode == "sleep" => {
            std::thread::sleep(long);
            std::process::exit(0);
        }
        None => {
            let mut child = helper_command(
                "lock:".to_owned() + &std::env::var("XTASK_TEST_DIR").unwrap_or_default(),
            );
            let status = child.status().map(|s| s.code().unwrap_or(9));
            std::process::exit(status.unwrap_or(8));
        }
        Some(("term", file)) => {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap_or_else(|_| std::process::exit(7));
            runtime.block_on(async {
                use tokio::signal::unix::{SignalKind, signal};
                let Ok(mut term) = signal(SignalKind::terminate()) else {
                    std::process::exit(6)
                };
                drop(std::fs::write(format!("{file}.ready"), ""));
                tokio::select! {
                    _ = term.recv() => {
                        drop(std::fs::write(file, "got SIGTERM"));
                        std::process::exit(0);
                    }
                    () = tokio::time::sleep(long) => std::process::exit(0),
                }
            });
        }
        Some(("lock", dir)) => {
            let taken = lock_gate(Path::new(dir));
            std::process::exit(if matches!(taken, Ok(Some(_))) { 0 } else { 3 });
        }
        Some(_) => {}
    }
}

fn helper_command(mode: String) -> Command {
    let exe = std::env::current_exe().unwrap_or_default();
    let mut command = Command::new(exe);
    command
        .args(["--exact", "merge::helper_process", "--nocapture"])
        .env("XTASK_TEST_HELPER", mode)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    command
}

/// Starts a helper. `gate` gives it `<PREFIX>_GATE=<gate>` as a gate's processes carry.
fn helper(mode: &str, gate: Option<&Path>, extra: &[(&str, &Path)]) -> Result<Helper, String> {
    let mut command = helper_command(mode.to_owned());
    if let Some(gate) = gate {
        command.env("FIXTURE_GATE", gate);
    }
    for (key, value) in extra {
        command.env(key, value);
    }
    command.spawn().map(Helper).map_err(|e| e.to_string())
}

/// #2711 R2-1 and R3-1: a gate's tests run in process groups of their own, so no group kill
/// reaches them. A driver that takes the lock from a dead one stops the processes the gate
/// started, whatever their group (found by `<PREFIX>_GATE=<dir>` in their environment or an
/// executable under `<dir>/target/`), SIGTERM first so nextest can reap its tests, and spares
/// everything else: a shell that was once in the worktree, an editor with a file argument, the
/// shared sccache server, a process of another worktree and every ancestor of the driver.
#[test]
fn a_takeover_stops_what_the_gate_started_and_spares_everything_else() -> Result<(), String> {
    let work = tmp("gate-orphans")?;
    let dir = work.join("xtask-gate-0");
    let target = dir.join("target/debug");
    std::fs::create_dir_all(&target).map_err(|e| e.to_string())?;
    let elsewhere = work.join("elsewhere");
    std::fs::create_dir_all(elsewhere.join("target")).map_err(|e| e.to_string())?;
    let copy = |at: &Path| -> Result<PathBuf, String> {
        std::fs::copy(std::env::current_exe().map_err(|e| e.to_string())?, at)
            .map_err(|e| e.to_string())?;
        Ok(at.to_path_buf())
    };
    let ready = work.join("term-file");
    // Registered: a gate was running when its driver died.
    put(&dir.with_extension("gate"), "1")?;
    // Leftovers of the dead gate. By environment only: argv does not name the worktree (M2).
    let mut by_env = helper("sleep", Some(&dir), &[])?;
    let mut traps = helper(&format!("term:{}", ready.display()), Some(&dir), &[])?;
    // By executable under <dir>/target/, with no marker in its environment.
    let mut by_exe = {
        let exe = copy(&target.join("leftover"))?;
        let mut command = Command::new(exe);
        command
            .args(["--exact", "merge::helper_process", "--nocapture"])
            .env_clear()
            .env("XTASK_TEST_HELPER", "sleep")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        Helper(command.spawn().map_err(|e| e.to_string())?)
    };
    // Bystanders that must survive.
    let crates = dir.join("crates");
    let mut shell = helper("sleep", None, &[("OLDPWD", &crates), ("PWD", &crates)])?;
    let mut editor = {
        let mut command = helper_command("sleep".into());
        command.arg(crates.join("lib.rs"));
        Helper(command.spawn().map_err(|e| e.to_string())?)
    };
    let mut cache = {
        let exe = copy(&target.join("sccache"))?;
        let mut command = Command::new(exe);
        command
            .args(["--exact", "merge::helper_process", "--nocapture"])
            .env("XTASK_TEST_HELPER", "sleep")
            .env("FIXTURE_GATE", &dir);
        Helper(command.spawn().map_err(|e| e.to_string())?)
    };
    let mut other = helper("sleep", Some(&elsewhere), &[])?;
    within("the trap helper is ready", || {
        ready.with_extension("ready").exists() || {
            std::fs::metadata(format!("{}.ready", ready.display())).is_ok()
        }
    })?;
    // The ancestors: the driver is a child of `chain`, which has the marker too.
    let mut chain = helper("chain", Some(&dir), &[("XTASK_TEST_DIR", &dir)])?;
    nap();
    // `chain` runs `lock:<dir>` and exits with its status, so it reaps from below.
    // The leftovers are this test's children, so it reaps them as they die (a zombie would
    // still be listed and make the takeover wait).
    let status = loop {
        let _: (bool, bool, bool) = (by_env.gone(), traps.gone(), by_exe.gone());
        if let Some(status) = chain.0.try_wait().map_err(|e| e.to_string())? {
            break status;
        }
        nap();
    };
    assert_eq!(
        status.code(),
        Some(0),
        "an ancestor of the driver was killed, or the lock failed: {status:?}"
    );
    within("the leftovers are gone", || {
        by_env.gone() && traps.gone() && by_exe.gone()
    })?;
    assert_eq!(
        std::fs::read_to_string(&ready).ok().as_deref(),
        Some("got SIGTERM"),
        "SIGTERM comes before SIGKILL"
    );
    for (name, bystander) in [
        ("a shell with PWD and OLDPWD in the worktree", &mut shell),
        ("an editor with a file argument", &mut editor),
        ("the sccache nimbus", &mut cache),
        ("a process of another worktree", &mut other),
    ] {
        assert!(!bystander.gone(), "{name} was killed");
    }
    assert!(
        !dir.with_extension("gate").exists(),
        "the registration is cleared"
    );
    drop(std::fs::remove_dir_all(&work));
    Ok(())
}

/// #2711 R2-1 and R3-5: a gate run to the end kills what it left behind; a takeover scans only
/// when a gate registered itself and did not finish.
#[test]
fn a_gate_run_to_the_end_takes_its_leftovers_and_its_registration() -> Result<(), String> {
    let work = tmp("gate-end")?;
    let dir = work.join("xtask-gate-0");
    std::fs::create_dir_all(dir.join("target")).map_err(|e| e.to_string())?;
    let pid = work.join("left.pid");
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let line = format!(
        "XTASK_TEST_HELPER=sleep XTASK_TEST_PID={} {} --exact merge::helper_process >/dev/null 2>&1 & exit 0",
        pid.display(),
        exe.display()
    );
    let command = ["sh", "-c", &line].map(str::to_owned);
    let log = work.join("run.log");
    let (_, _, _) = run_gate_in(&dir, &log, &command, &dir.join("target"), "head")?;
    let text = std::fs::read_to_string(&log).map_err(|e| e.to_string())?;
    assert!(text.starts_with("head\n"), "{text}");
    let left = std::fs::read_to_string(&pid).map_err(|e| e.to_string())?;
    within("the gate's leftover is gone", || {
        ps_dead(&work, left.trim())
    })?;
    assert!(!dir.with_extension("gate").exists());
    // Unregistered, a takeover does not even scan: a marked process stays.
    let mut marked = helper("sleep", Some(&dir), &[])?;
    drop(lock_gate(&dir)?.ok_or("lock")?);
    assert!(!marked.gone(), "no registration, no scan");
    // A guard dropped while a gate is registered kills what it left.
    put(&dir.with_extension("gate"), "1")?;
    // The takeover runs beside this thread, which reaps the zombie its kill leaves.
    std::thread::scope(|scope| {
        let taking = scope.spawn(|| lock_gate(&dir).map(drop));
        let gone = within("the takeover reaped", || marked.gone());
        let taken = taking
            .join()
            .unwrap_or_else(|_| Err("takeover panicked".into()));
        gone.and(taken)
    })?;
    drop(std::fs::remove_dir_all(&work));
    Ok(())
}

fn remote_gate_case(code: i32, output: &str) -> Result<(TempDir, (bool, String, String)), String> {
    let work = TempDir::new().map_err(|e| e.to_string())?;
    let dir = work.path().join("gate");
    std::fs::create_dir(&dir).map_err(|e| e.to_string())?;
    exe(
        work.path(),
        "burst",
        &format!(
            "[ \"$*\" = 'run -- cargo xtask check pr --train --base base-tip' ] || exit 2\n\
             [ \"$FIXTURE_GATE\" -ef . ] || exit 2\n\
             printf '%s\\n' '{output}'\nexit {code}"
        ),
    )?;
    let local = [
        "sh",
        "-c",
        "touch local-ran; echo 'check-result: ok=1 failed=0 not_run=0'",
    ]
    .map(str::to_owned);
    let command = [
        "cargo", "xtask", "check", "pr", "--train", "--base", "base-tip",
    ]
    .map(str::to_owned);
    let gate = run_remote_gate_in(
        &dir,
        &work.path().join("remote.log"),
        &work.path().join("burst"),
        &command,
        &local,
        &dir.join("target"),
        "worktree header\ngate: remote via burst",
    )?;
    assert!(
        !dir.with_extension("gate").exists(),
        "gate marker was cleared"
    );
    let bytes = std::fs::read_to_string(&gate.1)
        .map_err(|e| e.to_string())?
        .into_bytes();
    assert_eq!(gate.2, sha256_hex(&bytes));
    Ok((work, gate))
}

#[test]
fn remote_gate_moves_burst_lines_before_the_result() -> Result<(), String> {
    let result = "check-result: ok=1 failed=0 not_run=0";
    let (work, (green, log, _)) = remote_gate_case(
        0,
        &format!("burst: started\nstep fmt: ok\n{result}\nburst: uploaded\nburst: stopped"),
    )?;
    assert!(green);
    let text = std::fs::read_to_string(log).map_err(|e| e.to_string())?;
    assert_eq!(
        text,
        format!(
            "worktree header\ngate: remote via burst\nburst: started\nburst: uploaded\nburst: stopped\nstep fmt: ok\n{result}\n"
        )
    );
    assert!(!work.path().join("gate/local-ran").exists());
    Ok(())
}

#[test]
fn remote_gate_preserves_diagnostics_before_the_native_verdict() -> Result<(), String> {
    let green = "check-result: ok=74 failed=0 not_run=0 held=0";
    let unavailable = "simd-x86: remote unavailable";
    assert!(!is_green(0, &format!("{green}\n{unavailable}\n")));

    // Model the transport reorder unless the merge driver requests one worker stream.
    let work = TempDir::new().map_err(|e| e.to_string())?;
    exe(
        work.path(),
        "burst",
        &format!(
            "if [ \"${{BURST_GATE_MERGE_STREAMS:-}}\" = 1 ]; then\n\
               printf '%s\\n' 'simd-x86 native: tier avx512 on fixture' '{green}'\n\
             else\n\
               printf '%s\\n' '{green}' 'simd-x86 native: tier avx512 on fixture'\n\
             fi"
        ),
    )?;
    let command = ["true"].map(str::to_owned);
    let log = work.path().join("gate.log");
    let gate = run_remote_gate_in(
        work.path(),
        &log,
        &work.path().join("burst"),
        &command,
        &command,
        &work.path().join("target"),
        "",
    )?;
    let log = std::fs::read_to_string(log).map_err(|e| e.to_string())?;
    assert!(gate.0, "ordered native pass should be green: {log}");
    assert!(log.ends_with(&format!("{green}\n")));

    let (work, (passed, log, _)) = remote_gate_case(
        1,
        &format!(
            "{unavailable}\nstep simd-x86 native: FAIL (0.0s)\ncheck-result: ok=73 failed=1 not_run=0 held=0"
        ),
    )?;
    assert!(!passed);
    let log = std::fs::read_to_string(log).map_err(|e| e.to_string())?;
    assert!(log.ends_with("check-result: ok=73 failed=1 not_run=0 held=0\n"));
    assert!(!work.path().join("gate/local-ran").exists());
    Ok(())
}

#[test]
fn remote_gate_failure_never_runs_local() -> Result<(), String> {
    for code in [1, 2, 74, 76, 255] {
        let (work, (green, log, _)) = remote_gate_case(
            code,
            "check-result: ok=1 failed=0 not_run=0\nburst: remote error",
        )?;
        assert!(!green, "exit {code}");
        assert_eq!(Path::new(&log), work.path().join("remote.log"));
        assert!(!work.path().join("gate/local-ran").exists(), "exit {code}");
    }
    Ok(())
}

#[test]
fn remote_gate_lost_after_start_is_red_and_never_runs_local() -> Result<(), String> {
    let result = "check-result: ok=1 failed=0 not_run=0";
    let (work, gate) = remote_gate_case(REMOTE_LOST_EXIT, result)?;
    assert!(!gate.0, "a gate that started and lost contact is red");
    assert!(!work.path().join("gate/local-ran").exists());
    assert_eq!(gate.1, work.path().join("remote.log").display().to_string());
    let text = std::fs::read_to_string(&gate.1).map_err(|e| e.to_string())?;
    assert!(
        text.contains("remote gate lost contact after it started (burst exit 76): red"),
        "{text}"
    );
    Ok(())
}

#[test]
fn remote_gate_asks_burst_for_the_lost_exit_code_and_the_junit_report() -> Result<(), String> {
    let work = TempDir::new().map_err(|e| e.to_string())?;
    let dir = work.path().join("gate");
    std::fs::create_dir(&dir).map_err(|e| e.to_string())?;
    let xml = "<testsuite><testcase name=\"flaky\" classname=\"nimbus::it\"><flakyFailure/></testcase></testsuite>";
    exe(
        work.path(),
        "burst",
        &format!(
            "printf '%s %s\\n' \"$BURST_LOST_EXIT\" \"$BURST_COPYBACK_JUNIT\" > env.rec\n\
             mkdir -p target/nextest/pr && printf '%s' '{xml}' > target/nextest/pr/junit.xml\n\
             echo 'check-result: ok=1 failed=0 not_run=0'"
        ),
    )?;
    let command = ["true"].map(str::to_owned);
    let gate = run_remote_gate_in(
        &dir,
        &work.path().join("remote.log"),
        &work.path().join("burst"),
        &command,
        &command,
        &dir.join("target"),
        "header",
    )?;
    assert!(gate.0);
    let rec = std::fs::read_to_string(dir.join("env.rec")).map_err(|e| e.to_string())?;
    assert_eq!(rec.trim(), "76 pr");
    // The report burst copied back is still there for the driver's flake lines.
    let report = std::fs::read_to_string(dir.join("target/nextest/pr/junit.xml"))
        .map_err(|e| e.to_string())?;
    assert_eq!(
        xtask::test_budget::junit_flakes(&report),
        [("nimbus::it".to_owned(), "flaky".to_owned())]
    );
    Ok(())
}

#[test]
fn remote_gate_refusal_runs_local_in_its_own_log() -> Result<(), String> {
    let (work, (green, log, _)) = remote_gate_case(75, "burst: no capacity")?;
    assert!(green);
    assert!(work.path().join("gate/local-ran").exists());
    assert_eq!(Path::new(&log), work.path().join("remote.log.local"));
    let remote =
        std::fs::read_to_string(work.path().join("remote.log")).map_err(|e| e.to_string())?;
    assert!(remote.ends_with("remote gate refused (burst exit 75); running the local gate\n"));
    Ok(())
}

#[test]
fn remote_gate_zero_exit_does_not_override_a_red_or_lost_result() -> Result<(), String> {
    for output in [
        "check-result: ok=1 failed=1 not_run=0\nburst: stopped",
        "burst: connection lost",
        "check-result: ok=1 failed=0 not_run=0\nunexpected trailing output",
        "check-result: ok=1 failed=0 not_run=0\ncheck-result: ok=1 failed=0 not_run=0",
    ] {
        let (work, (green, _, _)) = remote_gate_case(0, output)?;
        assert!(!green, "{output}");
        assert!(!work.path().join("gate/local-ran").exists());
    }
    Ok(())
}

/// #2711 F5: before each reuse, `target/` keeps only its build caches, and a target over the cap
/// is removed with a reason.
#[test]
fn a_reused_target_keeps_only_build_caches_and_obeys_its_cap() -> Result<(), String> {
    let work = tmp("tidy")?;
    let dir = work.join("gate");
    for d in [
        "debug/deps",
        "doc",
        "demo/debug",
        "nextest/pr",
        "tmp/case",
        "xtask/merge",
    ] {
        std::fs::create_dir_all(dir.join("target").join(d)).map_err(|e| e.to_string())?;
    }
    for f in [
        "debug/deps/built",
        "doc/index.html",
        "nextest/pr/junit.xml",
        "tmp/case/left",
        "xtask/last-batch",
        "stray.txt",
        "CACHEDIR.TAG",
    ] {
        put(&dir.join("target").join(f), "x")?;
    }
    assert_eq!(tidy_target(&dir, 80)?, None);
    let mut left: Vec<String> = std::fs::read_dir(dir.join("target"))
        .map_err(|e| e.to_string())?
        .map(|entry| entry.map(|e| e.file_name().to_string_lossy().into_owned()))
        .collect::<Result<_, _>>()
        .map_err(|e| e.to_string())?;
    left.sort();
    assert_eq!(left, ["CACHEDIR.TAG", "debug", "demo", "doc"]);
    assert!(
        left.iter()
            .all(|name| TARGET_CACHES.contains(&name.as_str()))
    );
    assert!(dir.join("target/debug/deps/built").exists());
    // A cap of 0 GiB is always exceeded: the whole target goes, and the reason says why.
    let capped = tidy_target(&dir, 0)?.ok_or("no cap reason")?;
    assert!(capped.contains("over the 0 GiB cap"), "{capped}");
    assert!(!dir.join("target").exists());
    assert_eq!(tidy_target(&dir, 0)?, None, "no target, nothing to do");
    drop(std::fs::remove_dir_all(&work));
    Ok(())
}

/// #2711 F5: gate worktrees no driver has locked for longer than the age are removed with their
/// lock; a fresh one and a held one stay.
#[test]
fn reap_gates_removes_only_stale_unheld_gate_worktrees() -> Result<(), String> {
    let root = repo("reap-gates")?;
    let work = tmp("reap-gates-work")?;
    let (stale, fresh, held) = (
        work.join("xtask-gate-a"),
        work.join("xtask-gate-b"),
        work.join("xtask-gate-c"),
    );
    for d in [&stale, &fresh, &held] {
        std::fs::create_dir_all(d.join("target")).map_err(|e| e.to_string())?;
        put(&d.with_extension("lock"), "1")?;
    }
    let guard = lock_gate(&held)?.ok_or("lock")?;
    for d in [&stale, &held] {
        let status = Command::new("touch")
            .args(["-t", "202001010000"])
            .arg(d.with_extension("lock"))
            .status()
            .map_err(|e| e.to_string())?;
        assert!(status.success());
    }
    reap_gates(&root, &work, std::time::Duration::from_hours(7 * 24));
    assert!(!stale.exists() && !stale.with_extension("lock").exists());
    assert!(fresh.exists() && held.exists());
    drop(guard);
    for d in [&root, &work] {
        drop(std::fs::remove_dir_all(d));
    }
    Ok(())
}

/// #2711 R2-3: with no checkout (the train), a stale `index.lock` still sends the reused
/// worktree down the rebuild path, so the train's `git reset --hard` works afterwards.
#[test]
fn a_stale_index_lock_is_rebuilt_for_the_train_too() -> Result<(), String> {
    let repo = repo("train-lock")?;
    let first = rev(&repo, "HEAD")?;
    let work = tmp("train-lock-work")?;
    let dir = gate_dir(&repo, &work);
    reuse_worktree(&repo, &dir, &first, true)?;
    std::fs::create_dir_all(dir.join("target")).map_err(|e| e.to_string())?;
    put(&dir.join("target/built"), "artifact")?;
    let out = Command::new("git")
        .current_dir(&dir)
        .args([
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "index.lock",
        ])
        .output()
        .map_err(|e| e.to_string())?;
    put(Path::new(String::from_utf8_lossy(&out.stdout).trim()), "")?;
    let rebuilt = reuse_worktree(&repo, &dir, &first, false)?;
    assert!(matches!(rebuilt, Warmth::Rebuilt(_)), "{rebuilt:?}");
    git(&dir, &["reset", "-q", "--hard", &first])?;
    assert_eq!(
        std::fs::read_to_string(dir.join("target/built")).ok(),
        Some("artifact".into())
    );
    for d in [&repo, &work] {
        drop(std::fs::remove_dir_all(d));
    }
    Ok(())
}

/// #2711 R2-4: a lock taken on a file that a cleanup pass unlinked meanwhile is not a lock; the taker
/// opens the path again and locks the file a later taker will see.
#[test]
fn a_lock_on_an_unlinked_file_is_retaken_on_the_path() -> Result<(), String> {
    let work = tmp("gate-unlink")?;
    let dir = work.join("xtask-gate-0");
    let lock = dir.with_extension("lock");
    let first = lock_gate(&dir)?.ok_or("lock")?;
    std::fs::remove_file(&lock).map_err(|e| e.to_string())?;
    // The old holder still has its (now unlinked) inode locked; a new taker gets the new file.
    let second = lock_gate(&dir)?.ok_or("a new file at the path is free")?;
    assert!(lock_gate(&dir)?.is_none(), "and it is held");
    drop((first, second));
    drop(std::fs::remove_dir_all(&work));
    Ok(())
}

/// #2711 R2-2: the gate shares the driver's process group, so a signal to the group (Ctrl-C, a
/// closed terminal, a harness stopping the task) stops it; no group file is kept.
#[test]
fn a_signal_to_the_drivers_group_stops_the_gate() -> Result<(), String> {
    use std::os::unix::process::CommandExt as _;
    /// Kills the driver's group and the fake gate however the test ends.
    struct Cleanup(Option<std::process::Child>, PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            if let Some(driver) = self.0.as_mut() {
                drop(
                    Command::new("kill")
                        .args(["-KILL", "--", &format!("-{}", driver.id())])
                        .status(),
                );
                drop(driver.wait());
            }
            if let Ok(pid) = std::fs::read_to_string(&self.1) {
                drop(Command::new("kill").args(["-KILL", pid.trim()]).status());
            }
        }
    }
    let dir = tmp("ember-signal")?;
    let (root, bin, work) = (dir.join("root"), dir.join("bin"), dir.join("work"));
    for d in [&root, &bin, &work] {
        std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
    }
    git(&root, &["init", "-q", "-b", "main"])?;
    put(&root.join("rust-toolchain.toml"), "")?;
    commit(&root, "rust-toolchain.toml", "")?;
    git(&root, &["checkout", "-q", "-b", "pr"])?;
    commit(&root, "b.txt", "pr\n")?;
    git(&root, &["update-ref", "refs/pull/7/head", "HEAD"])?;
    git(&root, &["checkout", "-q", "main"])?;
    let head = rev(&root, "pr")?;
    let gh = format!(
        "case \"$1 $2\" in\n'repo view') echo owner/name;;\n'pr view') printf '{head}\\tmain\\n';;\n*) exit 0;;\nesac"
    );
    exe(&bin, "gh", &gh)?;
    let pid = dir.join("gate.pid");
    // The fake gate is the sleeping process itself: its pid file is the proof it runs.
    exe(
        &bin,
        "cargo",
        &format!("echo $$ > {}; exec perl -e 'sleep 600'", pid.display()),
    )?;
    let url = "https://github.com/owner/name.git";
    let mut cleanup = Cleanup(None, pid.clone());
    cleanup.0 = Some(
        Command::new(env!("CARGO_BIN_EXE_xtask"))
            .args(["merge", "7"])
            .current_dir(&root)
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("FIXTURE_MERGE_DIR", &work)
            .env("CARGO_HOME", dir.join("cargo-home"))
            .env("GIT_CONFIG_COUNT", "1")
            .env(
                "GIT_CONFIG_KEY_0",
                format!("url.{}.insteadOf", root.display()),
            )
            .env("GIT_CONFIG_VALUE_0", url)
            .env_remove("TESTSLOT")
            .process_group(0)
            .spawn()
            .map_err(|e| e.to_string())?,
    );
    let gate_pid = || {
        std::fs::read_to_string(&pid)
            .unwrap_or_default()
            .trim()
            .to_owned()
    };
    within("the fake gate runs", || {
        let gate = gate_pid();
        !gate.is_empty() && !ps_dead(&dir, &gate)
    })?;
    let group = format!("-{}", cleanup.0.as_ref().map_or(0, std::process::Child::id));
    let status = Command::new("kill")
        .args(["-INT", "--", &group])
        .status()
        .map_err(|e| e.to_string())?;
    assert!(status.success());
    if let Some(driver) = cleanup.0.as_mut() {
        driver.wait().map_err(|e| e.to_string())?;
    }
    within("the gate died with the group", || {
        ps_dead(&dir, &gate_pid())
    })?;
    drop(std::fs::remove_dir_all(&dir));
    Ok(())
}

fn dead_111(_root: &Path, pid: &str) -> bool {
    pid == "111111"
}

fn ps_cannot_run(_root: &Path, _pid: &str) -> bool {
    false
}

#[test]
fn reap_dead_removes_only_worktrees_the_probe_says_are_dead() -> Result<(), String> {
    let repo = repo("reap")?;
    let work = tmp("reap-work")?;
    let (dead, live, other) = (
        work.join("xtask-merge-9-111111"),
        work.join("xtask-merge-8-222222"),
        work.join("not-ours-111111"),
    );
    for dir in [&dead, &live, &other] {
        git(
            &repo,
            &["worktree", "add", "-q", "--detach", &dir.to_string_lossy()],
        )?;
    }
    // A `ps` that cannot run proves nothing: every worktree stays.
    reap_dead(&repo, &work, ps_cannot_run);
    assert!(dead.exists() && live.exists() && other.exists());
    reap_dead(&repo, &work, dead_111);
    assert!(!dead.exists(), "a dead run's worktree is removed");
    assert!(
        live.exists() && other.exists(),
        "a live run's and a foreign directory stay"
    );
    drop(std::fs::remove_dir_all(&repo));
    drop(std::fs::remove_dir_all(&work));
    Ok(())
}

fn exe(dir: &Path, name: &str, body: &str) -> Result<(), String> {
    let path = dir.join(name);
    put(&path, &format!("#!/bin/sh\n{body}\n"))?;
    Command::new("chmod")
        .arg("+x")
        .arg(&path)
        .status()
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Runs `xtask merge 7 --merge --subject Subj` against a local repository standing in for
/// `owner/name`, with a fake `gh` and `cargo` first on PATH. Returns the exit code, stderr and
/// the directory holding the records.
fn run_binary(fail_gh: bool, with_gh: bool) -> Result<(Option<i32>, String, PathBuf), String> {
    run_binary_held(fail_gh, with_gh, false)
}

/// [`run_binary`]; with `held`, this test holds the driver's gate lock while the binary runs.
fn run_binary_held(
    fail_gh: bool,
    with_gh: bool,
    held: bool,
) -> Result<(Option<i32>, String, PathBuf), String> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let dir = tmp(&format!("ember-{}", NEXT.fetch_add(1, Ordering::SeqCst)))?;
    run_binary_gate(&dir, fail_gh, with_gh, held, None, None)
}

fn run_binary_gate(
    dir: &Path,
    fail_gh: bool,
    with_gh: bool,
    held: bool,
    burst: Option<&Path>,
    mode: Option<&str>,
) -> Result<(Option<i32>, String, PathBuf), String> {
    let (code, _, stderr, dir) =
        run_binary_pr(dir, fail_gh, with_gh, held, burst, mode, ("b.txt", ""))?;
    Ok((code, stderr, dir))
}

/// [`run_binary_gate`] where the PR adds `pr.0` and `gh` reads `pr.1` as the head's `required`
/// status (`state<TAB>description`, empty for none). Main holds one crate, `crates/a`. Returns
/// the exit code, stdout, stderr and `dir`.
fn run_binary_pr(
    dir: &Path,
    fail_gh: bool,
    with_gh: bool,
    held: bool,
    burst: Option<&Path>,
    mode: Option<&str>,
    pr: (&str, &str),
) -> Result<(Option<i32>, String, String, PathBuf), String> {
    run_binary_with(dir, (fail_gh, with_gh, held), burst, mode, pr, |binary| {
        binary.args(["merge", "7", "--merge", "--subject", "Subj"]);
    })
}

fn run_binary_with(
    dir: &Path,
    (fail_gh, with_gh, held): (bool, bool, bool),
    burst: Option<&Path>,
    mode: Option<&str>,
    pr: (&str, &str),
    configure: impl FnOnce(&mut Command),
) -> Result<(Option<i32>, String, String, PathBuf), String> {
    let (root, bin, work) = (dir.join("root"), dir.join("bin"), dir.join("work"));
    for d in [
        &root,
        &bin,
        &work,
        &root.join("crates/a/src"),
        &root.join("docs"),
    ] {
        std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
    }
    git(&root, &["init", "-q", "-b", "main"])?;
    put(&root.join("rust-toolchain.toml"), "")?;
    commit(&root, "rust-toolchain.toml", "")?;
    commit(&root, "crates/a/Cargo.toml", "[package]\nname = \"a\"\n")?;
    git(&root, &["checkout", "-q", "-b", "pr"])?;
    commit(&root, pr.0, "pr\n")?;
    git(&root, &["update-ref", "refs/pull/7/head", "HEAD"])?;
    git(&root, &["checkout", "-q", "main"])?;
    let head = rev(&root, "pr")?;
    let rec = dir.join("gh.rec");
    let gh = format!(
        "case \"$1 $2\" in\n'repo view') echo owner/name;;\n'pr view') printf '{head}\\tmain\\n';;\n'api repos/owner/name/commits/'*) printf '%s' \"$GH_STATUS\";;\n*) echo \"$@\" >> {}; [ -n \"$GH_FAIL\" ] && {{ echo boom >&2; exit 2; }}; if [ \"$1 $2\" = 'pr merge' ]; then git merge --squash \"$9\" >/dev/null && git -c user.name=t -c user.email=t@t commit -qm \"${{11}}\" || exit 2; fi; exit 0;;\nesac",
        rec.display()
    );
    if with_gh {
        exe(&bin, "gh", &gh)?;
    }
    let cargo = format!(
        "echo \"$PWD $CARGO_TARGET_DIR ${{PATH%%:*}} $*\" >> {}; echo 'step fmt: ok (0.1s)'; echo 'check-result: ok=1 failed=0 not_run=0'",
        dir.join("cargo.rec").display()
    );
    exe(&bin, "cargo", &cargo)?;
    let mut path = bin.display().to_string();
    path.push_str(":/usr/bin:/bin");
    let url = "https://github.com/owner/name.git";
    let guard = if held {
        Some(lock_gate(&gate_dir(&root, &work))?.ok_or("lock")?)
    } else {
        None
    };
    let mut binary = Command::new(env!("CARGO_BIN_EXE_xtask"));
    binary.env_remove("FIXTURE_TRAIN_BURST");
    binary.env_remove("FIXTURE_TRAIN_GATE");
    if let Some(burst) = burst {
        binary.env("FIXTURE_TRAIN_BURST", burst);
    }
    if let Some(mode) = mode {
        binary.env("FIXTURE_TRAIN_GATE", mode);
    }
    configure(&mut binary);
    let out = binary
        .current_dir(&root)
        .env("PATH", path)
        .env("FIXTURE_MERGE_DIR", &work)
        .env("CARGO_HOME", dir.join("cargo-home"))
        .env("GH_FAIL", if fail_gh { "1" } else { "" })
        .env("GH_STATUS", pr.1)
        .env("GIT_CONFIG_COUNT", "1")
        .env(
            "GIT_CONFIG_KEY_0",
            format!("url.{}.insteadOf", root.display()),
        )
        .env("GIT_CONFIG_VALUE_0", url)
        .env_remove("TESTSLOT")
        .output()
        .map_err(|e| e.to_string())?;
    drop(guard);
    Ok((
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        dir.to_path_buf(),
    ))
}

const LOSS_RECORD: &str = "lost i-0123456789abcdef0 result-lost warm";
const GREEN_RESULT: &str = "echo 'check-result: ok=1 failed=0 not_run=0'";

struct RemoteLoss {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    calls: Vec<String>,
    logs: Vec<String>,
    statuses: String,
    local: bool,
}

fn remote_loss(
    record: &str,
    first: &str,
    second: &str,
    args: &[&str],
) -> Result<RemoteLoss, String> {
    let temp = TempDir::new().map_err(|e| e.to_string())?;
    let dir = temp.path();
    let calls = dir.join("attempts");
    let stale = dir.join("stale-loss");
    put(&stale, &format!("{LOSS_RECORD}\n"))?;
    exe(
        dir,
        "burst",
        &format!(
            r#"set -e
n=$(awk 'END {{print NR}}' '{calls}' 2>/dev/null || echo 0)
tree=$(git rev-parse 'HEAD^{{tree}}')
printf '%s|%s|%s|%s|%s\n' "$BURST_WARM_MAX" "$BURST_OOM_RETRY" "$BURST_ARCH" "$tree" "$*" >> '{calls}'
if [ "$n" = 1 ]; then
  {second}
else
  if [ -n "$BURST_LOST_FILE" ] && [ ! -e "$BURST_LOST_FILE" ] && [ -n '{record}' ]; then
    printf '%s\n' '{record}' > "$BURST_LOST_FILE"
  fi
  echo 'first remote attempt'
  {first}
  exit 76
fi"#,
            calls = calls.display()
        ),
    )?;
    let subjects = dir.join("subjects");
    put(&subjects, "Subj (#7)\n")?;
    let path = if args.contains(&"--subject") {
        std::fs::create_dir_all(dir.join("root/crates/kiln/src")).map_err(|e| e.to_string())?;
        "crates/kiln/src/lib.rs"
    } else {
        "crates/a/src/lib.rs"
    };
    let (code, stdout, stderr, _) = run_binary_with(
        dir,
        (false, true, false),
        Some(&dir.join("burst")),
        None,
        (path, ""),
        |binary| {
            binary.args(args);
            if args.contains(&"--subjects") {
                binary.arg(&subjects);
            }
            binary
                .env("BURST_WARM_MAX", "6")
                .env("BURST_OOM_RETRY", "0")
                .env("BURST_ARCH", "arm64")
                .env("BURST_LOST_FILE", &stale);
        },
    )?;
    assert_eq!(
        std::fs::read_to_string(stale).map_err(|e| e.to_string())?,
        format!("{LOSS_RECORD}\n")
    );
    let calls = std::fs::read_to_string(calls).unwrap_or_default();
    let logs = std::fs::read_dir(dir.join("root/target/xtask/merge"))
        .map_err(|e| format!("{stderr}\n{e}"))?
        .map(|entry| std::fs::read_to_string(entry?.path()))
        .collect::<Result<_, _>>()
        .map_err(|e| e.to_string())?;
    assert!(!calls.is_empty(), "no burst calls: {logs:?}");
    Ok(RemoteLoss {
        code,
        stdout,
        stderr,
        calls: calls.lines().map(str::to_owned).collect(),
        logs,
        statuses: std::fs::read_to_string(dir.join("gh.rec")).unwrap_or_default(),
        local: dir.join("cargo.rec").exists(),
    })
}

#[test]
fn single_remote_loss_retries_same_inputs_in_both_modes() -> Result<(), String> {
    for (record, cause, args, merge) in [
        (LOSS_RECORD, "result-lost", &["merge", "7"][..], false),
        (
            "no-answer i-0123456789abcdef0 spot-reclaim fresh",
            "spot-reclaim",
            &["merge", "7", "--merge", "--subject", "Subj"][..],
            true,
        ),
    ] {
        let second = format!("echo 'second remote attempt'\n{GREEN_RESULT}");
        let run = remote_loss(record, ":", &second, args)?;
        assert_eq!(run.code, Some(0), "{}\n{}", run.stdout, run.stderr);
        let notice = format!("PR #7 remote gate result lost ({cause}), starting one retry");
        assert_eq!(
            run.stdout.lines().filter(|line| *line == notice).count(),
            1,
            "{}",
            run.stdout
        );
        let [first, second] = run.calls.as_slice() else {
            return Err(format!("expected two remote attempts: {:?}", run.calls));
        };
        assert_eq!(first.strip_prefix("6|0|"), second.strip_prefix("0|1|"));
        let arch = if merge { "x86_64" } else { "arm64" };
        assert!(
            first.starts_with(&format!("6|0|{arch}|"))
                && second.starts_with(&format!("0|1|{arch}|")),
            "{first}\n{second}"
        );
        assert_eq!(run.logs.len(), 2);
        assert!(
            run.logs
                .iter()
                .any(|log| log.contains("first remote attempt"))
        );
        let retry = run
            .logs
            .iter()
            .find(|log| log.contains("second remote attempt"))
            .ok_or("missing retry log")?;
        let digest = sha256_hex(retry);
        assert_eq!(
            run.statuses.matches("/statuses/").count(),
            1,
            "{}",
            run.statuses
        );
        assert!(run.statuses.contains("state=success -f description="));
        assert!(run.statuses.contains(&format!("log:sha256:{digest}")));
        assert_eq!(run.statuses.contains("pr merge "), merge);
        assert!(!run.local);
    }
    Ok(())
}

#[test]
fn single_remote_loss_rejects_red_refused_or_invalid_retry() -> Result<(), String> {
    for outcome in [
        "exit 75",
        "exit 76",
        "echo 'check-result: ok=1 failed=1 not_run=0'; exit 1",
        "echo 'check-result: ok=1 failed=0 not_run=0 held=1'",
        "echo 'check-result: ok=1 failed=0'",
    ] {
        let second = format!("echo 'second remote attempt'\n{outcome}");
        let run = remote_loss(
            LOSS_RECORD,
            ":",
            &second,
            &["merge", "7", "--merge", "--subject", "Subj"],
        )?;
        assert_eq!(run.calls.len(), 2, "{outcome}: {}", run.stdout);
        assert_eq!(run.code, Some(1), "{outcome}: {}", run.stderr);
        assert_eq!(run.logs.len(), 2);
        assert!(
            run.logs
                .iter()
                .any(|log| log.contains("first remote attempt"))
        );
        let retry = run
            .logs
            .iter()
            .find(|log| log.contains("second remote attempt"))
            .ok_or("missing retry log")?;
        assert!(
            run.statuses
                .contains(&format!("log:sha256:{}", sha256_hex(retry)))
        );
        assert!(!run.local && !run.statuses.contains("pr merge "));
        assert_eq!(run.statuses.matches("state=failure").count(), 1);
        assert!(!run.statuses.contains("state=success"));
    }
    Ok(())
}

#[test]
fn single_remote_loss_does_not_report_first_attempt_flakes() -> Result<(), String> {
    let first = "mkdir -p target/nextest/pr\n\
        echo '<testsuites><testsuite name=\"it\"><testcase name=\"stale\"><flakyFailure/></testcase></testsuite></testsuites>' > target/nextest/pr/junit.xml";
    let second = format!("test ! -e target/nextest/pr/junit.xml\n{GREEN_RESULT}");
    let run = remote_loss(LOSS_RECORD, first, &second, &["merge", "7"])?;
    assert_eq!(run.code, Some(0), "{}\n{}", run.stdout, run.stderr);
    assert!(!run.stdout.contains("flake:"), "{}", run.stdout);
    Ok(())
}

#[test]
fn single_remote_loss_vetoes_invalid_evidence_or_prior_verdict() -> Result<(), String> {
    for (record, first) in [
        ("", ":"),
        ("lost invalid result-lost fresh", ":"),
        ("lost i-0123456789abcdef0 spot-reclaim warm", ":"),
        ("no-answer i-0123456789abcdef0 result-lost warm", ":"),
        ("no-answer i-0123456789abcdef0 other warm", ":"),
        ("lost i-0123456789abcdef0 result-lost unknown", ":"),
        ("lost i-0123456789abcdef0 result-lost warm extra", ":"),
        (
            "lost i-0123456789abcdef0 result-lost warm\nlost i-0123456789abcdef0 result-lost warm",
            ":",
        ),
        (LOSS_RECORD, "echo 'step fmt: FAIL (1s)'"),
        (LOSS_RECORD, "echo 'step fmt: ERROR failed to start'"),
        (LOSS_RECORD, "echo 'step test: not run'"),
        (LOSS_RECORD, GREEN_RESULT),
        (LOSS_RECORD, "echo 'check-result:'"),
        (
            LOSS_RECORD,
            "echo 'BURST_RETRY_OOM instance=i-0123456789abcdef0'",
        ),
    ] {
        let run = remote_loss(record, first, GREEN_RESULT, &["merge", "7"])?;
        assert_eq!(run.calls.len(), 1, "{record}, {first}: {}", run.stdout);
        assert_eq!(run.code, Some(1), "{}", run.stderr);
        assert_eq!(run.logs.len(), 1);
        assert!(!run.local && !run.statuses.contains("pr merge "));
        assert_eq!(run.statuses.matches("state=failure").count(), 1);
    }
    Ok(())
}

#[test]
fn single_remote_loss_spends_only_one_retry_across_a_base_move() -> Result<(), String> {
    let second = format!(
        r#"main=$(git rev-parse --path-format=absolute --git-common-dir)/..
echo moved > "$main/moved"
git -C "$main" add moved
git -C "$main" -c user.name=t -c user.email=t@t commit -qm move-tree
{GREEN_RESULT}"#
    );
    let run = remote_loss(
        LOSS_RECORD,
        ":",
        &second,
        &["merge", "7", "--merge", "--subject", "Subj"],
    )?;
    assert_eq!(run.calls.len(), 3, "{}\n{}", run.stdout, run.stderr);
    assert_ne!(run.calls.first(), run.calls.last());
    assert_eq!(run.code, Some(1));
    assert!(!run.local && !run.statuses.contains("pr merge "));
    assert_eq!(run.statuses.matches("state=success").count(), 1);
    assert_eq!(run.statuses.matches("state=failure").count(), 1);
    Ok(())
}

#[test]
fn single_remote_loss_policy_leaves_the_serial_train_on_one_attempt() -> Result<(), String> {
    let run = remote_loss(
        LOSS_RECORD,
        ":",
        GREEN_RESULT,
        &["merge", "--train", "7", "--subjects"],
    )?;
    assert_eq!(run.calls.len(), 1, "{}\n{}", run.stdout, run.stderr);
    assert_eq!(run.code, Some(1), "{}", run.stderr);
    assert!(!run.local && !run.statuses.contains("pr merge "));
    Ok(())
}

#[test]
fn system_gate_uses_remote_unless_forced_local_or_unconfigured() -> Result<(), String> {
    let burst =
        "echo \"$*\" > burst.rec; echo 'check-result: ok=1 failed=0 not_run=0'; echo 'burst: done'";
    let unusable = "gate: local (FIXTURE_TRAIN_BURST is not an executable file)";
    for (name, local, note) in [
        (Some("burst"), false, "gate: remote via "),
        (
            Some("burst"),
            true,
            "gate: local (FIXTURE_TRAIN_GATE=local)",
        ),
        (None, false, "gate: local (FIXTURE_TRAIN_BURST is unset)"),
        (Some("non-executable"), false, unusable),
        (Some("missing"), false, unusable),
        (Some("directory"), false, unusable),
    ] {
        let temp = TempDir::new().map_err(|e| e.to_string())?;
        exe(temp.path(), "burst", burst)?;
        put(&temp.path().join("non-executable"), burst)?;
        std::fs::create_dir(temp.path().join("directory")).map_err(|e| e.to_string())?;
        let selected = name.map(|name| temp.path().join(name));
        let (code, stderr, dir) = run_binary_gate(
            temp.path(),
            false,
            true,
            false,
            selected.as_deref(),
            local.then_some("local"),
        )?;
        assert_eq!(code, Some(0), "{stderr}");
        let remote = name == Some("burst") && !local;
        assert_eq!(dir.join("cargo.rec").exists(), !remote);
        let gate = gate_dir(&dir.join("root"), &dir.join("work"));
        assert_eq!(gate.join("burst.rec").exists(), remote);
        if remote {
            let args =
                std::fs::read_to_string(gate.join("burst.rec")).map_err(|e| e.to_string())?;
            let base = rev(&dir.join("root"), "main^1")?;
            assert_eq!(
                args.trim(),
                format!("run -- cargo xtask check pr --train --base {base}")
            );
        }
        let mut logs =
            std::fs::read_dir(dir.join("root/target/xtask/merge")).map_err(|e| e.to_string())?;
        let log = logs
            .next()
            .ok_or("no gate log")?
            .map_err(|e| e.to_string())?
            .path();
        let text = std::fs::read_to_string(log).map_err(|e| e.to_string())?;
        assert!(text.contains(note), "{text}");
    }
    Ok(())
}

#[test]
fn system_gate_setting_ignores_case_and_refuses_unknown_values() -> Result<(), String> {
    let burst =
        "echo \"$*\" > burst.rec; echo 'check-result: ok=1 failed=0 not_run=0'; echo 'burst: done'";
    for (value, remote) in [
        (" Local ", Some(false)),
        ("REMOTE", Some(true)),
        ("bogus", None),
    ] {
        let temp = TempDir::new().map_err(|e| e.to_string())?;
        exe(temp.path(), "burst", burst)?;
        let selected = temp.path().join("burst");
        let (code, stderr, dir) = run_binary_gate(
            temp.path(),
            false,
            true,
            false,
            Some(selected.as_path()),
            Some(value),
        )?;
        let gate = gate_dir(&dir.join("root"), &dir.join("work"));
        if let Some(remote) = remote {
            assert_eq!(code, Some(0), "{value}: {stderr}");
            assert_eq!(gate.join("burst.rec").exists(), remote, "{value}");
        } else {
            assert_ne!(code, Some(0), "{value}: {stderr}");
            assert!(
                stderr.contains("FIXTURE_TRAIN_GATE must be local or remote"),
                "{stderr}"
            );
            assert!(!gate.join("burst.rec").exists());
        }
    }
    Ok(())
}

fn rev(dir: &Path, name: &str) -> Result<String, String> {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["rev-parse", name])
        .output()
        .map_err(|e| e.to_string())?;
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

#[test]
fn the_binary_posts_the_status_and_merges_through_gh_in_the_drivers_gate_target()
-> Result<(), String> {
    let (code, stderr, dir) = run_binary(false, true)?;
    assert_eq!(code, Some(0), "{stderr}");
    let head = rev(&dir.join("root"), "pr")?;
    let rec = std::fs::read_to_string(dir.join("gh.rec")).map_err(|e| e.to_string())?;
    let lines: Vec<&str> = rec.lines().collect();
    let status = format!(
        "api repos/owner/name/statuses/{head} -f context=required -f state=success -f description=train:"
    );
    assert!(
        lines.first().is_some_and(|l| l.starts_with(&status)),
        "{rec}"
    );
    let flags = "--squash --delete-branch --match-head-commit";
    assert_eq!(
        lines.get(1).copied(),
        Some(format!("pr merge 7 -R owner/name {flags} {head} --subject Subj").as_str())
    );
    // The gate ran in the driver's fixed worktree with its target directory inside it (#2711).
    let cargo = std::fs::read_to_string(dir.join("cargo.rec")).map_err(|e| e.to_string())?;
    let target = cargo.split_whitespace().nth(1).unwrap_or_default();
    let fixed = gate_dir(&dir.join("root"), &dir.join("work"));
    assert_eq!(target, fixed.join("target").to_string_lossy(), "{cargo}");
    assert!(!target.contains("target/merge"));
    // The gate is `xtask check pr --train --base <base tip>`, and rustup's proxy dir leads its PATH.
    let base = rev(&dir.join("root"), "main^1")?;
    let words: Vec<&str> = cargo.split_whitespace().collect();
    assert_eq!(
        words.get(3..),
        Some(&["xtask", "check", "pr", "--train", "--base", base.as_str()][..])
    );
    let home_bin = dir.join("cargo-home/bin");
    assert_eq!(words.get(2).copied(), home_bin.to_str());
    // One log under the checkout's target/xtask/merge, headed by the worktree line that stderr
    // also prints; the fixed worktree and its lock file stay for the next gate, and no group
    // file is left.
    let line = format!("gate worktree: added {}", fixed.display());
    assert!(stderr.contains(&line), "{stderr}");
    let logs: Vec<PathBuf> = std::fs::read_dir(dir.join("root/target/xtask/merge"))
        .map_err(|e| e.to_string())?
        .map(|entry| entry.map(|e| e.path()).map_err(|e| e.to_string()))
        .collect::<Result<_, _>>()?;
    assert_eq!(logs.len(), 1);
    let log = std::fs::read_to_string(&logs[0]).map_err(|e| e.to_string())?;
    assert!(log.starts_with(&format!("{line}\n")), "{log}");
    let mut left: Vec<PathBuf> = std::fs::read_dir(dir.join("work"))
        .map_err(|e| e.to_string())?
        .map(|entry| entry.map(|e| e.path()).map_err(|e| e.to_string()))
        .collect::<Result<_, _>>()?;
    left.sort();
    assert_eq!(left, [fixed.clone(), fixed.with_extension("lock")]);
    drop(std::fs::remove_dir_all(&dir));
    Ok(())
}

/// #2711 F6: a gate that finds the driver's worktree held runs cold in a per-run worktree, says
/// so on stderr and in its log, leaves the fixed worktree alone and removes its own.
#[test]
fn a_gate_that_finds_the_worktree_held_runs_cold_and_says_so() -> Result<(), String> {
    let (code, stderr, dir) = run_binary_held(false, true, true)?;
    assert_eq!(code, Some(0), "{stderr}");
    let fixed = gate_dir(&dir.join("root"), &dir.join("work"));
    let cold = dir.join("work/xtask-merge-7-");
    assert!(stderr.contains("gate worktree: cold "), "{stderr}");
    assert!(
        stderr.contains(&format!(
            "({} is held by pid {})",
            fixed.display(),
            std::process::id()
        )),
        "{stderr}"
    );
    let cargo = std::fs::read_to_string(dir.join("cargo.rec")).map_err(|e| e.to_string())?;
    let target = cargo.split_whitespace().nth(1).unwrap_or_default();
    assert!(target.starts_with(&cold.display().to_string()), "{cargo}");
    let logs: Vec<PathBuf> = std::fs::read_dir(dir.join("root/target/xtask/merge"))
        .map_err(|e| e.to_string())?
        .map(|entry| entry.map(|e| e.path()).map_err(|e| e.to_string()))
        .collect::<Result<_, _>>()?;
    let log = std::fs::read_to_string(logs.first().ok_or("no log")?).map_err(|e| e.to_string())?;
    assert!(log.starts_with("gate worktree: cold "), "{log}");
    let left: Vec<PathBuf> = std::fs::read_dir(dir.join("work"))
        .map_err(|e| e.to_string())?
        .map(|entry| entry.map(|e| e.path()).map_err(|e| e.to_string()))
        .collect::<Result<_, _>>()?;
    assert_eq!(
        left,
        [fixed.with_extension("lock")],
        "no fixed tree, no cold tree"
    );
    drop(std::fs::remove_dir_all(&dir));
    Ok(())
}

#[test]
fn the_binary_exits_2_with_ghs_stderr_when_gh_fails_or_is_missing() -> Result<(), String> {
    let (code, stderr, dir) = run_binary(true, true)?;
    assert_eq!((code, stderr.contains("boom")), (Some(2), true), "{stderr}");
    drop(std::fs::remove_dir_all(&dir));
    let (code, stderr, dir) = run_binary(false, false)?;
    assert_eq!(code, Some(2), "{stderr}");
    assert!(stderr.contains("gh"), "{stderr}");
    drop(std::fs::remove_dir_all(&dir));
    Ok(())
}

#[test]
fn ps_dead_is_true_for_a_reaped_child_and_false_for_this_process() -> Result<(), String> {
    let mut child = Command::new("true").spawn().map_err(|e| e.to_string())?;
    let pid = child.id().to_string();
    child.wait().map_err(|e| e.to_string())?;
    let root = tmp("ps-dead")?;
    assert!(ps_dead(&root, &pid));
    assert!(!ps_dead(&root, &std::process::id().to_string()));
    drop(std::fs::remove_dir_all(&root));
    Ok(())
}

#[test]
fn held_steps_with_a_code_diff_are_refused_through_the_host() -> Result<(), String> {
    let dir = tmp("held-host")?;
    let log = dir.join("gate.log");
    for (changed, held, want) in [
        ("docs/x.md\ncrates/a/src/lib.rs\n", 2, 1),
        ("Cargo.toml", 2, 1),
        ("Cargo.lock", 2, 1),
        ("crates/a/src/lib.rs", 0, 0),
        ("docs/testing.md\nREADME.md\n", 2, 0),
        ("crates-notes.md", 2, 0),
    ] {
        let text = format!(
            "check-result: ok=4 failed=0 not_run=0 held={held}\n    Finished dev profile\n"
        );
        put(&log, &text)?;
        let mut stub = Stub::new(&[BASE]);
        stub.changed = changed.into();
        stub.log = Some(log.clone());
        assert_eq!(run(&mut stub, Some("S")), want, "{changed}, held={held}");
        assert_eq!(stub.count("gh pr merge"), usize::from(want == 0));
        assert!(stub.calls.contains(&format!("paths {BASE}")));
        let status = stub.calls.iter().find(|c| c.starts_with("gh api")).unwrap();
        if want == 1 {
            assert!(status.contains("state=failure"), "{status}");
            let text = std::fs::read_to_string(&log).map_err(|e| e.to_string())?;
            assert!(
                text.contains("refused: held steps hide a code change"),
                "{text}"
            );
            let sum = sha256_hex(text.as_bytes());
            assert!(status.contains(&format!("log:sha256:{sum}")), "{status}");
        } else {
            assert!(status.contains("state=success"), "{status}");
            assert_eq!(
                std::fs::read_to_string(&log).map_err(|e| e.to_string())?,
                text
            );
        }
    }
    std::fs::remove_dir_all(dir).map_err(|e| e.to_string())
}

#[test]
fn the_refusal_note_lands_in_the_log_and_turns_it_red() -> Result<(), String> {
    let log = tmp("held-note")?.join("gate.log");
    let ok = "check-result: ok=4 failed=0 not_run=0 held=2\n";
    put(&log, ok)?;
    assert!(is_green(0, ok));
    note_held_refusal(&log)?;
    let text = std::fs::read_to_string(&log).map_err(|e| e.to_string())?;
    assert!(
        text.starts_with(ok) && text.ends_with("or Cargo.lock)\n"),
        "{text}"
    );
    assert!(!is_green(0, &text));
    Ok(())
}

/// Lowercase hex of the SHA-256 of `data`; the 0.11 output array has no `LowerHex`.
fn sha256_hex(data: impl AsRef<[u8]>) -> String {
    use sha2::{Digest as _, Sha256};

    let mut out = String::with_capacity(64);
    for byte in Sha256::digest(data) {
        for nibble in [byte >> 4, byte & 0x0f] {
            // A nibble is at most 15, so the digit always exists.
            out.push(char::from_digit(u32::from(nibble), 16).unwrap_or('0'));
        }
    }
    out
}

/// The `required` description the gate posts for the stub's merged tree on base `BASE`.
fn bound(sum: &str) -> String {
    format!("train:abcdef012345,basetree:{BASE:.12},log:sha256:{sum}")
}

/// D374 (7): a `success` bound to this merged tree and base tree is reused: no gate, no new
/// status, no flake read, and the merge goes ahead; a dry run stops there with 0.
#[test]
fn a_matching_success_status_is_reused_without_a_gate() -> Result<(), String> {
    for subject in [Some("S"), None] {
        let mut stub = Stub::new(&[BASE]);
        stub.status = Ok(Some(("success".to_owned(), bound("beef"))));
        let mut out = Vec::new();
        assert_eq!(run_merge(7, subject, &mut stub, &mut out)?, 0);
        let text = String::from_utf8(out).map_err(|e| e.to_string())?;
        assert!(
            text.contains(&format!("required: reused {}\n", bound("beef"))),
            "{text}"
        );
        assert_eq!(stub.count(&format!("status {HEAD}")), 1, "{:?}", stub.calls);
        assert_eq!(stub.count("gate"), 0, "{:?}", stub.calls);
        assert_eq!(stub.count("gh api"), 0, "{:?}", stub.calls);
        assert_eq!(stub.junit_reads, 0);
        assert_eq!(
            stub.count("gh pr merge"),
            usize::from(subject.is_some()),
            "{:?}",
            stub.calls
        );
    }
    Ok(())
}

/// Any other status gates as before: another base tree or merged tree, a description that only
/// starts like the bound one, a state other than `success`, no status, or an unreadable one.
#[test]
fn a_status_for_another_tree_or_state_gates_again() -> Result<(), String> {
    let other_base = "train:abcdef012345,basetree:999999999999,log:sha256:beef".to_owned();
    let other_tree = format!("train:000000000000,basetree:{BASE:.12},log:sha256:beef");
    let no_comma = format!("train:abcdef012345,basetree:{BASE:.12}");
    let cases: [Result<Option<(String, String)>, String>; 7] = [
        Ok(Some(("success".to_owned(), other_base))),
        Ok(Some(("success".to_owned(), other_tree))),
        Ok(Some(("success".to_owned(), no_comma))),
        Ok(Some(("failure".to_owned(), bound("beef")))),
        Ok(Some(("pending".to_owned(), bound("beef")))),
        Ok(None),
        Err("gh: boom".to_owned()),
    ];
    for status in cases {
        let mut stub = Stub::new(&[BASE]);
        stub.status = status.clone();
        let mut out = Vec::new();
        assert_eq!(
            run_merge(7, Some("S"), &mut stub, &mut out)?,
            0,
            "{status:?}"
        );
        let text = String::from_utf8(out).map_err(|e| e.to_string())?;
        assert_eq!(stub.count("gate"), 1, "{status:?}: {:?}", stub.calls);
        assert!(!text.contains("required: reused"), "{status:?}: {text}");
        let posted = stub.calls.iter().find(|c| c.starts_with("gh api"));
        assert!(
            posted.is_some_and(|c| c.ends_with(&format!("description={} ", bound("feed")))),
            "{status:?}: {:?}",
            stub.calls
        );
        assert_eq!(stub.count("gh pr merge"), 1, "{status:?}");
        assert_eq!(
            text.contains("required: status unread (gh: boom); gating\n"),
            status.is_err(),
            "{text}"
        );
    }
    Ok(())
}

/// The system host reads the head's `required` status through `gh`: a bound `success` skips
/// cargo and merges; one for another base tree runs the gate.
#[test]
fn the_binary_reuses_a_bound_success_status_and_gates_on_another() -> Result<(), String> {
    for reuse in [true, false] {
        let temp = TempDir::new().map_err(|e| e.to_string())?;
        let dir = temp.path();
        // The same repository the run builds: its merged tree and base tree name the status.
        let (code, _, _, _) = run_binary_pr(dir, false, true, false, None, None, ("b.txt", ""))?;
        assert_eq!(code, Some(0));
        let root = dir.join("root");
        let base = rev(&root, "main^1")?;
        let base_tree = rev(&root, &format!("{base}^{{tree}}"))?;
        let tree = rev(&root, concat!("main^", "{tree}"))?;
        let base_tree = if reuse { base_tree } else { "9".repeat(40) };
        let status = format!("success\ttrain:{tree:.12},basetree:{base_tree:.12},log:sha256:00");
        let again = dir.join("again");
        let (code, stdout, stderr, again) =
            run_binary_pr(&again, false, true, false, None, None, ("b.txt", &status))?;
        assert_eq!(code, Some(0), "{stderr}");
        assert_eq!(
            stdout.contains("required: reused train:"),
            reuse,
            "{stdout}"
        );
        assert_eq!(again.join("cargo.rec").exists(), !reuse, "{stdout}{stderr}");
        let rec = std::fs::read_to_string(again.join("gh.rec")).map_err(|e| e.to_string())?;
        assert!(rec.contains("pr merge 7 -R owner/name"), "{rec}");
        assert_eq!(rec.contains("/statuses/"), !reuse, "{rec}");
    }
    Ok(())
}

/// D374 (7): with the burst host set, a merged diff that selects no crate gates locally and says
/// so; a crate diff still goes to the burst host, and so does a diff whose class cannot be read (a
/// manifest that does not parse), with the reason in the log.
#[test]
fn a_diff_that_selects_no_crate_gates_locally_with_the_burst_host_set() -> Result<(), String> {
    let burst =
        "echo \"$*\" > burst.rec; echo 'check-result: ok=1 failed=0 not_run=0'; echo 'burst: done'";
    for (file, remote) in [
        ("docs/x.md", false),
        ("crates/a/src/lib.rs", true),
        ("crates/a/Cargo.toml", true),
    ] {
        let temp = TempDir::new().map_err(|e| e.to_string())?;
        exe(temp.path(), "burst", burst)?;
        let selected = temp.path().join("burst");
        let (code, _, stderr, dir) = run_binary_pr(
            temp.path(),
            false,
            true,
            false,
            Some(selected.as_path()),
            None,
            (file, ""),
        )?;
        assert_eq!(code, Some(0), "{file}: {stderr}");
        let gate = gate_dir(&dir.join("root"), &dir.join("work"));
        assert_eq!(gate.join("burst.rec").exists(), remote, "{file}");
        assert_eq!(dir.join("cargo.rec").exists(), !remote, "{file}");
        let note = "gate: local (no crate selected)";
        assert_eq!(stderr.contains(note), !remote, "{file}: {stderr}");
        let mut logs =
            std::fs::read_dir(dir.join("root/target/xtask/merge")).map_err(|e| e.to_string())?;
        let log = logs
            .next()
            .ok_or("no gate log")?
            .map_err(|e| e.to_string())?
            .path();
        let text = std::fs::read_to_string(log).map_err(|e| e.to_string())?;
        let want = if remote { "gate: remote via " } else { note };
        assert!(text.contains(want), "{file}: {text}");
        let unread = file.ends_with("Cargo.toml");
        assert_eq!(
            text.contains("gate: class unread (crates/a/Cargo.toml: cannot read manifest"),
            unread,
            "{file}: {text}"
        );
    }
    Ok(())
}

fn conflict_on(files: &[&str]) -> Build {
    Build::Conflict(files.iter().map(|f| (*f).to_owned()).collect())
}

#[test]
fn a_conflict_stops_without_a_status() {
    for files in [vec!["docs/page.md"], vec!["docs/page.md", "crates/a.rs"]] {
        let mut stub = Stub::new(&[BASE]);
        stub.builds = vec![conflict_on(&files)];
        let mut out = Vec::new();
        assert_eq!(run_merge(7, Some("S"), &mut stub, &mut out), Ok(1));
        assert_eq!(stub.count("status"), 0);
        let said = String::from_utf8(out).unwrap();
        assert!(said.contains(&files.join(" ")), "{said}");
    }
}
