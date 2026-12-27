//! `SystemRunner`, testslot wrapping, rustup probes, step execution and x86 SIMD wrapper.

use super::*;

mod qual_5526 {
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::{Path, PathBuf};

    use serde_json::Value;

    pub(super) const ARM_ORDER: [(&str, ArmRole); 5] = [
        ("A1", ArmRole::Stock),
        ("B1", ArmRole::Candidate),
        ("A2", ArmRole::Stock),
        ("B2", ArmRole::Candidate),
        ("A3", ArmRole::Stock),
    ];

    pub(super) const REQUIRED_PHASES: [&str; 6] = [
        "clippy",
        "release-check",
        "build:main",
        "build:m8",
        "exec:main",
        "exec:m8",
    ];

    pub(super) const REQUIRED_ARM_FIELDS: [&str; 27] = [
        "arm",
        "launcher_sha",
        "fixture_sha",
        "base_sha",
        "host_id",
        "toolchain",
        "cache_digest",
        "warm_max",
        "target_empty_at_start",
        "started_at_unix",
        "finished_at_unix",
        "wall_s",
        "gate_log",
        "junit",
        "junit_mtime_unix",
        "samples",
        "phase_order",
        "phases",
        "rebuilt_units_after_handoff",
        "lock_wait_lines",
        "suites",
        "m8_filtered_gate_test",
        "oom_events",
        "min_available_mem_gib",
        "min_free_disk_gib",
        "peak_load",
        "peak_rss_gib",
    ];

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum ArmRole {
        Stock,
        Candidate,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum ArmReason {
        Red,
        Incomplete,
        Stale,
        Setup,
        Timing,
        Measure,
        Schedule,
        Rebuilt,
        Resource,
        Parity,
    }

    impl ArmReason {
        pub(super) const fn as_str(self) -> &'static str {
            match self {
                Self::Red => "red",
                Self::Incomplete => "incomplete",
                Self::Stale => "stale",
                Self::Setup => "setup",
                Self::Timing => "timing",
                Self::Measure => "measure",
                Self::Schedule => "schedule",
                Self::Rebuilt => "rebuilt",
                Self::Resource => "resource",
                Self::Parity => "parity",
            }
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(super) enum QualVerdict {
        Adopt,
        NoGo,
        Pending,
        Invalid { arm: String, reason: ArmReason },
        NeedsRuling(&'static str),
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(super) enum QualAction {
        Adopt,
        NoGo,
        Continue,
        Stop9,
        RerunInPlace(String),
        NeedsRuling(&'static str),
    }

    #[derive(Clone, Copy, Debug)]
    pub(super) struct QualLimits {
        pub(super) max_age_s: f64,
        pub(super) min_wall_s: f64,
        pub(super) max_wall_s: f64,
        pub(super) max_wall_clock_diff_s: f64,
        pub(super) min_available_mem_gib: f64,
        pub(super) min_free_disk_gib: f64,
    }

    impl QualLimits {
        pub(super) const DEFAULT: Self = Self {
            max_age_s: 14_400.0,
            min_wall_s: 600.0,
            max_wall_s: 3_600.0,
            max_wall_clock_diff_s: 5.0,
            min_available_mem_gib: 8.0,
            min_free_disk_gib: 50.0,
        };
    }

    #[derive(Clone, Debug)]
    pub(super) struct QualManifest {
        pub(super) stock_sha: String,
        pub(super) candidate_sha: String,
        pub(super) fixture_sha: String,
        pub(super) base_sha: String,
        pub(super) host_id: String,
        pub(super) toolchain: String,
        pub(super) cache_digest: String,
        pub(super) launched_at_unix: f64,
        pub(super) usd_per_hour: f64,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(super) struct SuiteOutcomes {
        pub(super) testcases: u64,
        pub(super) failures: u64,
        pub(super) reruns: u64,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(super) struct SuiteRecord {
        pub(super) binaries: Vec<String>,
        pub(super) selected: Vec<String>,
        pub(super) skipped: Vec<String>,
        pub(super) retries: u64,
        pub(super) outcomes: SuiteOutcomes,
    }

    #[derive(Clone, Copy, Debug)]
    pub(super) struct M8GateTiming {
        pub(super) time_s: f64,
        pub(super) attempts: u64,
    }

    #[derive(Clone, Debug)]
    pub(super) struct ArmRecord {
        pub(super) arm: String,
        pub(super) launcher_sha: String,
        pub(super) fixture_sha: String,
        pub(super) base_sha: String,
        pub(super) host_id: String,
        pub(super) toolchain: String,
        pub(super) cache_digest: String,
        pub(super) warm_max: i64,
        pub(super) target_empty_at_start: bool,
        pub(super) started_at_unix: f64,
        pub(super) finished_at_unix: f64,
        pub(super) wall_s: f64,
        pub(super) junit_mtime_unix: f64,
        pub(super) phase_order: Vec<String>,
        pub(super) phases: BTreeMap<String, [f64; 2]>,
        pub(super) rebuilt_units_after_handoff: u64,
        pub(super) lock_wait_lines: u64,
        pub(super) suites: BTreeMap<String, SuiteRecord>,
        pub(super) m8_filtered_gate_test: M8GateTiming,
        pub(super) oom_events: u64,
        pub(super) min_available_mem_gib: f64,
        pub(super) min_free_disk_gib: f64,
        pub(super) peak_load: f64,
        pub(super) peak_rss_gib: f64,
    }

    #[derive(Clone, Debug)]
    pub(super) struct ArmInput {
        pub(super) name: String,
        pub(super) exit_code: Option<i32>,
        pub(super) record: Option<ArmRecord>,
        pub(super) raw_gate_log: Option<String>,
        pub(super) raw_junit: Option<String>,
        pub(super) raw_samples: Option<String>,
    }

    #[derive(Clone, Copy, Debug)]
    pub(super) struct BudgetCheck {
        pub(super) arms_needed: usize,
        pub(super) remaining_min: f64,
        pub(super) needed_min: f64,
        pub(super) remaining_usd: f64,
        pub(super) needed_usd: f64,
        pub(super) fits: bool,
    }

    #[derive(Clone, Debug)]
    pub(super) struct UnitSets {
        pub(super) main: BTreeSet<String>,
        pub(super) m8: BTreeSet<String>,
    }

    fn json_str(obj: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
        obj.get(key)?.as_str().map(str::to_owned)
    }

    fn json_f64(obj: &serde_json::Map<String, Value>, key: &str) -> Option<f64> {
        let value = obj.get(key)?;
        if let Some(number) = value.as_f64() {
            return Some(number);
        }
        match value.as_str() {
            Some("NaN") => Some(f64::NAN),
            Some("Infinity") => Some(f64::INFINITY),
            Some("-Infinity") => Some(f64::NEG_INFINITY),
            Some(_) | None => None,
        }
    }

    fn json_u64(obj: &serde_json::Map<String, Value>, key: &str) -> Option<u64> {
        obj.get(key)?.as_u64()
    }

    fn json_strings(value: &Value) -> Option<Vec<String>> {
        value
            .as_array()?
            .iter()
            .map(|item| item.as_str().map(str::to_owned))
            .collect()
    }

    fn parse_suite(value: &Value) -> Option<SuiteRecord> {
        let obj = value.as_object()?;
        let outcomes = obj.get("outcomes")?.as_object()?;
        Some(SuiteRecord {
            binaries: json_strings(obj.get("binaries")?)?,
            selected: json_strings(obj.get("selected")?)?,
            skipped: json_strings(obj.get("skipped")?)?,
            retries: json_u64(obj, "retries")?,
            outcomes: SuiteOutcomes {
                testcases: json_u64(outcomes, "testcases")?,
                failures: json_u64(outcomes, "failures")?,
                reruns: json_u64(outcomes, "reruns")?,
            },
        })
    }

    fn parse_phases(value: &Value) -> Option<BTreeMap<String, [f64; 2]>> {
        let obj = value.as_object()?;
        let mut phases = BTreeMap::new();
        for (name, span) in obj {
            let pair = span.as_array()?;
            if pair.len() != 2 {
                return None;
            }
            let start = pair.first()?.as_f64()?;
            let end = pair.get(1)?.as_f64()?;
            phases.insert(name.clone(), [start, end]);
        }
        for required in REQUIRED_PHASES {
            if !phases.contains_key(required) {
                return None;
            }
        }
        Some(phases)
    }

    fn parse_arm_record(value: &Value) -> Option<(ArmRecord, String, String, String)> {
        let obj = value.as_object()?;
        for key in REQUIRED_ARM_FIELDS {
            if obj.get(key).is_none_or(Value::is_null) {
                return None;
            }
        }
        let suites_obj = obj.get("suites")?.as_object()?;
        let mut suites = BTreeMap::new();
        for required in ["test", "test-lane-mock"] {
            let suite = parse_suite(suites_obj.get(required)?)?;
            suites.insert(required.to_owned(), suite);
        }
        let m8_obj = obj.get("m8_filtered_gate_test")?.as_object()?;
        let m8_filtered_gate_test = M8GateTiming {
            time_s: json_f64(m8_obj, "time_s")?,
            attempts: json_u64(m8_obj, "attempts")?,
        };
        let gate_log = json_str(obj, "gate_log")?;
        let junit = json_str(obj, "junit")?;
        let samples = json_str(obj, "samples")?;
        let record = ArmRecord {
            arm: json_str(obj, "arm")?,
            launcher_sha: json_str(obj, "launcher_sha")?,
            fixture_sha: json_str(obj, "fixture_sha")?,
            base_sha: json_str(obj, "base_sha")?,
            host_id: json_str(obj, "host_id")?,
            toolchain: json_str(obj, "toolchain")?,
            cache_digest: json_str(obj, "cache_digest")?,
            warm_max: obj.get("warm_max")?.as_i64()?,
            target_empty_at_start: obj.get("target_empty_at_start")?.as_bool()?,
            started_at_unix: json_f64(obj, "started_at_unix")?,
            finished_at_unix: json_f64(obj, "finished_at_unix")?,
            wall_s: json_f64(obj, "wall_s")?,
            junit_mtime_unix: json_f64(obj, "junit_mtime_unix")?,
            phase_order: json_strings(obj.get("phase_order")?)?,
            phases: parse_phases(obj.get("phases")?)?,
            rebuilt_units_after_handoff: json_u64(obj, "rebuilt_units_after_handoff")?,
            lock_wait_lines: json_u64(obj, "lock_wait_lines")?,
            suites,
            m8_filtered_gate_test,
            oom_events: json_u64(obj, "oom_events")?,
            min_available_mem_gib: json_f64(obj, "min_available_mem_gib")?,
            min_free_disk_gib: json_f64(obj, "min_free_disk_gib")?,
            peak_load: json_f64(obj, "peak_load")?,
            peak_rss_gib: json_f64(obj, "peak_rss_gib")?,
        };
        Some((record, gate_log, junit, samples))
    }

    pub(super) fn load_manifest(dir: &Path) -> Result<QualManifest, String> {
        let path = dir.join("run.json");
        let text =
            std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let value: Value =
            serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        let obj = value
            .as_object()
            .ok_or_else(|| format!("{}: expected JSON object", path.display()))?;
        let need = |key: &str| {
            json_str(obj, key).ok_or_else(|| format!("{}: missing {key}", path.display()))
        };
        Ok(QualManifest {
            stock_sha: need("stock_sha")?,
            candidate_sha: need("candidate_sha")?,
            fixture_sha: need("fixture_sha")?,
            base_sha: need("base_sha")?,
            host_id: need("host_id")?,
            toolchain: need("toolchain")?,
            cache_digest: need("cache_digest")?,
            launched_at_unix: json_f64(obj, "launched_at_unix")
                .ok_or_else(|| format!("{}: missing launched_at_unix", path.display()))?,
            usd_per_hour: json_f64(obj, "usd_per_hour")
                .ok_or_else(|| format!("{}: missing usd_per_hour", path.display()))?,
        })
    }

    fn resolve_path(dir: &Path, raw: &str) -> PathBuf {
        let path = Path::new(raw);
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            dir.join(path)
        }
    }

    pub(super) fn load_arm(dir: &Path, name: &str) -> ArmInput {
        let exit_code = std::fs::read_to_string(dir.join(format!("{name}.exit")))
            .ok()
            .and_then(|text| text.trim().parse::<i32>().ok());
        let json_value = std::fs::read_to_string(dir.join(format!("{name}.json")))
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok());
        let parsed = json_value.as_ref().and_then(parse_arm_record);
        let fallback_log = json_value
            .as_ref()
            .and_then(Value::as_object)
            .and_then(|obj| json_str(obj, "gate_log"))
            .unwrap_or_else(|| format!("{name}.log"));
        let (record, gate_log_path, junit_path, samples_path) = match parsed {
            Some((rec, log, junit, samples)) => (Some(rec), log, Some(junit), Some(samples)),
            None => (None, fallback_log, None, None),
        };
        let raw_gate_log = std::fs::read_to_string(resolve_path(dir, &gate_log_path)).ok();
        let raw_junit = junit_path
            .as_deref()
            .and_then(|path| std::fs::read_to_string(resolve_path(dir, path)).ok());
        let raw_samples = samples_path
            .as_deref()
            .and_then(|path| std::fs::read_to_string(resolve_path(dir, path)).ok());
        ArmInput {
            name: name.to_owned(),
            exit_code,
            record,
            raw_gate_log,
            raw_junit,
            raw_samples,
        }
    }

    pub(super) fn load_present_arms(dir: &Path) -> Vec<ArmInput> {
        let mut arms = Vec::new();
        for (name, _) in ARM_ORDER {
            let has_exit = dir.join(format!("{name}.exit")).exists();
            let has_json = dir.join(format!("{name}.json")).exists();
            if has_exit || has_json {
                arms.push(load_arm(dir, name));
            }
        }
        arms
    }

    #[derive(Clone, Debug, PartialEq)]
    struct GateStepLine {
        id: String,
        outcome: String,
        seconds: Option<f64>,
    }

    fn parse_gate_steps(log: &str) -> Vec<GateStepLine> {
        let mut steps = Vec::new();
        for line in log.lines() {
            let Some(rest) = line.strip_prefix("step ") else {
                continue;
            };
            let Some((id, detail)) = rest.split_once(": ") else {
                continue;
            };
            let outcome = if detail.starts_with("ok") {
                "ok"
            } else if detail.starts_with("FAIL") {
                "FAIL"
            } else if detail.starts_with("ERROR") {
                "ERROR"
            } else if detail.starts_with("warn") {
                "warn"
            } else if detail.starts_with("skipped") {
                "skipped"
            } else if detail.starts_with("not run") || detail.starts_with("not_run") {
                "not run"
            } else {
                detail.split_whitespace().next().unwrap_or("")
            };
            let seconds = detail
                .strip_suffix("s)")
                .and_then(|before| before.rsplit_once('('))
                .map(|(_, inside)| inside.rsplit_once("; ").map_or(inside, |(_, tail)| tail))
                .and_then(|num| num.parse::<f64>().ok())
                .filter(|secs| secs.is_finite());
            steps.push(GateStepLine {
                id: id.to_owned(),
                outcome: outcome.to_owned(),
                seconds,
            });
        }
        steps
    }

    fn parse_junit_counts(xml: &str) -> SuiteOutcomes {
        let testcases = u64::try_from(xml.matches("<testcase").count()).unwrap_or(u64::MAX);
        let failures = u64::try_from(xml.matches("<failure").count()).unwrap_or(u64::MAX);
        let reruns = xml.matches("<flakyFailure").count()
            + xml.matches("<flakyError").count()
            + xml.matches("<rerunFailure").count()
            + xml.matches("<rerunError").count();
        SuiteOutcomes {
            testcases,
            failures,
            reruns: u64::try_from(reruns).unwrap_or(u64::MAX),
        }
    }

    struct SampleStats {
        oom_events: u64,
        min_mem: f64,
        min_disk: f64,
    }

    fn parse_samples(tsv: &str, wall_s: f64) -> Option<SampleStats> {
        let mut prev_t: Option<f64> = None;
        let mut first_oom: Option<u64> = None;
        let mut max_oom = 0_u64;
        let mut min_mem = f64::INFINITY;
        let mut min_disk = f64::INFINITY;
        for line in tsv.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let cols: Vec<_> = trimmed.split('\t').collect();
            if cols.len() < 6 {
                continue;
            }
            let Ok(t) = cols.first()?.parse::<f64>() else {
                // Skip a header row.
                if prev_t.is_none() {
                    continue;
                }
                return None;
            };
            let mem = cols.get(1)?.parse::<f64>().ok()?;
            let disk = cols.get(2)?.parse::<f64>().ok()?;
            let oom = cols.get(3)?.parse::<u64>().ok()?;
            let _load = cols.get(4)?.parse::<f64>().ok()?;
            let _rss = cols.get(5)?.parse::<f64>().ok()?;
            if !t.is_finite() || !mem.is_finite() || !disk.is_finite() || t < 0.0 {
                return None;
            }
            if let Some(prev) = prev_t {
                if t < prev || t - prev > 5.0 {
                    return None;
                }
            } else if t > 5.0 {
                return None;
            }
            prev_t = Some(t);
            let baseline = *first_oom.get_or_insert(oom);
            if oom < baseline {
                return None;
            }
            max_oom = max_oom.max(oom);
            min_mem = min_mem.min(mem);
            min_disk = min_disk.min(disk);
        }
        let last_t = prev_t?;
        if (wall_s - last_t).abs() > 5.0 {
            return None;
        }
        Some(SampleStats {
            oom_events: max_oom.saturating_sub(first_oom?),
            min_mem,
            min_disk,
        })
    }

    fn check_measurements(record: &ArmRecord, gate_log: &str, junit: &str, samples: &str) -> bool {
        let steps = parse_gate_steps(gate_log);
        let step_secs = |id: &str| {
            steps
                .iter()
                .find(|step| step.id == id)
                .and_then(|step| step.seconds)
        };
        let phase_len = |name: &str| record.phases.get(name).map(|[start, end]| end - start);
        let Some(clippy_step) = step_secs("clippy") else {
            return false;
        };
        let Some(release_step) = step_secs("release-check") else {
            return false;
        };
        let Some(main_step) = step_secs("test") else {
            return false;
        };
        let Some(m8_step) = step_secs("test-lane-mock") else {
            return false;
        };
        let Some(clippy_len) = phase_len("clippy") else {
            return false;
        };
        let Some(release_len) = phase_len("release-check") else {
            return false;
        };
        let Some(main_sum) = phase_len("build:main")
            .zip(phase_len("exec:main"))
            .map(|(a, b)| a + b)
        else {
            return false;
        };
        let Some(m8_sum) = phase_len("build:m8")
            .zip(phase_len("exec:m8"))
            .map(|(a, b)| a + b)
        else {
            return false;
        };
        if (clippy_len - clippy_step).abs() > 2.0
            || (release_len - release_step).abs() > 2.0
            || (main_sum - main_step).abs() > 5.0
            || (m8_sum - m8_step).abs() > 5.0
        {
            return false;
        }
        let Some(main_suite) = record.suites.get("test") else {
            return false;
        };
        if parse_junit_counts(junit) != main_suite.outcomes {
            return false;
        }
        let Some(stats) = parse_samples(samples, record.wall_s) else {
            return false;
        };
        if stats.oom_events != record.oom_events
            || (stats.min_mem - record.min_available_mem_gib).abs() > 1e-6
            || (stats.min_disk - record.min_free_disk_gib).abs() > 1e-6
        {
            return false;
        }
        let lock_waits = u64::try_from(
            gate_log
                .lines()
                .filter(|line| line.contains("Blocking waiting for file lock"))
                .count(),
        )
        .unwrap_or(u64::MAX);
        lock_waits == record.lock_wait_lines
    }

    pub(super) fn check_schedule(record: &ArmRecord, role: ArmRole) -> Option<ArmReason> {
        let clippy = *record.phases.get("clippy")?;
        let release = *record.phases.get("release-check")?;
        let build_main = *record.phases.get("build:main")?;
        let build_m8 = *record.phases.get("build:m8")?;
        let exec_main = *record.phases.get("exec:main")?;
        let exec_m8 = *record.phases.get("exec:m8")?;
        match role {
            ArmRole::Candidate => {
                let pos = |name: &str| record.phase_order.iter().position(|item| item == name);
                let (Some(clippy_pos), Some(main_pos), Some(m8_pos)) =
                    (pos("clippy"), pos("build:main"), pos("build:m8"))
                else {
                    return Some(ArmReason::Schedule);
                };
                let lint_window = [clippy[0], release[1]];
                let overlap = |a: [f64; 2], b: [f64; 2]| a[1].min(b[1]) - a[0].max(b[0]);
                let ok = main_pos < clippy_pos
                    && m8_pos < clippy_pos
                    && build_main[0] <= clippy[0]
                    && build_m8[0] <= clippy[0]
                    && overlap(build_main, lint_window) > 0.0
                    && overlap(build_m8, lint_window) > 0.0
                    && exec_main[0] >= build_main[1]
                    && exec_m8[0] >= build_m8[1];
                (!ok).then_some(ArmReason::Schedule)
            }
            ArmRole::Stock => {
                let ok = build_main[0] >= release[1]
                    && build_m8[0] >= release[1]
                    && exec_main[0] >= build_main[1]
                    && exec_m8[0] >= build_m8[1];
                (!ok).then_some(ArmReason::Schedule)
            }
        }
    }

    pub(super) fn qualify_arm(
        manifest: &QualManifest,
        arm: &ArmInput,
        role: ArmRole,
        limits: &QualLimits,
        now: f64,
        prior_junits: &[&str],
    ) -> Option<ArmReason> {
        if let Some(code) = arm.exit_code {
            if code != 0 {
                return Some(ArmReason::Red);
            }
            if let Some(log) = arm.raw_gate_log.as_deref()
                && log.contains("check-result:")
                && !xtask::merge::is_green(code, log)
            {
                return Some(ArmReason::Red);
            }
        } else {
            return Some(ArmReason::Incomplete);
        }
        let (Some(record), Some(log), Some(junit), Some(samples)) = (
            arm.record.as_ref(),
            arm.raw_gate_log.as_deref(),
            arm.raw_junit.as_deref(),
            arm.raw_samples.as_deref(),
        ) else {
            return Some(ArmReason::Incomplete);
        };
        if !log.contains("check-result:") {
            return Some(ArmReason::Incomplete);
        }
        let expected_sha = match role {
            ArmRole::Stock => &manifest.stock_sha,
            ArmRole::Candidate => &manifest.candidate_sha,
        };
        let stale = record.launcher_sha != *expected_sha
            || record.fixture_sha != manifest.fixture_sha
            || record.base_sha != manifest.base_sha
            || record.host_id != manifest.host_id
            || record.toolchain != manifest.toolchain
            || now - record.finished_at_unix > limits.max_age_s
            || record.junit_mtime_unix < record.started_at_unix
            || record.junit_mtime_unix > record.finished_at_unix
            || prior_junits.contains(&junit);
        if stale {
            return Some(ArmReason::Stale);
        }
        if record.warm_max != 0
            || !record.target_empty_at_start
            || record.cache_digest != manifest.cache_digest
        {
            return Some(ArmReason::Setup);
        }
        let clock_diff = (record.wall_s - (record.finished_at_unix - record.started_at_unix)).abs();
        let bad_phase = record.phases.values().any(|[start, end]| {
            !start.is_finite()
                || !end.is_finite()
                || start > end
                || *start < 0.0
                || *end > record.wall_s
        });
        if !record.wall_s.is_finite()
            || record.wall_s < limits.min_wall_s
            || record.wall_s > limits.max_wall_s
            || !clock_diff.is_finite()
            || clock_diff > limits.max_wall_clock_diff_s
            || bad_phase
        {
            return Some(ArmReason::Timing);
        }
        if !check_measurements(record, log, junit, samples) {
            return Some(ArmReason::Measure);
        }
        if let Some(reason) = check_schedule(record, role) {
            return Some(reason);
        }
        if role == ArmRole::Candidate && record.rebuilt_units_after_handoff > 0 {
            return Some(ArmReason::Rebuilt);
        }
        if record.oom_events > 0
            || record.min_available_mem_gib < limits.min_available_mem_gib
            || record.min_free_disk_gib < limits.min_free_disk_gib
        {
            return Some(ArmReason::Resource);
        }
        None
    }

    fn suite_terminal_equal(a: &SuiteRecord, b: &SuiteRecord) -> bool {
        a.binaries == b.binaries
            && a.selected == b.selected
            && a.skipped == b.skipped
            && a.outcomes.testcases == b.outcomes.testcases
            && a.outcomes.failures == b.outcomes.failures
    }

    pub(super) fn decide(
        manifest: &QualManifest,
        arms: &[ArmInput],
        limits: &QualLimits,
        now: f64,
    ) -> QualVerdict {
        let mut prior_junits = Vec::new();
        for (index, arm) in arms.iter().enumerate() {
            let Some((_, role)) = ARM_ORDER.get(index) else {
                return QualVerdict::Invalid {
                    arm: arm.name.clone(),
                    reason: ArmReason::Incomplete,
                };
            };
            if let Some(reason) = qualify_arm(manifest, arm, *role, limits, now, &prior_junits) {
                return QualVerdict::Invalid {
                    arm: arm.name.clone(),
                    reason,
                };
            }
            if let Some(junit) = arm.raw_junit.as_deref() {
                prior_junits.push(junit);
            }
        }
        if arms.len() < ARM_ORDER.len() {
            return QualVerdict::Pending;
        }
        let records: Vec<_> = arms.iter().filter_map(|arm| arm.record.as_ref()).collect();
        let Some([a1, b1, a2, b2, a3]) = records.get(..5) else {
            return QualVerdict::Pending;
        };
        if records
            .iter()
            .any(|rec| rec.m8_filtered_gate_test.time_s >= 180.0)
        {
            return QualVerdict::NeedsRuling("m8-deadline");
        }
        let min_a_attempts = a1
            .m8_filtered_gate_test
            .attempts
            .min(a2.m8_filtered_gate_test.attempts)
            .min(a3.m8_filtered_gate_test.attempts);
        if b1.m8_filtered_gate_test.attempts > min_a_attempts
            || b2.m8_filtered_gate_test.attempts > min_a_attempts
        {
            return QualVerdict::NeedsRuling("m8-deadline");
        }
        let check_identities = |arm: &ArmInput| -> Vec<(String, String)> {
            arm.raw_gate_log
                .as_deref()
                .map_or_else(Vec::new, parse_gate_steps)
                .into_iter()
                .map(|step| (step.id, step.outcome))
                .collect()
        };
        let Some(first_arm) = arms.first() else {
            return QualVerdict::Pending;
        };
        let base_checks = check_identities(first_arm);
        let mut retry_diff = false;
        for (arm, rec) in arms.iter().zip(&records).skip(1) {
            if check_identities(arm) != base_checks {
                return QualVerdict::Invalid {
                    arm: arm.name.clone(),
                    reason: ArmReason::Parity,
                };
            }
            for suite_name in ["test", "test-lane-mock"] {
                let (Some(base_suite), Some(cur_suite)) =
                    (a1.suites.get(suite_name), rec.suites.get(suite_name))
                else {
                    return QualVerdict::Invalid {
                        arm: arm.name.clone(),
                        reason: ArmReason::Parity,
                    };
                };
                if !suite_terminal_equal(base_suite, cur_suite) {
                    return QualVerdict::Invalid {
                        arm: arm.name.clone(),
                        reason: ArmReason::Parity,
                    };
                }
                if base_suite.retries != cur_suite.retries
                    || base_suite.outcomes.reruns != cur_suite.outcomes.reruns
                {
                    retry_diff = true;
                }
            }
        }
        if retry_diff {
            return QualVerdict::NeedsRuling("retry-parity");
        }
        if b1.wall_s < a1.wall_s.min(a2.wall_s) && b2.wall_s < a2.wall_s.min(a3.wall_s) {
            QualVerdict::Adopt
        } else {
            QualVerdict::NoGo
        }
    }

    pub(super) fn budget_check(
        manifest: &QualManifest,
        arms_needed: usize,
        w_s: f64,
        now: f64,
    ) -> BudgetCheck {
        let elapsed_s = now - manifest.launched_at_unix;
        let remaining_min = 240.0 - elapsed_s / 60.0;
        let count = f64::from(u32::try_from(arms_needed).unwrap_or(u32::MAX));
        let needed_min = count * (w_s / 60.0 + 5.0) + 15.0;
        let remaining_usd = 6.0 - manifest.usd_per_hour * elapsed_s / 3_600.0;
        let needed_usd = manifest.usd_per_hour * needed_min / 60.0;
        let fits = remaining_min >= needed_min && remaining_usd >= needed_usd;
        BudgetCheck {
            arms_needed,
            remaining_min,
            needed_min,
            remaining_usd,
            needed_usd,
            fits,
        }
    }

    pub(super) fn fits(manifest: &QualManifest, arms_needed: usize, w_s: f64, now: f64) -> bool {
        budget_check(manifest, arms_needed, w_s, now).fits
    }

    pub(super) fn historical_line(bracket: usize, a_left: f64, b: f64, a_right: f64) -> String {
        let mean = f64::midpoint(a_left, a_right);
        let gain = mean - b;
        let gain_pct = 100.0 * gain / mean;
        let spread = (a_left - a_right).abs();
        let ten_pct = if gain >= 0.10 * mean { "met" } else { "missed" };
        let three_x = if gain >= 3.0 * spread {
            "met"
        } else {
            "missed"
        };
        let bar = (0.10 * mean).max(3.0 * spread);
        let margin = gain - bar;
        format!(
            "qualification: historical bracket={bracket} mean_s={mean:.3} gain_s={gain:.3} \
             gain_pct={gain_pct:.2} spread_s={spread:.3} ten_pct={ten_pct} three_x={three_x} \
             bar_s={bar:.3} margin_s={margin:.3}"
        )
    }

    pub(super) fn owner_rule_line(bracket: usize, a_left: f64, b: f64, a_right: f64) -> String {
        let min_control = a_left.min(a_right);
        let result = if b < min_control { "beats" } else { "misses" };
        format!(
            "qualification: owner-rule bracket={bracket} b_s={b:.3} \
             min_control_s={min_control:.3} result={result}"
        )
    }

    pub(super) fn parse_units_file(text: &str) -> Option<UnitSets> {
        let mut main = BTreeSet::new();
        let mut m8 = BTreeSet::new();
        let mut section: Option<&str> = None;
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if trimmed == "[main]" || trimmed == "main:" {
                section = Some("main");
                continue;
            }
            if trimmed == "[lane-mock]" || trimmed == "lane-mock:" {
                section = Some("lane-mock");
                continue;
            }
            match section {
                Some("main") => {
                    main.insert(trimmed.to_owned());
                }
                Some("lane-mock") => {
                    m8.insert(trimmed.to_owned());
                }
                Some(_) | None => return None,
            }
        }
        (!main.is_empty() || !m8.is_empty()).then_some(UnitSets { main, m8 })
    }

    pub(super) fn report_lines(
        dir: &Path,
        manifest: &QualManifest,
        arms: &[ArmInput],
        verdict: &QualVerdict,
        now: f64,
    ) -> Vec<String> {
        let mut lines = Vec::new();
        let (verdict_tag, arm_tag, reason_tag) = match verdict {
            QualVerdict::Adopt => ("adopt", "none", "none"),
            QualVerdict::NoGo => ("no-go", "none", "none"),
            QualVerdict::Pending => ("pending", "none", "none"),
            QualVerdict::Invalid { arm, reason } => ("invalid", arm.as_str(), reason.as_str()),
            QualVerdict::NeedsRuling(reason) => ("needs-ruling", "none", *reason),
        };
        lines.push(format!(
            "qualification: verdict={verdict_tag} arm={arm_tag} reason={reason_tag}"
        ));
        let max_wall = arms
            .iter()
            .filter_map(|arm| arm.record.as_ref().map(|rec| rec.wall_s))
            .filter(|wall| wall.is_finite())
            .fold(0.0_f64, f64::max);
        let w_s = if max_wall > 0.0 { max_wall } else { 1_620.0 };
        let arms_needed = ARM_ORDER.len().saturating_sub(arms.len());
        let budget = budget_check(manifest, arms_needed, w_s, now);
        lines.push(format!(
            "qualification: budget arms_needed={} remaining_min={:.2} needed_min={:.2} \
             remaining_usd={:.4} needed_usd={:.4} fits={}",
            budget.arms_needed,
            budget.remaining_min,
            budget.needed_min,
            budget.remaining_usd,
            budget.needed_usd,
            if budget.fits { "yes" } else { "no" }
        ));
        for arm in arms {
            let Some(rec) = arm.record.as_ref() else {
                continue;
            };
            let host_min = rec.wall_s / 60.0;
            let usd = rec.wall_s * manifest.usd_per_hour / 3_600.0;
            lines.push(format!(
                "qualification: gate-cost arm={} host_min={host_min:.2} usd={usd:.4}",
                rec.arm
            ));
            if let (Some([bm_0, bm_1]), Some([bm8_0, bm8_1]), Some(em), Some(em8)) = (
                rec.phases.get("build:main"),
                rec.phases.get("build:m8"),
                rec.phases.get("exec:main"),
                rec.phases.get("exec:m8"),
            ) {
                let join_s = em[1].max(em8[1]);
                let post_join_s = rec.wall_s - join_s;
                lines.push(format!(
                    "qualification: intervals arm={} build_main={bm_0:.3},{bm_1:.3} \
                     build_m8={bm8_0:.3},{bm8_1:.3} join_s={join_s:.3} \
                     post_join_s={post_join_s:.3} lock_wait_lines={} \
                     peak_load={:.2} peak_rss_gib={:.2} min_mem_gib={:.2} min_disk_gib={:.2}",
                    rec.arm,
                    rec.lock_wait_lines,
                    rec.peak_load,
                    rec.peak_rss_gib,
                    rec.min_available_mem_gib,
                    rec.min_free_disk_gib
                ));
            }
        }
        let units_a = std::fs::read_to_string(dir.join("units-A1.txt"))
            .ok()
            .and_then(|text| parse_units_file(&text));
        let units_b = std::fs::read_to_string(dir.join("units-B1.txt"))
            .ok()
            .and_then(|text| parse_units_file(&text));
        if let (Some(ua), Some(ub)) = (units_a, units_b) {
            let shared = ua.main.intersection(&ua.m8).count();
            let m8_equal = if ua.m8 == ub.m8 { "yes" } else { "no" };
            let main_subset = if ub.main.is_subset(&ua.main) {
                "yes"
            } else {
                "no"
            };
            lines.push(format!(
                "qualification: units main_a={} main_b={} m8_a={} m8_b={} \
                 shared_main_m8={shared} m8_equal={m8_equal} main_b_subset_of_a={main_subset}",
                ua.main.len(),
                ub.main.len(),
                ua.m8.len(),
                ub.m8.len()
            ));
        } else {
            lines.push("qualification: units n/a: missing units listing".to_owned());
        }
        let recs: Vec<_> = arms.iter().filter_map(|arm| arm.record.as_ref()).collect();
        if let Some([a1, b1, a2, b2, a3]) = recs.get(..5) {
            lines.push(historical_line(1, a1.wall_s, b1.wall_s, a2.wall_s));
            lines.push(owner_rule_line(1, a1.wall_s, b1.wall_s, a2.wall_s));
            lines.push(historical_line(2, a2.wall_s, b2.wall_s, a3.wall_s));
            lines.push(owner_rule_line(2, a2.wall_s, b2.wall_s, a3.wall_s));
            let g1 = f64::midpoint(a1.wall_s, a2.wall_s) - b1.wall_s;
            let g2 = f64::midpoint(a2.wall_s, a3.wall_s) - b2.wall_s;
            let mean = f64::midpoint(g1, g2);
            let half = 12.706_204_736_432_095 * (g1 - g2).abs() / 2.0;
            lines.push(format!(
                "qualification: ci gain_mean_s={mean:.3} ci95_low_s={:.3} ci95_high_s={:.3}",
                mean - half,
                mean + half
            ));
        }
        lines
    }

    pub(super) fn launch_fits(dry_run_output: &str) -> bool {
        let od = dry_run_output.lines().find_map(|line| {
            if !line.contains("would launch c8g.8xlarge") {
                return None;
            }
            let (_, after) = line.split_once("(on-demand $")?;
            let (price, _) = after.split_once("/h)")?;
            price.parse::<f64>().ok().filter(|value| value.is_finite())
        });
        let lifetime = dry_run_output.lines().find_map(|line| {
            let (_, after) =
                line.split_once("a new one-shot instance would get a hard lifetime of ")?;
            let (mins, _) = after.split_once(" min")?;
            mins.parse::<u64>().ok()
        });
        let (Some(od), Some(lifetime)) = (od, lifetime) else {
            return false;
        };
        let p = od + 0.018;
        4.0 * p <= 6.00 && lifetime <= 240
    }

    pub(super) fn start_line_ok(line: &str, expected_price: f64) -> bool {
        if !line.contains("START") || !line.contains("c8g.8xlarge") || !line.contains("on-demand") {
            return false;
        }
        line.split_whitespace().any(|token| {
            let candidate = token
                .trim_start_matches("price=")
                .trim_start_matches('$')
                .trim_end_matches("/h")
                .trim_end_matches(',');
            candidate
                .parse::<f64>()
                .is_ok_and(|price| (price - expected_price).abs() < 1e-5)
        })
    }

    pub(super) fn terminated_ok(output: &str) -> bool {
        output == "terminated" || output == "terminated\n"
    }

    pub(super) fn next_action(
        verdict: &QualVerdict,
        arms_run: usize,
        reruns: usize,
        budget_fits: bool,
    ) -> QualAction {
        match verdict {
            QualVerdict::Adopt => QualAction::Adopt,
            QualVerdict::NoGo => QualAction::NoGo,
            QualVerdict::Pending => {
                if arms_run < ARM_ORDER.len() && budget_fits {
                    QualAction::Continue
                } else {
                    QualAction::NeedsRuling("budget")
                }
            }
            QualVerdict::NeedsRuling(reason) => QualAction::NeedsRuling(reason),
            QualVerdict::Invalid { arm, reason } => {
                if *reason == ArmReason::Parity {
                    return QualAction::NoGo;
                }
                if arm.starts_with('B')
                    && matches!(
                        reason,
                        ArmReason::Red
                            | ArmReason::Schedule
                            | ArmReason::Rebuilt
                            | ArmReason::Resource
                    )
                {
                    return QualAction::NoGo;
                }
                if arm == "A1" && *reason == ArmReason::Red {
                    return QualAction::Stop9;
                }
                if reruns >= 1 {
                    if *reason == ArmReason::Red && (arm == "A2" || arm == "A3") {
                        return QualAction::NeedsRuling("control-red");
                    }
                    return QualAction::NeedsRuling("second-invalid");
                }
                if !budget_fits {
                    return QualAction::NeedsRuling("budget");
                }
                QualAction::RerunInPlace(arm.clone())
            }
        }
    }

    pub(super) fn replacement_ok(
        diff_paths: &[&str],
        budget_fits_5: bool,
        check_ids: &[&str],
    ) -> bool {
        let has_approx = diff_paths
            .iter()
            .any(|path| path.starts_with("crates/quarry/src/approx/"));
        let mut wanted = ["clippy", "release-check", "test-lane-mock", "test"].iter();
        let mut next = wanted.next();
        for id in check_ids {
            if next.is_some_and(|want| want == id) {
                next = wanted.next();
            }
        }
        has_approx && budget_fits_5 && next.is_none()
    }

    pub(super) fn events_to_record(events: &str, arm: &str) -> Result<ArmRecord, String> {
        let mut phase_order = Vec::new();
        let mut build_main_start: Option<f64> = None;
        let mut build_main_end: Option<f64> = None;
        let mut build_m8_start: Option<f64> = None;
        let mut build_m8_end: Option<f64> = None;
        let mut clippy: Option<[f64; 2]> = None;
        let mut release: Option<[f64; 2]> = None;
        let mut exec_main: Option<[f64; 2]> = None;
        let mut exec_m8: Option<[f64; 2]> = None;
        for (index, line) in events.lines().enumerate() {
            let t = f64::from(u32::try_from(index).unwrap_or(u32::MAX));
            if line.starts_with("start:nextest run --profile pr") {
                build_main_start = Some(t);
                phase_order.push("build:main".to_owned());
            } else if line.starts_with("start:nextest run") && line.contains("--profile default") {
                build_m8_start = Some(t);
                phase_order.push("build:m8".to_owned());
            } else if line.starts_with("done:main") {
                build_main_end = Some(t);
            } else if line.starts_with("done:m8") {
                build_m8_end = Some(t);
            } else if line.starts_with("run:clippy") && clippy.is_none() {
                clippy = Some([t, t + 0.5]);
                phase_order.push("clippy".to_owned());
            } else if line.starts_with("run:check --release") && release.is_none() {
                release = Some([t, t + 0.5]);
                phase_order.push("release-check".to_owned());
            } else if line.starts_with("run:nextest run --profile pr") {
                if build_main_start.is_none() {
                    build_main_start = Some(t);
                    build_main_end = Some(t);
                    phase_order.push("build:main".to_owned());
                }
                exec_main = Some([t, t + 0.5]);
                phase_order.push("exec:main".to_owned());
            } else if line.starts_with("run:nextest run") && line.contains("--profile default") {
                if build_m8_start.is_none() {
                    build_m8_start = Some(t);
                    build_m8_end = Some(t);
                    phase_order.push("build:m8".to_owned());
                }
                exec_m8 = Some([t, t + 0.5]);
                phase_order.push("exec:m8".to_owned());
            }
        }
        let mut phases = BTreeMap::new();
        phases.insert("clippy".to_owned(), clippy.ok_or("missing clippy event")?);
        phases.insert(
            "release-check".to_owned(),
            release.ok_or("missing release-check event")?,
        );
        phases.insert(
            "build:main".to_owned(),
            [
                build_main_start.ok_or("missing build:main start")?,
                build_main_end.ok_or("missing build:main end")?,
            ],
        );
        phases.insert(
            "build:m8".to_owned(),
            [
                build_m8_start.ok_or("missing build:m8 start")?,
                build_m8_end.ok_or("missing build:m8 end")?,
            ],
        );
        phases.insert(
            "exec:main".to_owned(),
            exec_main.ok_or("missing exec:main event")?,
        );
        phases.insert(
            "exec:m8".to_owned(),
            exec_m8.ok_or("missing exec:m8 event")?,
        );
        Ok(ArmRecord {
            arm: arm.to_owned(),
            launcher_sha: "cand".to_owned(),
            fixture_sha: "fix".to_owned(),
            base_sha: "base".to_owned(),
            host_id: "i-1".to_owned(),
            toolchain: "1.99.0".to_owned(),
            cache_digest: "cache".to_owned(),
            warm_max: 0,
            target_empty_at_start: true,
            started_at_unix: 1_000.0,
            finished_at_unix: 2_000.0,
            wall_s: 1_000.0,
            junit_mtime_unix: 1_990.0,
            phase_order,
            phases,
            rebuilt_units_after_handoff: 0,
            lock_wait_lines: 0,
            suites: BTreeMap::new(),
            m8_filtered_gate_test: M8GateTiming {
                time_s: 120.0,
                attempts: 1,
            },
            oom_events: 0,
            min_available_mem_gib: 24.0,
            min_free_disk_gib: 70.0,
            peak_load: 10.0,
            peak_rss_gib: 5.0,
        })
    }
}

fn qual_samples_tsv(wall_s: f64, mem: f64, disk: f64, oom: u64) -> String {
    use std::fmt::Write as _;

    let mut tsv = String::from("sec\tmem_gib\tdisk_gib\toom\tload\trss_gib\n");
    let mut t = 0.0_f64;
    while t < wall_s {
        let row_oom = if t > 0.0 { oom } else { 0 };
        let _written = writeln!(tsv, "{t:.3}\t{mem:.2}\t{disk:.2}\t{row_oom}\t18.00\t6.20");
        t += 5.0;
    }
    let _written = writeln!(tsv, "{wall_s:.3}\t{mem:.2}\t{disk:.2}\t{oom}\t18.00\t6.20");
    tsv
}

fn arm_rec_mut(arms: &mut [qual_5526::ArmInput], index: usize) -> &mut qual_5526::ArmRecord {
    let Some(arm) = arms.get_mut(index) else {
        panic!("missing arm at index {index}");
    };
    let Some(rec) = arm.record.as_mut() else {
        panic!("missing record at index {index}");
    };
    rec
}

fn arm_suite_mut<'a>(
    arms: &'a mut [qual_5526::ArmInput],
    index: usize,
    name: &str,
) -> &'a mut qual_5526::SuiteRecord {
    let Some(suite) = arm_rec_mut(arms, index).suites.get_mut(name) else {
        panic!("missing suite {name} at index {index}");
    };
    suite
}

fn write_qual_arm_files(
    dir: &std::path::Path,
    name: &str,
    role: qual_5526::ArmRole,
    wall_s: f64,
    started_at: f64,
) -> Result<(), String> {
    let launcher_sha = match role {
        qual_5526::ArmRole::Stock => "stock-sha-111",
        qual_5526::ArmRole::Candidate => "cand-sha-222",
    };
    let gate_log_name = format!("{name}.log");
    let junit_name = format!("{name}.junit.xml");
    let samples_name = format!("{name}.samples.tsv");
    let gate_log = "Blocking waiting for file lock on package cache\n\
        Blocking waiting for file lock on artifact directory\n\
        step clippy: ok (150.0s)\n\
        step release-check: ok (120.0s)\n\
        step build-test-dev-node: ok (20.0s)\n\
        step test-lane-mock: ok (420.0s)\n\
        step test: ok (540.0s)\n\
        check-result: ok=5 failed=0 not_run=0 held=0\n";
    put(&dir.join(&gate_log_name), gate_log).map_err(|e| e.to_string())?;
    let junit = format!(
        "<testsuites id=\"{name}\"><testsuite>\
         <testcase name=\"t1\" classname=\"quarry\" time=\"0.1\"/>\
         <testcase name=\"t2\" classname=\"ember\" time=\"0.2\"/>\
         </testsuite></testsuites>\n"
    );
    put(&dir.join(&junit_name), &junit).map_err(|e| e.to_string())?;
    let samples = qual_samples_tsv(wall_s, 24.5, 72.0, 0);
    put(&dir.join(&samples_name), &samples).map_err(|e| e.to_string())?;
    put(&dir.join(format!("{name}.exit")), "0\n").map_err(|e| e.to_string())?;
    let (phase_order, phases) = match role {
        qual_5526::ArmRole::Stock => (
            serde_json::json!([
                "clippy",
                "release-check",
                "build:main",
                "build:m8",
                "exec:m8",
                "exec:main"
            ]),
            serde_json::json!({
                "clippy": [0.0, 150.0],
                "release-check": [150.0, 270.0],
                "build:main": [300.0, 660.0],
                "build:m8": [300.0, 560.0],
                "exec:m8": [560.0, 720.0],
                "exec:main": [660.0, 840.0]
            }),
        ),
        qual_5526::ArmRole::Candidate => (
            serde_json::json!([
                "build:main",
                "build:m8",
                "clippy",
                "release-check",
                "exec:m8",
                "exec:main"
            ]),
            serde_json::json!({
                "build:main": [0.0, 360.0],
                "build:m8": [0.0, 260.0],
                "clippy": [1.0, 151.0],
                "release-check": [151.0, 271.0],
                "exec:m8": [300.0, 460.0],
                "exec:main": [360.0, 540.0]
            }),
        ),
    };
    let finished_at = started_at + wall_s;
    let record = serde_json::json!({
        "arm": name,
        "launcher_sha": launcher_sha,
        "fixture_sha": "bc2de54c9977a15375e475e96939303487e3dee9",
        "base_sha": "c8d38c2e7a2fce18c2bc64c043d3b95018276e89",
        "host_id": "i-0123456789abcdef0",
        "toolchain": "1.99.0",
        "cache_digest": "sha256:fixed",
        "warm_max": 0,
        "target_empty_at_start": true,
        "started_at_unix": started_at,
        "finished_at_unix": finished_at,
        "wall_s": wall_s,
        "gate_log": gate_log_name,
        "junit": junit_name,
        "junit_mtime_unix": finished_at - 10.0,
        "samples": samples_name,
        "phase_order": phase_order,
        "phases": phases,
        "rebuilt_units_after_handoff": 0,
        "lock_wait_lines": 2,
        "suites": {
            "test": {
                "binaries": ["ember::it", "quarry::it"],
                "selected": ["t1", "t2"],
                "skipped": [],
                "retries": 0,
                "outcomes": {"testcases": 2, "failures": 0, "reruns": 0}
            },
            "test-lane-mock": {
                "binaries": ["ember::it"],
                "selected": ["m8_stub"],
                "skipped": [],
                "retries": 0,
                "outcomes": {"testcases": 1, "failures": 0, "reruns": 0}
            }
        },
        "m8_filtered_gate_test": {"time_s": 162.5, "attempts": 1},
        "oom_events": 0,
        "min_available_mem_gib": 24.5,
        "min_free_disk_gib": 72.0,
        "peak_load": 18.0,
        "peak_rss_gib": 6.2
    });
    put(&dir.join(format!("{name}.json")), &format!("{record}\n")).map_err(|e| e.to_string())
}

fn build_qual_dir(name: &str, walls: [f64; 5]) -> Result<(Scratch, f64), String> {
    let scratch = Scratch::new(name)?;
    let launched = 1_765_584_000.0_f64;
    let manifest = serde_json::json!({
        "stock_sha": "stock-sha-111",
        "candidate_sha": "cand-sha-222",
        "fixture_sha": "bc2de54c9977a15375e475e96939303487e3dee9",
        "base_sha": "c8d38c2e7a2fce18c2bc64c043d3b95018276e89",
        "host_id": "i-0123456789abcdef0",
        "instance_type": "c8g.8xlarge",
        "zone": "us-east-1a",
        "kernel": "6.8.0",
        "toolchain": "1.99.0",
        "cache_digest": "sha256:fixed",
        "launched_at_unix": launched,
        "usd_per_hour": 1.29416,
        "probe_before": {"ok": true},
        "probe_after": {"ok": true}
    });
    put(&scratch.0.join("run.json"), &format!("{manifest}\n")).map_err(|e| e.to_string())?;
    let mut cursor = launched + 300.0;
    for ((arm_name, role), wall) in qual_5526::ARM_ORDER.into_iter().zip(walls) {
        write_qual_arm_files(&scratch.0, arm_name, role, wall, cursor)?;
        cursor += wall + 60.0;
    }
    put(
        &scratch.0.join("units-A1.txt"),
        "[main]\nstore-1\nsearcher-1\nlint-only-1\n[lane-mock]\nstore-1\nm8-1\n",
    )
    .map_err(|e| e.to_string())?;
    put(
        &scratch.0.join("units-B1.txt"),
        "[main]\nstore-1\nsearcher-1\n[lane-mock]\nstore-1\nm8-1\n",
    )
    .map_err(|e| e.to_string())?;
    Ok((scratch, cursor + 30.0))
}

fn check_qual_disk_mutations(
    manifest: &qual_5526::QualManifest,
    now: f64,
    walls: [f64; 5],
) -> Result<(), String> {
    use qual_5526::{ArmReason, QualLimits, QualVerdict, decide, load_present_arms};

    // Nonzero exit with JUnit, record and suites deleted must report red, not incomplete.
    let (scratch, _) = build_qual_dir("qual-mut-red-exit", walls)?;
    put(&scratch.0.join("A1.exit"), "1\n").map_err(|e| e.to_string())?;
    std::fs::remove_file(scratch.0.join("A1.json")).map_err(|e| e.to_string())?;
    std::fs::remove_file(scratch.0.join("A1.junit.xml")).map_err(|e| e.to_string())?;
    std::fs::remove_file(scratch.0.join("A1.samples.tsv")).map_err(|e| e.to_string())?;
    let arms = load_present_arms(&scratch.0);
    assert_eq!(
        decide(manifest, &arms, &QualLimits::DEFAULT, now),
        QualVerdict::Invalid {
            arm: "A1".to_owned(),
            reason: ArmReason::Red,
        }
    );

    // Log with failed=1 gives red.
    let (scratch, _) = build_qual_dir("qual-mut-red-log", walls)?;
    let log_path = scratch.0.join("B1.log");
    let bad_log = std::fs::read_to_string(&log_path)
        .map_err(|e| e.to_string())?
        .replace("failed=0", "failed=1");
    put(&log_path, &bad_log).map_err(|e| e.to_string())?;
    let arms = load_present_arms(&scratch.0);
    assert_eq!(
        decide(manifest, &arms, &QualLimits::DEFAULT, now),
        QualVerdict::Invalid {
            arm: "B1".to_owned(),
            reason: ArmReason::Red,
        }
    );

    // Each missing file or missing check-result line gives incomplete.
    for missing in [
        "A1.exit",
        "A1.json",
        "A1.log",
        "A1.junit.xml",
        "A1.samples.tsv",
    ] {
        let (scratch, _) = build_qual_dir("qual-mut-missing-file", walls)?;
        std::fs::remove_file(scratch.0.join(missing)).map_err(|e| e.to_string())?;
        let arms = load_present_arms(&scratch.0);
        assert_eq!(
            decide(manifest, &arms, &QualLimits::DEFAULT, now),
            QualVerdict::Invalid {
                arm: "A1".to_owned(),
                reason: ArmReason::Incomplete,
            },
            "missing {missing}"
        );
    }
    let (scratch, _) = build_qual_dir("qual-mut-no-result", walls)?;
    put(&scratch.0.join("A1.log"), "step clippy: ok (150.0s)\n").map_err(|e| e.to_string())?;
    let arms = load_present_arms(&scratch.0);
    assert_eq!(
        decide(manifest, &arms, &QualLimits::DEFAULT, now),
        QualVerdict::Invalid {
            arm: "A1".to_owned(),
            reason: ArmReason::Incomplete,
        }
    );

    // Every named field missing or null in <arm>.json gives incomplete.
    let (scratch, _) = build_qual_dir("qual-mut-fields", walls)?;
    let orig_text =
        std::fs::read_to_string(scratch.0.join("A1.json")).map_err(|e| e.to_string())?;
    for field in qual_5526::REQUIRED_ARM_FIELDS {
        let mut parsed: serde_json::Value =
            serde_json::from_str(&orig_text).map_err(|e| e.to_string())?;
        parsed.as_object_mut().ok_or("json obj")?.remove(field);
        put(&scratch.0.join("A1.json"), &format!("{parsed}\n")).map_err(|e| e.to_string())?;
        let arms = load_present_arms(&scratch.0);
        assert_eq!(
            decide(manifest, &arms, &QualLimits::DEFAULT, now),
            QualVerdict::Invalid {
                arm: "A1".to_owned(),
                reason: ArmReason::Incomplete,
            },
            "missing field {field}"
        );
    }
    for required_phase in qual_5526::REQUIRED_PHASES {
        let mut parsed: serde_json::Value =
            serde_json::from_str(&orig_text).map_err(|e| e.to_string())?;
        parsed
            .get_mut("phases")
            .and_then(serde_json::Value::as_object_mut)
            .ok_or("phases obj")?
            .remove(required_phase);
        put(&scratch.0.join("A1.json"), &format!("{parsed}\n")).map_err(|e| e.to_string())?;
        let arms = load_present_arms(&scratch.0);
        assert_eq!(
            decide(manifest, &arms, &QualLimits::DEFAULT, now),
            QualVerdict::Invalid {
                arm: "A1".to_owned(),
                reason: ArmReason::Incomplete,
            },
            "missing phase {required_phase}"
        );
    }
    for required_suite in ["test", "test-lane-mock"] {
        let mut parsed: serde_json::Value =
            serde_json::from_str(&orig_text).map_err(|e| e.to_string())?;
        parsed
            .get_mut("suites")
            .and_then(serde_json::Value::as_object_mut)
            .ok_or("suites obj")?
            .remove(required_suite);
        put(&scratch.0.join("A1.json"), &format!("{parsed}\n")).map_err(|e| e.to_string())?;
        let arms = load_present_arms(&scratch.0);
        assert_eq!(
            decide(manifest, &arms, &QualLimits::DEFAULT, now),
            QualVerdict::Invalid {
                arm: "A1".to_owned(),
                reason: ArmReason::Incomplete,
            },
            "missing suite {required_suite}"
        );
    }
    Ok(())
}

fn check_qual_arm_mutations(
    manifest: &qual_5526::QualManifest,
    base_arms: &[qual_5526::ArmInput],
    now: f64,
) {
    use qual_5526::{ArmReason, QualLimits, QualVerdict, decide};

    let expect_invalid = |arms: &[qual_5526::ArmInput], arm: &str, reason: ArmReason| {
        assert_eq!(
            decide(manifest, arms, &QualLimits::DEFAULT, now),
            QualVerdict::Invalid {
                arm: arm.to_owned(),
                reason,
            }
        );
    };

    // Stale: swapped launcher_sha, old finished_at_unix, junit_mtime outside arm, duplicate JUnit.
    assert!(base_arms.len() >= 5);
    let mut arms = base_arms.to_vec();
    arm_rec_mut(&mut arms, 0).launcher_sha = manifest.candidate_sha.clone();
    expect_invalid(&arms, "A1", ArmReason::Stale);

    let mut arms = base_arms.to_vec();
    arm_rec_mut(&mut arms, 0).finished_at_unix = now - 14_401.0;
    expect_invalid(&arms, "A1", ArmReason::Stale);

    let mut arms = base_arms.to_vec();
    let started = arm_rec_mut(&mut arms, 0).started_at_unix;
    arm_rec_mut(&mut arms, 0).junit_mtime_unix = started - 1.0;
    expect_invalid(&arms, "A1", ArmReason::Stale);

    let mut arms = base_arms.to_vec();
    arms[1].raw_junit = arms[0].raw_junit.clone();
    expect_invalid(&arms, "B1", ArmReason::Stale);

    // Setup: warm_max=1, target_empty_at_start=false, different cache_digest.
    let mut arms = base_arms.to_vec();
    arm_rec_mut(&mut arms, 0).warm_max = 1;
    expect_invalid(&arms, "A1", ArmReason::Setup);

    let mut arms = base_arms.to_vec();
    arm_rec_mut(&mut arms, 0).target_empty_at_start = false;
    expect_invalid(&arms, "A1", ArmReason::Setup);

    let mut arms = base_arms.to_vec();
    arm_rec_mut(&mut arms, 0).cache_digest = "sha256:other".to_owned();
    expect_invalid(&arms, "A1", ArmReason::Setup);

    // Timing: wall_s 599, 3601, NaN, 6s off stamps, phase past wall_s.
    for bad_wall in [599.0, 3_601.0, f64::NAN] {
        let mut arms = base_arms.to_vec();
        let rec = arm_rec_mut(&mut arms, 0);
        rec.wall_s = bad_wall;
        if bad_wall.is_finite() {
            rec.finished_at_unix = rec.started_at_unix + bad_wall;
            rec.junit_mtime_unix = rec.finished_at_unix - 1.0;
        }
        expect_invalid(&arms, "A1", ArmReason::Timing);
    }
    let mut arms = base_arms.to_vec();
    arm_rec_mut(&mut arms, 0).wall_s += 6.0;
    expect_invalid(&arms, "A1", ArmReason::Timing);

    let mut arms = base_arms.to_vec();
    let rec = arm_rec_mut(&mut arms, 0);
    rec.phases
        .insert("exec:main".to_owned(), [660.0, rec.wall_s + 1.0]);
    expect_invalid(&arms, "A1", ArmReason::Timing);

    // Measure: step seconds mismatch (6s), JUnit mismatch, sample min, 6s gap, lock waits.
    let mut arms = base_arms.to_vec();
    let bad_step_log = arms[0]
        .raw_gate_log
        .as_deref()
        .unwrap_or("")
        .replace("step test: ok (540.0s)", "step test: ok (546.0s)");
    arms[0].raw_gate_log = Some(bad_step_log);
    expect_invalid(&arms, "A1", ArmReason::Measure);

    let mut arms = base_arms.to_vec();
    arm_suite_mut(&mut arms, 0, "test").outcomes.testcases = 9;
    expect_invalid(&arms, "A1", ArmReason::Measure);

    let mut arms = base_arms.to_vec();
    arm_rec_mut(&mut arms, 0).min_available_mem_gib = 20.0;
    expect_invalid(&arms, "A1", ArmReason::Measure);

    let mut arms = base_arms.to_vec();
    let wall = arm_rec_mut(&mut arms, 0).wall_s;
    arms[0].raw_samples = Some(format!(
        "sec\tmem_gib\tdisk_gib\toom\tload\trss_gib\n\
         0.000\t24.50\t72.00\t0\t18.00\t6.20\n\
         6.000\t24.50\t72.00\t0\t18.00\t6.20\n\
         {wall:.3}\t24.50\t72.00\t0\t18.00\t6.20\n"
    ));
    expect_invalid(&arms, "A1", ArmReason::Measure);

    let mut arms = base_arms.to_vec();
    arm_rec_mut(&mut arms, 0).lock_wait_lines = 99;
    expect_invalid(&arms, "A1", ArmReason::Measure);

    // Schedule: B build after clippy, zero overlap, exec before build end; A before release end.
    let mut arms = base_arms.to_vec();
    arm_rec_mut(&mut arms, 1).phase_order = vec![
        "clippy".to_owned(),
        "build:main".to_owned(),
        "build:m8".to_owned(),
        "release-check".to_owned(),
        "exec:m8".to_owned(),
        "exec:main".to_owned(),
    ];
    expect_invalid(&arms, "B1", ArmReason::Schedule);

    let mut arms = base_arms.to_vec();
    let rec = arm_rec_mut(&mut arms, 1);
    rec.phases.insert("clippy".to_owned(), [400.0, 550.0]);
    rec.phases
        .insert("release-check".to_owned(), [550.0, 670.0]);
    expect_invalid(&arms, "B1", ArmReason::Schedule);

    let mut arms = base_arms.to_vec();
    arm_rec_mut(&mut arms, 1)
        .phases
        .insert("exec:main".to_owned(), [350.0, 530.0]);
    expect_invalid(&arms, "B1", ArmReason::Schedule);

    let mut arms = base_arms.to_vec();
    arm_rec_mut(&mut arms, 0)
        .phases
        .insert("build:main".to_owned(), [200.0, 560.0]);
    expect_invalid(&arms, "A1", ArmReason::Schedule);

    // Rebuilt on B.
    let mut arms = base_arms.to_vec();
    arm_rec_mut(&mut arms, 1).rebuilt_units_after_handoff = 1;
    expect_invalid(&arms, "B1", ArmReason::Rebuilt);

    // Resource: 1 OOM, 7.99 GiB mem, 49.99 GiB disk (with matching samples).
    for (oom, mem, disk) in [(1_u64, 24.5, 72.0), (0, 7.99, 72.0), (0, 24.5, 49.99)] {
        let mut arms = base_arms.to_vec();
        let rec = arm_rec_mut(&mut arms, 1);
        rec.oom_events = oom;
        rec.min_available_mem_gib = mem;
        rec.min_free_disk_gib = disk;
        let wall = rec.wall_s;
        arms[1].raw_samples = Some(qual_samples_tsv(wall, mem, disk, oom));
        expect_invalid(&arms, "B1", ArmReason::Resource);
    }

    // Parity: differing check outcome or suite identity.
    let mut arms = base_arms.to_vec();
    let bad_outcome_log = arms[1].raw_gate_log.as_deref().unwrap_or("").replace(
        "step build-test-dev-node: ok (20.0s)",
        "step build-test-dev-node: warn (slow)",
    );
    arms[1].raw_gate_log = Some(bad_outcome_log);
    expect_invalid(&arms, "B1", ArmReason::Parity);

    let mut arms = base_arms.to_vec();
    arm_suite_mut(&mut arms, 1, "test")
        .selected
        .push("extra".to_owned());
    expect_invalid(&arms, "B1", ArmReason::Parity);

    // Retry-count-only difference gives needs-ruling(retry-parity).
    let mut arms = base_arms.to_vec();
    arm_suite_mut(&mut arms, 1, "test").retries = 1;
    assert_eq!(
        decide(manifest, &arms, &QualLimits::DEFAULT, now),
        QualVerdict::NeedsRuling("retry-parity")
    );

    // M8 deadline: time_s = 180.0 or extra B attempt gives needs-ruling(m8-deadline).
    let mut arms = base_arms.to_vec();
    arm_rec_mut(&mut arms, 1).m8_filtered_gate_test.time_s = 180.0;
    assert_eq!(
        decide(manifest, &arms, &QualLimits::DEFAULT, now),
        QualVerdict::NeedsRuling("m8-deadline")
    );

    let mut arms = base_arms.to_vec();
    arm_rec_mut(&mut arms, 1).m8_filtered_gate_test.attempts = 2;
    assert_eq!(
        decide(manifest, &arms, &QualLimits::DEFAULT, now),
        QualVerdict::NeedsRuling("m8-deadline")
    );
}

fn check_qual_order_budget_and_stops(
    manifest: &qual_5526::QualManifest,
    base_arms: &[qual_5526::ArmInput],
    now: f64,
) {
    use qual_5526::{
        ArmReason, ArmRole, QualAction, QualLimits, QualVerdict, check_schedule, decide, fits,
        launch_fits, next_action, qualify_arm, replacement_ok, start_line_ok, terminated_ok,
    };

    // (c) Order and boundaries.
    assert!(base_arms.len() >= 5);
    let stock_arm = &base_arms[0];
    assert_eq!(
        qualify_arm(
            manifest,
            stock_arm,
            ArmRole::Stock,
            &QualLimits::DEFAULT,
            now,
            &[]
        ),
        None
    );
    let Some(stock_rec) = stock_arm.record.as_ref() else {
        panic!("missing stock record");
    };
    assert_eq!(
        check_schedule(stock_rec, ArmRole::Candidate),
        Some(ArmReason::Schedule)
    );
    for count in 1..=4 {
        assert_eq!(
            decide(manifest, &base_arms[..count], &QualLimits::DEFAULT, now),
            QualVerdict::Pending
        );
    }
    let set_b1_wall = |wall_s: f64| {
        let mut arms = base_arms.to_vec();
        let rec = arm_rec_mut(&mut arms, 1);
        rec.wall_s = wall_s;
        rec.finished_at_unix = rec.started_at_unix + wall_s;
        rec.junit_mtime_unix = rec.finished_at_unix - 10.0;
        arms[1].raw_samples = Some(qual_samples_tsv(wall_s, 24.5, 72.0, 0));
        arms
    };
    let Some(a2_rec) = base_arms[2].record.as_ref() else {
        panic!("missing A2 record");
    };
    let min_b1 = stock_rec.wall_s.min(a2_rec.wall_s);
    assert_eq!(
        decide(manifest, &set_b1_wall(min_b1), &QualLimits::DEFAULT, now),
        QualVerdict::NoGo
    );
    assert_eq!(
        decide(
            manifest,
            &set_b1_wall(min_b1 - 0.001),
            &QualLimits::DEFAULT,
            now
        ),
        QualVerdict::Adopt
    );
    // Beats A1 (1585.444) but not A2 (1509.085) -> no-go.
    assert_eq!(
        decide(manifest, &set_b1_wall(1_550.0), &QualLimits::DEFAULT, now),
        QualVerdict::NoGo
    );

    // (d) Budget fits.
    let mut b_manifest = manifest.clone();
    b_manifest.usd_per_hour = 1.29416;
    assert!(fits(
        &b_manifest,
        4,
        1_585.0,
        b_manifest.launched_at_unix + 60.0 * 60.0
    ));
    assert!(!fits(
        &b_manifest,
        3,
        1_585.0,
        b_manifest.launched_at_unix + 150.0 * 60.0
    ));
    b_manifest.usd_per_hour = 2.00;
    assert!(!fits(
        &b_manifest,
        1,
        1_585.0,
        b_manifest.launched_at_unix + 150.0 * 60.0
    ));

    // (f) Stop 8 predicates.
    let good_quote = "would launch c8g.8xlarge us-east-1a (on-demand $1.27616/h)\n\
        a new one-shot instance would get a hard lifetime of 230 min\n";
    assert!(launch_fits(good_quote));
    assert!(!launch_fits(
        "would launch c8g.8xlarge us-east-1a (on-demand $1.49000/h)\n\
         a new one-shot instance would get a hard lifetime of 230 min\n"
    ));
    assert!(!launch_fits(
        "would launch c8g.8xlarge us-east-1a (on-demand $1.27616/h)\n\
         a new one-shot instance would get a hard lifetime of 241 min\n"
    ));
    assert!(!launch_fits(
        "a new one-shot instance would get a hard lifetime of 230 min\n"
    ));
    assert!(start_line_ok(
        "START i-123 c8g.8xlarge on-demand price=1.29416",
        1.29416
    ));
    assert!(!start_line_ok(
        "START i-123 c8g.8xlarge spot price=1.29416",
        1.29416
    ));
    assert!(!start_line_ok(
        "START i-123 c8g.4xlarge on-demand price=1.29416",
        1.29416
    ));
    assert!(!start_line_ok(
        "START i-123 c8g.8xlarge on-demand price=1.40000",
        1.29416
    ));
    assert!(terminated_ok("terminated"));
    assert!(terminated_ok("terminated\n"));
    assert!(!terminated_ok("shutting-down"));
    assert!(!terminated_ok("running"));
    assert!(!terminated_ok(""));
    assert!(!terminated_ok("terminated extra"));

    // (g) Stop 6 and 9 routing.
    assert_eq!(
        next_action(
            &QualVerdict::Invalid {
                arm: "A1".to_owned(),
                reason: ArmReason::Red,
            },
            1,
            0,
            true
        ),
        QualAction::Stop9
    );
    for reason in [
        ArmReason::Incomplete,
        ArmReason::Stale,
        ArmReason::Setup,
        ArmReason::Timing,
        ArmReason::Measure,
    ] {
        for arm in ["A1", "B1"] {
            assert_eq!(
                next_action(
                    &QualVerdict::Invalid {
                        arm: arm.to_owned(),
                        reason,
                    },
                    1,
                    0,
                    true
                ),
                QualAction::RerunInPlace(arm.to_owned())
            );
            assert_eq!(
                next_action(
                    &QualVerdict::Invalid {
                        arm: arm.to_owned(),
                        reason,
                    },
                    1,
                    1,
                    true
                ),
                QualAction::NeedsRuling("second-invalid")
            );
        }
    }
    for reason in [ArmReason::Schedule, ArmReason::Resource] {
        assert_eq!(
            next_action(
                &QualVerdict::Invalid {
                    arm: "A2".to_owned(),
                    reason,
                },
                3,
                0,
                true
            ),
            QualAction::RerunInPlace("A2".to_owned())
        );
    }
    assert_eq!(
        next_action(
            &QualVerdict::Invalid {
                arm: "A2".to_owned(),
                reason: ArmReason::Red,
            },
            3,
            0,
            true
        ),
        QualAction::RerunInPlace("A2".to_owned())
    );
    assert_eq!(
        next_action(
            &QualVerdict::Invalid {
                arm: "A3".to_owned(),
                reason: ArmReason::Red,
            },
            5,
            1,
            true
        ),
        QualAction::NeedsRuling("control-red")
    );
    for reason in [
        ArmReason::Red,
        ArmReason::Schedule,
        ArmReason::Rebuilt,
        ArmReason::Resource,
        ArmReason::Parity,
    ] {
        assert_eq!(
            next_action(
                &QualVerdict::Invalid {
                    arm: "B1".to_owned(),
                    reason,
                },
                2,
                0,
                true
            ),
            QualAction::NoGo
        );
    }
    assert_eq!(
        next_action(
            &QualVerdict::Invalid {
                arm: "A2".to_owned(),
                reason: ArmReason::Parity,
            },
            5,
            0,
            true
        ),
        QualAction::NoGo
    );

    let full_checks = [
        "fmt",
        "clippy",
        "release-check",
        "build-test-dev-node",
        "test-lane-mock",
        "test",
    ];
    assert!(replacement_ok(
        &["crates/quarry/src/approx/filtered.rs"],
        true,
        &full_checks
    ));
    assert!(!replacement_ok(
        &["crates/sprout/src/lib.rs"],
        true,
        &full_checks
    ));
    assert!(!replacement_ok(
        &["crates/quarry/src/approx/filtered.rs"],
        false,
        &full_checks
    ));
    assert!(!replacement_ok(
        &["crates/quarry/src/approx/filtered.rs"],
        true,
        &["clippy", "release-check", "test"]
    ));
}

#[test]
fn early_test_build_qualification_rejects_invalid_samples() -> Result<(), String> {
    use qual_5526::{
        ArmReason, ArmRole, QualLimits, QualVerdict, check_schedule, decide, events_to_record,
        load_manifest, load_present_arms, report_lines,
    };

    // (a) Valid five-arm directory with Dec 11-shaped numbers gives adopt and historical line.
    let walls = [1_585.444, 1_370.482_5, 1_509.085, 1_332.302, 1_585.444];
    let (scratch, now) = build_qual_dir("qual-valid", walls)?;
    let manifest = load_manifest(&scratch.0)?;
    let arms = load_present_arms(&scratch.0);
    let verdict = decide(&manifest, &arms, &QualLimits::DEFAULT, now);
    assert_eq!(verdict, QualVerdict::Adopt);
    let report = report_lines(&scratch.0, &manifest, &arms, &verdict, now);
    assert!(
        report.iter().any(
            |line| line.starts_with("qualification: historical bracket=1 ")
                && line.contains("ten_pct=met three_x=missed")
        ),
        "{report:?}"
    );
    assert!(
        report
            .iter()
            .any(|line| line.starts_with("qualification: units ")
                && line.contains("m8_equal=yes main_b_subset_of_a=yes")),
        "{report:?}"
    );

    // (b) One mutation per reason.
    check_qual_disk_mutations(&manifest, now, walls)?;
    check_qual_arm_mutations(&manifest, &arms, now);

    // (c), (d), (f), (g).
    check_qual_order_budget_and_stops(&manifest, &arms, now);

    // (e) Each line advances the logical clock. Peer order is independent.
    let main = "start:nextest run --profile pr --no-run";
    let m8 = "start:nextest run --profile default --no-run";
    let lint = "run:clippy\nrun:check --release";
    let exec = "run:nextest run --profile pr\nrun:nextest run --profile default";
    let stock = events_to_record(&format!("{lint}\n{exec}"), "A1")?;
    assert_eq!(check_schedule(&stock, ArmRole::Stock), None);
    assert_eq!(
        check_schedule(&stock, ArmRole::Candidate),
        Some(ArmReason::Schedule)
    );
    for (first, second) in [(main, m8), (m8, main)] {
        for completions in ["done:main\ndone:m8", "done:m8\ndone:main"] {
            let events = format!("{first}\n{second}\n{lint}\n{completions}\n{exec}");
            let candidate = events_to_record(&events, "B1")?;
            assert_eq!(
                check_schedule(&candidate, ArmRole::Candidate),
                None,
                "{events}"
            );
            assert_eq!(
                check_schedule(&candidate, ArmRole::Stock),
                Some(ArmReason::Schedule),
                "{events}"
            );
        }
    }
    for events in [
        format!("{main}\nrun:clippy\n{m8}\nrun:check --release\ndone:main\ndone:m8\n{exec}"),
        format!("{main}\n{m8}\ndone:m8\n{lint}\ndone:main\n{exec}"),
        format!("{main}\n{m8}\n{lint}\ndone:main\n{exec}\ndone:m8"),
    ] {
        let candidate = events_to_record(&events, "B1")?;
        assert_eq!(
            check_schedule(&candidate, ArmRole::Candidate),
            Some(ArmReason::Schedule),
            "{events}"
        );
    }
    let mut touching = events_to_record(
        &format!("{main}\n{m8}\n{lint}\ndone:main\ndone:m8\n{exec}"),
        "B1",
    )?;
    let clippy_start = touching.phases["clippy"][0];
    touching
        .phases
        .get_mut("build:m8")
        .ok_or("missing M8 interval")?[1] = clippy_start;
    assert_eq!(
        check_schedule(&touching, ArmRole::Candidate),
        Some(ArmReason::Schedule)
    );
    Ok(())
}

#[test]
#[ignore = "measurement: set XTASK_QUAL_5526_DIR and XTASK_QUAL_5526_ARMS"]
fn cold_train_gate_aba() -> Result<(), String> {
    use qual_5526::{
        ARM_ORDER, ArmReason, ArmRole, QualLimits, QualVerdict, check_schedule, decide,
        load_manifest, load_present_arms, report_lines,
    };

    let dir = PathBuf::from(
        std::env::var_os("XTASK_QUAL_5526_DIR").ok_or("XTASK_QUAL_5526_DIR is not set")?,
    );
    let expected_arms: usize = std::env::var("XTASK_QUAL_5526_ARMS")
        .map_err(|e| format!("XTASK_QUAL_5526_ARMS: {e}"))?
        .parse()
        .map_err(|e| format!("XTASK_QUAL_5526_ARMS: {e}"))?;
    let manifest = load_manifest(&dir)?;
    let arms = load_present_arms(&dir);
    assert_eq!(
        arms.len(),
        expected_arms,
        "expected {expected_arms} arm records in {}, found {}",
        dir.display(),
        arms.len()
    );
    let now = std::env::var("XTASK_QUAL_5526_NOW")
        .ok()
        .and_then(|raw| raw.parse::<f64>().ok())
        .unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0.0, |d| d.as_secs_f64())
        });
    let verdict = decide(&manifest, &arms, &QualLimits::DEFAULT, now);
    for line in report_lines(&dir, &manifest, &arms, &verdict, now) {
        println!("{line}");
    }
    for (index, arm) in arms.iter().enumerate() {
        let Some((_, role)) = ARM_ORDER.get(index) else {
            return Err(format!("unexpected arm index {index}"));
        };
        if let Some(rec) = arm.record.as_ref() {
            match role {
                ArmRole::Stock => assert_eq!(
                    check_schedule(rec, ArmRole::Candidate),
                    Some(ArmReason::Schedule),
                    "stock arm {} must not match candidate schedule",
                    arm.name
                ),
                ArmRole::Candidate => assert_eq!(
                    check_schedule(rec, ArmRole::Candidate),
                    None,
                    "candidate arm {} failed candidate schedule check",
                    arm.name
                ),
            }
        }
    }
    if arms.len() < ARM_ORDER.len() {
        assert_eq!(verdict, QualVerdict::Pending);
    } else {
        assert_eq!(verdict, QualVerdict::Adopt);
    }
    Ok(())
}

#[test]
fn a_binary_changed_file_does_not_break_the_lookup() -> Result<(), String> {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("binary-exists");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    std::io::Write::write_all(
        &mut std::fs::File::create(dir.join("full.bin")).map_err(|e| e.to_string())?,
        &[0xff_u8, 0xfe, 0x00, 0x80],
    )
    .map_err(|e| e.to_string())?;
    let mut runner = SystemRunner { root: dir };
    assert!(runner.exists("full.bin")?);
    assert!(!runner.exists("gone.bin")?);
    Ok(())
}

/// #6176 C7: the experiment listing names tracked and untracked `*.rs`, `Cargo.toml` and
/// `Cargo.lock` files under `experiments/`, and skips ignored build output, other files and
/// everything outside `experiments/`.
#[test]
fn experiment_files_lists_sources_and_skips_ignored() -> Result<(), String> {
    let scratch = scratch_store("experiment-files")?;
    let dir = &scratch.0;
    let write = |files: &[(&str, &str)]| -> Result<(), String> {
        for (path, body) in files {
            let path = dir.join(path);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            put(&path, body).map_err(|e| e.to_string())?;
        }
        Ok(())
    };
    write(&[
        (".gitignore", "target/\n"),
        ("experiments/foo/Cargo.toml", "[package]\nname = \"foo\"\n"),
        ("experiments/foo/Cargo.lock", "version = 4\n"),
        ("experiments/foo/README.md", "# foo\n\nStatus: live\n"),
        ("experiments/foo/src/main.rs", "fn main() {}\n"),
    ])?;
    git(dir, &["add", "."])?;
    git(dir, &["commit", "-q", "-m", "experiment"])?;
    write(&[
        ("experiments/foo/src/extra.rs", "pub fn extra() {}\n"),
        ("experiments/bar/Cargo.toml", "[package]\nname = \"bar\"\n"),
        ("experiments/foo/data/table.json", "{}\n"),
        (
            "experiments/foo/target/debug/build/out.rs",
            "// generated\n",
        ),
        ("experiments/foo/target/package/Cargo.toml", "[package]\n"),
        ("crates/sprout/src/lib.rs", "\n"),
    ])?;
    let mut runner = SystemRunner { root: dir.clone() };
    assert_eq!(
        runner.experiment_files()?,
        paths(&[
            "experiments/bar/Cargo.toml",
            "experiments/foo/Cargo.lock",
            "experiments/foo/Cargo.toml",
            "experiments/foo/src/extra.rs",
            "experiments/foo/src/main.rs",
        ])
    );
    Ok(())
}

fn scratch_store(name: &str) -> Result<Scratch, String> {
    let scratch = Scratch::new(name)?;
    let dir = &scratch.0;
    std::fs::create_dir_all(dir.join("crates/sprout/src")).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(dir.join("experiments")).map_err(|e| e.to_string())?;
    put(&dir.join("rust-toolchain.toml"), "[toolchain]\n").map_err(|e| e.to_string())?;
    std::fs::create_dir_all(dir.join(".config")).map_err(|e| e.to_string())?;
    put(&dir.join(".config/tools.toml"), TOOLS).map_err(|e| e.to_string())?;
    put(&dir.join(".config/nightly-toolchain"), NIGHTLY).map_err(|e| e.to_string())?;
    put(
        &dir.join("crates/sprout/Cargo.toml"),
        "[package]\nname = \"sprout\"\n",
    )
    .map_err(|e| e.to_string())?;
    git(dir, &["init", "-q", "-b", "main"])?;
    git(dir, &["add", "."])?;
    git(dir, &["commit", "-q", "-m", "base"])?;
    Ok(scratch)
}

/// The binary-level proof that a step that cannot spawn cargo exits 2. It runs in a one-crate
/// scratch repository with an untracked file in `store`, so the scope is that crate and the
/// steps that do not spawn cargo (the terraform shell tests and the other `--all` checks) are
/// not planned. `--all` here would run them in full before the exit code came back (#1921).
#[test]
fn cargo_spawn_failure_exits_2() -> Result<(), String> {
    let scratch = scratch_store("spawn-failure")?;
    let dir = &scratch.0;
    put(&dir.join("crates/sprout/src/lib.rs"), "").map_err(|e| e.to_string())?;
    let output = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(["check", "pr", "--base", "HEAD"])
        .current_dir(dir)
        .env("CARGO", "/nonexistent/serverd-no-cargo")
        // The run log goes in the target directory, which this repository does not ignore. Under
        // `target/` it would count as a changed file and widen the scope to all.
        .env("CARGO_TARGET_DIR", dir.join(".git/target"))
        .env_remove("TESTSLOT")
        .output()
        .map_err(|e| e.to_string())?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("scope: sprout"), "{output:?}");
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("cannot spawn"),
        "{output:?}"
    );
    Ok(())
}

#[test]
fn cargo_spawn_failure_is_a_setup_error() -> Result<(), String> {
    let mut stub = Stub::new(None, &["crates/sprout/src/lib.rs"]);
    stub.unspawnable = Some("clippy");
    let err = check(&mut stub, &[])
        .err()
        .ok_or("spawn failure was reported as a step result")?;
    assert!(err.contains("cannot spawn"), "{err}");
    Ok(())
}

#[test]
fn testslot_wraps_only_when_set_and_not_already_wrapped() {
    let me = PathBuf::from("/bin/xtask");
    let args = names(&["check", "pr", "--all"]);
    assert_eq!(wrap_command(None, false, &me, &args), None);
    assert_eq!(wrap_command(Some("/bin/slot"), true, &me, &args), None);
    assert_eq!(wrap_command(Some(""), false, &me, &args), None);
    assert_eq!(wrap_command(Some(""), true, &me, &args), None);
    assert_eq!(
        wrap_command(Some("/bin/slot"), false, &me, &args),
        Some(names(&[
            "/bin/slot",
            "--",
            "/bin/xtask",
            "check",
            "pr",
            "--all"
        ]))
    );
}

#[test]
fn testslot_passes_the_child_exit_code_through() -> Result<(), String> {
    let scratch = Scratch::new("slot")?;
    let slot = slot_script(&scratch.0, "[ \"$1\" = \"--\" ] && shift\nexec \"$@\"")?;
    let output = under_slot(&slot, &["check", "pr", "--base", "nosuchrev"])?;
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    // The wrapped child sees XTASK_UNDER_TESTSLOT and runs directly: one slot call, no loop.
    assert_eq!(slot_calls(&scratch.0), 1);
    Ok(())
}

#[test]
fn testslot_exit_code_is_the_slot_exit_code() -> Result<(), String> {
    let scratch = Scratch::new("slot-code")?;
    let slot = slot_script(&scratch.0, "exit 7")?;
    let output = under_slot(&slot, &["check", "pr", "--all"])?;
    assert_eq!(output.status.code(), Some(7), "{output:?}");
    assert_eq!(slot_calls(&scratch.0), 1);
    Ok(())
}

#[test]
fn testslot_wraps_known_arguments_and_not_unknown_flags() -> Result<(), String> {
    for (args, wrapped) in [
        (vec!["check", "pr", "--all"], true),
        (vec!["check", "pr", "--base", "main"], true),
        (vec!["check", "batch", "--base", "main"], true),
        (vec!["check", "batch", "--fuzz"], true),
        (vec!["check", "base-red"], true),
        (vec!["check", "base-red", "--base", "main"], true),
        (vec!["check", "pr", "--bogus"], false),
        (vec!["check", "pr", "--all", "--bogus"], false),
        (vec!["check", "pr", "--train", "--bogus"], false),
    ] {
        let scratch = Scratch::new("slot-args")?;
        let slot = slot_script(&scratch.0, "exit 7")?;
        let output = under_slot(&slot, &args)?;
        let want = if wrapped { Some(7) } else { Some(2) };
        assert_eq!(output.status.code(), want, "{args:?} {output:?}");
        assert_eq!(slot_calls(&scratch.0), usize::from(wrapped), "{args:?}");
        if !wrapped {
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(stderr.contains(xtask::check::USAGE), "{args:?} {stderr}");
        }
    }
    Ok(())
}

#[test]
fn testslot_wraps_every_batch_flag() -> Result<(), String> {
    for non_flag in ["", "--", "-h", "pr", "batch", "<rev>", "--bogus"] {
        assert!(!xtask::check::is_known_flag(non_flag), "{non_flag}");
    }
    let scratch = Scratch::new("slot-fuzz-smoke")?;
    let slot = slot_script(&scratch.0, "exit 7")?;
    let output = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .arg("fuzz-smoke")
        .env("TESTSLOT", &slot)
        .env("PATH", "/nonexistent/serverd-no-tools")
        .env_remove("XTASK_UNDER_TESTSLOT")
        .output()
        .map_err(|e| e.to_string())?;
    assert_eq!(output.status.code(), Some(7), "fuzz-smoke: {output:?}");
    let mut pr_tokens = xtask::check::USAGE.split(['[', ']', ' ']).peekable();
    let mut pr_flags = 0;
    while let Some(flag) = pr_tokens.next() {
        // `--plan-only` starts no step and takes no slot (`plan_only::plan_only_takes_no_test_slot`).
        if !flag.starts_with("--") || flag == xtask::check::plan_only::FLAG {
            continue;
        }
        pr_flags += 1;
        let mut args = vec!["check", "pr", flag];
        if let Some(placeholder) = pr_tokens.peek().copied().filter(|s| s.starts_with('<')) {
            args.push(if placeholder == "<rev>" {
                "main"
            } else {
                "fmt"
            });
        }
        let scratch = Scratch::new("slot-pr")?;
        let slot = slot_script(&scratch.0, "exit 7")?;
        let output = under_slot(&slot, &args)?;
        assert_eq!(output.status.code(), Some(7), "{args:?}: {output:?}");
        assert_eq!(slot_calls(&scratch.0), 1, "{args:?}");
    }
    assert!(pr_flags >= 7, "expected check::USAGE flags, saw {pr_flags}");
    for flag in xtask::check::BATCH_USAGE
        .split(['[', ']', ' '])
        .filter(|s| s.starts_with("--") && *s != xtask::check::plan_only::FLAG)
    {
        let scratch = Scratch::new("slot-batch")?;
        let slot = slot_script(&scratch.0, "exit 7")?;
        let output = under_slot(&slot, &["check", "batch", flag, "--base", "main"])?;
        assert_eq!(output.status.code(), Some(7), "{flag}: {output:?}");
        assert_eq!(slot_calls(&scratch.0), 1, "{flag}");
    }
    Ok(())
}

/// #2711 round 2: the step runner removes the report a `pr` or `heavy` nextest step writes
/// before it runs, so a run that writes none leaves no stale report for `test-budget`.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous test writes its fixture files"
)]
fn a_nextest_step_removes_its_stale_report_before_it_runs() -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = xtask::tempdir::TempDir::new().map_err(|e| e.to_string())?;
    let root = dir.path().to_owned();
    let report = xtask::test_budget::junit_path(&root, xtask::test_budget::PROFILE);
    let parent = report.parent().ok_or("no parent")?.to_owned();
    std::fs::create_dir_all(&parent).map_err(|e| e.to_string())?;
    std::fs::write(&report, r#"<testcase name="a" classname="b" time="1.0"/>"#)
        .map_err(|e| e.to_string())?;
    // `true` stands in for cargo: it exits 0 and writes no report.
    let step = Step {
        name: "test",
        args: names(&["nextest", "run", "--profile", "pr", "-p", "wisp"]),
        target: None,
        rustdocflags: false,
        program: Some("true"),
    };
    let mut out = Vec::new();
    assert_eq!(
        xtask::check::run_step_within(&root, &step, &mut out, None),
        Ok(true)
    );
    assert!(!report.exists(), "the stale report survived the step");
    // A report the runner cannot remove is a setup error naming it, and the step does not run.
    std::fs::write(&report, "stale").map_err(|e| e.to_string())?;
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o555))
        .map_err(|e| e.to_string())?;
    let locked = xtask::check::run_step_within(&root, &step, &mut out, None);
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755))
        .map_err(|e| e.to_string())?;
    let message = locked.unwrap_err();
    assert!(
        message.starts_with(&report.display().to_string()),
        "{message}"
    );
    // A step under another profile leaves the report alone.
    let other = Step {
        args: names(&["nextest", "run", "--profile", "ci"]),
        ..step
    };
    assert_eq!(
        xtask::check::run_step_within(&root, &other, &mut out, None),
        Ok(true)
    );
    assert!(report.exists());
    Ok(())
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous test writes its fixture files"
)]
fn experiment_config_drops_workspace_filters_and_overrides() -> Result<(), String> {
    let dir = xtask::tempdir::TempDir::new().map_err(|e| e.to_string())?;
    let root = dir.path().to_owned();
    std::fs::create_dir_all(root.join(".config")).map_err(|e| e.to_string())?;
    let source = r#"[store]
dir = "target/nextest"
[test-groups]
workspace-only = { max-threads = 1 }
[[profile.default.overrides]]
filter = "binary_id(xtask::it)"
test-group = "workspace-only"
[profile.pr]
default-filter = "not binary_id(xtask::it)"
retries = 2
test-threads = 4
slow-timeout = { period = "60s", terminate-after = 3 }
[[profile.pr.overrides]]
filter = "binary_id(xtask::it)"
slow-timeout = { period = "60s", terminate-after = 6 }
[profile.pr.junit]
path = "junit.xml"
[[profile.pr.overrides]]
filter = "binary_id(hearth::it)"
retries = 0
[profile.inventory]
slow-timeout = { period = "60s", terminate-after = 3 }
"#;
    std::fs::write(root.join(".config/nextest.toml"), source).map_err(|e| e.to_string())?;
    let experiment_report = xtask::test_budget::experiment_junit_path(&root, "foo");
    std::fs::create_dir_all(experiment_report.parent().ok_or("no parent")?)
        .map_err(|e| e.to_string())?;
    std::fs::write(&experiment_report, "stale").map_err(|e| e.to_string())?;
    let workspace_report = xtask::test_budget::junit_path(&root, "pr");
    std::fs::create_dir_all(workspace_report.parent().ok_or("no parent")?)
        .map_err(|e| e.to_string())?;
    std::fs::write(&workspace_report, "workspace").map_err(|e| e.to_string())?;
    let step = Step {
        name: "experiments-test",
        args: names(&[
            "nextest",
            "run",
            "--profile",
            "pr",
            "--manifest-path",
            "experiments/foo/Cargo.toml",
            "--target-dir",
            "target/experiments",
            "--offline",
            "--locked",
            "--config-file",
            "target/xtask/experiments/foo/nextest.toml",
        ]),
        target: Some("foo".to_owned()),
        rustdocflags: false,
        program: Some("true"),
    };
    let mut out = Vec::new();
    assert_eq!(
        xtask::check::run_step_within(&root, &step, &mut out, None),
        Ok(true)
    );
    assert!(
        !experiment_report.exists(),
        "stale experiment report survived"
    );
    assert_eq!(
        std::fs::read_to_string(&workspace_report).map_err(|e| e.to_string())?,
        "workspace"
    );
    let config = std::fs::read_to_string(root.join("target/xtask/experiments/foo/nextest.toml"))
        .map_err(|e| e.to_string())?;
    assert!(config.contains("[store]\ndir = \"../../target/experiments/nextest/foo\""));
    assert_eq!(config.matches("[store]").count(), 1);
    assert_eq!(config.matches("[profile.pr]").count(), 1);
    let table: toml::Table = toml::from_str(&config).map_err(|e| e.to_string())?;
    assert_eq!(table.len(), 2, "{table:?}");
    assert!(!table.contains_key("test-groups"));
    let pr = table["profile"]["pr"]
        .as_table()
        .ok_or("no generated pr table")?;
    assert!(!pr.contains_key("default-filter"));
    assert!(!pr.contains_key("overrides"));
    let workspace: toml::Table = toml::from_str(source).map_err(|e| e.to_string())?;
    let mut expected_pr = workspace["profile"]["pr"]
        .as_table()
        .ok_or("no fixture pr table")?
        .clone();
    expected_pr.remove("default-filter");
    expected_pr.remove("overrides");
    assert_eq!(pr, &expected_pr);
    assert!(table["profile"].get("inventory").is_none());
    assert!(
        table
            .values()
            .all(|section| section.get("default-filter").is_none())
    );
    Ok(())
}

#[test]
fn system_runner_reads_files_and_asks_for_tools() -> Result<(), String> {
    let scratch = Scratch::new("batch-read")?;
    put(&scratch.0.join("a.txt"), "hello\n").map_err(|e| e.to_string())?;
    std::fs::create_dir(scratch.0.join("dir")).map_err(|e| e.to_string())?;
    let mut runner = SystemRunner { root: scratch.0 };
    assert_eq!(runner.read_file("a.txt")?.as_deref(), Some("hello\n"));
    assert_eq!(runner.read_file("missing.txt")?, None);
    assert!(runner.read_file("dir").err().is_some());
    assert!(runner.tool_version("cargo-fmt").is_some());
    assert_eq!(runner.tool_version("cargo-no-such-tool-zz"), None);
    assert!(!runner.has_toolchain("nightly-1999-01-01"));
    assert!(!runner.has_miri("nightly-1999-01-01"));
    Ok(())
}

#[test]
fn system_runner_finds_unsafe_opt_in_in_src_only() -> Result<(), String> {
    let scratch = Scratch::new("batch-unsafe")?;
    let krate = scratch.0.join("crates/a");
    let src = krate.join("src/nested");
    for dir in [src.clone(), krate.join("tests")] {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let io = |e: std::io::Error| e.to_string();
    let inherits = "[package]\nname = \"a\"\n[lints]\nworkspace = true\n";
    put(&krate.join("Cargo.toml"), inherits).map_err(io)?;
    put(&krate.join("src/lib.rs"), "#![forbid(unsafe_code)]\n").map_err(io)?;
    put(&src.join("notes.txt"), ALLOW).map_err(io)?;
    // miri runs --lib, so an opt-in outside src/ does not count.
    put(&krate.join("tests/t.rs"), ALLOW).map_err(io)?;
    let mut runner = SystemRunner {
        root: scratch.0.clone(),
    };
    assert!(!runner.has_unsafe("crates/a")?);
    put(&src.join("raw.rs"), ALLOW).map_err(io)?;
    assert!(runner.has_unsafe("crates/a")?);
    std::fs::remove_file(src.join("raw.rs")).map_err(io)?;
    assert!(!runner.has_unsafe("crates/a")?);
    put(&krate.join("Cargo.toml"), "[package]\nname = \"a\"\n").map_err(io)?;
    assert!(runner.has_unsafe("crates/a")?);
    assert!(!runner.has_unsafe("crates/none")?);
    let bad = scratch.0.join("crates/b/src");
    std::fs::create_dir_all(&bad).map_err(io)?;
    std::io::Write::write_all(
        &mut std::fs::File::create(bad.join("x.rs")).map_err(io)?,
        &[0xff_u8, 0xfe],
    )
    .map_err(io)?;
    assert!(runner.has_unsafe("crates/b").err().is_some());
    Ok(())
}

/// Whether a trimmed source line mentions `unsafe_code` outside a comment, other than a forbid
/// attribute: a forbid is the opposite of an opt-in (a module may forbid it on its own).
fn unsafe_opt_in_line(l: &str) -> bool {
    let forbid = matches!(
        l.trim_end(),
        "#![forbid(unsafe_code)]" | "#[forbid(unsafe_code)]"
    );
    !l.starts_with("//") && l.contains("unsafe_code") && !forbid
}

#[test]
fn only_a_forbid_attribute_is_not_an_unsafe_opt_in() {
    assert!(!unsafe_opt_in_line("#![forbid(unsafe_code)]"));
    assert!(!unsafe_opt_in_line("#[forbid(unsafe_code)]"));
    assert!(!unsafe_opt_in_line("// allow(unsafe_code)"));
    assert!(unsafe_opt_in_line("#![allow(unsafe_code)]"));
    assert!(unsafe_opt_in_line(
        r#"#![allow(unsafe_code, reason = "forbid( elsewhere")]"#
    ));
    assert!(unsafe_opt_in_line("#![expect(unsafe_code)]"));
    assert!(unsafe_opt_in_line(
        "#![forbid(unsafe_code)] #![allow(unsafe_code)]"
    ));
    assert!(unsafe_opt_in_line("    unsafe_code,"));
}

#[test]
fn system_runner_reports_a_dirty_tree_outside_target() -> Result<(), String> {
    let scratch = Scratch::new("batch-dirty")?;
    git(&scratch.0, &["init", "-q", "-b", "main"])?;
    put(&scratch.0.join("f.rs"), "fn one() {}\\n").map_err(|e| e.to_string())?;
    git(&scratch.0, &["add", "."])?;
    git(&scratch.0, &["commit", "-q", "-m", "one"])?;
    let mut runner = SystemRunner {
        root: scratch.0.clone(),
    };
    assert!(!runner.dirty()?);
    std::fs::create_dir_all(scratch.0.join("target/xtask/fuzz-corpus/x"))
        .map_err(|e| e.to_string())?;
    put(&scratch.0.join("target/xtask/fuzz-corpus/x/a"), "1").map_err(|e| e.to_string())?;
    assert!(!runner.dirty()?);
    put(&scratch.0.join("new.rs"), "fn two() {}\\n").map_err(|e| e.to_string())?;
    assert!(runner.dirty()?);
    std::fs::remove_file(scratch.0.join("new.rs")).map_err(|e| e.to_string())?;
    put(&scratch.0.join("f.rs"), "fn changed() {}\\n").map_err(|e| e.to_string())?;
    assert!(runner.dirty()?);
    Ok(())
}

#[test]
fn system_runner_writes_last_batch() -> Result<(), String> {
    let scratch = Scratch::new("batch-diff")?;
    git(&scratch.0, &["init", "-q", "-b", "main"])?;
    put(&scratch.0.join("f.rs"), "fn one() {}\n").map_err(|e| e.to_string())?;
    git(&scratch.0, &["add", "."])?;
    git(&scratch.0, &["commit", "-q", "-m", "one"])?;
    git(&scratch.0, &["tag", "base"])?;
    put(&scratch.0.join("f.rs"), "fn two() {}\n").map_err(|e| e.to_string())?;
    git(&scratch.0, &["commit", "-q", "-am", "two"])?;
    let mut runner = SystemRunner {
        root: scratch.0.clone(),
    };
    assert_eq!(runner.read_file("target/xtask/last-batch")?, None);
    runner.record_batch()?;
    let head = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(&scratch.0)
        .output()
        .map_err(|e| e.to_string())?;
    let head = String::from_utf8_lossy(&head.stdout).trim().to_owned();
    assert_eq!(head.len(), 40);
    assert_eq!(
        runner.read_file("target/xtask/last-batch")?.as_deref(),
        Some(head.as_str())
    );
    Ok(())
}

/// The system runner keeps the batch state in `target/xtask/batch-state` and locks
/// `target/xtask/batch-state.lock` beside it. Each write replaces the whole state through a temp
/// file in the same directory, never appends, never creates the directory and leaves no temp file;
/// a temp file a killed write left is never read and the next write replaces it (#4991).
#[test]
fn system_runner_replaces_the_whole_batch_state() -> Result<(), String> {
    let scratch = Scratch::new("batch-state")?;
    let mut runner = SystemRunner {
        root: scratch.0.clone(),
    };
    assert_eq!(BATCH_STATE, "target/xtask/batch-state");
    assert_eq!(BATCH_LOCK, "target/xtask/batch-state.lock");
    let temp = scratch.0.join("target/xtask/batch-state.tmp");
    let write = runner.state_writer();
    let error = write("batch-state v2 key\n").unwrap_err();
    assert!(error.contains("batch-state.tmp"), "{error}");
    assert_eq!(runner.read_file(BATCH_STATE)?, None);
    let lock = runner.lock_state()?;
    assert!(scratch.0.join(BATCH_LOCK).is_file());
    write("batch-state v2 key\nstart fmt\n")?;
    put(&temp, "batch-state v2 key\nok fm").map_err(|e| e.to_string())?;
    assert_eq!(
        runner.read_file(BATCH_STATE)?.as_deref(),
        Some("batch-state v2 key\nstart fmt\n")
    );
    write("batch-state v2 key\nok fmt\n")?;
    assert_eq!(
        runner.read_file(BATCH_STATE)?.as_deref(),
        Some("batch-state v2 key\nok fmt\n")
    );
    assert!(!temp.exists(), "{}", temp.display());
    // A writer made on another thread writes the same file.
    let other = runner.state_writer();
    std::thread::spawn(move || other("batch-state v2 other\n"))
        .join()
        .map_err(|_panic| "writer panicked")??;
    assert_eq!(
        runner.read_file(BATCH_STATE)?.as_deref(),
        Some("batch-state v2 other\n")
    );
    drop(lock);
    Ok(())
}

#[test]
fn system_runner_refuses_unreadable_paths_instead_of_treating_them_as_absent() -> Result<(), String>
{
    let scratch = Scratch::new("batch-notdir")?;
    let io = |e: std::io::Error| e.to_string();
    // src is a file: read_dir fails with something other than NotFound.
    let a = scratch.0.join("crates/a");
    std::fs::create_dir_all(&a).map_err(io)?;
    put(&a.join("src"), "not a directory").map_err(io)?;
    // Cargo.toml is a directory: reading it fails with something other than NotFound.
    let b = scratch.0.join("crates/b");
    std::fs::create_dir_all(b.join("Cargo.toml")).map_err(io)?;
    std::fs::create_dir_all(b.join("src")).map_err(io)?;
    let mut runner = SystemRunner { root: scratch.0 };
    assert!(runner.has_unsafe("crates/a").err().is_some());
    assert!(runner.has_unsafe("crates/b").err().is_some());
    Ok(())
}

/// Set for the child run of `fake_rustup_answers_are_used`, which has a fake `rustup` on `PATH`.
const FAKE_RUSTUP: &str = "XTASK_TEST_FAKE_RUSTUP";

#[test]
fn rustup_answers_decide_toolchain_and_miri() -> Result<(), String> {
    let scratch = Scratch::new("fake-rustup")?;
    let bin = scratch.0.join("bin");
    std::fs::create_dir_all(&bin).map_err(|e| e.to_string())?;
    let script = bin.join("rustup");
    // `rustup toolchain list`, then `rustup component list --installed --toolchain NAME`.
    let text = "#!/bin/sh\n\
        if [ \"$1\" = toolchain ]; then\n\
          echo 'stable-x86_64-unknown-linux-gnu (default)'\n\
          echo 'nightly-2026-10-13-x86_64-unknown-linux-gnu'\n\
          echo 'nightly-2026-10-14'\n\
          exit 0\n\
        fi\n\
        case \"$5\" in\n\
          nightly-2026-10-13) echo cargo-x86_64; echo miri-x86_64-unknown-linux-gnu ;;\n\
          nightly-2026-10-14) echo cargo-x86_64; echo miri ;;\n\
          broken) echo miri-x86_64; exit 1 ;;\n\
          *) echo cargo-x86_64; echo rust-src ;;\n\
        esac\n";
    put(&script, text).map_err(|e| e.to_string())?;
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;
    }
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    let output = Command::new(me)
        .args([
            "--exact",
            "check::runner::fake_rustup_answers_are_used",
            "--test-threads=1",
        ])
        .env(FAKE_RUSTUP, "1")
        .env("PATH", &bin)
        .output()
        .map_err(|e| e.to_string())?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{output:?}");
    assert!(stdout.contains("1 passed"), "{stdout}");
    Ok(())
}

/// The child half of `rustup_answers_decide_toolchain_and_miri`; a no-op in a normal run.
#[test]
fn fake_rustup_answers_are_used() {
    if std::env::var_os(FAKE_RUSTUP).is_none() {
        return;
    }
    let mut runner = SystemRunner {
        root: PathBuf::from("."),
    };
    assert!(runner.has_toolchain("nightly-2026-10-13"));
    assert!(runner.has_toolchain("nightly-2026-10-14"));
    assert!(runner.has_toolchain("stable-x86_64-unknown-linux-gnu"));
    assert!(!runner.has_toolchain("nightly-2026-10-12"));
    assert!(!runner.has_toolchain("nightly-2026-10-1"));
    assert!(!runner.has_toolchain("xyzzy"));
    // #6163: only dated nightlies are listed, so the floating `nightly` channel is not installed.
    assert!(!runner.has_toolchain("nightly"));
    assert!(runner.has_toolchain("stable"));
    assert!(runner.has_miri("nightly-2026-10-13"));
    assert!(runner.has_miri("nightly-2026-10-14"));
    assert!(!runner.has_miri("nightly-2026-10-12"));
    // A failing rustup gives no lines, whatever it printed.
    assert!(!runner.has_miri("broken"));
}

/// A step named `name` that prints `summary` on stdout and exits with `code`.
fn printing_step(name: &'static str, summary: &str, code: i32) -> Step {
    Step {
        name,
        args: vec!["-c".to_owned(), format!("echo '{summary}'; exit {code}")],
        target: None,
        rustdocflags: false,
        program: Some("/bin/sh"),
    }
}

#[test]
fn counted_batch_steps_fail_unless_exactly_the_expected_tests_passed() {
    let mut runner = SystemRunner {
        root: crate::root(),
    };
    let result = |passed: u32, failed: u32| {
        format!(
            "test result: ok. {passed} passed; {failed} failed; 0 ignored; 0 measured; 9 filtered out"
        )
    };
    for (name, expected) in [
        ("test-lemma-aggregate", 2),
        ("test-fable-max-row", 3),
        ("test-quarry-default-tail", 1),
        ("test-nimbus-max-write", 2),
        ("test-text-latency", 2),
        ("test-filter-latency", 2),
        ("test-get-latency", 2),
        ("test-mid-size-pins", 3),
        ("test-steady-intake", 2),
        ("test-steady-intake-full", 12),
    ] {
        for (summary, code, want) in [
            (result(expected, 0), 0, true),
            // A renamed test, or one that lost its `#[ignore]`, runs nothing and exits 0.
            (result(0, 0), 0, false),
            (result(expected - 1, 0), 0, false),
            (result(expected + 1, 0), 0, false),
            (result(expected, 1), 0, false),
            (result(expected, 0), 101, false),
            ("running 0 tests".to_owned(), 0, false),
            ("test result: ok. 0 passed; 0 failed".to_owned(), 0, false),
        ] {
            let step = printing_step(name, &summary, code);
            assert_eq!(runner.run(&step), Ok(want), "{name}: {summary} exit {code}");
        }
    }
    // Only the named steps are counted.
    assert_eq!(
        runner.run(&printing_step("deny", &result(0, 0), 0)),
        Ok(true)
    );
}

/// #5757: an evidence step removes a stale artifact before it runs, writes the bound header and
/// stdout only on a pass with the exact pass count, and the reader receives the invocation's
/// run fields and the in-memory digest even when the file is replaced after the pass.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous test writes its fixture files"
)]
fn an_evidence_step_writes_its_bound_output_only_on_a_pass() -> Result<(), String> {
    let dir = xtask::tempdir::TempDir::new().map_err(|e| e.to_string())?;
    let root = dir.path().to_owned();
    let mut runner = SystemRunner { root: root.clone() };
    let run = EvidenceRun {
        head: "1".repeat(40),
        base: "2".repeat(40),
        plan: "3".repeat(64),
        steps: 42,
        run: "123-456".to_owned(),
    };
    let fields = run.fields();
    let evidence_path = |step: &str| root.join(BATCH_EVIDENCE_DIR).join(format!("{step}.out"));
    let sha256 = |bytes: &[u8]| -> String {
        use sha2::{Digest as _, Sha256};
        use std::fmt::Write as _;

        let mut hasher = Sha256::new();
        hasher.update(bytes);
        let mut hex = String::with_capacity(64);
        for byte in hasher.finalize() {
            let _infallible = write!(hex, "{byte:02x}");
        }
        hex
    };
    let summary = |passed: u32| {
        format!(
            "test result: ok. {passed} passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.0s"
        )
    };
    let expected = |step: &str, passed: u32| {
        format!(
            "batch-evidence v1 step={step} {fields}\n{}\n",
            summary(passed)
        )
        .into_bytes()
    };
    let context = StepContext {
        seeds: 7,
        evidence: Some(Arc::new(Evidence::new(run.clone()))),
    };

    // A passing seed run writes exactly the header plus its captured stdout, and keeps that file's
    // digest in memory.
    assert_eq!(
        runner.run_for_gate_in(
            &printing_step("test-two-process", &summary(1), 0),
            Some(&context)
        )?,
        StepResult::Ok(None)
    );
    let seeded_bytes =
        std::fs::read(evidence_path("test-two-process")).map_err(|e| e.to_string())?;
    assert_eq!(seeded_bytes, expected("test-two-process", 1));
    let seeded_digest = sha256(&seeded_bytes);
    let evidence = context.evidence.as_ref().ok_or("no evidence")?;
    assert_eq!(
        evidence.digest("test-two-process"),
        Some(seeded_digest.clone())
    );

    // A passing latency step writes its own artifact and digest.
    assert_eq!(
        runner.run_for_gate_in(
            &printing_step("test-text-latency", &summary(2), 0),
            Some(&context)
        )?,
        StepResult::Ok(None)
    );
    let latency_bytes =
        std::fs::read(evidence_path("test-text-latency")).map_err(|e| e.to_string())?;
    assert_eq!(latency_bytes, expected("test-text-latency", 2));
    let latency_digest = sha256(&latency_bytes);
    assert_eq!(
        context
            .evidence
            .as_ref()
            .ok_or("no evidence")?
            .digest("test-text-latency"),
        Some(latency_digest.clone())
    );

    let reader = |marker: &std::path::Path| Step {
        name: "demo-m5",
        args: vec![
            "-c".to_owned(),
            format!(
                "printf '%s\\n%s\\n' \"$XTASK_BATCH_EVIDENCE_RUN\" \"$XTASK_BATCH_EVIDENCE_SHA256\" > '{}'",
                marker.display()
            ),
            "--evidence".to_owned(),
        ],
        target: None,
        rustdocflags: false,
        program: Some("/bin/sh"),
    };
    let marker = root.join("reader.txt");
    assert_eq!(
        runner.run_for_gate_in(&reader(&marker), Some(&context))?,
        StepResult::Ok(None)
    );
    let seen = std::fs::read_to_string(&marker).map_err(|e| e.to_string())?;
    let lines: Vec<&str> = seen.lines().collect();
    assert_eq!(lines.first().copied(), Some(fields.as_str()), "{seen:?}");
    let want_digests =
        format!("test-two-process={seeded_digest},test-text-latency={latency_digest}");
    assert_eq!(
        lines.get(1).copied(),
        Some(want_digests.as_str()),
        "{seen:?}"
    );

    // Bytes from another plan copied over the artifact after the pass do not change the digest
    // the reader gets from this invocation's in-memory evidence.
    let other = format!(
        "batch-evidence v1 step=test-two-process head={} base={} plan={} steps=1 run=other\nseeds=7\n",
        "4".repeat(40),
        "5".repeat(40),
        "6".repeat(64)
    )
    .into_bytes();
    std::fs::write(evidence_path("test-two-process"), &other).map_err(|e| e.to_string())?;
    let other_digest = sha256(&other);
    let second_marker = root.join("reader2.txt");
    assert_eq!(
        runner.run_for_gate_in(&reader(&second_marker), Some(&context))?,
        StepResult::Ok(None)
    );
    let seen_again = std::fs::read_to_string(&second_marker).map_err(|e| e.to_string())?;
    assert!(seen_again.contains(&seeded_digest), "{seen_again}");
    assert!(!seen_again.contains(&other_digest), "{seen_again}");

    // Exit 1 removes the stale artifact and leaves no digest; the reader fails before spawning
    // when any step it reads has no digest.
    let failing = StepContext {
        seeds: 7,
        evidence: Some(Arc::new(Evidence::new(run.clone()))),
    };
    assert_eq!(
        runner.run_for_gate_in(
            &printing_step("test-two-process", &summary(1), 1),
            Some(&failing)
        )?,
        StepResult::Failed
    );
    assert!(!evidence_path("test-two-process").exists());
    assert_eq!(
        failing
            .evidence
            .as_ref()
            .ok_or("no evidence")?
            .digest("test-two-process"),
        None
    );
    assert_eq!(
        runner.run_for_gate_in(
            &printing_step("test-text-latency", &summary(2), 0),
            Some(&failing)
        )?,
        StepResult::Ok(None)
    );
    let missing_seeded_marker = root.join("missing-seeded.txt");
    let error = runner
        .run_for_gate_in(&reader(&missing_seeded_marker), Some(&failing))
        .expect_err("missing seed-run digest");
    assert!(error.contains("test-two-process"), "{error}");
    assert!(!missing_seeded_marker.exists());

    // 1 passed of 2 removes the stale latency artifact and leaves no digest.
    let counted = StepContext {
        seeds: 7,
        evidence: Some(Arc::new(Evidence::new(run))),
    };
    assert_eq!(
        runner.run_for_gate_in(
            &printing_step("test-text-latency", &summary(1), 0),
            Some(&counted)
        )?,
        StepResult::Failed
    );
    assert!(!evidence_path("test-text-latency").exists());
    assert_eq!(
        counted
            .evidence
            .as_ref()
            .ok_or("no evidence")?
            .digest("test-text-latency"),
        None
    );
    assert_eq!(
        runner.run_for_gate_in(
            &printing_step("test-two-process", &summary(1), 0),
            Some(&counted)
        )?,
        StepResult::Ok(None)
    );
    let missing_latency_marker = root.join("missing-latency.txt");
    let error = runner
        .run_for_gate_in(&reader(&missing_latency_marker), Some(&counted))
        .expect_err("missing latency digest");
    assert!(error.contains("test-text-latency"), "{error}");
    assert!(!missing_latency_marker.exists());
    Ok(())
}

#[test]
fn parallel_m5_receives_the_batch_run_and_both_evidence_digests() -> Result<(), String> {
    let dir = xtask::tempdir::TempDir::new().map_err(|e| e.to_string())?;
    let runner = SystemRunner {
        root: dir.path().to_owned(),
    };
    let evidence = Arc::new(Evidence::new(EvidenceRun {
        head: "1".repeat(40),
        base: "2".repeat(40),
        plan: "3".repeat(64),
        steps: 42,
        run: "123-456".to_owned(),
    }));
    let beside = runner.detached_in(Some(Arc::new(StepContext {
        seeds: 7,
        evidence: Some(Arc::clone(&evidence)),
    })));
    let mut digests = Vec::new();
    for (name, count) in [("test-two-process", 1), ("test-text-latency", 2)] {
        let summary = format!(
            "test result: ok. {count} passed; 0 failed; 0 ignored; 0 measured; 0 filtered out"
        );
        assert!(beside(&printing_step(name, &summary, 0))?);
        let digest = evidence
            .digest(name)
            .ok_or_else(|| format!("missing {name} digest"))?;
        digests.push(format!("{name}={digest}"));
    }
    let reader = Step {
        name: "demo-m5",
        args: vec![
            "-c".to_owned(),
            "printf '%s\\n%s\\n' \"$XTASK_BATCH_EVIDENCE_RUN\" \"$XTASK_BATCH_EVIDENCE_SHA256\" > reader.txt".to_owned(),
            "--evidence".to_owned(),
        ],
        target: None,
        rustdocflags: false,
        program: Some("/bin/sh"),
    };
    assert!(beside(&reader)?);
    let seen = std::fs::read_to_string(dir.path().join("reader.txt")).map_err(|e| e.to_string())?;
    assert_eq!(
        seen,
        format!("{}\n{}\n", evidence.run().fields(), digests.join(","))
    );
    Ok(())
}

/// #5757: the seed run runs with the batch's one seed count, taken from the step context.
#[test]
fn the_seed_run_runs_with_the_contexts_seed_count() -> Result<(), String> {
    let dir = xtask::tempdir::TempDir::new().map_err(|e| e.to_string())?;
    let root = dir.path().to_owned();
    let mut runner = SystemRunner { root: root.clone() };
    let context = StepContext {
        seeds: 7,
        evidence: None,
    };
    let mut seeded = printing_step("test-two-process", "", 0);
    seeded.args = vec![
        "-c".to_owned(),
        "echo \"$TWO_PROCESS_SEEDS\" > seeds.txt; \
         echo 'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out'"
            .to_owned(),
    ];
    assert_eq!(
        runner.run_for_gate_in(&seeded, Some(&context))?,
        StepResult::Ok(None)
    );
    let seen = std::fs::read_to_string(root.join("seeds.txt")).map_err(|e| e.to_string())?;
    assert_eq!(seen, "7\n");
    Ok(())
}

#[test]
fn counted_steps_sum_the_result_line_of_every_test_binary() {
    // #4955: a shared-build ignored step runs every `it` binary of the workspace; the ones whose
    // tests match no filter print `0 passed` first. The count is the sum over every line.
    let mut runner = SystemRunner {
        root: crate::root(),
    };
    let line = |passed: u32, failed: u32| {
        format!(
            "test result: ok. {passed} passed; {failed} failed; 0 ignored; 0 measured; 9 filtered out"
        )
    };
    for (lines, want) in [
        (vec![line(0, 0), line(2, 0), line(0, 0)], true),
        (vec![line(1, 0), line(1, 0)], true),
        (vec![line(0, 0), line(1, 0), line(0, 0)], false),
        (vec![line(2, 0), line(1, 0)], false),
        (vec![line(0, 0), line(2, 1)], false),
    ] {
        let step = printing_step("test-lemma-aggregate", &lines.join("\n"), 0);
        assert_eq!(runner.run(&step), Ok(want), "{lines:?}");
    }
}

#[test]
fn work_py_batch_base_output_is_a_commit_and_its_source() {
    let sha = "0123456789abcdef0123456789abcdef01234567";
    let err = format!("batch base: {sha} (work:batch marker of 2026-12-01T00:00:00Z on #4787)\n");
    assert_eq!(
        parse_batch_base(true, format!("{sha}\n").as_bytes(), err.as_bytes()),
        Ok((
            sha.to_owned(),
            "work:batch marker of 2026-12-01T00:00:00Z on #4787".to_owned()
        ))
    );
    for (success, stdout, stderr, want) in [
        (
            false,
            sha,
            "work: gh: not found\n",
            "the batch base command failed: work: gh: not found",
        ),
        (false, "", "", "the batch base command failed: <no output>"),
        (
            true,
            "origin/batch/base",
            "",
            "the batch base command printed no commit",
        ),
        (
            true,
            sha.get(1..).unwrap_or_default(),
            "",
            "the batch base command printed no commit",
        ),
        (
            true,
            "0123456789ABCDEF0123456789abcdef01234567",
            "",
            "the batch base command printed no commit",
        ),
        (
            true,
            sha,
            "batch base: other (x)\n",
            "the batch base command named no source",
        ),
        (true, sha, "", "the batch base command named no source"),
    ] {
        let got = parse_batch_base(success, stdout.as_bytes(), stderr.as_bytes());
        assert!(
            got.as_ref().is_err_and(|e| e.starts_with(want)),
            "{stdout:?} {stderr:?}: {got:?}"
        );
    }
}

#[test]
fn system_runner_reads_the_batch_base_from_work_py() -> Result<(), String> {
    // #4955: `check batch` asks `work.py batch-base` in the checkout root for its base.
    let scratch = Scratch::new("batch-base-work-py")?;
    let script = scratch.0.join("scripts/kit/work.py");
    std::fs::create_dir_all(scratch.0.join("scripts/kit")).map_err(|e| e.to_string())?;
    let sha = "0123456789abcdef0123456789abcdef01234567";
    let body = format!(
        "import sys\n\
         if sys.argv[1:] != ['batch-base']:\n    sys.exit('argv ' + repr(sys.argv[1:]))\n\
         print('batch base: {sha} (marker on #4787)', file=sys.stderr)\n\
         print('{sha}')\n"
    );
    put(&script, &body).map_err(|e| e.to_string())?;
    let mut runner = SystemRunner { root: scratch.0 };
    assert_eq!(
        runner.github_base(),
        Ok((sha.to_owned(), "marker on #4787".to_owned()))
    );
    put(&script, "import sys\nsys.exit('work: gh: not found')\n").map_err(|e| e.to_string())?;
    let refused = runner.github_base();
    assert!(
        matches!(refused, Err(ref e) if e.starts_with("the batch base command failed: work: gh: not found")),
        "{refused:?}"
    );
    Ok(())
}

/// A repository of three commits on `main` (`a`, `b`, `c` add one file each) with branch `base`
/// at the first, and a depth-1 clone of it as burst ships one.
fn shallow_fixture(tag: &str) -> Result<(Scratch, PathBuf, String), String> {
    let scratch = Scratch::new(tag)?;
    let source = scratch.0.join("source");
    std::fs::create_dir_all(&source).map_err(|e| e.to_string())?;
    git(&source, &["init", "-q", "-b", "main"])?;
    // As in the repository, `target/` (where `write_diff` writes) is ignored.
    put(&source.join(".gitignore"), "/target/\n").map_err(|e| e.to_string())?;
    git(&source, &["add", ".gitignore"])?;
    for name in ["a", "b", "c"] {
        put(&source.join(name), name).map_err(|e| e.to_string())?;
        git(&source, &["add", name])?;
        git(&source, &["commit", "-q", "-m", name])?;
        if name == "a" {
            git(&source, &["branch", "base"])?;
        }
    }
    let base = git(&source, &["rev-parse", "base"])?.trim().to_owned();
    let clone = scratch.0.join("clone");
    let url = format!("file://{}", source.display());
    git(&scratch.0, &["clone", "-q", "--depth=1", &url, "clone"])?;
    Ok((scratch, clone, base))
}

#[test]
fn a_shallow_batch_diffs_from_a_base_it_holds_and_names_one_it_lacks() -> Result<(), String> {
    // #4955: burst ships a depth-1 clone. Without the base commit the batch says how to ship it.
    let (_scratch, clone, base) = shallow_fixture("batch-shallow")?;
    let mut runner = SystemRunner {
        root: clone.clone(),
    };
    let err = runner
        .batch_changes("origin/base")
        .err()
        .unwrap_or_default();
    assert!(err.contains("is not in this shallow clone"), "{err}");
    assert!(err.contains("work.py batch-base --publish"), "{err}");

    // With the base commit alone (burst ships an origin/<ref> the command line names at depth 1),
    // there is still no merge base; the diff is from the base's tree, with a note.
    git(
        &clone,
        &[
            "fetch",
            "-q",
            "--depth=1",
            "origin",
            "+refs/heads/base:refs/remotes/origin/base",
        ],
    )?;
    let mut diff = runner.batch_changes("origin/base")?;
    diff.changed.sort();
    assert_eq!(diff.changed, [PathBuf::from("b"), PathBuf::from("c")]);
    // The commit the diff is from goes on the `batch-plan:` line, where `work.py done` proves
    // it is an ancestor of the head before a green record (#4991 round 1).
    assert_eq!(diff.from, base);
    let note = diff.note.unwrap_or_default();
    assert!(
        note.starts_with("note: shallow clone: no history joins origin/base to HEAD"),
        "{note}"
    );
    assert!(note.contains(&base), "{note}");
    assert!(
        note.ends_with("work.py done --to green checks that on GitHub"),
        "{note}"
    );
    // A complete history diffs from the merge base and prints no note.
    git(&clone, &["fetch", "-q", "--unshallow", "origin"])?;
    let mut diff = runner.batch_changes("origin/base")?;
    diff.changed.sort();
    assert_eq!(diff.changed, [PathBuf::from("b"), PathBuf::from("c")]);
    assert_eq!((diff.from, diff.note), (base, None));
    assert_eq!(runner.head()?, git(&clone, &["rev-parse", "HEAD"])?.trim());
    let missing = runner.batch_changes("no-such-ref");
    assert!(
        matches!(missing, Err(ref e) if !e.is_empty()),
        "{missing:?}"
    );
    Ok(())
}

/// Only the native driver's exit `75` plus its exact raw line at the start of a line is
/// `NotRun`; every near miss, a signal, a timeout, another step or another mode stays `Failed`.
#[test]
fn simd_x86_native_rejects_the_exact_unavailable_marker() -> Result<(), String> {
    let temp = xtask::tempdir::TempDir::new().map_err(|e| e.to_string())?;
    let mut runner = SystemRunner {
        root: temp.path().to_owned(),
    };
    let native = || {
        let mut step = program_step(Some("bash"));
        step.name = "simd-x86";
        step.target = Some("native".to_owned());
        step
    };
    let run = |runner: &mut SystemRunner, step: &Step, body: &str| {
        let mut step = step.clone();
        step.args = names(&["-c", body]);
        runner.run_for_gate(&step)
    };
    let marker = "simd-x86: remote unavailable";
    let not_run = || StepResult::NotRun("remote unavailable");
    let cases: [(String, Step, String, StepResult); 15] = [
        (
            "exact marker, exit 75".to_owned(),
            native(),
            format!("printf '%s\\n' '{marker}' >&2; exit 75"),
            not_run(),
        ),
        (
            "prior wrapper lines, exit 75".to_owned(),
            native(),
            format!("printf '%s\\n' 'simd-x86 native: retrying' '{marker}' >&2; exit 75"),
            not_run(),
        ),
        (
            "4095-byte line then marker, exit 75".to_owned(),
            native(),
            format!("printf '%s\\n' \"$(printf 'x%.0s' {{1..4095}})\" '{marker}' >&2; exit 75"),
            not_run(),
        ),
        (
            "4096-byte line joined to marker, exit 75".to_owned(),
            native(),
            format!(
                "printf '%s' \"$(printf 'x%.0s' {{1..4096}})\" >&2; printf '%s\\n' '{marker}' >&2; exit 75"
            ),
            StepResult::Failed,
        ),
        (
            "empty stderr, exit 75".to_owned(),
            native(),
            "exit 75".to_owned(),
            StepResult::Failed,
        ),
        (
            "near match, exit 75".to_owned(),
            native(),
            format!("printf '%s\\n' '{marker} (fixture detail)' >&2; exit 75"),
            StepResult::Failed,
        ),
        (
            "marker without a trailing newline, exit 75".to_owned(),
            native(),
            format!("printf '%s' '{marker}' >&2; exit 75"),
            StepResult::Failed,
        ),
        (
            "marker on stdout only, exit 75".to_owned(),
            native(),
            format!("printf '%s\\n' '{marker}'; exit 75"),
            StepResult::Failed,
        ),
        (
            "marker, exit 1".to_owned(),
            native(),
            format!("printf '%s\\n' '{marker}' >&2; exit 1"),
            StepResult::Failed,
        ),
        (
            "marker, exit 0 (#5244 refusal)".to_owned(),
            native(),
            format!("printf '%s\\n' '{marker}' >&2; exit 0"),
            StepResult::Failed,
        ),
        (
            "ordinary diagnostic, exit 0".to_owned(),
            native(),
            "printf '%s\\n' 'simd-x86 native: tier avx512 on fixture' >&2; exit 0".to_owned(),
            StepResult::Ok(None),
        ),
        (
            "signal after marker".to_owned(),
            native(),
            format!("printf '%s\\n' '{marker}' >&2; kill -TERM $$"),
            StepResult::Failed,
        ),
        (
            "wrong target, exit 75 with marker".to_owned(),
            {
                let mut step = native();
                step.target = Some("miri".to_owned());
                step
            },
            format!("printf '%s\\n' '{marker}' >&2; exit 75"),
            StepResult::Failed,
        ),
        (
            "no target, exit 75 with marker".to_owned(),
            {
                let mut step = native();
                step.target = None;
                step
            },
            format!("printf '%s\\n' '{marker}' >&2; exit 75"),
            StepResult::Failed,
        ),
        (
            "another step with the native target, exit 75 with marker".to_owned(),
            {
                let mut step = native();
                step.name = "notices";
                step
            },
            format!("printf '%s\\n' '{marker}' >&2; exit 75"),
            StepResult::Failed,
        ),
    ];
    for (case, step, body, want) in cases {
        assert_eq!(run(&mut runner, &step, &body)?, want, "{case}");
    }
    // A step that reached its deadline is Failed even after the marker: no exit code to trust.
    let mut felt = native();
    felt.args = names(&[
        "-c",
        &format!("printf '%s\\n' '{marker}' >&2; exec sleep 30"),
    ]);
    let felt_root = temp.path().to_owned();
    let timed_out = bounded_for(20, move || {
        let mut out = Vec::new();
        xtask::check::run_step_within(
            &felt_root,
            &felt,
            &mut out,
            Some(std::time::Duration::from_secs(1)),
        )
    })?;
    assert_eq!(timed_out, Ok(false));
    Ok(())
}

/// An unavailable native step is not a pass: `check` and `check batch` both report it as
/// `not run (remote unavailable; ...)` counted under `not_run`, keep running the later serial
/// steps, and stay red for `merge::is_green`.
#[test]
fn simd_x86_native_not_run_continues_and_stays_red() -> Result<(), String> {
    let changed = ["crates/kiln/src/lib.rs"];
    let mut stub = Stub::new(None, &changed);
    stub.native_unavailable = true;
    let (ok, lines) = check(&mut stub, &[])?;
    assert!(!ok, "{lines:?}");
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with("step simd-x86 native: not run (remote unavailable; ")),
        "{lines:?}"
    );
    let text = lines.join("\n");
    let summary = lines.last().ok_or("check printed no result line")?.clone();
    assert!(summary.contains("ok="), "{summary}");
    assert!(summary.contains(" failed=0 not_run=1 held=0"), "{summary}");
    assert!(!xtask::merge::is_green(0, &text), "{text}");
    assert!(!xtask::merge::is_green(1, &text), "{text}");

    let mut batch_stub = BatchStub::new(&changed);
    batch_stub.inner.native_unavailable = true;
    let (ok, lines) = batch(&mut batch_stub, &[])?;
    assert!(!ok, "{lines:?}");
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with("step simd-x86 native: not run (remote unavailable; ")),
        "{lines:?}"
    );
    for later in ["demo-m2", "demo-m5", "fault-scan"] {
        assert!(
            batch_stub
                .inner
                .ran_steps()
                .iter()
                .any(|step| step.name == later),
            "{later} did not run after the not-run step: {lines:?}"
        );
    }
    let marks = batch_stub.state();
    assert!(
        marks.lines().any(|line| line == "fail simd-x86 native"),
        "{marks}"
    );
    assert!(
        !marks.lines().any(|line| line == "ok simd-x86 native"),
        "{marks}"
    );
    assert!(!batch_stub.recorded, "{lines:?}");
    assert!(
        !lines.iter().any(|line| line.starts_with("batch-green: ")),
        "{lines:?}"
    );
    Ok(())
}

/// #4788: on macOS a cargo test step strips symbols and omits debug info so the e2e `it` binary
/// maps under the dyld shared region. Elsewhere and for other steps the profile is untouched.
#[test]
fn steps_carry_the_macos_strip_environment_only_on_macos() {
    let args = |a: &[&str]| a.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    let stripped = [
        ("CARGO_PROFILE_TEST_DEBUG", "none"),
        ("CARGO_PROFILE_TEST_SPLIT_DEBUGINFO", "off"),
        ("CARGO_PROFILE_TEST_STRIP", "symbols"),
    ];
    for test_step in [
        args(&["nextest", "run", "--locked"]),
        args(&["+nightly", "nextest", "list"]),
        args(&["test", "-p", "ember", "--test", "it"]),
        args(&["mutants", "--in-diff", "d.diff"]),
    ] {
        assert_eq!(
            test_profile_env(&test_step, true),
            stripped,
            "{test_step:?}"
        );
        assert!(
            test_profile_env(&test_step, false).is_empty(),
            "{test_step:?}"
        );
    }
    for other in [
        args(&["clippy", "--locked", "--", "-D", "warnings"]),
        args(&["doc", "--no-deps"]),
        args(&["check", "--tests", "--locked"]),
    ] {
        assert!(test_profile_env(&other, true).is_empty(), "{other:?}");
        assert!(test_profile_env(&other, false).is_empty(), "{other:?}");
    }
}

/// #4788: the command a gate step spawns carries those variables for a cargo test step on a macOS
/// host, and never for another host, another cargo step or a step with a program of its own.
#[test]
fn a_spawned_cargo_test_step_carries_the_strip_environment() {
    let set =
        |args: &[&str], program: Option<&'static str>, macos: bool| -> Vec<(String, String)> {
            let step = Step {
                name: "test",
                args: args.iter().map(|a| (*a).to_owned()).collect(),
                target: None,
                rustdocflags: false,
                program,
            };
            step_command(std::path::Path::new("."), &step, macos)
                .get_envs()
                .filter_map(|(key, value)| {
                    Some((key.to_str()?.to_owned(), value?.to_str()?.to_owned()))
                })
                .collect()
        };
    // Every gate Cargo step also turns debug info off unless the caller set the variable, so the
    // exact set depends on this process's environment; the strip variables override it.
    let with_gate = |own: &[(&str, &str)]| -> Vec<(String, String)> {
        let mut all = BTreeMap::new();
        for (key, value) in xtask::config::active().gate.build_env_here() {
            all.insert(key.to_owned(), value.to_owned());
        }
        for (key, value) in own {
            all.insert((*key).to_owned(), (*value).to_owned());
        }
        all.into_iter().collect()
    };
    let stripped = with_gate(&[
        ("CARGO_PROFILE_TEST_DEBUG", "none"),
        ("CARGO_PROFILE_TEST_SPLIT_DEBUGINFO", "off"),
        ("CARGO_PROFILE_TEST_STRIP", "symbols"),
    ]);
    assert_eq!(set(&["nextest", "run"], None, true), stripped);
    assert_eq!(set(&["nextest", "run"], None, false), with_gate(&[]));
    let unset = Vec::<(String, String)>::new();
    assert_eq!(set(&["nextest", "run"], Some("true"), true), unset);
    assert_eq!(set(&["clippy"], None, true), with_gate(&[]));
}

/// `SystemRunner::base_file` reads a file at the merge base of `HEAD` and `base`: not the base
/// tip, not the working tree. A path absent there is `None`, read without pathspec magic (`:/ab`
/// is not `ab`), and an unknown base ref is an error (#4947 review, finding 3).
#[test]
fn system_runner_base_file_reads_the_merge_base() -> Result<(), String> {
    let scratch = Scratch::new("base-file")?;
    let dir = &scratch.0;
    let write = |name: &str, text: &str| put(&dir.join(name), text).map_err(|e| e.to_string());
    git(dir, &["init", "-q", "-b", "main"])?;
    write("Cargo.lock", "fork point\n")?;
    write("ab", "pathspec bait\n")?;
    git(dir, &["add", "."])?;
    git(dir, &["commit", "-q", "-m", "fork point"])?;
    git(dir, &["checkout", "-q", "-b", "topic"])?;
    write("Cargo.lock", "topic\n")?;
    write("new.txt", "topic only\n")?;
    git(dir, &["add", "."])?;
    git(dir, &["commit", "-q", "-m", "topic"])?;
    git(dir, &["checkout", "-q", "main"])?;
    write("Cargo.lock", "main later\n")?;
    git(dir, &["commit", "-q", "-am", "main later"])?;
    git(dir, &["checkout", "-q", "topic"])?;
    write("Cargo.lock", "working tree\n")?;
    let mut runner = SystemRunner { root: dir.clone() };
    assert_eq!(
        runner.base_file("main", "Cargo.lock")?.as_deref(),
        Some("fork point\n")
    );
    assert_eq!(runner.base_file("main", "new.txt")?, None);
    assert_eq!(runner.base_file("main", ":/ab")?, None);
    let unknown = runner.base_file("no-such-ref", "Cargo.lock");
    assert!(
        unknown
            .as_ref()
            .is_err_and(|e| e.starts_with("git merge-base HEAD no-such-ref: ")),
        "{unknown:?}"
    );
    Ok(())
}

/// A `PATH` of one directory that links every program of this process's `PATH` except `kill`.
fn path_without_kill(bin: &std::path::Path) -> Result<std::ffi::OsString, String> {
    std::fs::create_dir_all(bin).map_err(|e| e.to_string())?;
    for dir in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let link = bin.join(entry.file_name());
            // The first directory wins, as in a search of `PATH`.
            if entry.file_name() != "kill" && link.symlink_metadata().is_err() {
                std::os::unix::fs::symlink(entry.path(), link).map_err(|e| e.to_string())?;
            }
        }
    }
    Ok(bin.into())
}

fn dev_node_gate(
    dir: &std::path::Path,
    mode: &str,
) -> Result<(std::process::Output, PathBuf), String> {
    use std::os::unix::fs::PermissionsExt as _;

    let e2e = dir.join("crates/ember");
    std::fs::create_dir_all(e2e.join("src/demo")).map_err(|e| e.to_string())?;
    put(&e2e.join("Cargo.toml"), "[package]\nname = \"ember\"\n").map_err(|e| e.to_string())?;
    put(&e2e.join("src/demo/m6.rs"), "").map_err(|e| e.to_string())?;

    let fixture = dir.join(".git");
    let artifact = dir.join("target/demo/native-triple/debug/serverd");
    std::fs::create_dir_all(artifact.parent().unwrap()).map_err(|e| e.to_string())?;
    let artifact_message = serde_json::json!({
        "reason": "compiler-artifact",
        "target": {"name": "serverd"},
        "executable": artifact,
        "fresh": true,
    });
    put(
        &fixture.join("artifact.json"),
        &format!("{artifact_message}\n"),
    )
    .map_err(|e| e.to_string())?;
    let cargo = fixture.join("cargo");
    put(
        &cargo,
        r#"#!/bin/sh
set -eu
case "$1 $2" in
'nextest --version') echo 'cargo-nextest 0.9.150';;
build\ *)
    echo build >> .git/build-started
    printf '%s\n' '{"reason":"compiler-artifact","target":{"name":"other"},"executable":"/wrong"}'
    printf '%s\n' '{"reason":"compiler-message","target":{"name":"serverd"},"executable":"/wrong"}'
    case "$FIXTURE_MODE" in fails|killed|no-kill)
        # Goes on once the test build has a compiler, or after 5 s when the builds run in turn.
        tries=0
        while [ ! -s .git/compiler ] && [ "$tries" -lt 50 ]; do
            sleep 0.1
            tries=$((tries + 1))
        done
        # The gate itself gets the signal, and nothing it started does.
        if [ "$FIXTURE_MODE" = killed ]; then kill -TERM "$PPID"; fi
        exit 1
    esac
    if [ "$FIXTURE_MODE" != unreported ]; then
        if [ "$FIXTURE_MODE" = valid ]; then
            printf 'built node\n' > "$FIXTURE_ARTIFACT"
            chmod +x "$FIXTURE_ARTIFACT"
        elif [ "$FIXTURE_MODE" = unusable ]; then
            printf 'not executable\n' > "$FIXTURE_ARTIFACT"
            chmod 644 "$FIXTURE_ARTIFACT"
        fi
        cat .git/artifact.json
    fi
    ;;
'nextest run')
    case " $* " in
    *' --no-run '*)
        # The build beside the product, on a host large enough: it has no staged node yet.
        test -z "${EMBER_TEST_NIMBUS:-}"
        case "$FIXTURE_MODE" in fails|killed|no-kill)
            # A helper with a new parent and no hold on the output, then the compiler.
            (sleep 60 < /dev/null > /dev/null 2>&1 & echo $! > .git/helper)
            sleep 60 &
            echo $! > .git/compiler
            wait
        esac
        exit 0
        ;;
    esac
    case " $* " in
    *' --profile pr '*)
        suite=main
        printf 'replacement node\n' > "$FIXTURE_ARTIFACT"
        ;;
    *) suite=companion;;
    esac
    printf '%s' "${EMBER_TEST_NIMBUS:-}" > ".git/$suite"
    case "$EMBER_TEST_NIMBUS" in /*) ;; *) exit 92 ;; esac
    test -x "$EMBER_TEST_NIMBUS"
    test "$(cat "$EMBER_TEST_NIMBUS")" = 'built node'
    ;;
*) exit 91;;
esac
"#,
    )
    .map_err(|e| e.to_string())?;
    std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755))
        .map_err(|e| e.to_string())?;
    let path = if mode == "no-kill" {
        path_without_kill(&fixture.join("bin"))?
    } else {
        std::env::var_os("PATH").unwrap_or_default()
    };
    let output = Command::new(env!("CARGO_BIN_EXE_xtask"))
        // Plain `check pr` defers the companion on this diff unless it is named (#5840).
        .args(["check", "pr", "--base", "HEAD", "--only", "test,test-lane-mock"])
        .current_dir(dir)
        .env("CARGO", cargo)
        .env("CARGO_TARGET_DIR", dir.join("target"))
        .env("FIXTURE_ARTIFACT", &artifact)
        .env_remove("EMBER_TEST_NIMBUS")
        .env("FIXTURE_MODE", mode)
        .env_remove("TESTSLOT")
        .env("PATH", path)
        .output()
        .map_err(|e| e.to_string())?;
    assert!(fixture.join("build-started").is_file(), "{output:?}");
    Ok((output, artifact))
}

#[test]
fn steps_share_one_staged_dev_node_until_both_suites_exit() -> Result<(), String> {
    let scratch = scratch_store("stage-dev-node")?;
    let dir = &scratch.0;
    let mut previous = None;
    for count in 1..=2 {
        let (output, artifact) = dev_node_gate(dir, "valid")?;
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            std::fs::read_to_string(dir.join(".git/build-started"))
                .map_err(|e| e.to_string())?
                .lines()
                .count(),
            count
        );
        let staged = |suite| {
            std::fs::read_to_string(dir.join(".git").join(suite))
                .map(PathBuf::from)
                .map_err(|e| e.to_string())
        };
        let path = staged("main")?;
        assert_eq!(path, staged("companion")?);
        assert!(path.starts_with(std::env::temp_dir()));
        assert!(!path.starts_with(dir.join("target")));
        assert!(!path.parent().unwrap().exists(), "{}", path.display());
        assert_ne!(previous.as_ref(), Some(&path));
        previous = Some(path);
        assert_eq!(
            std::fs::read_to_string(artifact).map_err(|e| e.to_string())?,
            "replacement node\n"
        );
    }
    resumed_batch_node(&["fresh"])
}

/// Whether `check pr` builds the tests beside the product here: 32 CPUs and 61 GiB.
fn builds_overlap_here() -> bool {
    let memory_kib = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|text| {
            let line = text.lines().find_map(|l| l.strip_prefix("MemTotal:"))?;
            line.split_whitespace().next()?.parse::<u64>().ok()
        })
        .unwrap_or(0);
    std::thread::available_parallelism().is_ok_and(|cpus| cpus.get() >= 32)
        && memory_kib >= 61 << 20
}

/// Runs the gate in `mode` and requires that the test build was up, and that its compiler and
/// its helper are gone long before their own 60 s are over.
fn canceled_build(mode: &str) -> Result<std::process::Output, String> {
    let scratch = scratch_store(mode)?;
    let dir = &scratch.0;
    let start = std::time::Instant::now();
    let (output, _) = dev_node_gate(dir, mode)?;
    assert!(!output.status.success(), "{output:?}");
    if !builds_overlap_here() {
        println!("{mode}: this host builds in turn, so no cancel to check");
        return Ok(output);
    }
    for name in ["compiler", "helper"] {
        let pid = std::fs::read_to_string(dir.join(".git").join(name))
            .map_err(|e| format!("the test build never ran: {name}: {e}"))?;
        // The system reaps a killed process a moment after the gate ends.
        loop {
            let alive = Command::new("kill")
                .args(["-0", pid.trim()])
                .output()
                .map_err(|e| e.to_string())?;
            if !alive.status.success() {
                break;
            }
            assert!(start.elapsed().as_secs() < 30, "{name} {pid} still runs");
            std::thread::park_timeout(std::time::Duration::from_millis(50));
        }
    }
    let seconds = start.elapsed().as_secs();
    assert!(seconds < 30, "the build ended by itself after {seconds} s");
    Ok(output)
}

/// A product build that fails ends the test build beside it with everything it started. On a
/// smaller host the test build never starts.
#[test]
fn a_failed_product_build_leaves_no_test_compiler() -> Result<(), String> {
    let output = canceled_build("fails")?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("step build-test-dev-node: FAIL"),
        "{output:?}"
    );
    assert!(stdout.contains("step test: not run"), "{output:?}");
    Ok(())
}

/// The build still ends when no signal can be sent, as at the process limit.
#[test]
fn a_cancel_without_a_kill_command_leaves_no_test_compiler() -> Result<(), String> {
    canceled_build("no-kill").map(drop)
}

/// A signal to xtask alone ends the test build beside the product build.
#[test]
fn a_killed_gate_leaves_no_test_compiler() -> Result<(), String> {
    use std::os::unix::process::ExitStatusExt as _;

    let output = canceled_build("killed")?;
    assert_eq!(output.status.signal(), Some(15), "{output:?}");
    Ok(())
}

/// The line of a step skipped for a missing tool (#6163).
fn tool_skip(label: &str, tool: &str) -> String {
    format!(
        "step {label}: skipped: tool {tool} not installed; install: {}",
        xtask::check::install_command(tool)
    )
}

/// #6163 C2: a step whose optional tool is missing is skipped with the install command, the later
/// steps still run and the gate passes. `check pr` and its `--rules` and `--train` plans classify
/// the steps; `check batch` plans its own steps and combines them with the train's. The tools
/// have no tier entry, as on a fresh gate host, and no pin is read.
#[test]
fn missing_optional_tool_skips_its_step() -> Result<(), String> {
    let unlisted = "[pr]\ncargo-nextest = \"*\"\n";
    let skips = [
        tool_skip("hygiene taplo", "taplo-cli"),
        tool_skip("hygiene typos", "typos-cli"),
        tool_skip("notices", "cargo-about"),
    ];
    for args in [&[][..], &["--rules"], &["--train"]] {
        let mut stub = Stub::new(None, &["about.toml"]);
        stub.missing_tools = vec!["taplo-cli", "typos-cli", "cargo-about"];
        stub.files
            .insert(".config/tools.toml".to_owned(), unlisted.to_owned());
        let (ok, lines) = check(&mut stub, args)?;
        assert!(ok, "{args:?}: {lines:?}");
        for skip in &skips {
            assert!(lines.contains(skip), "{args:?} {skip}: {lines:?}");
        }
        let ran = stub.ran_steps();
        assert!(
            ran.iter()
                .all(|s| s.name != "hygiene" && s.name != "notices"),
            "{args:?}: {ran:?}"
        );
        assert!(
            ran.iter().any(|s| s.name == "command-table"),
            "{args:?}: {ran:?}"
        );
    }
    let mut stub = BatchStub::new(&["docs/a.md"]);
    stub.missing = vec!["taplo-cli", "typos-cli", "cargo-deny", "cargo-vet"];
    stub.files
        .insert(".config/tools.toml".to_owned(), unlisted.to_owned());
    let (ok, lines) = batch(&mut stub, &[])?;
    assert!(ok, "{lines:?}");
    for (label, tool) in [
        ("hygiene taplo", "taplo-cli"),
        ("hygiene typos", "typos-cli"),
        ("deny", "cargo-deny"),
        ("vet", "cargo-vet"),
    ] {
        let prefix = format!("step {label}: ");
        let found: Vec<&String> = lines.iter().filter(|l| l.starts_with(&prefix)).collect();
        assert_eq!(found, [&tool_skip(label, tool)], "{lines:?}");
    }
    for name in ["hygiene", "deny", "vet"] {
        assert!(ran(&stub, name).is_empty(), "{name}: {lines:?}");
    }
    assert!(!ran(&stub, "test").is_empty(), "{lines:?}");
    Ok(())
}

/// #6163 C4: nextest stays required. Missing, it fails its step and the later steps do not run,
/// while a missing optional tool beside it is still only skipped.
#[test]
fn missing_nextest_still_fails_the_gate() -> Result<(), String> {
    assert_eq!(xtask::check::REQUIRED_TOOLS, ["cargo-nextest"]);
    let failed = ": FAIL tool cargo-nextest not installed; run scripts/setup.sh";
    let mut stub = Stub::new(None, &["crates/fable/src/lib.rs"]);
    stub.missing_tools = vec!["cargo-nextest", "taplo-cli"];
    let (ok, lines) = check(&mut stub, &[])?;
    assert!(!ok, "{lines:?}");
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("step test") && l.ends_with(failed)),
        "{lines:?}"
    );
    assert!(
        lines.contains(&"step test-budget: not run".to_owned()),
        "{lines:?}"
    );
    assert!(
        lines.contains(&tool_skip("hygiene taplo", "taplo-cli")),
        "{lines:?}"
    );
    assert!(stub.ran_steps().iter().all(|s| s.name != "test"));
    let mut stub = BatchStub::new(&["docs/a.md"]);
    stub.missing = vec!["cargo-nextest"];
    let (ok, lines) = batch(&mut stub, &[])?;
    assert!(!ok, "{lines:?}");
    assert!(lines.iter().any(|l| l.ends_with(failed)), "{lines:?}");
    assert!(ran(&stub, "test").is_empty(), "{lines:?}");
    Ok(())
}

#[test]
fn steps_stop_before_nextest_without_a_resolved_dev_node() -> Result<(), String> {
    for (mode, expected) in [
        ("unreported", "Cargo did not report a serverd executable"),
        ("missing", "cannot stage serverd executable"),
        ("unusable", "unusable staged serverd executable"),
    ] {
        let scratch = scratch_store(mode)?;
        let dir = &scratch.0;
        let (output, _) = dev_node_gate(dir, mode)?;
        assert!(!output.status.success(), "{output:?}");
        assert!(!dir.join(".git/main").exists(), "{output:?}");
        assert!(!dir.join(".git/companion").exists(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("step build-test-dev-node: FAIL"),
            "{output:?}"
        );
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(expected),
            "{output:?}"
        );
    }
    resumed_batch_node(&["unreported", "missing", "unusable"])
}

/// #4896: a batch builds the product binary once for the main suite and the run that reads it,
/// and a resumed batch builds it again before that run, never reusing the last run's copy.
fn resumed_batch_node(modes: &[&str]) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt as _;

    let scratch = scratch_store("resume-node")?;
    let dir = &scratch.0;
    let fixture = dir.join(".git");
    let cargo = fixture.join("cargo");
    put(&cargo, r#"#!/bin/sh
set -eu
case "$1 $2" in
    'nextest --version') echo 'cargo-nextest 0.9.150' ;;
    'deny --version') echo 'cargo-deny 0.20.2' ;;
    'vet --version') echo 'cargo-vet 0.10.3' ;;
    build\ *)
        echo build >> .git/builds
        if [ "$MODE" = unreported ]; then exit 0; fi
        artifact=.git/node-$MODE
        if [ "$MODE" != missing ]; then
            echo "$MODE" > "$artifact"
            if [ "$MODE" != unusable ]; then chmod +x "$artifact"; fi
        fi
        printf '{"reason":"compiler-artifact","target":{"name":"serverd"},"executable":"%s"}\n' "$artifact"
        ;;
    'nextest run'|'run --locked')
        case " $* " in
            *" demo m2 "*) name=m2 ;;
            *" nextest run "*" --profile default "*) name=companion ;;
            *" nextest run "*) name=main ;;
            *" demo m5 "*|*" fault-scan "*) exit 0 ;;
            *) exit 90 ;;
        esac
        echo "$name" >> .git/consumers
        echo "$*" >> .git/commands
        case "$EMBER_TEST_NIMBUS" in /*) ;; *) exit 91 ;; esac
        test -x "$EMBER_TEST_NIMBUS"
        test "$(cat "$EMBER_TEST_NIMBUS")" = "$MODE"
        echo "$EMBER_TEST_NIMBUS" > ".git/$name"
        echo "$EMBER_TEST_NIMBUS" >> .git/paths
        ;;
    *) exit 92 ;;
esac
"#).map_err(|e| e.to_string())?;
    std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755))
        .map_err(|e| e.to_string())?;
    let path = std::env::join_paths(
        std::iter::once(fixture.clone())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .map_err(|e| e.to_string())?;
    let run = |mode: &str, args: &[&str]| {
        for name in ["builds", "consumers", "commands", "paths"] {
            put(&fixture.join(name), "").map_err(|e| e.to_string())?;
        }
        Command::new(env!("CARGO_BIN_EXE_xtask"))
            .current_dir(dir)
            .args(["check", "batch", "--base", "HEAD"])
            .args(args)
            .env_remove("TESTSLOT")
            .env_remove("EMBER_TEST_NIMBUS")
            .env("CARGO", &cargo)
            .env("CARGO_TARGET_DIR", dir.join("target"))
            .env("PATH", &path)
            .env("MODE", mode)
            .output()
            .map_err(|e| e.to_string())
    };
    let read = |name| std::fs::read_to_string(fixture.join(name)).map_err(|e| e.to_string());
    let initial = run("initial", &["--only", "test,demo-m2"])?;
    let log = format!(
        "{}\n{}",
        String::from_utf8_lossy(&initial.stdout),
        String::from_utf8_lossy(&initial.stderr)
    );
    if log.contains("the batch needs at least") {
        // The real batch command refuses small hosts before it can plan any steps.
        return Ok(());
    }
    assert!(initial.status.success(), "{log}");
    assert!(
        log.contains("progress: step build-test-dev-node: ok"),
        "{log}"
    );
    assert_eq!(read("builds")?, "build\n");
    // The batch runs the workspace `test`, any train-qualified `test train-<digest>` and the beside
    // companion `test-lane-mock`. The companion runs beside `test`, so compare as a sorted multiset.
    let mains = log
        .lines()
        .filter_map(|line| line.strip_prefix("progress: step "))
        .filter_map(|rest| rest.split(": ok").next().filter(|_| rest.contains(": ok")))
        .filter(|label| *label == "test" || label.starts_with("test train-"))
        .count();
    assert!(mains >= 1, "{log}");
    let mut consumers: Vec<String> = read("consumers")?.lines().map(str::to_owned).collect();
    consumers.sort();
    let mut expected = vec!["companion".to_owned(), "m2".to_owned()];
    expected.extend(std::iter::repeat_n("main".to_owned(), mains));
    expected.sort();
    assert_eq!(consumers, expected, "{log}\n{}", read("commands")?);
    let commands = read("commands")?;
    let mut seen = std::collections::BTreeSet::new();
    for command in commands.lines() {
        assert!(
            seen.insert(command),
            "command ran twice: {command}\n{commands}"
        );
    }
    // Every invocation reads the one staged binary, not just the last writer of `.git/<name>`.
    let previous = read("m2")?;
    let paths = read("paths")?;
    assert_eq!(paths.lines().count(), expected.len(), "{paths}");
    assert!(paths.lines().all(|path| path == previous.trim()), "{paths}");
    assert_eq!(read("main")?, previous);
    assert_eq!(read("companion")?, previous);
    assert!(!std::path::Path::new(previous.trim()).exists());
    put(&fixture.join("resume"), &log).map_err(|e| e.to_string())?;
    for mode in modes {
        let output = run(mode, &["--from", "demo-m2", "--resume", ".git/resume"])?;
        assert_eq!(read("builds")?, "build\n", "{output:?}");
        if *mode == "fresh" {
            assert!(output.status.success(), "{output:?}");
            assert_eq!(read("consumers")?, "m2\n");
            let fresh = read("m2")?;
            assert_ne!(fresh, previous);
            assert!(!std::path::Path::new(fresh.trim()).exists());
        } else {
            assert!(!output.status.success(), "{output:?}");
            assert!(
                String::from_utf8_lossy(&output.stdout).contains("step build-test-dev-node: FAIL"),
                "{output:?}"
            );
            assert!(read("consumers")?.is_empty(), "{output:?}");
        }
    }
    Ok(())
}
