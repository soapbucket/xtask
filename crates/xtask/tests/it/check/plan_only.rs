//! `--plan-only`: `check pr` and `check batch` print their plan as JSON lines, then as
//! `pr-step:` or `batch-step:` lines with their identity records, and run nothing.

use super::*;

const KEYS: [&str; 6] = ["label", "tier", "lane", "status", "command", "note"];

/// Each JSON line parsed, after checking that it holds exactly [`KEYS`] in that order.
fn parse(lines: &[String]) -> Result<Vec<serde_json::Value>, String> {
    lines
        .iter()
        .filter(|line| line.starts_with('{'))
        .map(|line| {
            let at: Vec<usize> = KEYS
                .iter()
                .map(|key| line.find(&format!("\"{key}\":")).unwrap_or(usize::MAX))
                .collect();
            assert!(at.is_sorted() && at.last() != Some(&usize::MAX), "{line}");
            let value: serde_json::Value = serde_json::from_str(line).map_err(|e| e.to_string())?;
            assert_eq!(
                value.as_object().map(serde_json::Map::len),
                Some(6),
                "{line}"
            );
            Ok(value)
        })
        .collect()
}

fn field<'a>(value: &'a serde_json::Value, key: &str) -> &'a str {
    value
        .get(key)
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
}

/// The labels of the `step <label>: ...` result lines, in printed order.
fn step_labels(lines: &[String]) -> Vec<String> {
    lines
        .iter()
        .filter_map(|line| line.strip_prefix("step ")?.split_once(": "))
        .map(|(label, _)| label.to_owned())
        .collect()
}

/// The labels of the lines that start with `prefix` and a state word.
fn prefixed<'a>(lines: &'a [String], prefix: &str) -> Vec<&'a str> {
    lines
        .iter()
        .filter_map(|line| line.strip_prefix(prefix)?.split_once(' '))
        .map(|(_, label)| label)
        .collect()
}

#[test]
fn check_pr_plan_only_prints_the_plan_in_order_and_runs_nothing() -> Result<(), String> {
    let changed = ["crates/sprout/src/lib.rs"];
    let mut stub = Stub::new(None, &changed);
    let (ok, lines) = check(&mut stub, &["--plan-only"])?;
    assert!(ok, "{lines:?}");
    assert_eq!(stub.ran_steps(), []);
    let plan = parse(&lines)?;
    assert_ne!(plan.len(), 0);
    for line in &plan {
        assert_eq!(field(line, "tier"), "pr:full", "{line}");
        assert!(
            ["chain", "beside", "detached"].contains(&field(line, "lane")),
            "{line}"
        );
        let command = line.get("command").and_then(serde_json::Value::as_array);
        assert!(command.is_some_and(|c| !c.is_empty()), "{line}");
    }
    // The same input gives the same bytes: a shadow check diffs them.
    let (_, again) = check(&mut Stub::new(None, &changed), &["--plan-only"])?;
    assert_eq!(lines, again);
    // The labels are the steps a real run reports, in the same order.
    let (_, ran) = check(&mut Stub::new(None, &changed), &[])?;
    let labels: Vec<&str> = plan.iter().map(|line| field(line, "label")).collect();
    assert_eq!(labels, step_labels(&ran));
    // The `pr-step:` lines name the same steps in the same order, each with one identity.
    assert_eq!(prefixed(&lines, "pr-step: "), labels);
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.starts_with("pr-identity: {"))
            .count(),
        labels.len()
    );
    let fmt = plan.iter().find(|line| field(line, "label") == "fmt");
    assert_eq!(
        fmt.map(|line| line.get("command").cloned()),
        Some(Some(serde_json::json!([
            "cargo", "fmt", "--all", "--check"
        ])))
    );
    Ok(())
}

#[test]
fn check_pr_plan_only_names_the_light_tier_and_the_selection() -> Result<(), String> {
    let mut stub = Stub::new(None, &["docs/guide.md"]);
    let (_, lines) = check(&mut stub, &["--plan-only"])?;
    let plan = parse(&lines)?;
    assert_ne!(plan.len(), 0);
    assert!(
        plan.iter().all(|line| field(line, "tier") == "pr:light"),
        "{lines:?}"
    );
    let (_, only) = check(
        &mut Stub::new(None, &["crates/sprout/src/lib.rs"]),
        &["--plan-only", "--only", "fmt"],
    )?;
    let only = parse(&only)?;
    assert_eq!(
        only.iter().map(|l| field(l, "label")).collect::<Vec<_>>(),
        ["fmt"]
    );
    let mut stub = Stub::new(None, &["crates/sprout/src/lib.rs"]);
    let (ok, rules) = check(&mut stub, &["--rules", "--plan-only"])?;
    assert!(ok);
    assert_eq!(stub.ran_steps(), []);
    let rules = parse(&rules)?;
    assert_ne!(rules.len(), 0);
    assert!(rules.iter().all(|line| field(line, "tier") == "rules"));
    Ok(())
}

#[test]
fn check_batch_plan_only_prints_the_plan_and_writes_nothing() -> Result<(), String> {
    let changed = ["crates/sprout/src/lib.rs"];
    let mut stub = BatchStub::new(&changed);
    // A dirty tree refuses a real batch; the plan alone runs nothing, so it is allowed.
    stub.dirty = true;
    let (ok, lines) = batch(&mut stub, &["--plan-only", "--base", "HEAD"])?;
    assert!(ok, "{lines:?}");
    assert_eq!(stub.inner.ran_steps(), []);
    assert_eq!(stub.state(), "");
    assert!(!stub.recorded);
    let plan = parse(&lines)?;
    assert!(plan.iter().all(|line| field(line, "tier") == "batch"));
    let (_, again) = batch(&mut stub, &["--plan-only", "--base", "HEAD"])?;
    assert_eq!(lines, again);
    let mut real = BatchStub::new(&changed);
    let (_, ran) = batch(&mut real, &["--base", "HEAD"])?;
    let labels: Vec<&str> = plan.iter().map(|line| field(line, "label")).collect();
    assert_eq!(labels, step_labels(&ran));
    assert!(plan.iter().any(|line| field(line, "lane") == "detached"));
    // The full plan's `batch-step:` lines are the ones a real run prints.
    let steps = prefixed(&lines, "batch-step: ");
    assert_eq!(steps, prefixed(&ran, "batch-step: "));
    assert_eq!(steps, labels);
    Ok(())
}

#[test]
fn check_batch_plan_only_refuses_the_split_and_resume_flags() {
    let mut stub = BatchStub::new(&[]);
    for args in [
        &["--plan-only", "--hosts", "2", "--base", "HEAD"][..],
        &["--plan-only", "--shard", "1/2", "--only", "fmt"],
        &["--plan-only", "--from", "fmt", "--resume", "log"],
    ] {
        let error = batch(&mut stub, args).err().unwrap_or_default();
        assert!(
            error.starts_with("--plan-only cannot be combined with"),
            "{args:?}: {error}"
        );
    }
    assert_eq!(stub.inner.ran_steps(), []);
}

#[test]
fn plan_only_takes_no_test_slot() -> Result<(), String> {
    for tier in ["pr", "batch"] {
        let scratch = Scratch::new("slot-plan")?;
        let slot = slot_script(&scratch.0, "exit 7")?;
        let output = under_slot(&slot, &["check", tier, "--plan-only"])?;
        assert_ne!(output.status.code(), Some(7), "{tier}: {output:?}");
        assert_eq!(slot_calls(&scratch.0), 0, "{tier}");
    }
    Ok(())
}
