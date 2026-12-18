//! Crate guide hygiene (#2970): every `crates/<crate>/AGENTS.md` names its crate, keeps the
//! three sections in order, carries a `sh` Fast Verification fence that runs the crate's tests,
//! and holds no em or en dash. Exactly one directory level: a guide under a crate's subdirectory
//! is not a crate guide and is not checked.

#![expect(clippy::disallowed_methods, reason = "synchronous fixture setup")]

use std::path::Path;

/// Everything wrong with `text` read as the guide of `crate_name`; empty when it passes.
fn problems(crate_name: &str, text: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut lines = text.lines();
    match lines.next() {
        Some(first) if first == format!("# {crate_name}") => {}
        Some(first) => found.push(format!("H1 is {first:?}, not '# {crate_name}'")),
        None => found.push("empty guide".to_owned()),
    }
    let mut at = Vec::new();
    for (index, line) in text.lines().enumerate() {
        for section in ["## Ownership", "## Invariants", "## Fast Verification"] {
            if line.trim_end() == section {
                at.push((section, index));
            }
        }
    }
    let order = ["## Ownership", "## Invariants", "## Fast Verification"];
    let positions: Vec<Option<usize>> = order
        .iter()
        .map(|want| at.iter().find(|(name, _)| name == want).map(|(_, i)| *i))
        .collect();
    if let (Some(ownership), Some(invariants), Some(verification)) =
        (positions[0], positions[1], positions[2])
        && !(ownership < invariants && invariants < verification)
    {
        found.push("sections out of order".to_owned());
    }
    for (name, position) in order.iter().zip(&positions) {
        if position.is_none() {
            found.push(format!("missing section {name}"));
        }
    }
    if let Some(position) = positions[2] {
        match fence_after(text, position) {
            Some((language, body)) if language == "sh" => {
                if !body.contains(&format!("-p {crate_name}")) {
                    found.push(format!(
                        "Fast Verification fence does not name `-p {crate_name}`"
                    ));
                }
            }
            Some((language, _)) => {
                found.push(format!(
                    "Fast Verification fence language is {language:?}, not sh"
                ));
            }
            None => found.push("Fast Verification has no fenced block".to_owned()),
        }
    }
    if text.contains('\u{2014}') || text.contains('\u{2013}') {
        found.push("guide holds an em or en dash; use `--`".to_owned());
    }
    found
}

/// The `(language, body)` of the first fence that follows line `at`.
fn fence_after(text: &str, at: usize) -> Option<(String, String)> {
    let mut lines = text.lines().skip(at + 1);
    let open = lines.by_ref().find(|line| line.starts_with("```"))?;
    let language = open.trim_start_matches("```").trim().to_owned();
    let body: Vec<&str> = lines
        .by_ref()
        .take_while(|line| !line.starts_with("```"))
        .collect();
    Some((language, body.join("\n")))
}

/// The crate guides under `crates/`: one entry per `crates/<crate>/AGENTS.md`.
fn guides(root: &Path) -> Result<Vec<(String, String)>, String> {
    let crates = root.join("crates");
    let mut found = Vec::new();
    for entry in std::fs::read_dir(&crates).map_err(|e| format!("{}: {e}", crates.display()))? {
        let dir = entry.map_err(|e| e.to_string())?.path();
        let guide = dir.join("AGENTS.md");
        if !guide.is_file() {
            continue;
        }
        let name = dir
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or("bad crate directory name")?
            .to_owned();
        let text =
            std::fs::read_to_string(&guide).map_err(|e| format!("{}: {e}", guide.display()))?;
        found.push((name, text));
    }
    found.sort();
    Ok(found)
}

#[test]
fn each_rule_refuses_its_broken_fixture() {
    let good = "# demo\n\nIntro.\n\n## Ownership\n\n- Owns it.\n\n## Invariants\n\n- Stays safe.\n\n## Fast Verification\n\n```sh\ncargo nextest run --locked -p demo\n```\n";
    assert_eq!(problems("demo", good), Vec::<String>::new());

    let cases = [
        (good.replacen("# demo", "# other", 1), "H1 is"),
        (good.replacen("## Invariants\n\n", "", 1), "missing section ## Invariants"),
        (
            "# demo\n\n## Invariants\n\n- Stays safe.\n\n## Ownership\n\n- Owns it.\n\n## Fast Verification\n\n```sh\ncargo nextest run --locked -p demo\n```\n".to_owned(),
            "sections out of order",
        ),
        (
            good.replacen("```sh", "```bash", 1),
            "not sh",
        ),
        (
            good.replacen("-p demo", "-p other", 1),
            "`-p demo`",
        ),
        (
            good.replacen("Intro.", "Intro -- with a dash.", 1)
                .replacen("Intro --", "Intro \u{2014}", 1),
            "em or en dash",
        ),
    ];
    for (fixture, needle) in cases {
        let found = problems("demo", &fixture);
        assert!(
            found.iter().any(|p| p.contains(needle)),
            "{needle}: {found:?}"
        );
    }
}

#[test]
fn a_nested_guide_is_not_a_crate_guide() -> Result<(), String> {
    let dir = xtask::tempdir::TempDir::with_prefix("guides").map_err(|e| e.to_string())?;
    let nested = dir.path().join("crates/demo/tests");
    std::fs::create_dir_all(&nested).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(dir.path().join("crates/demo")).map_err(|e| e.to_string())?;
    std::fs::write(dir.path().join("crates/demo/AGENTS.md"), "# demo\n")
        .map_err(|e| e.to_string())?;
    std::fs::write(nested.join("AGENTS.md"), "# nested\n").map_err(|e| e.to_string())?;
    let all = guides(dir.path())?;
    assert_eq!(all.len(), 1, "{all:?}");
    assert_eq!(all.first().map(|(name, _)| name.as_str()), Some("demo"));
    Ok(())
}
