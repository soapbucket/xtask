//! `[gate] per_crate_compile` and `[gate] doctests` on a real Cargo workspace, and the gate's
//! debug-info default: each key leaves the plan as it was until the manifest sets it.

use super::*;

/// The steps both manifests plan, behind the `[gate]` table each test passes.
const STEPS: &str = "\n[[step]]\nname = \"clippy\"\nrole = \"lint\"\ntier = [\"pr\"]\n\n\
[[step]]\nname = \"build-compile\"\nrole = \"build-compile\"\ntier = [\"pr\"]\n\n\
[[step]]\nname = \"test-compile\"\nrole = \"test-compile\"\ntier = [\"pr\"]\n\n\
[[step]]\nname = \"test-doctests\"\nrole = \"doctests\"\ntier = [\"pr\"]\n";

/// A workspace where `gamma` turns `alpha/extra` on and `beta` does not, and only `alpha` has
/// a doctest; its second commit changes `alpha`. Returns the scratch and the first commit.
#[expect(clippy::disallowed_methods, reason = "synchronous fixture setup")]
fn workspace(gate: &str) -> Result<(Scratch, String), String> {
    let scratch = Scratch::new("features")?;
    let root = scratch.0.join("repo");
    let toolchain = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../rust-toolchain.toml"),
    )
    .map_err(|e| e.to_string())?;
    let package = |name: &str, deps: &str| {
        format!("[package]\nname = \"{name}\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n{deps}")
    };
    let files = [
        (
            ".config/xtask.toml".to_owned(),
            format!("schema = 1\n{gate}{STEPS}"),
        ),
        (".gitignore".to_owned(), "target/\n".to_owned()),
        ("rust-toolchain.toml".to_owned(), toolchain),
        (
            "Cargo.toml".to_owned(),
            "[workspace]\nresolver = \"3\"\nmembers = [\"crates/*\"]\n".to_owned(),
        ),
        (
            "crates/alpha/Cargo.toml".to_owned(),
            package("alpha", "[features]\nextra = []\n"),
        ),
        (
            "crates/alpha/src/lib.rs".to_owned(),
            "//! Alpha.\n\n/// One.\n///\n/// ```\n/// assert_eq!(alpha::one(), 1);\n/// ```\n\
             pub fn one() -> u32 {\n    1\n}\n"
                .to_owned(),
        ),
        (
            "crates/beta/Cargo.toml".to_owned(),
            package("beta", "[dependencies]\nalpha = { path = \"../alpha\" }\n"),
        ),
        (
            "crates/beta/src/lib.rs".to_owned(),
            "//! Beta.\n".to_owned(),
        ),
        (
            "crates/gamma/Cargo.toml".to_owned(),
            package(
                "gamma",
                "[dependencies]\nalpha = { path = \"../alpha\", features = [\"extra\"] }\n",
            ),
        ),
        (
            "crates/gamma/src/lib.rs".to_owned(),
            "//! Gamma.\n".to_owned(),
        ),
    ];
    for (path, text) in &files {
        let path = root.join(path);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        std::fs::write(&path, text).map_err(|e| e.to_string())?;
    }
    let lock = super::super::cargo(&root, &["generate-lockfile", "--offline"])
        .output()
        .map_err(|e| e.to_string())?;
    assert!(lock.status.success(), "{lock:?}");
    git(&root, &["init", "-q"])?;
    git(&root, &["add", "-A"])?;
    git(&root, &["commit", "-qm", "start"])?;
    let base = git(&root, &["rev-parse", "HEAD"])?.trim().to_owned();
    let lib = root.join("crates/alpha/src/lib.rs");
    let text = std::fs::read_to_string(&lib).map_err(|e| e.to_string())?;
    std::fs::write(
        &lib,
        format!("{text}\n/// Two.\npub fn two() -> u32 {{\n    2\n}}\n"),
    )
    .map_err(|e| e.to_string())?;
    git(&root, &["commit", "-qam", "change alpha"])?;
    Ok((scratch, base))
}

/// `check pr --plan-only --base <base>` in the workspace: each step's label, status and command.
fn planned(scratch: &Scratch, base: &str) -> Result<Vec<(String, String, String)>, String> {
    let output = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(["check", "pr", "--plan-only", "--base", base])
        .current_dir(scratch.0.join("repo"))
        .env_remove("TESTSLOT")
        .env_remove("XTASK_MANIFEST")
        .output()
        .map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{text}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    text.lines()
        .filter(|line| line.starts_with('{'))
        .map(|line| {
            let value: serde_json::Value = serde_json::from_str(line).map_err(|e| e.to_string())?;
            let field = |key: &str| {
                value
                    .get(key)
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_owned()
            };
            let command: Vec<&str> = value
                .get("command")
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(serde_json::Value::as_str)
                .collect();
            Ok((field("label"), field("status"), command.join(" ")))
        })
        .collect()
}

fn status_of(plan: &[(String, String, String)], label: &str) -> String {
    plan.iter().find(|(l, _, _)| l == label).map_or_else(
        || format!("{label} not planned"),
        |(_, status, _)| status.clone(),
    )
}

fn command_of(plan: &[(String, String, String)], label: &str) -> String {
    plan.iter()
        .find(|(l, _, _)| l == label)
        .map_or_default(|(_, _, command)| command.clone())
}

#[test]
fn only_crates_whose_features_differ_keep_their_own_passes() -> Result<(), String> {
    let (scratch, base) =
        workspace("\n[gate]\nper_crate_compile = \"divergent\"\ndoctests = \"found\"\n")?;
    let plan = planned(&scratch, &base)?;
    // `alpha` alone lacks `extra` and so does `beta`'s build; `gamma` resolves as the lint does.
    for (label, status) in [
        ("build-compile alpha", "run"),
        ("test-compile alpha", "run"),
        ("build-compile beta", "run"),
        ("test-compile beta", "run"),
        ("build-compile gamma", "skipped"),
        ("test-compile gamma", "skipped"),
        ("clippy", "run"),
    ] {
        assert_eq!(status_of(&plan, label), status, "{label}: {plan:#?}");
    }
    // Only `alpha` has a doctest.
    assert_eq!(
        command_of(&plan, "test-doctests"),
        "cargo test --doc -p alpha --locked",
        "{plan:#?}"
    );
    Ok(())
}

#[test]
fn without_the_keys_every_crate_keeps_its_passes() -> Result<(), String> {
    let (scratch, base) = workspace("")?;
    let plan = planned(&scratch, &base)?;
    for name in ["alpha", "beta", "gamma"] {
        for step in ["build-compile", "test-compile"] {
            let label = format!("{step} {name}");
            assert_eq!(status_of(&plan, &label), "run", "{label}: {plan:#?}");
        }
    }
    assert_eq!(
        command_of(&plan, "test-doctests"),
        "cargo test --doc -p alpha -p beta -p gamma --locked"
    );
    Ok(())
}

/// Every gate Cargo step builds without debug info, unless the caller set the variable; a step
/// with a program of its own gets nothing.
#[test]
fn gate_cargo_steps_build_without_debug_info() {
    let step = Step {
        name: "clippy",
        args: names(&["clippy", "--workspace"]),
        target: None,
        rustdocflags: false,
        program: None,
    };
    let command = step_command(std::path::Path::new("."), &step, false);
    for name in ["CARGO_PROFILE_DEV_DEBUG", "CARGO_PROFILE_TEST_DEBUG"] {
        let set = command
            .get_envs()
            .find(|(key, _)| *key == name)
            .and_then(|(_, value)| value);
        if std::env::var_os(name).is_some() {
            assert_eq!(set, None, "{name}: the caller's value stays");
        } else {
            assert_eq!(set, Some(std::ffi::OsStr::new("0")), "{name}");
        }
    }
    let program = Step {
        program: Some("taplo"),
        ..step
    };
    let command = step_command(std::path::Path::new("."), &program, false);
    assert!(
        !command
            .get_envs()
            .any(|(key, _)| key == "CARGO_PROFILE_DEV_DEBUG")
    );
}
