//! `cargo xtask worktree gc [--dry-run | --apply] [--max-age-mins N]`: reaps stale worktrees.
//! Every guard fails closed: anything the tool cannot prove safe is kept.
#![forbid(unsafe_code)]
use serde_json::Value;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};
const USAGE: &str = "usage: cargo xtask worktree gc [--dry-run | --apply] [--max-age-mins <N>]";
/// The default age below which a worktree is never a candidate, also used by the merge train.
pub const DEFAULT_MAX_AGE_MINS: u64 = 120;
/// Name prefixes of detached checkouts made only to look at a commit; `repo.worktree_throwaway`
/// adds a workspace's own.
const THROWAWAY: [&str; 4] = ["rev-", "oc-", "xtask-gate-", "wt-rev-"];
/// More open claims or pull requests than this are treated as a truncated answer and fail closed.
const GH_LIMIT: usize = 200;
const LEASE_MARKER: &str = "<!-- lease:v1 ";
/// What the collector decided for one worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Left alone, with the reason.
    Keep(String),
    /// Directory is gone; `git worktree prune` clears the record.
    Prunable,
    /// Safe to remove, with the reason.
    Reap(String),
}

/// One pull request that used a branch as its head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrState {
    /// `OPEN`, `MERGED` or `CLOSED`.
    pub state: String,
    /// The commit the pull request head ended on.
    pub head: String,
}

/// What the collector asks GitHub; tests use a stub so no check touches the network.
pub trait Probe {
    /// Branches named by live `lease.py` claims.
    ///
    /// # Errors
    ///
    /// Returns a message when the claims cannot be read in full; the collector then keeps everything.
    fn live_lease_branches(&self) -> Result<Vec<String>, String>;
    /// Every pull request whose head branch is `branch`.
    ///
    /// # Errors
    ///
    /// Returns a message when the pull requests cannot be read in full.
    fn pr_states(&self, branch: &str) -> Result<Vec<PrState>, String>;
}

/// The real probe: `gh` against the repository the checkout belongs to.
#[derive(Debug)]
pub struct GhProbe {
    dir: PathBuf,
    repo: Result<String, String>,
}

impl GhProbe {
    /// Resolves the repository name once; a failure is kept and reported by every query.
    #[must_use]
    pub fn new(dir: &Path) -> Self {
        let repo = gh(
            dir,
            &[
                "repo",
                "view",
                "--json",
                "nameWithOwner",
                "--jq",
                ".nameWithOwner",
            ],
        );
        Self {
            dir: dir.to_path_buf(),
            repo: repo.map(|r| r.trim().to_owned()),
        }
    }

    fn list(&self, kind: &str, args: &[&str]) -> Result<Vec<Value>, String> {
        let repo = self.repo.as_deref().map_err(Clone::clone)?;
        let mut line = vec![kind, "list", "-R", repo, "--limit", "200"];
        line.extend_from_slice(args);
        let rows: Vec<Value> =
            serde_json::from_str(&gh(&self.dir, &line)?).map_err(|e| format!("gh json: {e}"))?;
        if rows.len() >= GH_LIMIT {
            return Err(format!("gh {kind} list may be truncated at {GH_LIMIT}"));
        }
        Ok(rows)
    }
}

impl Probe for GhProbe {
    fn live_lease_branches(&self) -> Result<Vec<String>, String> {
        let issues = self.list(
            "issue",
            &[
                "--state",
                "open",
                "--label",
                "status:in-progress",
                "--json",
                "comments",
            ],
        )?;
        lease_branches(&issues)
    }

    fn pr_states(&self, branch: &str) -> Result<Vec<PrState>, String> {
        let rows = self.list(
            "pr",
            &[
                "--head",
                branch,
                "--state",
                "all",
                "--json",
                "state,headRefOid",
            ],
        )?;
        Ok(rows
            .iter()
            .map(|r| PrState {
                state: text(r, "state"),
                head: text(r, "headRefOid"),
            })
            .collect())
    }
}

/// `gh` returns at most this many comments per issue; a full page may hide a later claim.
const GH_COMMENT_PAGE: usize = 100;

/// Branches named by live `lease.py` claim markers in the comments of `issues`.
///
/// # Errors
///
/// Returns a message when an issue carries a full page of comments, because a claim posted after
/// the page would be invisible and its worktree would lose its protection.
pub(crate) fn lease_branches(issues: &[Value]) -> Result<Vec<String>, String> {
    let mut branches = Vec::new();
    for issue in issues {
        let comments = issue
            .get("comments")
            .and_then(Value::as_array)
            .map_or(&[][..], Vec::as_slice);
        if comments.len() >= GH_COMMENT_PAGE {
            return Err(format!(
                "an issue has {GH_COMMENT_PAGE} or more comments; claims may be hidden"
            ));
        }
        let claims = comments
            .iter()
            .filter_map(|c| c.get("body").and_then(Value::as_str))
            .flat_map(|b| b.split(LEASE_MARKER).skip(1));
        let marks =
            claims.filter_map(|m| serde_json::from_str::<Value>(m.split(" -->").next()?).ok());
        branches.extend(
            marks
                .filter(|m| text(m, "state") == "live")
                .map(|m| text(&m, "branch"))
                .filter(|b| !b.is_empty()),
        );
    }
    Ok(branches)
}

fn text(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn gh(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("gh")
        .current_dir(dir)
        .args(args)
        .output()
        .map_err(|e| format!("gh: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(format!(
            "gh {} failed",
            args.first().copied().unwrap_or_default()
        ))
    }
}

#[derive(Default)]
struct Entry {
    path: PathBuf,
    branch: Option<String>,
    locked: bool,
}

fn git(dir: &Path, args: &[&str]) -> Result<(bool, String), String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|e| format!("git: {e}"))?;
    Ok((
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    ))
}

fn parse_list(text: &str) -> Vec<Entry> {
    let mut entries: Vec<Entry> = Vec::new();
    for line in text.lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            entries.push(Entry {
                path: PathBuf::from(path),
                ..Entry::default()
            });
        } else if let Some(last) = entries.last_mut() {
            if let Some(b) = line.strip_prefix("branch ") {
                last.branch = Some(b.strip_prefix("refs/heads/").unwrap_or(b).to_owned());
            } else if line == "locked" || line.starts_with("locked ") {
                last.locked = true;
            }
        }
    }
    entries
}

fn canon(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}
/// What the guards need beyond the worktree itself.
struct Ctx<'a> {
    base: &'a str,
    leases: Result<Vec<String>, String>,
    probe: &'a dyn Probe,
    /// The manifest's extra throwaway prefixes.
    extra: &'a [String],
}

/// Whether a detached worktree's directory name marks it as a throwaway checkout.
pub(crate) fn throwaway(name: &str, extra: &[String]) -> bool {
    THROWAWAY
        .iter()
        .copied()
        .chain(extra.iter().map(String::as_str))
        .any(|p| name.starts_with(p))
}

fn decide(entry: &Entry, ctx: &Ctx<'_>, age_ok: impl Fn(&Path) -> Option<bool>) -> Decision {
    let keep = |why: &str| Decision::Keep(why.to_owned());
    if entry.locked {
        return keep("locked");
    }
    if !entry.path.is_dir() {
        return Decision::Prunable;
    }
    let name = entry
        .path
        .file_name()
        .map_or_default(|n| n.to_string_lossy().into_owned());
    match &ctx.leases {
        Err(e) => return Decision::Keep(format!("claims unreadable: {e}")),
        Ok(live)
            if live
                .iter()
                .any(|l| entry.branch.as_deref() == Some(l) || name.contains(l.as_str())) =>
        {
            return keep("live claim");
        }
        Ok(_) => {}
    }
    if age_ok(&entry.path) != Some(true) {
        return keep("younger than the age limit or age unknown");
    }
    match git(
        &entry.path,
        &["status", "--porcelain", "--untracked-files=normal"],
    ) {
        Ok((true, out)) if out.trim().is_empty() => {}
        _ => return keep("dirty or status failed"),
    }
    match &entry.branch {
        None if !throwaway(&name, ctx.extra) => keep("detached but not a throwaway name"),
        None => match git(
            &entry.path,
            &[
                "for-each-ref",
                "--count=1",
                "--contains",
                "HEAD",
                "refs/heads",
                "refs/remotes",
            ],
        ) {
            Ok((true, out)) if !out.trim().is_empty() => {
                Decision::Reap("stale clean throwaway worktree".to_owned())
            }
            _ => keep("HEAD holds commits no branch or remote contains"),
        },
        Some(b) if b == "main" || b == "master" => keep("main branch"),
        Some(b) => branch_decision(entry, b, ctx),
    }
}

/// A clean branch worktree goes when its work is on the base or a finished pull request holds
/// every commit; anything unproven stays.
fn branch_decision(entry: &Entry, branch: &str, ctx: &Ctx<'_>) -> Decision {
    let keep = |why: String| Decision::Keep(why);
    if let Ok((true, _)) = git(
        &entry.path,
        &["merge-base", "--is-ancestor", "HEAD", ctx.base],
    ) {
        return Decision::Reap(format!("HEAD merged into {}", ctx.base));
    }
    let head = match git(&entry.path, &["rev-parse", "HEAD"]) {
        Ok((true, h)) => h.trim().to_owned(),
        _ => return keep("HEAD unreadable".to_owned()),
    };
    match ctx.probe.pr_states(branch) {
        Err(e) => keep(format!("pull request lookup failed: {e}")),
        Ok(prs) if prs.iter().any(|p| p.state == "OPEN") => keep("pull request open".to_owned()),
        Ok(prs)
            if prs
                .iter()
                .any(|p| matches!(p.state.as_str(), "MERGED" | "CLOSED") && p.head == head) =>
        {
            Decision::Reap("pull request finished with every commit pushed".to_owned())
        }
        Ok(_) => keep("not merged, or commits beyond its pull request".to_owned()),
    }
}

/// Plans the collection without touching anything.
///
/// # Errors
///
/// Returns a message when git cannot list the worktrees.
pub fn plan_gc(
    repo: &Path,
    cwd: &Path,
    now: SystemTime,
    max_age_mins: u64,
    probe: &dyn Probe,
) -> Result<Vec<(PathBuf, Decision)>, String> {
    let (ok, text) = git(repo, &["worktree", "list", "--porcelain"])?;
    if !ok {
        return Err(format!("git worktree list failed in {}", repo.display()));
    }
    let main = crate::config::active().repo.main.as_str();
    let base = if git(repo, &["rev-parse", "--verify", "-q", main])?.0 {
        main
    } else {
        "main"
    };
    let limit = Duration::from_secs(max_age_mins.saturating_mul(60));
    let age_ok = |p: &Path| {
        let modified = std::fs::metadata(p).and_then(|m| m.modified()).ok()?;
        Some(now.duration_since(modified).unwrap_or_default() >= limit)
    };
    let cwd = canon(cwd);
    let ctx = Ctx {
        base,
        leases: probe.live_lease_branches(),
        probe,
        extra: &crate::config::active().repo.worktree_throwaway,
    };
    Ok(parse_list(&text)
        .into_iter()
        .enumerate()
        .map(|(i, entry)| {
            let decision = if i == 0 {
                Decision::Keep("primary checkout".to_owned())
            } else if cwd.starts_with(canon(&entry.path)) {
                Decision::Keep("current directory".to_owned())
            } else {
                decide(&entry, &ctx, age_ok)
            };
            (entry.path, decision)
        })
        .collect())
}

/// Runs the collector, removing worktrees only when `apply` is set.
///
/// # Errors
///
/// Returns a message when planning or removal fails.
pub fn run(
    repo: &Path,
    cwd: &Path,
    apply: bool,
    max_age_mins: u64,
    probe: &dyn Probe,
    out: &mut dyn Write,
) -> Result<u8, String> {
    let plan = plan_gc(repo, cwd, SystemTime::now(), max_age_mins, probe)?;
    let mut failed = false;
    for (path, decision) in &plan {
        let shown = path.display();
        let line = match decision {
            Decision::Keep(why) => format!("keep   {shown}: {why}"),
            Decision::Prunable => format!("prune  {shown}: directory missing"),
            Decision::Reap(why) => format!("reap   {shown}: {why}"),
        };
        writeln!(out, "{line}").map_err(|e| e.to_string())?;
        if apply && let Decision::Reap(_) = decision {
            let target = path.to_string_lossy();
            if !git(repo, &["worktree", "remove", &target])?.0 {
                writeln!(out, "failed {shown}: git refused to remove it")
                    .map_err(|e| e.to_string())?;
                failed = true;
            }
        }
    }
    if apply && !git(repo, &["worktree", "prune"])?.0 {
        failed = true;
    }
    let verb = if apply {
        "applied"
    } else {
        "dry run (use --apply to remove)"
    };
    writeln!(out, "worktree gc: {verb}").map_err(|e| e.to_string())?;
    Ok(u8::from(failed))
}

fn parse_args(args: &[String]) -> Result<(bool, u64), String> {
    let (mut dry, mut apply, mut age) = (false, false, DEFAULT_MAX_AGE_MINS);
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--dry-run" => dry = true,
            "--apply" => apply = true,
            "--max-age-mins" => {
                age = iter.next().and_then(|n| n.parse().ok()).ok_or(USAGE)?;
            }
            _ => return Err(USAGE.to_owned()),
        }
    }
    if dry && apply {
        return Err(format!("--dry-run and --apply conflict; {USAGE}"));
    }
    Ok((apply, age))
}

/// Entry point for `cargo xtask worktree <args>`; returns the process exit code.
#[must_use]
pub fn exit_code(args: &[String]) -> u8 {
    let outcome = match args.split_first() {
        Some((sub, rest)) if sub == "gc" => parse_args(rest).and_then(|(apply, age)| {
            let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
            run(
                &cwd,
                &cwd,
                apply,
                age,
                &GhProbe::new(&cwd),
                &mut std::io::stdout(),
            )
        }),
        _ => Err(USAGE.to_owned()),
    };
    outcome.unwrap_or_else(|message| {
        drop(writeln!(std::io::stderr(), "xtask: {message}"));
        2
    })
}
