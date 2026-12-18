//! `StepSpec` table, path-triggered steps, counted steps and fixed-diff plan pins.

use super::*;

#[test]
fn infra_shell_tests_follow_changed_paths() -> Result<(), String> {
    for (path, expected) in [
        ("deploy/terraform/gcp/nodes.tf", true),
        ("deploy/terraform/build/node.sh.tftpl", true),
        ("deploy/README.md", true),
        ("scripts/cloud.sh", true),
        ("infra-other/main.tf", false),
        ("scripts/cloud.sh.bak", false),
        ("crates/sprout/src/lib.rs", false),
    ] {
        let mut stub = Stub::new(None, &[path]);
        check(&mut stub, &[])?;
        for script in [
            "identity",
            "cloud",
            "sync",
            "bootstrap",
            "nimbus",
            "arch",
            "bandwidth",
            "rehearsal",
        ] {
            let steps = stub.ran_steps();
            let step = steps
                .iter()
                .find(|s| s.name == format!("terraform-{script}"));
            assert_eq!(step.is_some(), expected, "{path}: {script}");
            if let Some(step) = step {
                assert_eq!(step.program, Some("bash"));
                assert_eq!(
                    step.args,
                    [format!("deploy/terraform/tests/{script}_test.sh")]
                );
            }
        }
    }
    // --all runs each shell test even without a changed path; a failing test fails the gate.
    for script in [
        "terraform-identity",
        "terraform-cloud",
        "terraform-sync",
        "terraform-bootstrap",
        "terraform-nimbus",
        "terraform-arch",
        "terraform-bandwidth",
        "terraform-rehearsal",
    ] {
        let mut stub = Stub::new(Some(script), &[]);
        assert!(!check(&mut stub, &["--all"])?.0, "{script}");
    }
    Ok(())
}

#[test]
fn owner_run_suite_runs_only_for_its_own_inputs() -> Result<(), String> {
    for (path, expected) in [
        ("scripts/owner-run.sh", true),
        ("deploy/terraform/tests/owner_run_test.sh", true),
        ("deploy/terraform/gcp/nodes.tf", false),
        ("scripts/cloud.sh", false),
        ("scripts/owner-run.sh.bak", false),
        ("crates/sprout/src/lib.rs", false),
    ] {
        let mut stub = Stub::new(None, &[path]);
        check(&mut stub, &[])?;
        let step = stub
            .ran_steps()
            .into_iter()
            .find(|s| s.name == "terraform-owner-run");
        assert_eq!(step.is_some(), expected, "{path}");
        if let Some(step) = step {
            assert_eq!(step.program, Some("bash"));
            assert_eq!(step.args, ["deploy/terraform/tests/owner_run_test.sh"]);
        }
        // Node shares the general triggers; owner-run never rides along with them.
        let node = stub
            .ran_steps()
            .into_iter()
            .any(|s| s.name == "terraform-nimbus");
        let general = path.starts_with("deploy/") || path == "scripts/cloud.sh";
        assert_eq!(node, general, "{path}");
    }
    // --all runs it like every other offline suite.
    let mut stub = Stub::new(Some("terraform-owner-run"), &[]);
    assert!(!check(&mut stub, &["--all"])?.0);
    Ok(())
}

fn assert_terraform_suite_triggers(
    step_name: &'static str,
    script: &str,
    cases: &[(&str, bool)],
) -> Result<(), String> {
    for &(path, expected) in cases {
        let mut stub = Stub::new(None, &[path]);
        check(&mut stub, &[])?;
        let step = stub.ran_steps().into_iter().find(|s| s.name == step_name);
        assert_eq!(step.is_some(), expected, "{path}");
        if let Some(step) = step {
            assert_eq!(step.program, Some("bash"));
            assert_eq!(step.args, [script]);
        }
    }
    // --all runs it like every other offline suite, and a failing run fails the gate.
    let mut stub = Stub::new(Some(step_name), &[]);
    assert!(!check(&mut stub, &["--all"])?.0);
    Ok(())
}

#[test]
fn product_vault_suite_runs_only_for_its_own_inputs() -> Result<(), String> {
    assert_terraform_suite_triggers(
        "terraform-product-vault",
        "deploy/terraform/tests/product_vault_test.sh",
        &[
            ("deploy/terraform/aws/product-vault/main.tf", true),
            ("deploy/terraform/gcp/product-vault/variables.tf", true),
            ("deploy/terraform/tests/product_vault_test.sh", true),
            ("deploy/terraform/tests/deadline.sh", true),
            ("deploy/terraform/aws/main.tf", false),
            ("deploy/terraform/gcp/nodes.tf", false),
            ("deploy/terraform/aws/product-vault-other/main.tf", false),
            ("deploy/terraform/tests/nimbus_test.sh", false),
            ("scripts/cloud.sh", false),
            ("crates/sprout/src/lib.rs", false),
        ],
    )
}

#[test]
fn audit_vault_suite_runs_only_for_its_own_inputs() -> Result<(), String> {
    assert_terraform_suite_triggers(
        "terraform-audit-vault",
        "deploy/terraform/tests/audit_vault_test.sh",
        &[
            ("deploy/terraform/aws/audit-vault/main.tf", true),
            ("deploy/terraform/gcp/audit-vault/variables.tf", true),
            ("deploy/terraform/tests/audit_vault_test.sh", true),
            ("deploy/terraform/tests/deadline.sh", true),
            ("deploy/terraform/aws/main.tf", false),
            ("deploy/terraform/gcp/nodes.tf", false),
            ("deploy/terraform/aws/product-vault/main.tf", false),
            ("deploy/terraform/aws/audit-vault-other/main.tf", false),
            ("deploy/terraform/tests/product_vault_test.sh", false),
            ("scripts/cloud.sh", false),
            ("crates/sprout/src/lib.rs", false),
        ],
    )
}

#[test]
fn fleet_suite_runs_only_for_its_own_inputs() -> Result<(), String> {
    assert_terraform_suite_triggers(
        "terraform-fleet",
        "deploy/terraform/tests/fleet_test.sh",
        &[
            ("deploy/terraform/aws/fleet/main.tf", true),
            ("deploy/terraform/aws/fleet/boot.sh.tftpl", true),
            ("deploy/terraform/tests/fleet_test.sh", true),
            ("deploy/terraform/tests/deadline.sh", true),
            ("deploy/terraform/aws/main.tf", false),
            ("deploy/terraform/aws/product-vault/main.tf", false),
            ("deploy/terraform/aws/fleet-other/main.tf", false),
            ("deploy/terraform/gcp/fleet/main.tf", false),
            ("deploy/terraform/tests/product_vault_test.sh", false),
            ("scripts/cloud.sh", false),
            ("crates/gauge/src/lib.rs", false),
        ],
    )
}

/// `COUNTED` is a hand-kept table; a rename that updates the plan and its own assertions but
/// misses the table would quietly stop counting the step. Tie every name to a planned step.
#[test]
fn every_counted_step_is_in_the_batch_plan() -> Result<(), String> {
    let mut stub = BatchStub::new(&["crates/sprout/src/lib.rs"]);
    let (ok, lines) = batch(&mut stub, &["--fuzz", "--sustained"])?;
    assert!(ok, "{lines:?}");
    let ran: Vec<String> = stub
        .inner
        .ran_steps()
        .into_iter()
        .map(|s| s.name.to_owned())
        .collect();
    for (name, _) in xtask::check::counted() {
        assert!(
            ran.iter().any(|step| step == name),
            "COUNTED names {name}, which the batch plan never runs: {ran:?}"
        );
    }
    Ok(())
}

#[test]
fn a_stale_command_table_fails_check_pr_under_its_name() -> Result<(), String> {
    let mut stub = Stub::new(None, &["docs/a.md"]);
    stub.failing = Some("command-table");
    let (ok, lines) = check(&mut stub, &[])?;
    assert!(!ok, "{lines:?}");
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("step command-table: FAIL")),
        "{lines:?}"
    );
    Ok(())
}

#[test]
fn notices_step_runs_for_its_inputs_and_all_only() -> Result<(), String> {
    for (changed, args, expected) in [
        ("Cargo.lock", &[][..], true),
        ("about.toml", &[][..], true),
        ("about.hbs", &[][..], true),
        ("deny.toml", &[][..], true),
        ("THIRD_PARTY_NOTICES.md", &[][..], true),
        ("docs/a.md", &["--all"][..], true),
        ("crates/wisp/src/lib.rs", &[][..], false),
        ("docs/a.md", &[][..], false),
    ] {
        let mut stub = Stub::new(None, &[changed]);
        check(&mut stub, args)?;
        let found = stub.ran_steps().into_iter().find(|s| s.name == "notices");
        assert_eq!(found.is_some(), expected, "{changed} {args:?}");
        if let Some(step) = found {
            assert_eq!(step.args, names(&["xtask", "notices", "--check"]));
        }
    }
    // A failing notices step fails the gate.
    let mut stub = Stub::new(Some("notices"), &["Cargo.lock"]);
    assert!(!check(&mut stub, &[])?.0);
    Ok(())
}

type CapturedStep = (String, &'static str, Option<u64>);

/// Captures each planned step's label, kind (`detached`, `run`, `held`, `skipped`), and
/// `deadline_for(step, None)` in seconds in plan order.
fn capture_plan(stub: &mut Stub, args: &[&str]) -> Result<Vec<CapturedStep>, String> {
    let (ok, lines) = check(stub, args)?;
    assert!(ok, "{lines:?}");
    let label_of = |step: &Step| {
        step.target
            .as_ref()
            .map_or_else(|| step.name.to_owned(), |t| format!("{} {t}", step.name))
    };
    let ran = stub.ran_steps();
    let detached: std::collections::BTreeSet<String> =
        stub.detached_steps().iter().map(label_of).collect();
    let mut captured = Vec::new();
    for line in &lines {
        let Some(rest) = line.strip_prefix("step ") else {
            continue;
        };
        let Some((label, status)) = rest.split_once(": ") else {
            return Err(format!("malformed step line: {line}"));
        };
        let entry = if status == "held (scope none)" {
            (label.to_owned(), "held", None)
        } else if status.starts_with("skipped:") {
            (label.to_owned(), "skipped", None)
        } else if status.starts_with("ok (") {
            let step = ran
                .iter()
                .find(|s| label_of(s) == label)
                .ok_or_else(|| format!("step {label} printed ok but never ran"))?;
            let kind = if detached.contains(label) {
                "detached"
            } else {
                "run"
            };
            let deadline = xtask::check::deadline_for(step, None).map(|d| d.as_secs());
            (label.to_owned(), kind, deadline)
        } else {
            return Err(format!("unexpected step status: {line}"));
        };
        captured.push(entry);
    }
    Ok(captured)
}

#[test]
fn five_fixed_diffs_pin_plan_steps_kinds_order_and_deadlines() -> Result<(), String> {
    let expected = |rows: &[(&str, &'static str, Option<u64>)]| -> Vec<CapturedStep> {
        rows.iter()
            .map(|(label, kind, deadline)| ((*label).to_owned(), *kind, *deadline))
            .collect()
    };

    // 1. Docs only (light tier, with check-text script present).
    let mut docs = Stub::new(None, &["docs/a.md"]);
    docs.present = vec!["docs/a.md", "scripts/kit/check-text.py"];
    assert_eq!(
        capture_plan(&mut docs, &[])?,
        expected(&[
            ("fmt", "detached", None),
            ("hygiene taplo", "detached", Some(600)),
            ("hygiene typos", "detached", Some(600)),
            ("command-table", "detached", None),
            ("doc-links", "detached", None),
            ("clippy", "held", None),
            ("release-check", "held", None),
            ("doc", "held", None),
            ("test", "held", None),
            ("test-budget", "held", None),
            ("test-doctests", "held", None),
            ("check-text", "detached", Some(600)),
            ("simd-x86", "skipped", None),
        ])
    );

    // 2. Infra only (scope none, the eight general terraform suites run detached).
    let mut infra = Stub::new(None, &["deploy/terraform/gcp/nodes.tf"]);
    assert_eq!(
        capture_plan(&mut infra, &[])?,
        expected(&[
            ("fmt", "detached", None),
            ("hygiene taplo", "detached", Some(600)),
            ("hygiene typos", "detached", Some(600)),
            ("command-table", "detached", None),
            ("doc-links", "detached", None),
            ("clippy", "held", None),
            ("release-check", "held", None),
            ("doc", "held", None),
            ("test", "held", None),
            ("test-budget", "held", None),
            ("test-doctests", "held", None),
            ("terraform-identity", "detached", Some(600)),
            ("terraform-cloud", "detached", Some(600)),
            ("terraform-sync", "detached", Some(600)),
            ("terraform-bootstrap", "detached", Some(600)),
            ("terraform-nimbus", "detached", Some(600)),
            ("terraform-encryption", "detached", Some(600)),
            ("terraform-arch", "detached", Some(600)),
            ("terraform-bandwidth", "detached", Some(600)),
            ("terraform-rehearsal", "detached", Some(600)),
            ("simd-x86", "skipped", None),
        ])
    );

    // 3. One leaf crate (writer: no reverse dependents).
    let mut leaf = Stub::new(None, &["crates/wisp/src/lib.rs"]);
    assert_eq!(
        capture_plan(&mut leaf, &[])?,
        expected(&[
            ("fmt", "detached", None),
            ("hygiene taplo", "detached", Some(600)),
            ("hygiene typos", "detached", Some(600)),
            ("command-table", "detached", None),
            ("doc-links", "detached", None),
            ("clippy", "run", None),
            ("release-check", "run", None),
            ("build-compile wisp", "run", None),
            ("doc", "run", None),
            ("test-doc wisp", "run", None),
            ("build-test-dev-node", "run", Some(3600)),
            ("test-lane-mock", "detached", Some(3600)),
            ("test", "run", Some(3600)),
            ("test-budget", "run", None),
            ("test-doctests", "run", Some(3600)),
            ("simd-x86", "skipped", None),
        ])
    );

    // 4. One core crate (store: expands to sorter and writer plus the store clippy matrix).
    let mut core = Stub::new(None, &["crates/sprout/src/lib.rs"]);
    assert_eq!(
        capture_plan(&mut core, &[])?,
        expected(&[
            ("fmt", "detached", None),
            ("hygiene taplo", "detached", Some(600)),
            ("hygiene typos", "detached", Some(600)),
            ("command-table", "detached", None),
            ("doc-links", "detached", None),
            ("clippy", "run", None),
            ("clippy-sprout-no-features", "detached", None),
            ("clippy-sprout-s3-only", "detached", None),
            ("clippy-sprout-gcs-only", "detached", None),
            ("clippy-sprout-testing-only", "detached", None),
            ("clippy-sprout-s3-gcs", "detached", None),
            ("clippy-sprout-s3-testing", "detached", None),
            ("clippy-sprout-gcs-testing", "detached", None),
            ("clippy-sprout-s3-gcs-testing", "detached", None),
            ("clippy-sprout-conformance", "detached", None),
            ("release-check", "run", None),
            ("build-compile hearth", "run", None),
            ("test-compile hearth", "run", None),
            ("build-compile sprout", "run", None),
            ("test-compile sprout", "run", None),
            ("build-compile wisp", "run", None),
            ("test-compile wisp", "run", None),
            ("doc", "run", None),
            ("doc-default hearth", "run", None),
            ("test-doc hearth", "run", None),
            ("doc-default sprout", "run", None),
            ("test-doc sprout", "run", None),
            ("doc-default wisp", "run", None),
            ("test-doc wisp", "run", None),
            ("build-test-dev-node", "run", Some(3600)),
            ("test-lane-mock", "detached", Some(3600)),
            ("test", "run", Some(3600)),
            ("test-budget", "run", None),
            ("test-doctests", "run", Some(3600)),
            ("simd-x86", "skipped", None),
        ])
    );

    // 5. --all (whole workspace plus every triggered step).
    let mut all = Stub::new(None, &[]);
    assert_eq!(
        capture_plan(&mut all, &["--all"])?,
        expected(&[
            ("fmt", "detached", None),
            ("hygiene taplo", "detached", Some(600)),
            ("hygiene typos", "detached", Some(600)),
            ("command-table", "detached", None),
            ("doc-links", "detached", None),
            ("clippy", "run", None),
            ("clippy-fuzz-libfuzzer", "run", None),
            ("clippy-sprout-no-features", "detached", None),
            ("clippy-sprout-s3-only", "detached", None),
            ("clippy-sprout-gcs-only", "detached", None),
            ("clippy-sprout-testing-only", "detached", None),
            ("clippy-sprout-s3-gcs", "detached", None),
            ("clippy-sprout-s3-testing", "detached", None),
            ("clippy-sprout-gcs-testing", "detached", None),
            ("clippy-sprout-s3-gcs-testing", "detached", None),
            ("clippy-sprout-conformance", "detached", None),
            ("release-check", "run", None),
            ("build-compile", "run", None),
            ("test-compile fable", "run", None),
            ("test-compile harbor", "run", None),
            ("test-compile hearth", "run", None),
            ("test-compile quarry", "run", None),
            ("test-compile sprout", "run", None),
            ("test-compile wisp", "run", None),
            ("test-compile xtask", "run", None),
            ("doc", "run", None),
            ("doc-default fable", "run", None),
            ("test-doc fable", "run", None),
            ("doc-default hearth", "run", None),
            ("test-doc hearth", "run", None),
            ("doc-default quarry", "run", None),
            ("test-doc quarry", "run", None),
            ("doc-default sprout", "run", None),
            ("test-doc sprout", "run", None),
            ("doc-default wisp", "run", None),
            ("test-doc wisp", "run", None),
            ("build-test-dev-node", "run", Some(3600)),
            ("test-lane-mock", "detached", Some(3600)),
            ("test", "run", Some(3600)),
            ("test-budget", "run", None),
            ("test-doctests", "run", Some(3600)),
            ("notices", "detached", None),
            ("deny-advisories", "detached", Some(600)),
            ("terraform-identity", "detached", Some(600)),
            ("terraform-cloud", "detached", Some(600)),
            ("terraform-sync", "detached", Some(600)),
            ("terraform-bootstrap", "detached", Some(600)),
            ("terraform-nimbus", "detached", Some(600)),
            ("terraform-encryption", "detached", Some(600)),
            ("terraform-arch", "detached", Some(600)),
            ("terraform-bandwidth", "detached", Some(600)),
            ("terraform-rehearsal", "detached", Some(600)),
            ("terraform-product-vault", "detached", Some(600)),
            ("terraform-audit-vault", "detached", Some(600)),
            ("terraform-fleet", "detached", Some(600)),
            ("terraform-owner-run", "detached", Some(600)),
            ("simd-x86", "skipped", None),
        ])
    );

    Ok(())
}

#[test]
fn terraform_encryption_runs_on_infra_only_diff() -> Result<(), String> {
    let mut stub = Stub::new(None, &["deploy/terraform/gcp/nodes.tf"]);
    let (ok, lines) = check(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    assert_eq!(lines.first().map(String::as_str), Some("scope: none"));
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("step terraform-encryption: ok (")),
        "{lines:?}"
    );
    let step = stub
        .detached_steps()
        .into_iter()
        .find(|s| s.name == "terraform-encryption")
        .ok_or("terraform-encryption did not run detached")?;
    assert_eq!(step.program, Some("bash"));
    assert_eq!(step.args, ["deploy/terraform/tests/encryption_test.sh"]);
    assert_eq!(
        xtask::check::deadline_for(&step, None),
        Some(std::time::Duration::from_secs(
            xtask::check::SHELL_DEADLINE_SECS
        ))
    );

    let mut unrelated = Stub::new(None, &["crates/wisp/src/lib.rs"]);
    check(&mut unrelated, &[])?;
    assert!(
        unrelated
            .ran_steps()
            .iter()
            .all(|s| s.name != "terraform-encryption")
    );

    let mut failing = Stub::new(Some("terraform-encryption"), &[]);
    assert!(!check(&mut failing, &["--all"])?.0);
    Ok(())
}

/// The planned `deny-advisories` steps, detached, with no arguments.
fn advisory_steps(stub: &Stub) -> usize {
    let detached = stub.detached_steps();
    let found: Vec<&Step> = detached
        .iter()
        .filter(|s| s.name == "deny-advisories")
        .collect();
    for step in &found {
        assert!(step.args.is_empty() && step.program.is_none(), "{step:?}");
    }
    found.len()
}

/// #12: every merge gate (`--train --base <rev>`, in either flag order) and `--all` plan exactly
/// one detached advisory step, whatever the diff, docs-only and empty included. A lane's
/// `--train` without a base and a plain `--base` follow the path triggers.
#[test]
fn deny_advisories_runs_in_every_merge_gate() -> Result<(), String> {
    for changed in [
        &[][..],
        &["docs/a.md"][..],
        &["crates/wisp/src/lib.rs"][..],
        &["deploy/terraform/gcp/nodes.tf"][..],
    ] {
        for args in [
            &["--train", "--base", "origin/main"][..],
            &["--base", "origin/main", "--train"][..],
            &["--all"][..],
        ] {
            let mut stub = Stub::new(None, changed);
            let (ok, lines) = check(&mut stub, args)?;
            assert!(ok, "{changed:?} {args:?}: {lines:?}");
            assert_eq!(advisory_steps(&stub), 1, "{changed:?} {args:?}: {lines:?}");
        }
        for args in [&["--train"][..], &["--base", "origin/main"][..], &[][..]] {
            let mut stub = Stub::new(None, changed);
            check(&mut stub, args)?;
            assert_eq!(advisory_steps(&stub), 0, "{changed:?} {args:?}");
        }
    }
    // A failing advisory step fails the merge gate.
    let mut stub = Stub::new(Some("deny-advisories"), &["docs/a.md"]);
    assert!(!check(&mut stub, &["--train", "--base", "origin/main"])?.0);
    Ok(())
}

/// #12: an ordinary PR check plans the advisory step when the root lockfile or the deny policy
/// changes, and not for a nested lockfile, the other notices inputs or source.
#[test]
fn deny_advisories_runs_for_its_inputs_only() -> Result<(), String> {
    for (changed, expected) in [
        (&["Cargo.lock"][..], 1),
        (&["deny.toml"][..], 1),
        (&["Cargo.lock", "deny.toml"][..], 1),
        (&["about.toml"][..], 0),
        (&["THIRD_PARTY_NOTICES.md"][..], 0),
        (&["experiments/probe/Cargo.lock"][..], 0),
        (&["crates/wisp/src/lib.rs"][..], 0),
        (&["docs/a.md"][..], 0),
    ] {
        let mut stub = Stub::new(None, changed);
        check(&mut stub, &[])?;
        assert_eq!(advisory_steps(&stub), expected, "{changed:?}");
    }
    let mut stub = Stub::new(Some("deny-advisories"), &["Cargo.lock"]);
    assert!(!check(&mut stub, &[])?.0);
    Ok(())
}

/// #12: without cargo-deny a merge gate cannot be green, even on a docs-only diff, and says how
/// to install it.
#[test]
fn deny_advisories_missing_tool_fails_with_setup_hint() -> Result<(), String> {
    let mut stub = Stub::new(None, &["docs/a.md"]);
    stub.missing_tools.push("cargo-deny");
    let (ok, lines) = check(&mut stub, &["--train", "--base", "origin/main"])?;
    assert!(!ok, "{lines:?}");
    assert!(
        lines.iter().any(|l| l.starts_with(
            "step deny-advisories: FAIL tool cargo-deny not installed; run scripts/setup.sh"
        )),
        "{lines:?}"
    );
    assert_eq!(advisory_steps(&stub), 0);
    Ok(())
}
