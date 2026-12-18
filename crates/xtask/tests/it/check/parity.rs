//! The xtask pin's short gate: a diff that changes only the pin file (with its companions and
//! the parity goldens) plans the clean-tree steps and the `xtask-parity` step, and a pin change
//! with anything else plans as before. The fixture's clean-tree plans are its parity goldens.

use std::path::Path;

use super::*;

/// The fixture's pin file, a companion and its goldens (`paths.xtask_*`).
const PIN: &str = ".config/xtask-pin.toml";
const COMPANION: &str = "tools/xtask-shim/run.sh";
const GOLDENS: [&str; 3] = [
    ".config/plans/pr.txt",
    ".config/plans/all.txt",
    ".config/plans/batch.txt",
];

/// The fixture workspace's root, where the goldens live.
fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/fixture")
}

/// The JSON plan lines of `lines`.
fn plan(lines: &[String]) -> Result<Vec<serde_json::Value>, String> {
    lines
        .iter()
        .filter(|line| line.starts_with('{'))
        .map(|line| serde_json::from_str(line).map_err(|e| e.to_string()))
        .collect()
}

fn field<'a>(line: &'a serde_json::Value, key: &str) -> &'a str {
    line.get(key)
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
}

fn labels(plan: &[serde_json::Value]) -> Vec<String> {
    plan.iter().map(|l| field(l, "label").to_owned()).collect()
}

#[test]
fn a_pin_only_diff_plans_the_clean_tree_steps_and_the_parity_step() -> Result<(), String> {
    let (_, clean) = check(&mut Stub::new(None, &[]), &["--plan-only"])?;
    let clean = plan(&clean)?;
    for changed in [
        &[PIN][..],
        &[PIN, COMPANION],
        &[PIN, GOLDENS[0], GOLDENS[2]],
    ] {
        let (ok, lines) = check(&mut Stub::new(None, changed), &["--plan-only"])?;
        assert!(ok, "{changed:?}: {lines:?}");
        let pinned = plan(&lines)?;
        assert!(
            pinned.iter().all(|l| field(l, "tier") == "pr:light"),
            "{changed:?}: {lines:#?}"
        );
        let mut want = labels(&clean);
        want.push("xtask-parity".to_owned());
        assert_eq!(labels(&pinned), want, "{changed:?}");
        let parity = pinned.last().ok_or("no plan")?;
        assert_eq!(field(parity, "lane"), "detached");
        assert_eq!(field(parity, "status"), "run");
        let mut command = vec!["xtask-in-process", "xtask-parity"];
        command.extend(GOLDENS);
        assert_eq!(
            parity.get("command"),
            Some(&serde_json::json!(command)),
            "{changed:?}"
        );
    }
    // A real run starts the parity step and builds nothing.
    let mut stub = Stub::new(None, &[PIN]);
    let (ok, lines) = check(&mut stub, &[])?;
    assert!(ok, "{lines:#?}");
    let ran: Vec<&str> = stub.ran_steps().iter().map(|s| s.name).collect();
    assert!(ran.contains(&"xtask-parity"), "{ran:?}");
    assert!(
        !ran.contains(&"clippy") && !ran.contains(&"test"),
        "{ran:?}"
    );
    Ok(())
}

#[test]
fn a_pin_with_any_other_change_plans_as_before() -> Result<(), String> {
    // Today the pin is a path no rule names, which widens to the whole workspace; another such
    // path stands in for it.
    for other in [
        "crates/sprout/src/lib.rs",
        "docs/guide.md",
        "tools/other.sh",
    ] {
        let (_, with_pin) = check(&mut Stub::new(None, &[PIN, other]), &["--plan-only"])?;
        let (_, stand_in) = check(
            &mut Stub::new(None, &["tools/unnamed.toml", other]),
            &["--plan-only"],
        )?;
        assert_eq!(with_pin, stand_in, "{other}");
        let with_pin = plan(&with_pin)?;
        assert!(
            with_pin.iter().all(|l| field(l, "tier") == "pr:full"),
            "{other}"
        );
        assert!(!labels(&with_pin).iter().any(|l| l == "xtask-parity"));
    }
    // A companion or a golden without the pin is no pin change.
    for alone in [COMPANION, GOLDENS[1]] {
        let (_, lines) = check(&mut Stub::new(None, &[alone]), &["--plan-only"])?;
        assert!(
            !labels(&plan(&lines)?).iter().any(|l| l == "xtask-parity"),
            "{alone}"
        );
    }
    // `--all` ignores the diff.
    let (_, all) = check(&mut Stub::new(None, &[PIN]), &["--all", "--plan-only"])?;
    assert!(!labels(&plan(&all)?).iter().any(|l| l == "xtask-parity"));
    Ok(())
}

/// The three clean-tree plans the parity step compares, as the fixture's stub prints them, each
/// with its golden. `XTASK_BLESS=1` rewrites the goldens.
#[test]
#[expect(clippy::disallowed_methods, reason = "synchronous golden update")]
fn the_clean_tree_plans_match_the_goldens() -> Result<(), String> {
    let (_, pr) = check(
        &mut Stub::new(None, &[]),
        &["--plan-only", "--base", "HEAD"],
    )?;
    let (_, all) = check(
        &mut Stub::new(None, &[]),
        &["--all", "--plan-only", "--base", "HEAD"],
    )?;
    let (_, batch) = batch(&mut BatchStub::new(&[]), &["--plan-only", "--base", "HEAD"])?;
    let bless = std::env::var_os("XTASK_BLESS").is_some();
    for (golden, lines) in GOLDENS.iter().zip([pr, all, batch]) {
        let path = fixture().join(golden);
        let text: String = lines.iter().flat_map(|l| [l.as_str(), "\n"]).collect();
        if bless {
            std::fs::write(&path, &text).map_err(|e| e.to_string())?;
        }
        let want = std::fs::read_to_string(&path).map_err(|e| format!("{golden}: {e}"))?;
        assert!(
            text == want,
            "{golden} differs from the plan; rerun with XTASK_BLESS=1 if the change is meant"
        );
    }
    Ok(())
}

/// A workspace in a scratch git repository with a one-step manifest and a pin, run through the
/// built binary.
struct Workspace(Scratch);

impl Workspace {
    fn root(&self) -> PathBuf {
        self.0.0.join("repo")
    }

    #[expect(clippy::disallowed_methods, reason = "synchronous fixture setup")]
    fn new(goldens: bool) -> Result<Self, String> {
        let scratch = Scratch::new("parity")?;
        let workspace = Self(scratch);
        let root = workspace.root();
        for dir in [".config", "crates/alpha/src"] {
            std::fs::create_dir_all(root.join(dir)).map_err(|e| e.to_string())?;
        }
        let parity = if goldens {
            "[paths]\nxtask_parity = { pr = \"plans/pr.txt\", all = \"plans/all.txt\", batch = \"plans/batch.txt\" }\n"
        } else {
            ""
        };
        let manifest = format!(
            "schema = 1\n{parity}\n[[step]]\nname = \"words\"\ntier = [\"pr\", \"batch\"]\nlane = \"detached\"\ncmd = [\"true\"]\n"
        );
        for (path, text) in [
            (".config/xtask.toml", manifest.as_str()),
            (".config/nightly-toolchain", NIGHTLY),
            (".config/xtask-pin.toml", "version = \"1.0.0\"\n"),
            ("rust-toolchain.toml", "[toolchain]\nchannel = \"stable\"\n"),
            (".gitignore", "target/\n"),
            (
                "crates/alpha/Cargo.toml",
                "[package]\nname = \"alpha\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
            ),
            ("crates/alpha/src/lib.rs", "//! Alpha.\n"),
        ] {
            std::fs::write(root.join(path), text).map_err(|e| e.to_string())?;
        }
        git(&root, &["init", "-q"])?;
        workspace.commit("start")?;
        Ok(workspace)
    }

    fn commit(&self, message: &str) -> Result<(), String> {
        git(&self.root(), &["add", "-A"])?;
        git(&self.root(), &["commit", "-qm", message]).map(drop)
    }

    /// Runs the binary; returns whether it exited 0 and its stdout, then its stderr when it
    /// failed.
    fn xtask(&self, args: &[&str]) -> Result<(bool, String), String> {
        let output = Command::new(env!("CARGO_BIN_EXE_xtask"))
            .args(args)
            .current_dir(self.root())
            .env_remove("TESTSLOT")
            .env_remove("XTASK_MANIFEST")
            .output()
            .map_err(|e| e.to_string())?;
        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        if !output.status.success() {
            text.push_str(&String::from_utf8_lossy(&output.stderr));
        }
        Ok((output.status.success(), text))
    }

    /// Writes the three goldens from the binary's own clean-tree plans and commits them.
    #[expect(clippy::disallowed_methods, reason = "synchronous fixture setup")]
    fn bless(&self) -> Result<(), String> {
        let plans = self.root().join("plans");
        std::fs::create_dir_all(&plans).map_err(|e| e.to_string())?;
        for (name, args) in [
            ("pr", &["check", "pr", "--plan-only", "--base", "HEAD"][..]),
            (
                "all",
                &["check", "pr", "--all", "--plan-only", "--base", "HEAD"],
            ),
            (
                "batch",
                &["check", "batch", "--plan-only", "--base", "HEAD"],
            ),
        ] {
            let (ok, text) = self.xtask(args)?;
            assert!(ok, "{name}: {text}");
            std::fs::write(plans.join(format!("{name}.txt")), text).map_err(|e| e.to_string())?;
        }
        self.commit("goldens")
    }

    #[expect(clippy::disallowed_methods, reason = "synchronous fixture setup")]
    fn bump_pin(&self, version: &str) -> Result<(), String> {
        std::fs::write(
            self.root().join(".config/xtask-pin.toml"),
            format!("version = \"{version}\"\n"),
        )
        .map_err(|e| e.to_string())?;
        self.commit("pin")
    }
}

#[test]
#[expect(clippy::disallowed_methods, reason = "synchronous fixture edit")]
fn the_parity_step_compares_the_clean_tree_plans_with_the_goldens() -> Result<(), String> {
    let workspace = Workspace::new(true)?;
    workspace.bless()?;
    let base = git(&workspace.root(), &["rev-parse", "HEAD"])?;
    let base = base.trim();
    workspace.bump_pin("1.0.1")?;
    let (ok, text) = workspace.xtask(&["check", "pr", "--base", base])?;
    assert!(ok, "{text}");
    assert!(
        text.lines().any(|l| l.starts_with("step xtask-parity: ok")),
        "{text}"
    );
    assert!(
        text.lines()
            .any(|l| l == "tier: light (xtask pin only: .config/xtask-pin.toml)"),
        "{text}"
    );
    // A stale golden fails the step and names the line.
    let golden = workspace.root().join("plans/all.txt");
    let stale = std::fs::read_to_string(&golden).map_err(|e| e.to_string())?;
    std::fs::write(&golden, format!("{stale}stale line\n")).map_err(|e| e.to_string())?;
    workspace.commit("stale golden")?;
    let (ok, text) = workspace.xtask(&["check", "pr", "--base", base])?;
    assert!(!ok, "{text}");
    let at = stale.lines().count() + 1;
    assert!(
        text.contains(&format!(
            "xtask-parity: all: `xtask check pr --all --plan-only --base HEAD` differs from plans/all.txt at line {at}"
        )),
        "{text}"
    );
    assert!(text.contains("  golden: stale line"), "{text}");
    Ok(())
}

#[test]
fn without_goldens_the_parity_step_is_skipped_with_a_note() -> Result<(), String> {
    let workspace = Workspace::new(false)?;
    let base = git(&workspace.root(), &["rev-parse", "HEAD"])?;
    workspace.bump_pin("1.0.1")?;
    let (ok, text) = workspace.xtask(&["check", "pr", "--plan-only", "--base", base.trim()])?;
    assert!(ok, "{text}");
    let lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let parity = plan(&lines)?
        .into_iter()
        .find(|l| field(l, "label") == "xtask-parity")
        .ok_or_else(|| format!("no parity step: {text}"))?;
    assert_eq!(field(&parity, "status"), "skipped");
    assert_eq!(
        field(&parity, "note"),
        "no parity goldens (paths.xtask_parity)"
    );
    assert!(plan(&lines)?.iter().all(|l| field(l, "tier") == "pr:light"));
    Ok(())
}
