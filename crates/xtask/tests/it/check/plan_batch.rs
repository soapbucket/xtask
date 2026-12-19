//! check batch plan building, fuzz, miri, archived experiments and unsafe opt-in checks.

use super::*;

const SMALL_HOST_MEMINFO: &str = "MemTotal:       64644096 kB\n";

#[test]
fn system_runner_reads_absolute_meminfo_outside_the_checkout() -> Result<(), String> {
    let checkout = Scratch::new("batch-checkout")?;
    let host = Scratch::new("batch-host")?;
    let path = std::path::absolute(host.0.join("meminfo")).map_err(|e| e.to_string())?;
    put(&path, SMALL_HOST_MEMINFO).map_err(|e| e.to_string())?;
    let mut runner = SystemRunner { root: checkout.0 };
    let meminfo = runner.read_file(path.to_str().ok_or("non-UTF-8 meminfo path")?)?;
    assert_eq!(meminfo.as_deref(), Some(SMALL_HOST_MEMINFO));
    Ok(())
}

#[test]
fn a_64_gib_host_is_refused_before_any_step() {
    let mut stub = BatchStub::new(&["crates/sprout/src/lib.rs"]);
    stub.files
        .insert("/proc/meminfo".to_owned(), SMALL_HOST_MEMINFO.to_owned());
    let error = batch(&mut stub, &[]).err().unwrap_or_default();
    assert!(error.contains("61 GiB"), "{error}");
    assert!(error.contains("96 GiB"), "{error}");
    assert!(error.contains("repo.batch_memory_gib"), "{error}");
    let steps = stub.inner.ran_steps();
    assert!(steps.is_empty(), "ran steps before refusal: {steps:?}");
    assert_eq!(stub.state(), "");
    assert!(!stub.recorded);
}

#[test]
fn a_refused_small_host_writes_no_batch_state() -> Result<(), String> {
    let scratch = Scratch::new("batch-memory-floor")?;
    let mut stub = on_disk(&["crates/sprout/src/lib.rs"], &scratch);
    stub.files
        .insert("/proc/meminfo".to_owned(), SMALL_HOST_MEMINFO.to_owned());
    let (result, lines) = batch_raw(&stub, &[])?;
    let error = result.err().unwrap_or_default();
    assert!(error.contains("repo.batch_memory_gib"), "{error} {lines:?}");
    assert!(!scratch.0.join(BATCH_STATE).exists());
    assert!(!scratch.0.join(BATCH_LOCK).exists());
    assert!(stub.inner.ran_steps().is_empty(), "{lines:?}");
    Ok(())
}

#[test]
fn a_128_gib_host_runs_the_batch() -> Result<(), String> {
    let mut stub = BatchStub::new(&["crates/sprout/src/lib.rs"]);
    stub.files.insert(
        "/proc/meminfo".to_owned(),
        "MemTotal:       131072000 kB\n".to_owned(),
    );
    let (ok, lines) = batch(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    assert!(green_record(&lines).is_some(), "{lines:?}");
    Ok(())
}

#[test]
fn a_host_with_no_or_unreadable_meminfo_runs_the_batch() -> Result<(), String> {
    for meminfo in [None, Some("MemFree: 5 kB\nMemTotal: lots\n")] {
        let mut stub = BatchStub::new(&["crates/sprout/src/lib.rs"]);
        if let Some(text) = meminfo {
            stub.files
                .insert("/proc/meminfo".to_owned(), text.to_owned());
        }
        let (ok, lines) = batch(&mut stub, &[])?;
        assert!(ok, "{meminfo:?} {lines:?}");
        assert!(green_record(&lines).is_some(), "{meminfo:?} {lines:?}");
    }
    Ok(())
}

#[test]
fn full_fuzz_plan_and_prerequisites() -> Result<(), String> {
    let mut stub = BatchStub::new(&["crates/fable/src/lib.rs"]);
    let (ok, lines) = batch(&mut stub, &["--fuzz", "--fuzz-all"])?;
    assert!(ok, "{lines:?}");
    assert!(lines.iter().any(|l| l.starts_with("step fuzz-all: ok (")));
    assert_eq!(first_args(&stub, "fuzz-all"), Some(Vec::new()));
    assert_eq!(ran(&stub, "fuzz").len(), 0);
    // #6163: a missing cargo-fuzz or nightly skips the smoke with the install command.
    for nightly_missing in [false, true] {
        let mut stub = BatchStub::new(&[]);
        stub.no_nightly = nightly_missing;
        if !nightly_missing {
            stub.missing.push("cargo-fuzz");
        }
        let (ok, lines) = batch(&mut stub, &["--fuzz-all"])?;
        assert!(ok, "{lines:?}");
        let tool = if nightly_missing {
            "nightly-2026-10-13"
        } else {
            "cargo-fuzz"
        };
        assert!(
            lines.contains(&format!(
                "step fuzz-all: skipped: tool {tool} not installed; install: {}",
                xtask::check::install_command(tool)
            )),
            "{lines:?}"
        );
        assert_eq!(ran(&stub, "fuzz-all").len(), 0);
    }
    Ok(())
}

/// C10 (#5840): every batch plans the manifest's `deferred` steps, the companion suite included
/// on a diff no path list names, beside and before `test`. The train plans the companion on this
/// diff, so the batch runs the train's command for it (#5765).
#[test]
fn batch_plans_every_step_check_pr_defers() -> Result<(), String> {
    let mut stub = BatchStub::new(&["crates/nimbus/src/tally_task.rs"]);
    stub.inner.graph = Some(WorkspaceGraph {
        crates: vec![CrateNode {
            name: "nimbus".to_owned(),
            dir: "crates/nimbus".to_owned(),
            deps: Vec::new(),
            testing: true,
            train_only: false,
        }],
    });
    let (ok, lines) = batch(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    for name in deferred_steps() {
        assert!(!ran(&stub, name).is_empty(), "{name}: {lines:?}");
    }
    let m8 = first_args(&stub, "test-lane-mock").ok_or("no test-lane-mock")?;
    assert!(
        m8.starts_with(&names(&[
            "nextest", "run", "--locked", "-p", "ember", "--lib"
        ])),
        "{m8:?}"
    );
    assert!(
        m8.ends_with(&names(&[
            "--profile",
            "default",
            "--no-tests",
            "fail",
            "-E",
            "binary_id(=ember) & test(=demo::m6_spline::fera_vami::mock_zorefa_row_godi_for_kureke_before_its_fepafu)",
        ])),
        "{m8:?}"
    );
    assert_eq!(ran(&stub, "test-lane-mock").len(), 1, "{lines:?}");
    let at = |prefix: &str| lines.iter().position(|l| l.starts_with(prefix));
    assert!(
        at("step test-lane-mock: ok").is_some() && at("step test-lane-mock:") < at("step test: ok"),
        "{lines:?}"
    );
    assert!(
        !lines.iter().any(|l| l.starts_with("deferred to batch:")),
        "{lines:?}"
    );
    Ok(())
}

#[test]
fn batch_runs_pr_steps_with_all_scope() -> Result<(), String> {
    let mut stub = BatchStub::new(&["docs/a.md"]);
    let (ok, lines) = batch(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    assert_eq!(lines.first().map(String::as_str), Some("scope: all"));
    let compile = ran(&stub, "build-compile");
    assert_eq!(compile.len(), 1);
    for step in compile {
        assert_eq!(step.target, None);
        assert_eq!(
            step.args,
            names(&["clippy", "--workspace", "--locked", "--", "-D", "warnings"])
        );
    }
    for name in ["fmt", "clippy", "test", "doc"] {
        let args = first_args(&stub, name).ok_or("step did not run")?;
        assert!(
            name == "fmt" || args.contains(&"--workspace".to_owned()),
            "{name}: {args:?}"
        );
    }
    assert_eq!(
        first_args(&stub, "test-lemma-aggregate"),
        Some(names(&[
            "test",
            "--workspace",
            "--features",
            "sprout/gcs,sprout/s3",
            "--locked",
            "--test",
            "it",
            "--",
            "--ignored",
            "lemma::journal_malola_kuzavo_full_vose",
            "v1_journal_vato::journal_vato_zezuve_dulisi",
            "--exact",
        ]))
    );
    assert_eq!(
        first_args(&stub, "test-steady-intake"),
        Some(names(&[
            "test",
            "--workspace",
            "--features",
            "sprout/gcs,sprout/s3",
            "--locked",
            "--test",
            "it",
            "--",
            "--ignored",
            "zitose_intake::memory",
            "zitose_intake::mock",
            "--exact",
            "--test-threads=1"
        ]))
    );
    assert_eq!(first_args(&stub, "test-steady-intake-full"), None);
    assert!(
        lines
            .iter()
            .any(|line| line.contains("test-steady-intake-full: skipped: on demand (--sustained)")),
        "{lines:?}"
    );
    assert_eq!(first_args(&stub, "deny"), Some(names(&["deny", "check"])));
    assert_eq!(first_args(&stub, "vet"), Some(names(&["vet", "--locked"])));
    // The ignored 64 MiB row cases run in the batch tier, not in `check pr`.
    assert_eq!(
        first_args(&stub, "test-fable-max-row"),
        Some(names(&[
            "test",
            "--workspace",
            "--features",
            "sprout/gcs,sprout/s3",
            "--locked",
            "--test",
            "it",
            "--",
            "--ignored",
            "parcel::max_row",
            "row::max_row",
            "--test-threads=1"
        ]))
    );
    // The ignored 256 MiB request and 64 MiB document round-trip cases run in the batch tier.
    assert_eq!(
        first_args(&stub, "test-nimbus-max-write"),
        Some(names(&[
            "test",
            "--workspace",
            "--features",
            "sprout/gcs,sprout/s3",
            "--locked",
            "--test",
            "it",
            "--",
            "--ignored",
            "documents::memito_domu_tikefo_has_full_bazimu",
            "documents::max_record_mobe_vada_mize_by_get_and_probe",
            "--exact",
            "--test-threads=1"
        ]))
    );
    assert_eq!(
        first_args(&stub, "test-text-latency"),
        Some(names(&[
            "test",
            "--workspace",
            "--features",
            "sprout/gcs,sprout/s3",
            "--locked",
            "--test",
            "it",
            "--",
            "--ignored",
            "pomu_zorefa::batch_",
            "--nocapture"
        ]))
    );
    // The mid-size and cold counter pins run in the batch tier (#2476).
    assert_eq!(
        first_args(&stub, "test-mid-size-pins"),
        Some(names(&[
            "test",
            "--profile",
            "release-test",
            "-p",
            "ivy",
            "--locked",
            "--target-dir",
            "target/mid-size-pins",
            "--test",
            "it",
            "--",
            "--ignored",
            "quarry::latency::mid_vigi_letobi_bavu",
            "quarry::latency::mid_vigi_sepema_lafe_fosege_full",
            "quarry::latency::fatu_letobi_lugigo",
            "--exact",
            "--nocapture"
        ]))
    );
    // The two-process seed run runs its 200 seeds in the batch tier (#1782).
    assert_eq!(
        first_args(&stub, "test-two-process"),
        Some(names(&[
            "test",
            "--workspace",
            "--features",
            "sprout/gcs,sprout/s3",
            "--locked",
            "--test",
            "it",
            "--",
            "--ignored",
            "model_two_felulo::kupa_tenu",
            "--exact",
            "--nocapture",
        ]))
    );
    Ok(())
}

#[test]
fn two_process_step_prints_its_counters() -> Result<(), String> {
    let mut stub = BatchStub::new(&["docs/a.md"]);
    stub.two_process_seeds = SeedsOverride::Unset;
    let (ok, lines) = batch(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    let args = first_args(&stub, "test-two-process").ok_or("step did not run")?;
    assert!(
        args.ends_with(&names(&[
            "--ignored",
            "model_two_felulo::kupa_tenu",
            "--exact",
            "--nocapture"
        ])),
        "{args:?}"
    );
    Ok(())
}

/// #6163: a missing optional tool skips its step with the install command, the later steps still
/// run, and the batch passes.
#[test]
fn missing_tool_fails_with_setup_hint() -> Result<(), String> {
    let mut stub = BatchStub::new(&["docs/a.md"]);
    stub.missing = vec!["cargo-deny"];
    let (ok, lines) = batch(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    let want = "step deny: skipped: tool cargo-deny not installed; install: cargo install --locked cargo-deny";
    assert!(lines.contains(&want.to_owned()), "{lines:?}");
    assert_eq!(ran(&stub, "deny").len(), 0);
    assert_eq!(ran(&stub, "vet").len(), 1);
    Ok(())
}

/// #6163: whatever its tier, or with no tier entry at all, a missing optional tool skips its step
/// by name; nothing is read from the tools file.
#[test]
fn batch_reads_pins_from_every_tier() -> Result<(), String> {
    for (tool, step, args) in [
        ("cargo-deny", "deny", &[][..]),
        ("cargo-vet", "vet", &[][..]),
    ] {
        let mut stub = BatchStub::new(&["crates/a/src/lib.rs"]);
        stub.missing = vec![tool];
        let (_, lines) = batch(&mut stub, args)?;
        let want = format!(
            "step {step}: skipped: tool {tool} not installed; install: cargo install --locked {tool}"
        );
        assert!(lines.contains(&want), "{want}\n{lines:?}");
    }
    // A tool with no tier entry runs when installed, and skips when it is not.
    for missing in [false, true] {
        let mut stub = BatchStub::new(&["docs/a.md"]);
        stub.files.insert(
            ".config/tools.toml".to_owned(),
            "[pr]\ncargo-nextest = \"*\"\n".to_owned(),
        );
        if missing {
            stub.missing = vec!["cargo-vet"];
        }
        let (ok, lines) = batch(&mut stub, &[])?;
        assert!(ok, "{lines:?}");
        assert_eq!(ran(&stub, "vet").len(), usize::from(!missing), "{lines:?}");
    }
    Ok(())
}

#[test]
fn conditional_steps_skip_with_reason() -> Result<(), String> {
    let mut stub = BatchStub::new(&["docs/a.md"]);
    let (ok, lines) = batch(&mut stub, &["--fuzz"])?;
    assert!(ok, "{lines:?}");
    for want in [
        "step fuzz: skipped: no fuzz targets",
        "step miri: skipped: no unsafe changed",
    ] {
        assert!(lines.contains(&want.to_owned()), "{want}: {lines:?}");
    }
    assert!(stub.recorded);
    Ok(())
}

#[test]
fn fuzz_is_on_demand() -> Result<(), String> {
    let mut stub = BatchStub::new(&["crates/fable/src/lib.rs"]);
    stub.files
        .insert("fuzz/Cargo.toml".to_owned(), FUZZ.to_owned());
    let (ok, lines) = batch(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    assert!(
        lines.contains(&"step fuzz: skipped: on demand (--fuzz)".to_owned()),
        "{lines:?}"
    );
    assert_eq!(ran(&stub, "fuzz").len(), 0);
    assert!(stub.recorded);

    // The flag turns the step on.
    let mut only_fuzz = stub.clone();
    only_fuzz.inner = Stub::new(None, &["crates/fable/src/lib.rs"]);
    let (ok, _) = batch(&mut only_fuzz, &["--fuzz"])?;
    assert!(ok);
    assert_eq!(ran(&only_fuzz, "fuzz").len(), 1);
    Ok(())
}

#[test]
fn feature_build_builds_in_batch_after_test_and_never_in_pr() -> Result<(), String> {
    let mut stub = BatchStub::new(&["crates/sprout/src/lib.rs"]);
    let (ok, lines) = batch(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    assert_eq!(
        first_args(&stub, "hosted-probe-build"),
        Some(names(&[
            "check",
            "--locked",
            "--all-targets",
            "-p",
            "hearth",
            "--features",
            "hosted-probe",
        ]))
    );
    let steps: Vec<&str> = lines
        .iter()
        .filter_map(|l| l.strip_prefix("step "))
        .filter_map(|l| l.split(':').next())
        .collect();
    let test_at = steps.iter().position(|n| *n == "test").ok_or("no test")?;
    let early_at = steps
        .iter()
        .position(|n| *n == "hosted-probe-build")
        .ok_or("no hosted-probe-build")?;
    // It follows `test` on the serial lane, after the last test step and before `test-doctests`.
    assert!(test_at < early_at, "{steps:?}");
    let doctests_at = steps
        .iter()
        .position(|n| *n == "test-doctests")
        .ok_or("no test-doctests")?;
    assert!(early_at < doctests_at, "{steps:?}");
    // It is on the serial chain, never detached: a failed `test` stops the chain, so a detached
    // step would still run on its own thread and this one must not.
    let mut stopped = BatchStub::new(&["crates/sprout/src/lib.rs"]);
    stopped.inner.failing = Some("test");
    let (ok, stopped_lines) = batch(&mut stopped, &[])?;
    assert!(!ok, "{stopped_lines:?}");
    assert!(
        stopped_lines
            .iter()
            .any(|l| l == "step hosted-probe-build: not run"),
        "{stopped_lines:?}"
    );
    assert!(
        ran(&stopped, "hosted-probe-build").is_empty(),
        "a detached step would still start after `test` failed"
    );

    // `check pr` never compiles the owner-run feature.
    let mut pr = Stub::new(None, &["crates/wisp/src/lib.rs"]);
    check(&mut pr, &[])?;
    assert!(
        pr.ran_steps()
            .iter()
            .all(|s| s.name != "hosted-probe-build"),
        "{:?}",
        pr.ran_steps().iter().map(|s| s.name).collect::<Vec<_>>()
    );
    Ok(())
}

#[test]
fn vet_runs_in_the_chain_after_test() -> Result<(), String> {
    // vet rewrites supply-chain/*.toml, which the test step's taplo check reads, so it must never
    // overlap test (#1110): a failing test leaves vet unstarted.
    let mut stub = BatchStub::new(&["crates/sprout/src/lib.rs"]);
    stub.inner.failing = Some("test");
    let (ok, lines) = batch(&mut stub, &[])?;
    assert!(!ok);
    assert!(lines.contains(&"step vet: not run".to_owned()), "{lines:?}");
    assert_eq!(ran(&stub, "vet").len(), 0);
    Ok(())
}

/// #6176 C6 (owner, Dec 18 2026): `check batch` compiles, once, each live experiment its diff
/// reaches only through cargo path dependencies (compile only, no test step), and nothing for a
/// change that does not reach it; `check pr` plans none of these
/// (`path_dependency_reach_plans_nothing_in_check_pr`).
#[test]
fn batch_compiles_experiments_reached_through_path_dependencies() -> Result<(), String> {
    let batch_stub = |changed: &str| {
        let mut stub = BatchStub::new(&[changed]);
        stub.experiments = experiments_of(&[("dep", "Status: live")]);
        for (path, body) in PATH_DEPENDENCY_FILES {
            stub.files.insert((*path).to_owned(), (*body).to_owned());
            if path.starts_with("experiments/") {
                stub.inner.experiment_files.push(path);
            }
        }
        stub
    };
    let targets = |stub: &BatchStub, name: &str| -> Vec<Option<String>> {
        ran(stub, name).into_iter().map(|s| s.target).collect()
    };
    for changed in PATH_DEPENDENCY_REACHES {
        let mut stub = batch_stub(changed);
        let (ok, lines) = batch(&mut stub, &[])?;
        assert!(ok, "{changed}: {lines:?}");
        assert_eq!(
            targets(&stub, "experiments"),
            [Some("dep".to_owned())],
            "{changed}: {lines:?}"
        );
        assert!(targets(&stub, "experiments-test").is_empty(), "{changed}");
    }
    for changed in PATH_DEPENDENCY_MISSES {
        let mut stub = batch_stub(changed);
        let (ok, lines) = batch(&mut stub, &[])?;
        assert!(ok, "{changed}: {lines:?}");
        assert!(
            targets(&stub, "experiments").is_empty(),
            "{changed}: {lines:?}"
        );
    }
    Ok(())
}

#[test]
fn batch_plan_has_no_experiment_or_smoke_step() -> Result<(), String> {
    let mut stub = BatchStub::new(&["crates/ember/Cargo.toml", "Cargo.lock"]);
    stub.experiments = experiments_of(&[
        ("live-one", "Status: live"),
        ("runs", "Status: live"),
        ("py-one", "Status: live\nLang: python"),
        (
            "old-one",
            "Status: archived at abc1234; rerun from that commit",
        ),
    ]);
    let (ok, lines) = batch(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    for forbidden in [
        "experiments",
        "experiments-smoke-build",
        "experiments-smoke",
    ] {
        assert!(
            ran(&stub, forbidden).is_empty(),
            "batch planned {forbidden}: {:?}",
            ran(&stub, forbidden)
        );
    }
    assert!(
        !lines.iter().any(|l| l.starts_with("experiments total:")
            || l.starts_with("step experiments ")
            || l.starts_with("step experiments-smoke")),
        "{lines:?}"
    );
    let archive = ran(&stub, "experiments-archive");
    assert_eq!(archive.len(), 1, "{archive:?}");
    assert_eq!(archive[0].target.as_deref(), Some("old-one"));
    Ok(())
}

#[test]
fn batch_checks_each_archived_commit_holds_its_folder() -> Result<(), String> {
    let mut stub = BatchStub::new(&["docs/a.md"]);
    let (ok, lines) = batch(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    let archive = ran(&stub, "experiments-archive");
    assert_eq!(archive.len(), 1, "{archive:?}");
    let step = archive.first().ok_or("no archive step")?;
    assert_eq!(
        step.args,
        names(&["cat-file", "-e", "abc1234:experiments/old-one"])
    );
    assert_eq!(step.program, Some("git"));
    // A commit that is missing or lacks the folder fails the batch, naming the entry.
    let mut stub = BatchStub::new(&["docs/a.md"]);
    stub.inner.failing = Some("experiments-archive");
    let (ok, lines) = batch(&mut stub, &[])?;
    assert!(!ok, "{lines:?}");
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("step experiments-archive old-one: FAIL")),
        "{lines:?}"
    );
    assert!(!stub.recorded);
    Ok(())
}

#[test]
fn an_unreadable_experiment_readme_is_a_setup_error() -> Result<(), String> {
    let mut stub = BatchStub::new(&["docs/a.md"]);
    stub.experiments = Err("experiments/a/README.md: unknown status `alive`".to_owned());
    let (result, _lines) = batch_raw(&stub, &[])?;
    let err = result.expect_err("bad README");
    assert!(err.contains("experiments/a/README.md"), "{err}");
    Ok(())
}

#[test]
fn batch_runs_m2_with_ten_thousand_documents() -> Result<(), String> {
    let mut stub = BatchStub::new(&["crates/ember/src/demo/m2.rs"]);
    let (ok, lines) = batch(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    assert_eq!(
        first_args(&stub, "demo-m2"),
        Some(names(&[
            "run", "--locked", "-p", "ember", "--", "demo", "m2", "--docs", "10000"
        ]))
    );
    assert_eq!(
        first_args(&stub, "demo-m5"),
        Some(names(&[
            "run",
            "--locked",
            "-p",
            "ember",
            "--",
            "demo",
            "m5",
            "--hours",
            "1",
            "--seeds",
            "200",
            "--evidence",
            BATCH_EVIDENCE_DIR
        ]))
    );
    Ok(())
}

#[test]
fn demo_m5_and_the_seed_run_share_one_seed_count() -> Result<(), String> {
    const CHILD: &str = "XTASK_TEST_TWO_PROCESS_SEEDS";
    if std::env::var_os(CHILD).is_some() {
        let mut stub = BatchStub::new(&["docs/a.md"]);
        let (ok, lines) = batch(&mut stub, &[])?;
        assert!(ok, "{lines:?}");
        assert_eq!(
            first_args(&stub, "demo-m5"),
            Some(names(&[
                "run",
                "--locked",
                "-p",
                "ember",
                "--",
                "demo",
                "m5",
                "--hours",
                "1",
                "--seeds",
                "2000",
                "--evidence",
                BATCH_EVIDENCE_DIR
            ])),
            "{lines:?}"
        );
        let seeded = ran(&stub, "test-two-process")
            .into_iter()
            .next()
            .ok_or("test-two-process did not run")?;
        let command = step_command(std::path::Path::new("."), &seeded, false);
        let mut seeds = None;
        for (key, value) in command.get_envs() {
            if key == "TWO_PROCESS_SEEDS" {
                seeds = value;
            }
        }
        assert_eq!(seeds, Some(std::ffi::OsStr::new("2000")), "{command:?}");
        return Ok(());
    }

    let mut default = BatchStub::new(&["docs/a.md"]);
    default.two_process_seeds = SeedsOverride::Unset;
    let (ok, lines) = batch(&mut default, &[])?;
    assert!(ok, "{lines:?}");
    assert_eq!(
        first_args(&default, "demo-m5"),
        Some(names(&[
            "run",
            "--locked",
            "-p",
            "ember",
            "--",
            "demo",
            "m5",
            "--hours",
            "1",
            "--seeds",
            "200",
            "--evidence",
            BATCH_EVIDENCE_DIR
        ])),
        "{lines:?}"
    );
    for value in ["x", "0"] {
        let mut invalid = BatchStub::new(&["docs/a.md"]);
        invalid.two_process_seeds = SeedsOverride::Value(value.to_owned());
        let error = batch(&mut invalid, &[]).expect_err("not a seed count");
        assert!(error.contains("TWO_PROCESS_SEEDS"), "{value}: {error}");
        assert!(invalid.inner.ran_steps().is_empty(), "{value}: {error}");
    }

    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    let output = Command::new(me)
        .args([
            "--exact",
            "check::plan_batch::demo_m5_and_the_seed_run_share_one_seed_count",
            "--test-threads=1",
        ])
        .env(CHILD, "1")
        .env("TWO_PROCESS_SEEDS", "2000")
        .output()
        .map_err(|e| e.to_string())?;
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("1 passed"), "{stdout}");
    Ok(())
}

#[test]
fn demo_m5_reads_evidence_only_when_both_steps_run() -> Result<(), String> {
    let changed = ["docs/a.md"];
    let no_evidence = names(&[
        "run", "--locked", "-p", "ember", "--", "demo", "m5", "--hours", "1", "--seeds", "200",
    ]);
    let with_evidence = names(&[
        "run",
        "--locked",
        "-p",
        "ember",
        "--",
        "demo",
        "m5",
        "--hours",
        "1",
        "--seeds",
        "200",
        "--evidence",
        BATCH_EVIDENCE_DIR,
    ]);
    let note =
        |step: &str| format!("note: demo-m5 produces its own evidence: {step} not in this run");
    let mut full = BatchStub::new(&changed);
    full.two_process_seeds = SeedsOverride::Unset;
    let (ok, full_lines) = batch(&mut full, &[])?;
    assert!(ok, "{full_lines:?}");
    let resume = cut_off_log(&full_lines, STUB_HEAD);
    let cases: [(&[&str], bool, &[&str]); 6] = [
        (
            &["--only", "demo-m5"],
            false,
            &["test-two-process", "test-text-latency"],
        ),
        (
            &["--from", "demo-m5"],
            false,
            &["test-two-process", "test-text-latency"],
        ),
        (
            &["--from", "demo-m5", "--resume", RESUME_LOG],
            false,
            &["test-two-process", "test-text-latency"],
        ),
        (
            &["--except", "test-two-process"],
            false,
            &["test-two-process"],
        ),
        (
            &["--from", "test-text-latency"],
            false,
            &["test-two-process"],
        ),
        (
            &["--only", "test-two-process,test-text-latency,demo-m5"],
            true,
            &[],
        ),
    ];
    for (args, evidence, missing) in cases {
        let mut stub = BatchStub::new(&changed);
        stub.two_process_seeds = SeedsOverride::Unset;
        stub.files.insert(RESUME_LOG.to_owned(), resume.clone());
        let (ok, lines) = batch(&mut stub, args)?;
        assert!(ok, "{args:?}: {lines:?}");
        let expected = if evidence {
            &with_evidence
        } else {
            &no_evidence
        };
        assert_eq!(
            first_args(&stub, "demo-m5").as_deref(),
            Some(expected.as_slice()),
            "{args:?}: {lines:?}"
        );
        for step in ["test-two-process", "test-text-latency"] {
            let want = note(step);
            let present = lines.contains(&want);
            assert_eq!(
                present,
                missing.contains(&step),
                "{args:?}: {step}: {lines:?}"
            );
        }
    }
    Ok(())
}

/// Mutant: add `fault-scan` to the `check pr` plan, or drop it from `check batch`.
#[test]
fn batch_lists_fault_scan_step() -> Result<(), String> {
    let mut batch_stub = BatchStub::new(&["crates/ember/src/vafo_tenu/mod.rs"]);
    let (ok, lines) = batch(&mut batch_stub, &[])?;
    assert!(ok, "{lines:?}");
    assert_eq!(
        first_args(&batch_stub, "fault-scan"),
        Some(names(&[
            "run",
            "--locked",
            "-p",
            "ember",
            "--",
            "fault-scan",
            "--op",
            "all",
            "--scenario",
            "all",
            "--window",
            "both",
            "--seeds",
            "2",
        ]))
    );
    let mut pr_stub = Stub::new(None, &["crates/ember/src/vafo_tenu/mod.rs"]);
    let (pr_ok, pr_lines) = check(&mut pr_stub, &["--all"])?;
    assert!(pr_ok, "{pr_lines:?}");
    assert!(
        pr_stub.ran_steps().iter().all(|s| s.name != "fault-scan"),
        "pr plan must not run fault-scan: {:?}",
        pr_stub.ran_steps()
    );
    Ok(())
}

#[test]
fn fuzz_runs_only_targets_of_changed_crates() -> Result<(), String> {
    let mut stub = BatchStub::new(&["crates/fable/src/lib.rs"]);
    stub.files
        .insert("fuzz/Cargo.toml".to_owned(), FUZZ.to_owned());
    let (ok, lines) = batch(&mut stub, &["--fuzz"])?;
    assert!(ok, "{lines:?}");
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("step fuzz container: ok (")),
        "{lines:?}"
    );

    let mut other = BatchStub::new(&["crates/sprout/src/lib.rs"]);
    other
        .files
        .insert("fuzz/Cargo.toml".to_owned(), FUZZ.to_owned());
    let (_, lines) = batch(&mut other, &["--fuzz"])?;
    assert_eq!(ran(&other, "fuzz").len(), 0);
    let want = "step fuzz: skipped: no fuzz target changed";
    assert!(lines.contains(&want.to_owned()), "{lines:?}");

    let mut harness = BatchStub::new(&["fuzz/fuzz_targets/container.rs"]);
    harness
        .files
        .insert("fuzz/Cargo.toml".to_owned(), FUZZ.to_owned());
    batch(&mut harness, &["--fuzz"])?;
    assert_eq!(ran(&harness, "fuzz").len(), 1);
    Ok(())
}

/// A small synthetic decoder inventory (the test's own fixture, not the repository's rows) and a
/// fuzz manifest listing the frame, root, parcel and container targets, over a `formats`
/// dependency. Each target owns a `[coverage]` row on its own source file; frame, root and parcel
/// also read `container.rs` through `[exercises]`.
fn fuzz_batch(changed: &[&str]) -> BatchStub {
    let mut stub = BatchStub::new(changed);
    let manifest = ["frame", "root", "parcel", "container"].iter().fold(
        FUZZ.split("[[bin]]").next().unwrap_or("").to_owned(),
        |m, t| format!("{m}[[bin]]\nname = \"{t}\"\npath = \"fuzz_targets/{t}.rs\"\n"),
    );
    stub.files.insert("fuzz/Cargo.toml".to_owned(), manifest);
    let reads_container = "[exercises]\n\"crates/fable/src/container.rs\" = ";
    for (name, text) in [
        ("na", "[coverage]\n".to_owned()),
        (
            "frame",
            format!(
                "[seeds]\nframe = \"resealed\"\n[coverage]\n\"crates/fable/src/frame.rs::decode_extended#1\" = \"frame|Frame::decode_extended(\"\n{reads_container}\"frame\"\n"
            ),
        ),
        (
            "root",
            format!(
                "[seeds]\nroot = \"resealed.root\"\n[coverage]\n\"crates/fable/src/root.rs::decode#1\" = \"root|Root::decode(\"\n{reads_container}\"root\"\n"
            ),
        ),
        (
            "parcel",
            format!(
                "[seeds]\nsegment = \"resealed\"\n[coverage]\n\"crates/fable/src/parcel.rs::decode#1\" = \"parcel|Parcel::decode(\"\n{reads_container}\"parcel\"\n"
            ),
        ),
        (
            "container",
            "[seeds]\ncontainer = \"empty.plain\"\n[coverage]\n\"crates/fable/src/container.rs::verify#1\" = \"container|.verify(\"\n".to_owned(),
        ),
    ] {
        stub.files
            .insert(format!("fuzz/inventory/{name}.toml"), text);
    }
    stub
}

fn fuzz_targets_run(stub: &BatchStub) -> Vec<String> {
    let mut targets: Vec<String> = stub
        .inner
        .ran_steps()
        .into_iter()
        .filter(|s| s.name == "fuzz")
        .filter_map(|s| s.target)
        .collect();
    targets.sort();
    targets
}

#[test]
fn fuzz_batch_changing_only_wal_rs_plans_the_wal_target() -> Result<(), String> {
    // Acceptance row 1 of #1644: not the parcel, ROOT or container targets.
    let mut stub = fuzz_batch(&["crates/fable/src/frame.rs"]);
    let (ok, lines) = batch(&mut stub, &["--fuzz"])?;
    assert!(ok, "{lines:?}");
    assert_eq!(fuzz_targets_run(&stub), names(&["frame"]), "{lines:?}");
    Ok(())
}

#[test]
fn fuzz_batch_changing_a_shared_file_plans_every_target_that_reads_it() -> Result<(), String> {
    let mut stub = fuzz_batch(&["crates/fable/src/container.rs"]);
    batch(&mut stub, &["--fuzz"])?;
    assert_eq!(
        fuzz_targets_run(&stub),
        names(&["container", "frame", "parcel", "root"])
    );
    Ok(())
}

#[test]
fn fuzz_batch_changing_a_fuzz_target_file_plans_that_target() -> Result<(), String> {
    // Acceptance row 2 of #1644, for the target file, its corpus and its dictionary.
    for changed in [
        "fuzz/fuzz_targets/root.rs",
        "fuzz/corpus/root/resealed.root",
        "fuzz/root.dict",
    ] {
        let mut stub = fuzz_batch(&[changed]);
        let (ok, lines) = batch(&mut stub, &["--fuzz"])?;
        assert!(ok, "{lines:?}");
        assert_eq!(fuzz_targets_run(&stub), names(&["root"]), "{changed}");
    }
    // A shared harness file runs them all.
    let mut stub = fuzz_batch(&["fuzz/fixtures.rs"]);
    batch(&mut stub, &["--fuzz"])?;
    assert_eq!(fuzz_targets_run(&stub).len(), 4);
    Ok(())
}

#[test]
fn fuzz_batch_runs_every_target_for_a_source_file_the_inventory_does_not_name() -> Result<(), String>
{
    let mut stub = fuzz_batch(&["crates/fable/src/brand_new_decoder.rs"]);
    batch(&mut stub, &["--fuzz"])?;
    assert_eq!(fuzz_targets_run(&stub).len(), 4);
    // Tests of a fuzzed crate and unrelated crates run none.
    let mut stub = fuzz_batch(&["crates/fable/tests/it/frame.rs", "crates/xtask/src/lib.rs"]);
    let (_, lines) = batch(&mut stub, &["--fuzz"])?;
    assert_eq!(fuzz_targets_run(&stub), Vec::<String>::new());
    assert!(lines.contains(&"step fuzz: skipped: no fuzz target changed".to_owned()));
    Ok(())
}

#[test]
fn fuzz_fails_a_target_without_committed_seeds() -> Result<(), String> {
    let mut stub = BatchStub::new(&["crates/fable/src/lib.rs"]);
    stub.files
        .insert("fuzz/Cargo.toml".to_owned(), FUZZ.to_owned());
    stub.absent_dirs = names(&["fuzz/corpus/container"]);
    let (ok, lines) = batch(&mut stub, &["--fuzz"])?;
    assert!(!ok, "{lines:?}");
    assert_eq!(ran(&stub, "fuzz").len(), 0);
    let want = "step fuzz: FAIL missing seed fuzz/corpus/container/seed";
    assert!(lines.contains(&want.to_owned()), "{lines:?}");
    assert!(!stub.recorded);
    Ok(())
}

#[test]
fn fuzz_runs_for_table_form_dependency() -> Result<(), String> {
    let mut stub = BatchStub::new(&["crates/fable/src/lib.rs"]);
    stub.files
        .insert("fuzz/Cargo.toml".to_owned(), FUZZ_TABLE.to_owned());
    batch(&mut stub, &["--fuzz"])?;
    assert_eq!(ran(&stub, "fuzz").len(), 1);
    Ok(())
}

#[test]
fn fuzz_runs_when_a_dependency_of_formats_changed() -> Result<(), String> {
    // The fuzz crate depends on store, which depends on formats: a formats change reaches it.
    let mut stub = BatchStub::new(&["crates/fable/src/lib.rs"]);
    stub.files
        .insert("fuzz/Cargo.toml".to_owned(), FUZZ_STORE.to_owned());
    batch(&mut stub, &["--fuzz"])?;
    assert_eq!(ran(&stub, "fuzz").len(), 1);
    // A change in a crate nothing the fuzz crate uses depends on does not.
    let mut other = BatchStub::new(&["crates/xtask/src/lib.rs"]);
    other
        .files
        .insert("fuzz/Cargo.toml".to_owned(), FUZZ_STORE.to_owned());
    batch(&mut other, &["--fuzz"])?;
    assert_eq!(ran(&other, "fuzz").len(), 0);
    Ok(())
}

#[test]
fn miri_runs_for_changed_crates_with_unsafe() -> Result<(), String> {
    let mut stub = BatchStub::new(&["crates/fable/src/lib.rs", "crates/sprout/src/lib.rs"]);
    stub.unsafe_dirs = vec!["crates/fable"];
    let (ok, lines) = batch(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    assert_eq!(
        first_args(&stub, "miri"),
        Some(names(&[
            "+nightly-2026-10-13",
            "miri",
            "test",
            "-p",
            "fable",
            "--lib",
            "--target-dir",
            "target/miri-fable"
        ]))
    );
    assert_eq!(ran(&stub, "miri").len(), 1);
    Ok(())
}

fn e2e_batch() -> BatchStub {
    let mut stub = BatchStub::new(&["docs/a.md"]);
    let mut workspace = graph();
    workspace.crates.push(node("ember", &["fable"]));
    stub.inner.graph = Some(workspace);
    stub
}

fn e2e_build_at(steps: &[Step]) -> Result<usize, String> {
    steps
        .iter()
        .position(|s| s.name == "build-compile" && s.target.as_deref() == Some("ember"))
        .ok_or_else(|| "no ember build".to_owned())
}

#[test]
fn miri_runs_detached_from_the_start() -> Result<(), String> {
    let mut stub = BatchStub::new(&["crates/kiln/src/lib.rs"]);
    let mut workspace = graph();
    workspace.crates.push(node("kiln", &[]));
    stub.inner.graph = Some(workspace);
    stub.unsafe_dirs.push("crates/kiln");
    // The first chain step cannot finish until both Miri passes are running.
    stub.inner.meeting = Some((vec!["fmt", "miri", "simd-x86"], Rendezvous::new(3)));
    let (ok, lines) = batch(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    let detached = stub.inner.detached_steps();
    let lattice = detached
        .iter()
        .find(|s| s.name == "miri")
        .ok_or("no Miri")?;
    assert_eq!(
        lattice.args,
        [
            "+nightly-2026-10-13",
            "miri",
            "test",
            "-p",
            "kiln",
            "--lib",
            "--target-dir",
            "target/miri-kiln",
        ]
    );
    let modes: Vec<_> = detached
        .iter()
        .filter(|s| s.name == "simd-x86")
        .map(|s| s.target.as_deref())
        .collect();
    assert_eq!(modes, [Some("miri")]);
    assert_eq!(ran(&stub, "simd-x86").len(), 2);
    Ok(())
}

#[test]
fn docs_run_beside_with_their_own_target_dir() -> Result<(), String> {
    let mut stub = e2e_batch();
    stub.inner.meeting = Some((vec!["doc", "test-compile"], Rendezvous::new(2)));
    let (ok, lines) = batch(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    let steps = stub.inner.ran_steps();
    let build = e2e_build_at(&steps)?;
    let detached = stub.inner.detached_steps();
    let mut docs = 0;
    for (at, step) in steps.iter().enumerate() {
        if matches!(step.name, "doc" | "doc-default" | "test-doc") {
            docs += 1;
            assert!(at > build && detached.contains(step), "{step:?}");
            assert!(step.rustdocflags);
            assert!(!step.args.iter().any(|a| a == "--target-dir"));
        }
    }
    assert_eq!(docs, 11);
    Ok(())
}

fn assert_e2e_command(step: &Step) {
    assert_eq!(step.program, None);
    let command = step_command(std::path::Path::new("."), step, false);
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .map_or_else(|| PathBuf::from("target"), PathBuf::from)
        .join("ember-beside");
    assert!(
        command
            .get_envs()
            .any(|(k, v)| k == "CARGO_TARGET_DIR" && v == Some(target.as_os_str()))
    );
    assert!(
        command
            .get_envs()
            .any(|(k, v)| k == "CARGO_BUILD_JOBS" && v == Some(std::ffi::OsStr::new("8")))
    );
}

#[test]
fn e2e_runs_leave_the_chain_or_name_what_they_share() -> Result<(), String> {
    let mut stub = e2e_batch();
    // M2 stages a private node, M5 binds port zero, and the seed run uses stub stores.
    // M2 overlaps test compilation. M5 measures latency after nextest finishes.
    stub.inner.meeting = Some((vec!["demo-m2", "test-compile"], Rendezvous::new(2)));
    let (ok, lines) = batch(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    let steps = stub.inner.ran_steps();
    let build = e2e_build_at(&steps)?;
    let test = steps
        .iter()
        .position(|s| s.name == "test")
        .ok_or("no test")?;
    let detached = stub.inner.detached_steps();
    let mut runs = Vec::new();
    for (at, step) in steps.iter().enumerate() {
        if matches!(
            step.name,
            "build-instr-stage" | "instr" | "demo-m2" | "demo-m5" | "fault-scan"
        ) {
            assert!(detached.contains(step), "{step:?}");
            assert_e2e_command(step);
            if matches!(step.name, "demo-m5" | "fault-scan") {
                assert!(at > test, "{step:?}");
            } else if step.name != "build-instr-stage" {
                assert!(at > build, "{step:?}");
            }
            runs.push(step.name);
        }
    }
    assert_eq!(
        runs,
        [
            "build-instr-stage",
            "instr",
            "demo-m2",
            "demo-m5",
            "fault-scan"
        ]
    );
    Ok(())
}

#[test]
fn failed_demo_stops_waiting_e2e_runs() -> Result<(), String> {
    let mut stub = e2e_batch();
    // Hold M2 until the driver has queued both followers and reached vet.
    stub.inner.meeting = Some((vec!["demo-m2", "vet"], Rendezvous::new(2)));
    stub.inner.failing = Some("demo-m2");
    let (ok, lines) = batch(&mut stub, &[])?;
    assert!(!ok, "{lines:?}");
    assert!(lines.iter().any(|l| l.starts_with("step demo-m2: FAIL")));
    for name in ["demo-m5", "fault-scan"] {
        assert!(ran(&stub, name).is_empty(), "{name}");
        assert!(
            lines.contains(&format!("step {name}: not run")),
            "{lines:?}"
        );
    }
    Ok(())
}

#[test]
fn parallel_m5_waits_for_both_evidence_steps_without_m2() -> Result<(), String> {
    for producer in ["test-two-process", "test-text-latency"] {
        let mut stub = e2e_batch();
        // Keep this producer running until M5 and the seed run are queued. The
        // driver must be free to reach vet while the M5 worker waits.
        stub.inner.meeting = Some((vec![producer, "vet"], Rendezvous::new(2)));
        stub.inner.failing = Some(producer);
        let (ok, lines) = batch(
            &mut stub,
            &[
                "--only",
                "build-compile ember,test-two-process,test-text-latency,vet,demo-m5,fault-scan",
            ],
        )?;
        assert!(!ok, "{lines:?}");
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with(&format!("step {producer}: FAIL"))),
            "{lines:?}"
        );
        assert!(
            lines.iter().any(|l| l.starts_with("step vet: ok")),
            "{lines:?}"
        );
        for name in ["demo-m5", "fault-scan"] {
            assert!(ran(&stub, name).is_empty(), "{name}");
            assert!(
                lines.contains(&format!("step {name}: not run")),
                "{lines:?}"
            );
        }
    }
    Ok(())
}

#[test]
fn m5_waits_for_nextest_even_without_m2() -> Result<(), String> {
    let mut stub = e2e_batch();
    stub.inner.failing = Some("test");
    let (ok, lines) = batch(
        &mut stub,
        &["--only", "build-compile ember,test,demo-m5,fault-scan"],
    )?;
    assert!(!ok, "{lines:?}");
    // `test-lane-mock` runs beside the kept `test` (#5840), on its own thread in either order.
    let chain: Vec<&str> = ran_names(&stub)
        .into_iter()
        .filter(|name| *name != "test-lane-mock")
        .collect();
    assert_eq!(chain, ["build-test-dev-node", "build-compile", "test"]);
    assert!(
        lines.contains(&"step demo-m5: not run".to_owned()),
        "{lines:?}"
    );
    Ok(())
}

#[test]
fn missing_vet_blocks_e2e_runs_at_the_compile_boundary() -> Result<(), String> {
    // #6163: cargo-vet is optional, so its step is skipped and does not block the e2e runs.
    let mut stub = e2e_batch();
    stub.missing = vec!["cargo-vet"];
    let (ok, lines) = batch(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    let skip = format!(
        "step vet: skipped: tool cargo-vet not installed; install: {}",
        xtask::check::install_command("cargo-vet")
    );
    assert!(lines.contains(&skip), "{lines:?}");
    assert!(ran(&stub, "vet").is_empty(), "{lines:?}");
    for name in ["demo-m2", "demo-m5", "fault-scan"] {
        assert!(!ran(&stub, name).is_empty(), "{name}: {lines:?}");
    }
    Ok(())
}

#[test]
fn filtering_out_a_demo_keeps_the_other_runs_serial() -> Result<(), String> {
    let mut stub = e2e_batch();
    let (ok, lines) = batch(&mut stub, &["--except", "demo-m5"])?;
    assert!(ok, "{lines:?}");
    let steps = stub.inner.ran_steps();
    let detached = stub.inner.detached_steps();
    let mut runs = Vec::new();
    for step in &steps {
        if matches!(step.name, "demo-m2" | "demo-m5" | "fault-scan") {
            assert!(!detached.contains(step));
            assert_e2e_command(step);
            runs.push(step.name);
        }
    }
    assert_eq!(runs, ["demo-m2", "fault-scan"]);
    Ok(())
}

#[test]
fn lane_moves_keep_the_step_set() -> Result<(), String> {
    // The same graph without the separate e2e compile has the original serial plan.
    let mut serial = BatchStub::new(&["docs/a.md"]);
    let (ok, before) = batch(&mut serial, &[])?;
    assert!(ok, "{before:?}");
    let mut stub = e2e_batch();
    let (ok, lines) = batch(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    let mut expected: Vec<_> = before
        .iter()
        .filter(|l| l.starts_with("batch-step: "))
        .map(String::as_str)
        .collect();
    let at = expected
        .iter()
        .position(|l| *l == "batch-step: run build-compile")
        .ok_or("no build")?;
    expected.insert(at + 1, "batch-step: run build-compile ember");
    expected.insert(at + 2, "batch-step: run test-compile ember");
    let header: Vec<_> = lines
        .iter()
        .filter(|l| l.starts_with("batch-step: "))
        .map(String::as_str)
        .collect();
    assert_eq!(header, expected);
    let labels: Vec<_> = header
        .iter()
        .filter_map(|l| l.splitn(3, ' ').nth(2))
        .collect();
    let results: Vec<_> = lines
        .iter()
        .filter_map(|l| l.strip_prefix("step ")?.split_once(": ").map(|p| p.0))
        .collect();
    assert_eq!(results, labels);
    let result = format!(
        "check-result: ok={} failed=0 not_run=0 held=0",
        labels.len()
    );
    assert!(lines.contains(&result), "{result}: {lines:?}");
    assert_eq!(
        xtask::check::counted()
            .into_iter()
            .map(|(_, n)| n)
            .collect::<Vec<_>>(),
        [2, 3, 1, 2, 1, 2, 12, 2, 2, 2, 3]
    );
    // The 11 docs and 4 e2e runs have moved, with no extra steps in the result.
    assert_eq!(
        stub.inner.detached_steps().len(),
        serial.inner.detached_steps().len() + 15
    );
    Ok(())
}

/// The skip line of a step whose nightly toolchain, or its Miri, is not installed (#6163).
fn nightly_skip(step: &str, miri: bool) -> String {
    let nightly = NIGHTLY.trim();
    let what = if miri {
        format!("{nightly} (miri)")
    } else {
        nightly.to_owned()
    };
    format!(
        "step {step}: skipped: tool {what} not installed; install: {}",
        xtask::check::install_command(nightly)
    )
}

#[test]
fn missing_nightly_fails_with_setup_hint() -> Result<(), String> {
    let mut stub = BatchStub::new(&["crates/fable/src/lib.rs"]);
    stub.files
        .insert("fuzz/Cargo.toml".to_owned(), FUZZ.to_owned());
    stub.unsafe_dirs = vec!["crates/fable"];
    stub.no_nightly = true;
    let (ok, lines) = batch(&mut stub, &["--fuzz"])?;
    assert!(ok, "{lines:?}");
    assert!(lines.contains(&nightly_skip("fuzz", false)), "{lines:?}");
    assert!(lines.contains(&nightly_skip("miri", true)), "{lines:?}");
    assert_eq!(ran(&stub, "fuzz").len(), 0);
    assert_eq!(ran(&stub, "miri").len(), 0);
    Ok(())
}

#[test]
fn missing_nightly_fails_the_miri_step_when_fuzz_is_skipped() -> Result<(), String> {
    let mut stub = BatchStub::new(&["crates/fable/src/lib.rs"]);
    stub.unsafe_dirs = vec!["crates/fable"];
    stub.no_nightly = true;
    let (ok, lines) = batch(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    assert!(lines.contains(&nightly_skip("miri", true)), "{lines:?}");
    assert_eq!(ran(&stub, "miri").len(), 0);
    Ok(())
}

#[test]
fn missing_miri_component_fails_only_the_miri_step() -> Result<(), String> {
    let mut stub = BatchStub::new(&["crates/fable/src/lib.rs"]);
    stub.files
        .insert("fuzz/Cargo.toml".to_owned(), FUZZ.to_owned());
    stub.unsafe_dirs = vec!["crates/fable"];
    stub.no_miri = true;
    let (ok, lines) = batch(&mut stub, &["--fuzz"])?;
    assert!(ok, "{lines:?}");
    assert!(lines.contains(&nightly_skip("miri", true)), "{lines:?}");
    assert_eq!(ran(&stub, "fuzz").len(), 1);
    assert_eq!(ran(&stub, "miri").len(), 0);
    Ok(())
}

/// #6163: a missing cargo-fuzz skips the selected targets as one `fuzz` step, naming the tool
/// and its install command with no pinned version, and the other steps still run.
#[test]
fn missing_fuzz_tool_names_pinned_version() -> Result<(), String> {
    let mut stub = BatchStub::new(&["crates/fable/src/lib.rs"]);
    stub.files
        .insert("fuzz/Cargo.toml".to_owned(), FUZZ.to_owned());
    stub.missing = vec!["cargo-fuzz"];
    let (ok, lines) = batch(&mut stub, &["--fuzz"])?;
    assert!(ok, "{lines:?}");
    let want = "step fuzz: skipped: tool cargo-fuzz not installed; install: cargo install --locked cargo-fuzz";
    assert!(lines.contains(&want.to_owned()), "{lines:?}");
    assert_eq!(
        lines.iter().filter(|l| l.starts_with("step fuzz:")).count(),
        1,
        "{lines:?}"
    );
    assert_eq!(ran(&stub, "fuzz").len(), 0);
    assert_eq!(ran(&stub, "vet").len(), 1, "{lines:?}");
    Ok(())
}

#[test]
fn base_comes_from_the_flag_or_last_batch_and_is_printed() -> Result<(), String> {
    let mut recorded = BatchStub::new(&["crates/sprout/src/lib.rs"]);
    let (_, lines) = batch(&mut recorded, &[])?;
    assert_eq!(
        lines.get(1).map(String::as_str),
        Some("base: deadbeef (last-batch; github: no GitHub access in this runner)")
    );

    // GitHub's base wins over last-batch when it answers (#4955).
    let mut github = BatchStub::new(&["crates/sprout/src/lib.rs"]);
    github.github = Some(Ok((
        "c0ffee".to_owned(),
        "work:batch marker of 2026-12-01T00:00:00Z on #4787".to_owned(),
    )));
    let (_, lines) = batch(&mut github, &[])?;
    assert_eq!(
        lines.get(1).map(String::as_str),
        Some("base: c0ffee (github: work:batch marker of 2026-12-01T00:00:00Z on #4787)")
    );

    let mut flagged = BatchStub::new(&["crates/sprout/src/lib.rs"]);
    let (_, lines) = batch(&mut flagged, &["--base", "abc123"])?;
    assert_eq!(
        lines.get(1).map(String::as_str),
        Some("base: abc123 (--base)")
    );
    Ok(())
}

#[test]
fn no_base_and_no_last_batch_is_refused() {
    for recorded in [None, Some("\n")] {
        let mut stub = BatchStub::new(&["crates/sprout/src/lib.rs"]);
        stub.files.remove("target/xtask/last-batch");
        if let Some(text) = recorded {
            stub.files
                .insert("target/xtask/last-batch".to_owned(), text.to_owned());
        }
        stub.github = Some(Err("work.py batch-base failed: gh: not found".to_owned()));
        let err = batch(&mut stub, &[]).err().unwrap_or_default();
        assert!(
            err.starts_with(
                "no batch base: the batch base command failed (work.py batch-base failed: gh: not \
                 found) and there is no target/xtask/last-batch; pass --base <rev>"
            ),
            "{err}"
        );
        assert!(err.contains("--base origin/batch/base"), "{err}");
        assert_eq!(stub.inner.ran_steps().len(), 0);
        assert!(!stub.recorded);
    }
}

#[test]
fn dirty_tree_is_refused() {
    let mut stub = BatchStub::new(&["crates/sprout/src/lib.rs"]);
    stub.dirty = true;
    let err = batch(&mut stub, &["--base", "abc"])
        .err()
        .unwrap_or_default();
    assert!(err.contains("commit or stash first"), "{err}");
    assert_eq!(stub.inner.ran_steps().len(), 0);
}

#[test]
fn last_batch_is_recorded_only_after_a_green_run() -> Result<(), String> {
    let mut red = BatchStub::new(&["crates/sprout/src/lib.rs"]);
    red.inner.failing = Some("vet");
    let (ok, _) = batch(&mut red, &[])?;
    assert!(!ok);
    assert!(!red.recorded);

    let mut green = BatchStub::new(&["crates/sprout/src/lib.rs"]);
    let (ok, _) = batch(&mut green, &[])?;
    assert!(ok);
    assert!(green.recorded);
    Ok(())
}

/// #6163: the batch reads no tool list, so it runs without `.config/tools.toml`, and still
/// refuses an absent `.config/nightly-toolchain`.
#[test]
fn batch_refuses_an_unpinned_or_absent_pin_file() -> Result<(), String> {
    let mut stub = BatchStub::new(&["docs/a.md"]);
    stub.files.remove(".config/tools.toml");
    let (ok, lines) = batch(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    let mut absent = BatchStub::new(&["docs/a.md"]);
    absent.files.remove(".config/nightly-toolchain");
    assert!(batch(&mut absent, &[]).err().is_some());
    Ok(())
}

#[test]
fn unsafe_opt_in_detection() {
    // Inputs that fooled the old quote-splitting lexer. With the opt-in attribute present the
    // crate can hold unsafe; without it the compiler would reject the body, so no opt-in.
    for body in [
        "let c = '\"'; unsafe { x() }",
        "if c == '\"' { unsafe { y() } }",
        "/* \" */ unsafe { x() }",
        "let s = r#\"a\"b\"#; unsafe { x() }",
        "let s = \"\\\\\"; unsafe { x() }",
    ] {
        assert!(opts_into_unsafe(&format!("{ALLOW}{body}")), "{body}");
        assert!(!opts_into_unsafe(body), "{body}");
    }
    assert!(opts_into_unsafe("#[expect(unsafe_code)]\nmod raw {}"));
    assert!(opts_into_unsafe("#![ allow ( clippy::all, unsafe_code )]"));
    assert!(opts_into_unsafe(
        "#![cfg_attr(test, allow(\n    unsafe_code,\n))]"
    ));
    assert!(!opts_into_unsafe(
        "#![forbid(unsafe_code)]\n#![allow(dead_code)]"
    ));
    assert!(!opts_into_unsafe(
        "#[allow(dead_code)] fn f() {} // unsafe_code"
    ));
}

#[test]
fn manifest_without_workspace_lints_may_hold_unsafe() {
    assert!(!manifest_leaves_unsafe_lint(
        "[package]\nname = \"a\"\n[lints]\nworkspace = true\n"
    ));
    assert!(manifest_leaves_unsafe_lint("[package]\nname = \"a\"\n"));
    assert!(manifest_leaves_unsafe_lint(
        "[package]\nname = \"a\"\n[lints]\nworkspace = false\n"
    ));
    assert!(manifest_leaves_unsafe_lint(
        "[package]\nname = \"a\"\n[lints]\nworkspace = true\n[lints.rust]\nunsafe_code = \"allow\"\n"
    ));
}

#[test]
fn fuzz_runs_when_the_only_workspace_crate_is_the_dependency() -> Result<(), String> {
    let mut stub = BatchStub::new(&["crates/fable/src/lib.rs"]);
    stub.inner.graph = Some(WorkspaceGraph {
        crates: vec![node("fable", &[])],
    });
    stub.files
        .insert("fuzz/Cargo.toml".to_owned(), FUZZ.to_owned());
    let (ok, lines) = batch(&mut stub, &["--fuzz"])?;
    assert!(ok, "{lines:?}");
    assert_eq!(ran(&stub, "fuzz").len(), 1, "{lines:?}");
    Ok(())
}

#[test]
fn fuzz_refuses_a_malformed_fuzz_manifest() -> Result<(), String> {
    for (manifest, want) in [
        ("[package\nname = \"f\"\n", "cannot read manifest"),
        ("bin = 3\n", "bin must be an array of tables, got integer"),
        ("bin = [3]\n", "bin entry must be a table, got integer"),
        ("[[bin]]\npath = \"x.rs\"\n", "[[bin]] entry has no name"),
        (
            "[[bin]]\nname = 3\n",
            "bin.name must be a string, got integer",
        ),
        (
            "[[bin]]\nname = \"t\"\n[dependencies]\nfable = 3\n",
            "fable",
        ),
    ] {
        let mut stub = BatchStub::new(&["crates/fable/src/lib.rs"]);
        stub.files
            .insert("fuzz/Cargo.toml".to_owned(), manifest.to_owned());
        let (result, _) = batch_raw(&stub, &["--fuzz"])?;
        let error = result.unwrap_err();
        assert!(
            error.contains("fuzz/Cargo.toml") && error.contains(want),
            "{manifest}: {error}"
        );
    }
    Ok(())
}

/// The batch `test` step's arguments after `nextest run`: its package and feature selection.
fn test_selection(stub: &BatchStub) -> Vec<String> {
    // The run options the batch adds to nextest (#5615) are not part of the shared selection.
    let mut selection = Vec::new();
    let mut args = first_args(stub, "test")
        .unwrap_or_default()
        .into_iter()
        .skip(2);
    while let Some(arg) = args.next() {
        if arg == "--profile" || arg == "--retries" {
            let _value = args.next();
        } else if arg != "--no-fail-fast" {
            selection.push(arg);
        }
    }
    selection
}

#[test]
fn ignored_steps_reuse_the_test_build_and_run_beside() -> Result<(), String> {
    // #4955: `cargo test -p <package>` resolved another feature set and rebuilt every workspace
    // crate per step. Every dev-profile ignored step now passes the `test` step's selection, and
    // each starts beside the chain.
    let mut stub = BatchStub::new(&["crates/sprout/src/lib.rs"]);
    let (ok, lines) = batch(&mut stub, &["--sustained"])?;
    assert!(ok, "{lines:?}");
    let selection = test_selection(&stub);
    assert!(
        selection.contains(&"--workspace".to_owned()),
        "{selection:?}"
    );
    let ignored: Vec<Step> = stub
        .inner
        .ran_steps()
        .into_iter()
        .filter(|s| s.args.iter().any(|a| a == "--ignored"))
        .collect();
    assert_eq!(ignored.len(), xtask::check::counted().len());
    let beside: Vec<&str> = stub.inner.detached_steps().iter().map(|s| s.name).collect();
    for step in &ignored {
        let release = step.name == "test-mid-size-pins";
        let head: Vec<String> = step
            .args
            .iter()
            .skip(1)
            .take(selection.len())
            .cloned()
            .collect();
        if release {
            assert_eq!(
                step.args.get(..5).map(<[String]>::to_vec),
                Some(names(&["test", "--profile", "release-test", "-p", "ivy"])),
                "{step:?}"
            );
        } else {
            assert_eq!(
                head, selection,
                "{} does not share the test build",
                step.name
            );
            assert!(!step.args.iter().any(|a| a == "-p"), "{step:?}");
        }
        // The on-demand full sustained step stays on the chain; every other one runs beside it.
        assert_eq!(
            beside.contains(&step.name),
            step.name != "test-steady-intake-full",
            "{}",
            step.name
        );
    }
    // The release pins' cold build starts with the batch: a detached `--no-run` of the same
    // units, so the pins step finds it fresh.
    let prebuild = stub
        .inner
        .ran_steps()
        .into_iter()
        .find(|s| s.name == "build-mid-size-pins")
        .ok_or("no build-mid-size-pins step")?;
    assert_eq!(
        prebuild.args,
        names(&[
            "test",
            "--profile",
            "release-test",
            "-p",
            "ivy",
            "--locked",
            "--target-dir",
            "target/mid-size-pins",
            "--test",
            "it",
            "--no-run"
        ])
    );
    assert!(beside.contains(&"build-mid-size-pins"), "{beside:?}");
    Ok(())
}

/// The `batch-plan:` and `batch-step:` lines of a batch's output.
fn plan_header(lines: &[String]) -> Vec<String> {
    lines
        .iter()
        .filter(|l| l.starts_with("batch-plan: ") || l.starts_with("batch-step: "))
        .cloned()
        .collect()
}

/// #4991: every run prints the full plan (the head it tests, the commit its diff is from, the plan
/// digest that keys its state, and one line per step) before `--only`, `--except` or `--from`
/// select from it, so a filtered run prints the same lines as a full one.
#[test]
fn every_batch_run_prints_the_full_plan_it_selects_from() -> Result<(), String> {
    let mut full = BatchStub::new(&["crates/sprout/src/lib.rs"]);
    let (ok, lines) = batch(&mut full, &[])?;
    assert!(ok, "{lines:?}");
    let header = plan_header(&lines);
    let results: Vec<&String> = lines.iter().filter(|l| l.starts_with("step ")).collect();
    let first = header.first().map_or("", String::as_str);
    assert!(
        first.starts_with(&format!(
            "batch-plan: head={STUB_HEAD} base={STUB_FROM} plan="
        )),
        "{lines:?}"
    );
    assert!(
        first.ends_with(&format!(" steps={}", results.len())),
        "{lines:?}"
    );
    assert_eq!(header.len(), results.len() + 1, "{lines:?}");
    // The header comes before the first result line.
    let first_result = lines.iter().position(|l| l.starts_with("step "));
    let last_header = lines.iter().rposition(|l| l.starts_with("batch-step: "));
    assert!(last_header < first_result, "{lines:?}");
    for (step, result) in header.iter().skip(1).zip(&results) {
        let (state, label) = step
            .strip_prefix("batch-step: ")
            .and_then(|rest| rest.split_once(' '))
            .ok_or_else(|| format!("bad line {step}"))?;
        assert!(
            result.starts_with(&format!("step {label}: ")),
            "{step} / {result}"
        );
        let skipped = result.starts_with(&format!("step {label}: skipped: "));
        assert_eq!(state == "skip", skipped, "{step} / {result}");
        assert!(state == "run" || state == "skip", "{step}");
    }
    assert!(
        header.contains(&"batch-step: run fmt".to_owned()),
        "{header:?}"
    );
    assert!(
        header.contains(&"batch-step: skip fuzz".to_owned()),
        "{header:?}"
    );

    for filter in [
        &["--only", "fmt"][..],
        &["--from", "demo-m5"],
        &["--except", "vet"],
    ] {
        let mut part = BatchStub::new(&["crates/sprout/src/lib.rs"]);
        let (ok, part_lines) = batch(&mut part, filter)?;
        assert!(ok, "{filter:?}: {part_lines:?}");
        assert_eq!(plan_header(&part_lines), header, "{filter:?}");
    }

    // An optional tool the host lacks skips its step (#6163), and the plan names it `skip`.
    let mut no_deny = BatchStub::new(&["crates/sprout/src/lib.rs"]);
    no_deny.missing.push("cargo-deny");
    let (ok, lines) = batch(&mut no_deny, &[])?;
    assert!(ok, "{lines:?}");
    assert!(
        plan_header(&lines).contains(&"batch-step: skip deny".to_owned()),
        "{lines:?}"
    );
    // A required tool the host lacks is `missing`, which never prints a `batch-green:` record.
    let mut no_nextest = BatchStub::new(&["crates/sprout/src/lib.rs"]);
    no_nextest.missing.push("cargo-nextest");
    let (ok, lines) = batch(&mut no_nextest, &[])?;
    assert!(!ok, "{lines:?}");
    assert!(
        plan_header(&lines).contains(&"batch-step: missing test".to_owned()),
        "{lines:?}"
    );
    assert!(
        !lines.iter().any(|l| l.starts_with("batch-green:")),
        "{lines:?}"
    );
    Ok(())
}

/// A green full run records `last-batch` only when its diff is from a proven merge base: the
/// shallow fallback's base (its note printed) is proven only by `work.py done --to green` on
/// GitHub, so a later run here never diffs from it unproven (#4991 round 2).
#[test]
fn a_shallow_fallback_diff_never_records_last_batch() -> Result<(), String> {
    let mut proven = BatchStub::new(&["crates/sprout/src/lib.rs"]);
    let (ok, lines) = batch(&mut proven, &[])?;
    assert!(ok, "{lines:?}");
    assert!(
        proven.recorded,
        "a full green batch from a merge base records it"
    );
    let note = "note: shallow clone: no history joins origin/batch/base to HEAD";
    let mut shallow = BatchStub::new(&["crates/sprout/src/lib.rs"]);
    shallow.diff_note = Some(note.to_owned());
    let (ok, lines) = batch(&mut shallow, &[])?;
    assert!(ok, "{lines:?}");
    assert!(lines.iter().any(|l| l == note), "{lines:?}");
    assert!(
        !shallow.recorded,
        "a shallow fallback diff recorded last-batch"
    );
    Ok(())
}

#[test]
fn from_finishes_a_cut_off_batch_without_recording_it() -> Result<(), String> {
    let mut stub = BatchStub::new(&["crates/sprout/src/lib.rs"]);
    let (ok, lines) = batch(&mut stub, &["--from", "demo-m5"])?;
    assert!(ok, "{lines:?}");
    let ran: Vec<&str> = stub.inner.ran_steps().iter().map(|s| s.name).collect();
    assert_eq!(ran, ["demo-m5", "fault-scan"], "{lines:?}");
    assert!(
        lines.iter().any(|l| l.starts_with("partial: 2 of ")),
        "{lines:?}"
    );
    assert!(
        lines.last().is_some_and(|l| l.starts_with("partial: ")),
        "a partial batch must not end in check-result: {lines:?}"
    );
    assert!(!stub.recorded, "a partial batch recorded last-batch");

    let mut only = BatchStub::new(&["crates/sprout/src/lib.rs"]);
    let (ok, _) = batch(&mut only, &["--only", "test-two-process,vet"])?;
    assert!(ok);
    let ran: Vec<&str> = only.inner.ran_steps().iter().map(|s| s.name).collect();
    assert_eq!(ran.len(), 2, "{ran:?}");
    assert!(
        ran.contains(&"test-two-process") && ran.contains(&"vet"),
        "{ran:?}"
    );
    assert!(!only.recorded);

    let mut except = BatchStub::new(&["crates/sprout/src/lib.rs"]);
    let (ok, _) = batch(&mut except, &["--except", "demo-m5"])?;
    assert!(ok);
    assert!(ran_names(&except).iter().all(|n| *n != "demo-m5"));
    assert!(ran_names(&except).contains(&"fault-scan"));
    assert!(!except.recorded);
    Ok(())
}

#[test]
fn from_the_pins_step_keeps_its_release_build() -> Result<(), String> {
    // #4955: `--from test-mid-size-pins` dropped `build-mid-size-pins`, the step before it, so on
    // a fresh host the pins step compiled its cold release build inside its test deadline.
    let mut stub = BatchStub::new(&["crates/sprout/src/lib.rs"]);
    let (ok, lines) = batch(&mut stub, &["--from", "test-mid-size-pins"])?;
    assert!(ok, "{lines:?}");
    let ran = ran_names(&stub);
    assert!(ran.contains(&"build-mid-size-pins"), "{ran:?}");
    assert!(ran.contains(&"test-mid-size-pins"), "{ran:?}");
    assert!(!ran.contains(&"test-get-latency"), "{ran:?}");
    assert!(
        lines
            .iter()
            .any(|l| l
                == "note: test-mid-size-pins also runs build-mid-size-pins, the build it reads"),
        "{lines:?}"
    );
    assert!(!stub.recorded);
    Ok(())
}

fn ran_names(stub: &BatchStub) -> Vec<&'static str> {
    stub.inner.ran_steps().iter().map(|s| s.name).collect()
}

#[test]
fn batch_step_filters_refuse_with_the_batch_usage() {
    for args in [
        &["--only", "no-such-step"][..],
        &["--from", "no-such-step"],
        &["--only", "fmt", "--from", "vet"],
        &["--except", "fmt", "--only", "vet"],
        &["--only", "fmt,"],
        &["--from"],
    ] {
        let mut stub = BatchStub::new(&["crates/sprout/src/lib.rs"]);
        let err = batch(&mut stub, args).err().unwrap_or_default();
        assert!(err.ends_with(xtask::check::BATCH_USAGE), "{args:?}: {err}");
        assert!(!err.contains("check pr"), "{args:?}: {err}");
        assert_eq!(stub.inner.ran_steps().len(), 0, "{args:?}");
    }
    let mut stub = BatchStub::new(&["crates/sprout/src/lib.rs"]);
    let err = batch(&mut stub, &["--only", "no-such-step"])
        .err()
        .unwrap_or_default();
    assert!(
        err.starts_with("unknown step `no-such-step`; steps in this plan: "),
        "{err}"
    );
    assert!(err.contains("test-two-process"), "{err}");
}

#[test]
fn an_exact_ignored_step_expects_one_pass_per_filter() -> Result<(), String> {
    // #4955: `test-mid-size-pins` names three exact tests and expected two passes, so the first
    // batch to reach it failed with `libtest reported Some((3, 0, 0))`.
    let mut stub = BatchStub::new(&["crates/sprout/src/lib.rs"]);
    let (ok, lines) = batch(&mut stub, &["--sustained"])?;
    assert!(ok, "{lines:?}");
    let mut checked = 0;
    for step in stub.inner.ran_steps() {
        let Some(at) = step.args.iter().position(|a| a == "--ignored") else {
            continue;
        };
        if !step.args.iter().any(|a| a == "--exact") {
            continue;
        }
        let filters = step
            .args
            .iter()
            .skip(at + 1)
            .take_while(|a| !a.starts_with("--"))
            .count();
        let expected = xtask::check::counted()
            .iter()
            .find(|(name, _)| *name == step.name)
            .map(|(_, passes)| *passes);
        assert_eq!(
            expected,
            u64::try_from(filters).ok(),
            "{}: {:?}",
            step.name,
            step.args
        );
        checked += 1;
    }
    assert!(checked >= 5, "{checked} exact steps");
    Ok(())
}

/// The `batch-green:` record among a run's lines, if it printed one.
fn green_record(lines: &[String]) -> Option<&String> {
    lines.iter().find(|l| l.starts_with("batch-green: "))
}

/// The step lines of `state`, each `<mark> <label>`, after its `batch-state v2` key line.
fn marks(state: &str) -> Vec<String> {
    let mut lines = state.lines();
    assert!(
        lines
            .next()
            .is_some_and(|l| l.starts_with("batch-state v2 ")),
        "{state}"
    );
    lines.map(str::to_owned).collect()
}

/// A stub over `state`, the batch state of an earlier run on the same tree.
fn resumed(changed: &[&str], state: &str) -> BatchStub {
    let stub = BatchStub::new(changed);
    if let Ok(mut held) = stub.state.lock() {
        *held = Some(state.to_owned());
    }
    stub
}

/// A full green run prints its `batch-green:` record as its last line, naming the head, the
/// commit its diff is from, the plan digest of its `batch-plan:` line and the step count, and
/// keeps every step's result in the batch state under that key (#4991).
#[test]
fn a_full_green_batch_prints_its_record_last() -> Result<(), String> {
    let mut stub = BatchStub::new(&["crates/sprout/src/lib.rs"]);
    let (ok, lines) = batch(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    let plan = lines
        .iter()
        .find_map(|l| l.strip_prefix("batch-plan: "))
        .ok_or("no batch-plan line")?;
    assert_eq!(
        lines.last().map(String::as_str),
        Some(format!("batch-green: {plan}").as_str())
    );
    assert_eq!(
        lines
            .iter()
            .filter(|l| l.starts_with("batch-green: "))
            .count(),
        1,
        "{lines:?}"
    );
    let state = stub.state();
    let key = plan.rsplit_once(" steps=").map_or(plan, |(key, _)| key);
    assert!(
        state.starts_with(&format!("batch-state v2 {key}\n")),
        "{state}"
    );
    let marks = marks(&state);
    assert!(marks.iter().any(|l| l == "ok fault-scan"), "{state}");
    assert!(marks.iter().all(|l| !l.starts_with("fail ")), "{state}");
    Ok(())
}

/// #4991 round 3 blocker: work.py judged a batch complete from a floor of step names, and a run
/// went green with SIMD, package, hygiene, archive and fuzz steps missing. xtask judges it from
/// its own full plan: a state that lacks an `ok` result for any one planned step prints no
/// record when a `--from` run finishes the rest, and with every result the same run prints it.
/// (`build-instr-stage` and `instr` run only on a Linux host with Valgrind and pins; the unit
/// test `a_missing_or_held_step_never_covers_the_plan` and its sibling cover any `run` label.)
#[test]
fn a_state_without_any_one_planned_step_prints_no_record() -> Result<(), String> {
    let changed = ["crates/kiln/src/lib.rs", "crates/fable/src/frame.rs"];
    let rich = || {
        let mut stub = fuzz_batch(&changed);
        let mut workspace = graph();
        workspace.crates.push(CrateNode {
            name: "kiln".to_owned(),
            dir: "crates/kiln".to_owned(),
            deps: Vec::new(),
            train_only: false,
            testing: true,
        });
        workspace.crates.push(node("ember", &["fable"]));
        stub.inner.graph = Some(workspace);
        stub.unsafe_dirs.push("crates/kiln");
        stub
    };
    let mut full = rich();
    let (ok, lines) = batch(&mut full, &["--fuzz"])?;
    assert!(ok, "{lines:?}");
    assert!(green_record(&lines).is_some(), "{lines:?}");
    let state = full.state();
    for label in [
        "simd-x86 miri",
        "simd-x86 native",
        "miri kiln",
        "build-compile",
        "build-compile ember",
        "hygiene typos",
        "test-compile kiln",
        "doc-default kiln",
        "test-doc kiln",
        "experiments-archive old-one",
        "fuzz frame",
    ] {
        let line = format!("ok {label}");
        assert!(state.lines().any(|l| l == line), "{label}: {state}");
        let without = state
            .lines()
            .filter(|l| *l != line)
            .fold(String::new(), |mut text, l| {
                text.push_str(l);
                text.push('\n');
                text
            });
        let mut part = rich();
        part.state = resumed(&changed, &without).state;
        let (ok, lines) = batch(&mut part, &["--fuzz", "--from", "fault-scan"])?;
        assert!(ok, "{label}: {lines:?}");
        assert_eq!(ran_names(&part), ["fault-scan"], "{label}");
        assert_eq!(green_record(&lines), None, "{label}: {lines:?}");
    }
    let mut whole = rich();
    whole.state = resumed(&changed, &state).state;
    let (ok, lines) = batch(&mut whole, &["--fuzz", "--from", "fault-scan"])?;
    assert!(ok, "{lines:?}");
    assert!(
        lines.last().is_some_and(|l| l.starts_with("batch-green: ")),
        "{lines:?}"
    );
    Ok(())
}

/// One way a resume differs from the state it finds: its name, the change to the stub and the
/// extra `check batch` flags.
type ResumeCase = (&'static str, fn(&mut BatchStub), &'static [&'static str]);

/// A resume adds to the state of its own head, base and plan only: a `--from`, `--only` or
/// `--except` run over the state of another head, base or plan digest is refused before any step
/// runs and leaves that state as it was (#4991).
#[test]
fn a_resume_at_another_head_base_or_plan_is_refused() -> Result<(), String> {
    let changed = ["crates/sprout/src/lib.rs"];
    let mut first = BatchStub::new(&changed);
    let (ok, _) = batch(&mut first, &[])?;
    assert!(ok);
    let state = first.state();
    let cases: [ResumeCase; 3] = [
        ("head", |s| s.head = "3".repeat(40), &[]),
        ("base", |s| s.from = "4".repeat(40), &[]),
        ("plan", |_| {}, &["--sustained"]),
    ];
    for (why, change, extra) in cases {
        for filter in [
            &["--from", "fault-scan"][..],
            &["--only", "fault-scan"],
            &["--except", "fault-scan"],
        ] {
            let mut next = resumed(&changed, &state);
            change(&mut next);
            let args: Vec<&str> = extra.iter().chain(filter).copied().collect();
            let (result, lines) = batch_raw(&next, &args)?;
            if filter[0] == "--from" {
                // A resume adds only to the state of the same key: it refuses another key's state.
                let error = result.err().unwrap_or_default();
                assert!(
                    error.contains("is not this run's state")
                        && error.contains("adds only to the state of the same head, base and plan"),
                    "{why} {filter:?}: {error} {lines:?}"
                );
                assert!(next.inner.ran_steps().is_empty(), "{why} {filter:?}");
                assert_eq!(next.state(), state, "{why} {filter:?}");
            } else {
                // An --only or --except run starts a fresh state at its own key and runs its step
                // (Dec 2026: a single-step check on a warm checkout always found the last batch's
                // state and was refused). It never prints a green record.
                assert!(result.is_ok(), "{why} {filter:?}: {result:?} {lines:?}");
                assert!(!next.inner.ran_steps().is_empty(), "{why} {filter:?}");
                assert_ne!(next.state(), state, "{why} {filter:?}");
                assert_eq!(green_record(&lines), None, "{why} {filter:?}");
            }
        }
        // A full run at the new key starts the state over and goes green.
        let mut fresh = resumed(&changed, &state);
        change(&mut fresh);
        let (ok, lines) = batch(&mut fresh, extra)?;
        assert!(ok, "{why}: {lines:?}");
        assert!(green_record(&lines).is_some(), "{why}: {lines:?}");
        assert_ne!(fresh.state(), state, "{why}");
    }
    Ok(())
}

/// A failed step keeps the record back until a run at the same key passes it: the failure is
/// the step's latest result until then (#4991).
#[test]
fn a_failed_step_blocks_the_record_until_a_rerun_passes_it() -> Result<(), String> {
    let changed = ["crates/sprout/src/lib.rs"];
    // Finish the parallel pins step before demo-m5 can stop the batch.
    let mut seed = BatchStub::new(&changed);
    let (ok, lines) = batch(&mut seed, &[])?;
    assert!(ok && green_record(&lines).is_some(), "{lines:?}");
    let mut red = resumed(&changed, &seed.state());
    red.inner.failing = Some("demo-m5");
    let (ok, lines) = batch(&mut red, &["--from", "demo-m5"])?;
    assert!(!ok);
    assert_eq!(green_record(&lines), None, "{lines:?}");
    let state = red.state();
    assert!(marks(&state).iter().any(|l| l == "fail demo-m5"), "{state}");
    // The failure stays the latest result: a resume after it prints nothing.
    let mut after = resumed(&changed, &state);
    let (ok, lines) = batch(&mut after, &["--from", "fault-scan"])?;
    assert!(ok, "{lines:?}");
    assert_eq!(green_record(&lines), None, "{lines:?}");
    let mut rerun = resumed(&changed, &after.state());
    let (ok, lines) = batch(&mut rerun, &["--from", "demo-m5"])?;
    assert!(ok, "{lines:?}");
    assert_eq!(ran_names(&rerun), ["demo-m5", "fault-scan"]);
    assert!(
        lines.last().is_some_and(|l| l.starts_with("batch-green: ")),
        "{lines:?}"
    );
    Ok(())
}

/// `--only` and `--except` runs add their results to the state but never print the record, even
/// when the state then covers the plan; a `--from` run at the same key does (#4991).
#[test]
fn only_and_except_runs_record_results_but_never_the_record() -> Result<(), String> {
    let changed = ["crates/sprout/src/lib.rs"];
    let mut red = BatchStub::new(&changed);
    red.inner.failing = Some("fault-scan");
    let (ok, _) = batch(&mut red, &[])?;
    assert!(!ok);
    for filter in [&["--only", "fault-scan"][..], &["--except", "fmt"]] {
        let mut part = resumed(&changed, &red.state());
        let (ok, lines) = batch(&mut part, filter)?;
        assert!(ok, "{filter:?}: {lines:?}");
        assert_eq!(green_record(&lines), None, "{filter:?}: {lines:?}");
        let state = part.state();
        assert_eq!(
            marks(&state)
                .iter()
                .rfind(|l| l.ends_with(" fault-scan"))
                .map(String::as_str),
            Some("ok fault-scan"),
            "{filter:?}: {state}"
        );
        let mut finish = resumed(&changed, &part.state());
        let (ok, lines) = batch(&mut finish, &["--from", "fault-scan"])?;
        assert!(ok, "{filter:?}: {lines:?}");
        assert!(green_record(&lines).is_some(), "{filter:?}: {lines:?}");
    }
    Ok(())
}

/// A batch stub whose state is the real `target/xtask/batch-state` under `scratch`.
fn on_disk(changed: &[&str], scratch: &Scratch) -> BatchStub {
    let mut stub = BatchStub::new(changed);
    stub.state_root = Some(scratch.0.clone());
    stub
}

/// Sets the mode of the file at `path`.
fn chmod(path: &std::path::Path, mode: u32) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// #4991 round 4 blocker, the review's repro on a real state path: run A (`--only demo-m5` at
/// one base) is still running its step when run B (a full run at another base) starts. B is
/// refused at once and runs nothing, so it never replaces A's state, and A's pass never lands
/// under B's key: B's later `--from` is refused, not certified.
#[test]
fn a_second_run_on_one_state_path_is_refused_while_the_first_runs() -> Result<(), String> {
    let scratch = Scratch::new("batch-overlap")?;
    let changed = ["crates/sprout/src/lib.rs"];
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    let go_rx = Mutex::new(go_rx);
    let mut first = on_disk(&changed, &scratch);
    first.from = "3".repeat(40);
    first.inner.during = Some((
        "demo-m5",
        Arc::new(move || {
            let _sent = started_tx.send(());
            if let Ok(go) = go_rx.lock() {
                let _woken = go.recv_timeout(std::time::Duration::from_secs(8));
            }
        }),
    ));
    let a = std::thread::spawn(move || batch_raw(&first, &["--base", "A", "--only", "demo-m5"]));
    started_rx
        .recv_timeout(std::time::Duration::from_secs(8))
        .map_err(|e| format!("run A never reached demo-m5: {e}"))?;
    let during_a = std::fs::read_to_string(scratch.0.join(BATCH_STATE)).unwrap_or_default();
    let mut second = on_disk(&changed, &scratch);
    second.inner.failing = Some("demo-m5");
    let (result, lines) = batch_raw(&second, &["--base", "B"])?;
    // Let A finish before any assertion, so a failure never leaves its step waiting.
    let _released = go_tx.send(());
    let (a_result, a_lines) = a.join().map_err(|_panic| "run A panicked")??;
    let refused = result.err().unwrap_or_default();
    assert!(
        refused.contains("another `cargo xtask check batch` is running on")
            && refused.contains(BATCH_LOCK),
        "{refused} {lines:?}"
    );
    assert!(second.inner.ran_steps().is_empty(), "{lines:?}");
    assert_eq!(a_result, Ok(true), "{a_lines:?}");
    let state = std::fs::read_to_string(scratch.0.join(BATCH_STATE)).unwrap_or_default();
    let header = |text: &str| text.lines().next().map(str::to_owned);
    assert_eq!(header(&state), header(&during_a), "{state}");
    // B's resume finds A's state, not its own, and is refused rather than certified.
    let (result, lines) = batch_raw(&second, &["--base", "B", "--from", "fault-scan"])?;
    let error = result.err().unwrap_or_default();
    assert!(
        error.contains("is not this run's state"),
        "{error} {lines:?}"
    );
    assert_eq!(green_record(&lines), None, "{lines:?}");
    Ok(())
}

/// #4991 round 4 major, the review's repro on a real state path: after a pass of `demo-m5`, a
/// rerun of it fails and its result cannot be written (the state's directory turns read-only
/// while the step runs, so no new state can replace it). The rerun's start already took the
/// earlier pass out of force, so a later `--from` finds no `ok` for `demo-m5` and prints no
/// record.
#[test]
fn a_lost_result_write_never_leaves_an_earlier_pass_in_force() -> Result<(), String> {
    let scratch = Scratch::new("batch-lost-write")?;
    let changed = ["crates/sprout/src/lib.rs"];
    let dir = scratch.0.join("target/xtask");
    let mut first = on_disk(&changed, &scratch);
    let (ok, lines) = batch(&mut first, &["--except", "fault-scan"])?;
    assert!(ok, "{lines:?}");
    let mut rerun = on_disk(&changed, &scratch);
    rerun.inner.failing = Some("demo-m5");
    let locked = dir.clone();
    rerun.inner.during = Some(("demo-m5", Arc::new(move || drop(chmod(&locked, 0o555)))));
    let (result, lines) = batch_raw(&rerun, &["--only", "demo-m5"])?;
    chmod(&dir, 0o755)?;
    assert_eq!(result, Ok(false), "{lines:?}");
    assert_eq!(ran_names(&rerun), ["demo-m5"], "{lines:?}");
    let mut finish = on_disk(&changed, &scratch);
    let (ok, lines) = batch(&mut finish, &["--from", "fault-scan"])?;
    assert!(ok, "{lines:?}");
    assert_eq!(ran_names(&finish), ["fault-scan"]);
    assert_eq!(green_record(&lines), None, "{lines:?}");
    Ok(())
}

/// A state the run cannot write its start to (its directory is read-only, so no new state can
/// replace it) runs no step: the run stops with an error naming the state and the step, and
/// leaves the state byte for byte as it was (#4991). That holds for a chain step (`--only
/// demo-m5`) and for the detached steps a full run starts first.
#[test]
fn a_state_the_run_cannot_write_runs_no_step() -> Result<(), String> {
    let scratch = Scratch::new("batch-read-only")?;
    let changed = ["crates/sprout/src/lib.rs"];
    let path = scratch.0.join(BATCH_STATE);
    let dir = scratch.0.join("target/xtask");
    let mut first = on_disk(&changed, &scratch);
    let (ok, lines) = batch(&mut first, &[])?;
    assert!(ok, "{lines:?}");
    let before = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
    for (filter, step) in [(&["--only", "demo-m5"][..], "demo-m5"), (&[], "fmt")] {
        chmod(&dir, 0o555)?;
        let next = on_disk(&changed, &scratch);
        let outcome = batch_raw(&next, filter);
        chmod(&dir, 0o755)?;
        let (result, lines) = outcome?;
        let error = result.err().unwrap_or_default();
        assert!(
            error.contains(&format!("cannot record start {step}")) && error.contains(BATCH_STATE),
            "{filter:?}: {error} {lines:?}"
        );
        assert!(next.inner.ran_steps().is_empty(), "{filter:?}: {lines:?}");
        assert_eq!(
            std::fs::read_to_string(&path).map_err(|e| e.to_string())?,
            before
        );
    }
    Ok(())
}

/// A run cut off while a step runs leaves that step's earlier pass out of force: the state on
/// disk at that moment, restored after the run, holds no `ok` for the step, so a `--from` that
/// finishes the batch prints no record (#4991).
#[test]
fn a_run_cut_off_after_a_start_leaves_the_step_not_ok() -> Result<(), String> {
    let scratch = Scratch::new("batch-cut-off")?;
    let changed = ["crates/sprout/src/lib.rs"];
    let path = scratch.0.join(BATCH_STATE);
    let snapshot = scratch.0.join("cut-off-state");
    let mut first = on_disk(&changed, &scratch);
    let (ok, lines) = batch(&mut first, &[])?;
    assert!(ok, "{lines:?}");
    assert!(green_record(&lines).is_some(), "{lines:?}");
    let mut rerun = on_disk(&changed, &scratch);
    let (from, to) = (path.clone(), snapshot.clone());
    rerun.inner.during = Some(("demo-m5", Arc::new(move || drop(std::fs::copy(&from, &to)))));
    let (ok, lines) = batch(&mut rerun, &["--only", "demo-m5"])?;
    assert!(ok, "{lines:?}");
    // The run is killed where the snapshot was taken: its state is what the kill leaves.
    std::fs::copy(&snapshot, &path).map_err(|e| e.to_string())?;
    let mut finish = on_disk(&changed, &scratch);
    let (ok, lines) = batch(&mut finish, &["--from", "fault-scan"])?;
    assert!(ok, "{lines:?}");
    assert_eq!(green_record(&lines), None, "{lines:?}");
    Ok(())
}

/// The batch lock: while another holder has it, a run is refused before it writes the state or
/// runs a step; once it is free the same run goes ahead; and a run that panics releases it, so
/// the next run is not refused (#4991).
#[test]
fn a_held_state_lock_refuses_the_run_and_a_panic_releases_it() -> Result<(), String> {
    let scratch = Scratch::new("batch-lock")?;
    let changed = ["crates/sprout/src/lib.rs"];
    let path = scratch.0.join(BATCH_STATE);
    let lock = scratch.0.join(BATCH_LOCK);
    std::fs::create_dir_all(scratch.0.join("target/xtask")).map_err(|e| e.to_string())?;
    put(&lock, "").map_err(|e| e.to_string())?;
    let holder = std::fs::File::open(&lock).map_err(|e| e.to_string())?;
    holder.try_lock().map_err(|e| e.to_string())?;
    let blocked = on_disk(&changed, &scratch);
    let (result, lines) = batch_raw(&blocked, &[])?;
    let error = result.err().unwrap_or_default();
    assert!(
        error.contains("another `cargo xtask check batch` is running on"),
        "{error} {lines:?}"
    );
    assert!(blocked.inner.ran_steps().is_empty(), "{lines:?}");
    assert!(!path.exists(), "a refused run wrote {}", path.display());
    drop(holder);
    let mut panicking = on_disk(&changed, &scratch);
    panicking.inner.panicking = Some("demo-m5");
    // demo-m5 runs in the chain, so its panic unwinds through `run_batch` and its thread.
    let panicked = batch_raw(&panicking, &[]).err().unwrap_or_default();
    assert!(panicked.contains("did not finish"), "{panicked}");
    let mut after = on_disk(&changed, &scratch);
    let (ok, lines) = batch(&mut after, &[])?;
    assert!(ok, "{lines:?}");
    assert!(green_record(&lines).is_some(), "{lines:?}");
    Ok(())
}

/// #4991 round 5 blocker, the review's sequence on a real state path: a pass of `demo-m5`, then a
/// start of it cut off before its newline (`start demo-`), then a rerun of `demo-m5` that ends
/// inside the step. A state holding a line with no newline is damaged, never read in part: the
/// finishing `--from` is refused and prints no record, and a full run starts the state over.
#[test]
fn a_torn_state_line_never_leaves_an_earlier_pass_in_force() -> Result<(), String> {
    use std::io::Write as _;
    let scratch = Scratch::new("batch-torn")?;
    let changed = ["crates/sprout/src/lib.rs"];
    let path = scratch.0.join(BATCH_STATE);
    let mut first = on_disk(&changed, &scratch);
    let (ok, lines) = batch(&mut first, &["--except", "fault-scan"])?;
    assert!(ok, "{lines:?}");
    let seeded = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
    let pass = seeded
        .lines()
        .find(|l| l.ends_with("ok demo-m5"))
        .ok_or_else(|| format!("no pass of demo-m5: {seeded}"))?;
    let prefix = pass.strip_suffix("ok demo-m5").unwrap_or_default();
    std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .and_then(|mut file| file.write_all(format!("{prefix}start demo-").as_bytes()))
        .map_err(|e| e.to_string())?;
    let mut rerun = on_disk(&changed, &scratch);
    rerun.inner.panicking = Some("demo-m5");
    // The rerun ends inside its step (a panic) or is refused; either way it records no result.
    drop(batch_raw(&rerun, &["--only", "demo-m5"]));
    // The --only rerun starts the damaged state over (only a --from resume refuses one), so the
    // earlier pass of demo-m5 is gone, and the finishing --from prints no record because
    // demo-m5 has no ok result at this key.
    let restarted = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
    assert!(!restarted.contains("ok demo-m5"), "{restarted}");
    let finish = on_disk(&changed, &scratch);
    let (result, lines) = batch_raw(&finish, &["--from", "fault-scan"])?;
    assert_eq!(green_record(&lines), None, "{result:?} {lines:?}");
    let mut full = on_disk(&changed, &scratch);
    let (ok, lines) = batch(&mut full, &[])?;
    assert!(ok, "{lines:?}");
    assert!(green_record(&lines).is_some(), "{lines:?}");
    Ok(())
}

/// The path the resume tests give `--resume`; the stub serves it from its files.
const RESUME_LOG: &str = "resume.log";

/// The captured output of a run cut off before `demo-m5`: the `batch-plan:` and `batch-step:`
/// lines of `lines`, then one whole `progress:` ok line at `head` for every step that runs
/// except `demo-m5` and `fault-scan`.
fn cut_off_log(lines: &[String], head: &str) -> String {
    let mut log = String::new();
    for line in lines
        .iter()
        .filter(|l| l.starts_with("batch-plan: ") || l.starts_with("batch-step: "))
    {
        log.push_str(line);
        log.push('\n');
    }
    for label in lines
        .iter()
        .filter_map(|l| l.strip_prefix("batch-step: run "))
        .filter(|label| *label != "demo-m5" && *label != "fault-scan")
    {
        log.push_str("progress: step ");
        log.push_str(label);
        log.push_str(": ok (1.5s) at 9s head=");
        log.push_str(head);
        log.push('\n');
    }
    log
}

/// The lines of `text` that `keep` accepts, each ended by a newline.
fn keep_lines(text: &str, keep: impl Fn(&str) -> bool) -> String {
    let mut kept = String::new();
    for line in text.lines().filter(|l| keep(l)) {
        kept.push_str(line);
        kept.push('\n');
    }
    kept
}

/// A stub that serves `log` as the resume file.
fn with_log(changed: &[&str], log: &str) -> BatchStub {
    let mut stub = BatchStub::new(changed);
    stub.files.insert(RESUME_LOG.to_owned(), log.to_owned());
    stub
}

/// The plan lines of a full run on the stub tree, so a log can be cut from them.
fn full_run_lines(changed: &[&str]) -> Result<Vec<String>, String> {
    let mut first = BatchStub::new(changed);
    let (ok, lines) = batch(&mut first, &[])?;
    assert!(ok, "{lines:?}");
    Ok(lines)
}

/// #5000 A1: the log of a cut-off run, given to `--from <step> --resume <log>` on a fresh host,
/// finishes the batch: the steps before `--from` do not run again and the run prints the record.
#[test]
fn a_cut_off_run_resumes_from_its_log_and_goes_green() -> Result<(), String> {
    let changed = ["crates/sprout/src/lib.rs"];
    let log = cut_off_log(&full_run_lines(&changed)?, STUB_HEAD);
    let mut next = with_log(&changed, &log);
    let (ok, lines) = batch(&mut next, &["--from", "demo-m5", "--resume", RESUME_LOG])?;
    assert!(ok, "{lines:?}");
    assert_eq!(ran_names(&next), ["demo-m5", "fault-scan"], "{lines:?}");
    assert!(green_record(&lines).is_some(), "{lines:?}");
    assert!(
        marks(&next.state()).iter().all(|l| !l.starts_with("fail ")),
        "{}",
        next.state()
    );

    // A stale-head `ok` line does not count: with it the step is not seeded, so the record is
    // withheld (mutant: drop the head check on `ok` lines).
    let stale = log.replace(
        &format!("head={STUB_HEAD}\n"),
        &format!("head={}\n", "9".repeat(40)),
    );
    let mut next = with_log(&changed, &stale);
    let (ok, lines) = batch(&mut next, &["--from", "demo-m5", "--resume", RESUME_LOG])?;
    assert!(ok, "{lines:?}");
    assert!(green_record(&lines).is_none(), "{lines:?}");
    Ok(())
}

/// #5000 A2: a log of another head, base or plan is refused with its own message and the state
/// is untouched; so is a log with no plan line, an `ok` for a label outside the plan, and one
/// the run cannot read (mutant: accept a partial key match).
#[test]
fn a_log_of_another_head_base_or_plan_is_refused_and_writes_nothing() -> Result<(), String> {
    let changed = ["crates/sprout/src/lib.rs"];
    let lines = full_run_lines(&changed)?;
    let log = cut_off_log(&lines, STUB_HEAD);
    let head_line = format!("head={STUB_HEAD} ");
    let cases = [
        (
            "head",
            log.replacen(&head_line, &format!("head={} ", "3".repeat(40)), 1),
        ),
        (
            "base",
            log.replacen(
                &format!("base={STUB_FROM} "),
                &format!("base={} ", "4".repeat(40)),
                1,
            ),
        ),
        ("plan", log.replacen("plan=", "plan=0", 1)),
    ];
    for (why, text) in cases {
        let next = with_log(&changed, &text);
        let before = next.state();
        let (result, _) = batch_raw(&next, &["--from", "demo-m5", "--resume", RESUME_LOG])?;
        let error = result.err().unwrap_or_default();
        assert!(
            error.contains("resume log") && error.contains(&format!("{why} differs")),
            "{why}: {error}"
        );
        assert!(next.inner.ran_steps().is_empty(), "{why}");
        assert_eq!(next.state(), before, "{why}");
    }
    let bad = [
        (
            "no batch-plan",
            "progress: step fmt: ok (1.0s) at 1s head=x\n".to_owned(),
        ),
        (
            "not a step",
            format!("{log}progress: step nosuchstep: ok (1.0s) at 9s head={STUB_HEAD}\n"),
        ),
    ];
    for (why, text) in bad {
        let next = with_log(&changed, &text);
        let before = next.state();
        let (result, _) = batch_raw(&next, &["--from", "demo-m5", "--resume", RESUME_LOG])?;
        let error = result.err().unwrap_or_default();
        assert!(error.contains(why), "{why}: {error}");
        assert!(next.inner.ran_steps().is_empty(), "{why}");
        assert_eq!(next.state(), before, "{why}");
    }
    let next = BatchStub::new(&changed);
    let (result, _) = batch_raw(&next, &["--from", "demo-m5", "--resume", "missing.log"])?;
    assert!(
        result.err().unwrap_or_default().contains("cannot read"),
        "an unreadable log must be refused"
    );
    Ok(())
}

/// #5000 A3: a cut-off `progress:` line and a `FAIL` line seed nothing, and the note names the
/// step, so the record is withheld until that step runs (mutant: count a cut-off line).
#[test]
fn a_cut_off_or_failed_progress_line_seeds_no_pass() -> Result<(), String> {
    let changed = ["crates/sprout/src/lib.rs"];
    let lines = full_run_lines(&changed)?;
    let whole = cut_off_log(&lines, STUB_HEAD);
    for tail in [
        "progress: step vet: o",
        "progress: step vet: FAIL (3.0s) at 9s head=",
    ] {
        let mut log = keep_lines(&whole, |l| !l.starts_with("progress: step vet: ok"));
        log.push_str(tail);
        let mut next = with_log(&changed, &log);
        let (ok, out) = batch(&mut next, &["--from", "demo-m5", "--resume", RESUME_LOG])?;
        assert!(ok, "{tail}: {out:?}");
        assert!(green_record(&out).is_none(), "{tail}: {out:?}");
        assert!(
            out.iter()
                .any(|l| l.starts_with("note: resume log:") && l.contains("vet")),
            "{tail}: {out:?}"
        );
        assert!(
            !marks(&next.state()).iter().any(|l| l == "ok vet"),
            "{tail}: {}",
            next.state()
        );
    }
    Ok(())
}

/// #5000 A4: a log holding two runs counts only the lines after the last `batch-plan:`.
#[test]
fn only_the_last_run_of_an_appended_log_counts() -> Result<(), String> {
    let changed = ["crates/sprout/src/lib.rs"];
    let lines = full_run_lines(&changed)?;
    let second = cut_off_log(&lines, STUB_HEAD);
    // The first run passed `fault-scan`; the second, which counts, did not.
    let first = format!("{second}progress: step fault-scan: ok (1.0s) at 9s head={STUB_HEAD}\n");
    let mut next = with_log(&changed, &format!("{first}{second}"));
    let (ok, out) = batch(&mut next, &["--from", "demo-m5", "--resume", RESUME_LOG])?;
    assert!(ok, "{out:?}");
    assert_eq!(ran_names(&next), ["demo-m5", "fault-scan"], "{out:?}");
    // Every `ok` is in the earlier run and the last run has none: nothing seeds, so the run
    // that finishes `fault-scan` alone cannot print the record.
    let plan_only = keep_lines(&second, |l| !l.starts_with("progress: "));
    let mut next = with_log(&changed, &format!("{second}{plan_only}"));
    let (ok, out) = batch(&mut next, &["--from", "fault-scan", "--resume", RESUME_LOG])?;
    assert!(ok, "{out:?}");
    assert!(green_record(&out).is_none(), "{out:?}");
    Ok(())
}

/// #5000 A5: `--resume` needs `--from` and refuses `--only` and `--except`.
#[test]
fn resume_needs_from_and_refuses_only_and_except() {
    for args in [
        &["--resume", RESUME_LOG][..],
        &["--resume", RESUME_LOG, "--only", "fmt"],
        &["--only", "fmt", "--resume", RESUME_LOG],
        &["--resume", RESUME_LOG, "--except", "fmt"],
    ] {
        let stub = BatchStub::new(&["crates/sprout/src/lib.rs"]);
        let result = batch_raw(&stub, args).map(|(r, _)| r);
        let error = result.ok().and_then(Result::err).unwrap_or_default();
        assert!(
            error.starts_with("--resume needs --from"),
            "{args:?}: {error}"
        );
        assert!(error.contains("usage: cargo xtask check batch"), "{args:?}");
        assert!(stub.inner.ran_steps().is_empty(), "{args:?}");
    }
    let stub = BatchStub::new(&["crates/sprout/src/lib.rs"]);
    let missing = batch_raw(&stub, &["--from", "fmt", "--resume"]).map(|(r, _)| r);
    assert!(
        missing
            .ok()
            .and_then(Result::err)
            .is_some_and(|e| e.starts_with("usage: cargo xtask check batch")),
        "a --resume with no path is a usage error"
    );
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, serde::Deserialize)]
struct LoggedCommand {
    name: String,
    target: Option<String>,
    program: Option<String>,
    args: Vec<String>,
    rustdocflags: bool,
    in_process: Option<String>,
}

#[derive(Debug, PartialEq, Eq, serde::Deserialize)]
struct LoggedStep {
    label: String,
    state: String,
    #[serde(flatten)]
    command: LoggedCommand,
}

/// The `batch-identity:` records of a run, in order.
fn identities(lines: &[String]) -> Result<Vec<LoggedStep>, String> {
    lines
        .iter()
        .filter_map(|l| l.strip_prefix("batch-identity: "))
        .map(|json| serde_json::from_str(json).map_err(|e| format!("{e}: {json}")))
        .collect()
}

/// The command a stub ran, as its identity record names it. The experiment worker binds its
/// private scratch path after planning; check that binding before comparing the original
/// argument vectors across runs.
fn captured(step: &Step) -> LoggedCommand {
    let mut args = step.args.clone();
    if matches!(step.name, "experiments" | "experiments-test") {
        let dir = PathBuf::from(args.pop().unwrap_or_default());
        assert!(dir.is_absolute() && dir.ends_with("target"), "{dir:?}");
        assert_eq!(args.pop().as_deref(), Some("--target-dir"));
    }
    let implementation = match step.name {
        "command-table" | "doc-links" | "test-budget" | "fuzz" | "fuzz-all" => Some(step.name),
        "experiments-test-budget" => Some("test-budget"),
        "deny-advisories" => Some("advisories"),
        "heavy-changed-report" => Some("heavy-changed-report"),
        _ => None,
    };
    let target = match step.target.as_deref() {
        Some(t) if t.starts_with("train-") => None,
        Some(t) if t.contains(" train-") => {
            t.split_once(" train-").map(|(name, _)| name.to_owned())
        }
        _ => step.target.clone(),
    };
    LoggedCommand {
        name: step.name.to_owned(),
        target,
        args,
        program: step.program.map(str::to_owned),
        rustdocflags: step.rustdocflags,
        in_process: implementation.map(str::to_owned),
    }
}

/// A batch stub with a heavy tier, the script files the triggered steps read, and live, Python,
/// results-only, README-only and archived experiments.
fn union_fixture(changed: &[&str]) -> Result<BatchStub, String> {
    let mut stub = BatchStub::new(changed);
    stub.files.insert(
        xtask::test_budget::HEAVY_FILE.to_owned(),
        "[sprout]\n\"slow::case\" = \"budget_s=60 | full scale\"\n".to_owned(),
    );
    for path in [
        "scripts/kit/check-text.py",
        "scripts/kit/work.py",
        "scripts/setup.sh",
        "docs/a.md",
    ] {
        stub.files.insert(path.to_owned(), String::new());
    }
    stub.experiments = Ok(experiments_of(&[
        ("one", "Status: live"),
        ("two", "Status: live"),
        ("untouched", "Status: live"),
        ("results-only", "Status: live"),
        ("readme-only", "Status: live"),
        ("python-one", "Status: live\nLang: python"),
        (
            "old-one",
            "Status: archived at abc1234; rerun from that commit",
        ),
    ])?);
    Ok(stub)
}

/// #5765: for each kind of diff, every step `check pr --train --base <from>` runs on it runs
/// once in the batch, with the same command, and has one `run` identity record; a triggered
/// step runs in the batch only when the diff triggers it.
#[test]
fn batch_contains_every_train_identity() -> Result<(), String> {
    let cases: &[(&[&str], &[&str])] = &[
        (
            &[".cargo/config.toml"],
            &["test", "build-test-dev-node", "test-budget"],
        ),
        (&["crates/sprout/src/lib.rs"], &["test", "build-compile"]),
        (
            &["crates/quarry/src/blend.rs"],
            &["test-lane-mock", "build-test-dev-node"],
        ),
        (
            &[
                "scripts/kit/work.py",
                "scripts/setup.sh",
                "scripts/deleted.py",
                "docs/a.md",
            ],
            &[
                "script-syntax",
                "script-tests",
                "shell-syntax",
                "check-text",
            ],
        ),
        (
            &[
                "experiments/one/src/main.rs",
                "experiments/two/Cargo.toml",
                "experiments/readme-only/README.md",
                "experiments/results-only/results/data",
                "experiments/python-one/run.py",
            ],
            &["experiments", "experiments-test", "experiments-test-budget"],
        ),
        (
            &["deploy/terraform/tests/deadline.sh", "scripts/owner-run.sh"],
            &[
                "terraform-identity",
                "terraform-cloud",
                "terraform-sync",
                "terraform-bootstrap",
                "terraform-nimbus",
                "terraform-encryption",
                "terraform-arch",
                "terraform-bandwidth",
                "terraform-rehearsal",
                "terraform-product-vault",
                "terraform-audit-vault",
                "terraform-fleet",
                "terraform-owner-run",
            ],
        ),
        (&["Cargo.lock"], &["notices"]),
    ];
    for &(changed, expected) in cases {
        let mut full = union_fixture(changed)?;
        let mut pr = Stub::new(None, changed);
        pr.files.clone_from(&full.files);
        pr.experiments.clone_from(&full.experiments);
        // The merge base lists the same heavy entries, so the merge proves none again (#13).
        pr.base_files = Some(
            pr.files
                .iter()
                .filter(|(path, _)| path.as_str() == xtask::test_budget::HEAVY_FILE)
                .map(|(path, text)| (path.clone(), text.clone()))
                .collect(),
        );
        let (ok, output) = check(&mut pr, &["--train", "--base", STUB_FROM])?;
        assert!(ok, "{output:?}");
        let train = pr.ran_steps();
        let (ok, lines) = batch(&mut full, &["--base", STUB_FROM])?;
        assert!(
            ok && green_record(&lines).is_some(),
            "{changed:?}: {lines:?}"
        );
        assert_eq!(full.inner.bases, [STUB_FROM]);
        let commands: Vec<_> = full.inner.ran_steps().iter().map(captured).collect();
        let rows = identities(&lines)?;
        assert!(!rows.iter().any(|r| r.state == "held"));
        for name in expected {
            assert!(train.iter().any(|s| s.name == *name), "{changed:?}: {name}");
        }
        // #12: every merge gate checks advisories whatever the diff; the batch plans that step only
        // for its path triggers, so it is the one train step the batch may leave out.
        let advisories = train.iter().filter(|s| s.name == "deny-advisories").count();
        assert_eq!(advisories, 1, "{changed:?}");
        let triggered = changed.contains(&"Cargo.lock");
        assert_eq!(
            !ran(&full, "deny-advisories").is_empty(),
            triggered,
            "{changed:?}"
        );
        for step in train
            .iter()
            .filter(|s| triggered || s.name != "deny-advisories")
        {
            let id = captured(step);
            assert_eq!(
                commands.iter().filter(|c| **c == id).count(),
                1,
                "{changed:?}: {id:?}"
            );
            assert_eq!(
                rows.iter()
                    .filter(|r| r.state == "run" && r.command == id)
                    .count(),
                1,
                "{id:?}"
            );
        }
        for name in ["notices", "terraform-identity", "terraform-fleet"] {
            assert_eq!(
                !ran(&full, name).is_empty(),
                expected.contains(&name),
                "{changed:?}: {name}"
            );
        }
        // Every batch runs the companion suite once (#5840), the train's command when it has one.
        assert_eq!(ran(&full, "test-lane-mock").len(), 1, "{changed:?}");
        if let Some(test) = train.iter().find(|s| s.name == "test") {
            assert!(test.args.windows(2).any(|a| a == ["--retries", "1"]));
            assert!(test.args.iter().any(|arg| arg.contains("slow::case")));
            assert!(!test.args.iter().any(|arg| arg == "--no-fail-fast"));
        }
        if changed.contains(&".cargo/config.toml") {
            assert!(
                train
                    .iter()
                    .any(|s| s.name == "test" && s.args.iter().any(|a| a == "--workspace"))
            );
        }
        if expected.contains(&"check-text") {
            assert_eq!(ran(&full, "test-budget").len(), 0);
            assert!(
                commands
                    .iter()
                    .all(|c| !c.args.iter().any(|a| a == "scripts/deleted.py"))
            );
            assert!(
                first_args(&full, "check-text")
                    .unwrap_or_default()
                    .iter()
                    .any(|a| a == "docs/a.md")
            );
        }
        if expected.contains(&"experiments") {
            for name in ["experiments", "experiments-test", "experiments-test-budget"] {
                let steps = ran(&full, name);
                assert_eq!(
                    steps
                        .iter()
                        .map(|s| s.target.as_deref())
                        .collect::<Vec<_>>(),
                    [Some("one"), Some("two")]
                );
            }
            assert_eq!(ran(&full, "experiments-archive").len(), 1);
        }
    }
    Ok(())
}

/// #5765: the union runs each batch-only step once, keeps the workspace and train commands that
/// share a label apart under a `train-<digest>` target, and repeats no command.
#[test]
fn batch_union_preserves_extras_and_deduplicates_exact_steps() -> Result<(), String> {
    let mut stub = union_fixture(&["crates/sprout/src/lib.rs", "crates/fable/tests/a.rs"])?;
    stub.unsafe_dirs.push("crates/fable");
    let (ok, lines) = batch(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    let mut distinct = std::collections::BTreeSet::new();
    for row in identities(&lines)? {
        assert!(distinct.insert(row.command), "duplicate {}", row.label);
    }
    for name in [
        "fmt",
        "clippy-sprout-s3-only",
        "build-test-dev-node",
        "hosted-probe-build",
        "test-lemma-aggregate",
        "build-mid-size-pins",
        "test-mid-size-pins",
        "deny",
        "vet",
        "miri",
        "experiments-archive",
        "demo-m2",
        "demo-m5",
        "fault-scan",
    ] {
        assert_eq!(ran(&stub, name).len(), 1, "{name}");
    }
    for name in ["clippy", "release-check", "doc", "test", "test-doctests"] {
        let variants = ran(&stub, name);
        assert_eq!(variants.len(), 2, "{name}");
        // The train block follows the hosted build and precedes the workspace doctests.
        let (workspace, train) = match variants.as_slice() {
            [first, second] if name == "test-doctests" => (second, first),
            [first, second] => (first, second),
            _ => return Err(format!("{name}: {variants:?}")),
        };
        assert_ne!(workspace.args, train.args, "{name}");
        assert!(
            workspace.args.iter().any(|arg| arg == "--workspace"),
            "{name}"
        );
        assert_eq!(workspace.target, None, "{name}");
        assert!(
            train
                .target
                .as_deref()
                .is_some_and(|s| s.starts_with("train-")),
            "{name}"
        );
    }
    let builds = ran(&stub, "build-compile");
    for args in [
        &["clippy", "--workspace", "--locked", "--", "-D", "warnings"][..],
        &["clippy", "--locked", "-p", "sprout", "--", "-D", "warnings"],
        &["check", "--locked", "-p", "wisp"],
    ] {
        assert!(builds.iter().any(|s| s.args == names(args)), "{args:?}");
    }
    assert!(ran(&stub, "clippy").get(1).is_some_and(|s| {
        s.args
            .windows(2)
            .any(|a| a == ["--features", "sprout/gcs,sprout/s3"])
    }));
    let tests = ran(&stub, "test");
    let workspace = tests.first().ok_or("no workspace test")?;
    assert!(workspace.args.ends_with(&names(&[
        "--profile",
        "pr",
        "--no-fail-fast",
        "--retries",
        "1"
    ])));
    assert!(workspace.args.contains(&"--workspace".to_owned()));
    assert!(
        tests
            .get(1)
            .is_some_and(|s| s.args.contains(&"-E".to_owned()))
    );
    assert!(
        first_args(&stub, "test-lemma-aggregate")
            .unwrap_or_default()
            .get(1..)
            .is_some_and(|args| args.starts_with(&test_selection(&stub)))
    );
    Ok(())
}

/// #5765: one `batch-identity:` record per `batch-step:` line, in the same order, before the
/// first step line; the record of every step that ran names its command, and a filtered run
/// prints the same records.
#[test]
fn batch_logs_the_full_union_by_identity() -> Result<(), String> {
    let changed = [
        "crates/sprout/src/lib.rs",
        "scripts/kit/work.py",
        "experiments/one/src/lib.rs",
        "experiments/one/README.md",
    ];
    let mut full = union_fixture(&changed)?;
    let (ok, lines) = batch(&mut full, &[])?;
    assert!(ok, "{lines:?}");
    let rows = identities(&lines)?;
    let header: Vec<_> = lines
        .iter()
        .filter_map(|l| l.strip_prefix("batch-step: "))
        .collect();
    assert_eq!(rows.len(), header.len());
    assert!(
        lines
            .iter()
            .rposition(|l| l.starts_with("batch-identity: "))
            < lines.iter().position(|l| l.starts_with("step "))
    );
    let mut labels = std::collections::BTreeSet::new();
    for (row, line) in rows.iter().zip(header) {
        assert!(labels.insert(&row.label));
        assert_eq!(line, format!("{} {}", row.state, row.label));
    }
    assert!(
        rows.iter().any(|r| r.command.name == "script-syntax"
            && r.command.args.iter().any(|a| a.contains('\n')))
    );
    assert!(
        rows.iter()
            .any(|r| r.command.name == "doc-links" && r.command.in_process.is_some())
    );
    let verify = |stub: &BatchStub| -> Result<(), String> {
        for step in stub.inner.ran_steps() {
            let label = step
                .target
                .as_ref()
                .map_or_else(|| step.name.to_owned(), |t| format!("{} {t}", step.name));
            let row = rows
                .iter()
                .find(|r| r.label == label)
                .ok_or_else(|| format!("no record for {label}"))?;
            assert_eq!(row.state, "run");
            assert_eq!(row.command, captured(&step), "{label}");
            assert!(stub.state().lines().any(|l| l == format!("ok {label}")));
        }
        Ok(())
    };
    assert_eq!(
        rows.iter().filter(|r| r.state == "run").count(),
        full.inner.ran_steps().len()
    );
    verify(&full)?;
    for filter in [
        ["--only", "test"],
        ["--except", "vet"],
        ["--from", "test-budget"],
    ] {
        let mut part = union_fixture(&changed)?;
        let (ok, output) = batch(&mut part, &filter)?;
        assert!(ok && green_record(&output).is_none(), "{output:?}");
        assert_eq!(identities(&output)?, rows);
        verify(&part)?;
    }
    Ok(())
}

/// #5765: a run that cannot print its identity records stops before any step or state mark.
#[test]
fn identity_write_failure_stops_before_the_first_step() {
    struct RefuseIdentity(Vec<u8>);
    impl std::io::Write for RefuseIdentity {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.extend_from_slice(buf);
            if self
                .0
                .windows(b"batch-identity: ".len())
                .any(|w| w == b"batch-identity: ")
            {
                return Err(std::io::Error::other("cannot log identity"));
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut stub = BatchStub::new(&["crates/sprout/src/lib.rs"]);
    let mut out = RefuseIdentity(Vec::new());
    assert_eq!(
        run_batch(&[], &mut stub, &mut out).err().as_deref(),
        Some("cannot log identity")
    );
    assert_eq!(stub.inner.ran_steps().len(), 0);
    assert_eq!(marks(&stub.state()).len(), 0);
    assert!(!stub.recorded);
}

/// #5765: the train's test budget reads the report of the train's own test step, right before
/// it, in a full run and in every filtered run that keeps it; a request that names no
/// workspace test runs only the train's, and the product build comes first.
#[test]
fn train_budget_reads_its_own_report() -> Result<(), String> {
    let changed = ["crates/quarry/src/blend.rs"];
    let mut full = union_fixture(&changed)?;
    let (ok, lines) = batch(&mut full, &[])?;
    assert!(ok, "{lines:?}");
    let rows = identities(&lines)?;
    let train = rows
        .iter()
        .find(|r| r.label.starts_with("test train-"))
        .ok_or("no train test")?;
    let verify = |stub: &BatchStub| -> Result<(), String> {
        let detached = stub.inner.detached_steps();
        let serial: Vec<_> = stub
            .inner
            .ran_steps()
            .into_iter()
            .filter(|s| !detached.contains(s))
            .collect();
        let at = |name: &str| {
            serial
                .iter()
                .position(|s| s.name == name)
                .ok_or_else(|| format!("{name} did not run: {serial:?}"))
        };
        let budget = at("test-budget")?;
        let producer = budget.checked_sub(1).and_then(|i| serial.get(i));
        assert_eq!(producer.map(captured).as_ref(), Some(&train.command));
        assert!(at("build-test-dev-node")? < at("test")?);
        assert!(detached.iter().any(|s| s.name == "test-lane-mock"));
        Ok(())
    };
    verify(&full)?;
    for flags in [
        ["--only", "test-budget"],
        ["--from", "test-budget"],
        ["--except", "build-test-dev-node"],
    ] {
        let mut part = union_fixture(&changed)?;
        assert!(batch(&mut part, &flags)?.0, "{flags:?}");
        verify(&part)?;
    }
    let mut except = union_fixture(&changed)?;
    assert!(batch(&mut except, &["--except", &train.label])?.0);
    assert_eq!(ran(&except, "test").len(), 1);
    assert_eq!(ran(&except, "test-budget").len(), 0);
    let mut companion = union_fixture(&changed)?;
    assert!(batch(&mut companion, &["--only", "test-lane-mock"])?.0);
    assert_eq!(
        ran_names(&companion),
        ["build-test-dev-node", "test-lane-mock"]
    );
    let mut red = union_fixture(&changed)?;
    red.inner.failing = Some("test");
    let (ok, output) = batch(&mut red, &["--only", "test-budget"])?;
    assert!(!ok && green_record(&output).is_none());
    assert_eq!(ran(&red, "test-budget").len(), 0);
    let failed = ran(&red, "test");
    assert_eq!(failed.len(), 1);
    assert_eq!(failed.first().map(captured).as_ref(), Some(&train.command));

    let mut experiment =
        union_fixture(&["experiments/one/src/lib.rs", "experiments/two/src/lib.rs"])?;
    assert!(batch(&mut experiment, &["--only", "experiments-test-budget two"])?.0);
    assert_eq!(
        ran_names(&experiment),
        ["experiments-test", "experiments-test-budget"]
    );
    assert!(
        experiment
            .inner
            .ran_steps()
            .iter()
            .all(|s| s.target.as_deref() == Some("two"))
    );
    Ok(())
}

/// #5765: a bad heavy file refuses the batch before any step, and a missing tool, a failed
/// train step or a train step with no `ok` in the state keeps the batch from going green.
#[test]
fn missing_or_failed_train_step_prevents_batch_green() -> Result<(), String> {
    let changed = ["crates/sprout/src/lib.rs"];
    let mut invalid = BatchStub::new(&changed);
    invalid.files.insert(
        xtask::test_budget::HEAVY_FILE.into(),
        "[sprout]\n\"slow\" = \"\"\n".into(),
    );
    let error = batch(&mut invalid, &[]).err().unwrap_or_default();
    assert!(error.contains("has no reason"), "{error}");
    assert!(invalid.inner.ran_steps().is_empty() && !invalid.recorded);
    let mut missing = BatchStub::new(&changed);
    missing.missing.push("cargo-nextest");
    let (ok, output) = batch(&mut missing, &[])?;
    assert!(!ok && !missing.recorded && green_record(&output).is_none());
    assert!(
        identities(&output)?
            .iter()
            .any(|r| r.label.starts_with("test train-") && r.state == "missing")
    );
    let mut red = BatchStub::new(&changed);
    red.inner.failing = Some("test-budget");
    let (ok, output) = batch(&mut red, &[])?;
    assert!(!ok && !red.recorded && green_record(&output).is_none());
    assert!(red.state().lines().any(|l| l == "fail test-budget"));
    let mut full = BatchStub::new(&changed);
    assert!(batch(&mut full, &[])?.0);
    let state = full.state();
    let incomplete = keep_lines(&state, |l| !l.starts_with("ok test train-"));
    assert_ne!(incomplete, state);
    let mut part = resumed(&changed, &incomplete);
    let (ok, output) = batch(&mut part, &["--from", "demo-m5"])?;
    assert!(ok && !part.recorded && green_record(&output).is_none());
    Ok(())
}

/// #5765: a resume log from the workspace-only plan, or from a plan with another train
/// command, is refused: the union changes the plan digest.
#[test]
fn union_resume_rejects_a_different_plan() -> Result<(), String> {
    use sha2::{Digest as _, Sha256};
    use std::fmt::Write as _;
    let changed = ["crates/sprout/src/lib.rs"];
    let lines = full_run_lines(&changed)?;
    let log = cut_off_log(&lines, STUB_HEAD);
    let flags = ["--from", "demo-m5", "--resume", RESUME_LOG];
    let mut same = with_log(&changed, &log);
    let (ok, output) = batch(&mut same, &flags)?;
    assert!(ok && !same.recorded && green_record(&output).is_some());

    // The old workspace-only plan, with its real status and label digest.
    let old = keep_lines(&log, |l| {
        l.starts_with("batch-step: ")
            && !l.contains(" train-")
            && !l.contains("build-test-dev-node")
            && !l.contains("test-budget")
            && !l.contains("build-compile ")
    });
    let mut digest = String::with_capacity(64);
    for byte in Sha256::digest(old.as_bytes()) {
        let _infallible = write!(digest, "{byte:02x}");
    }
    let legacy = format!(
        "batch-plan: head={STUB_HEAD} base={STUB_FROM} plan={digest} steps={}\n{old}",
        old.lines().count()
    );
    let mut prior = with_log(&changed, &legacy);
    let mut variant = with_log(&changed, &log);
    variant.files.insert(
        xtask::test_budget::HEAVY_FILE.to_owned(),
        "[sprout]\n\"another::case\" = \"budget_s=60 | slow\"\n".to_owned(),
    );
    for stub in [&mut prior, &mut variant] {
        let error = batch(stub, &flags).err().unwrap_or_default();
        assert!(error.contains("plan differs"), "{error}");
        assert!(stub.inner.ran_steps().is_empty() && stub.state().is_empty() && !stub.recorded);
    }
    Ok(())
}
