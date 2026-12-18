//! Host calibration schema and drift comparator (#4055).
//!
//! Benchmarks and experiments capture [`HostCalibration`] readings before and after each measured
//! run via `cargo xtask host-probe`, and compare pairs with `cargo xtask host-drift` so host noise
//! (CPU boost state, memory bandwidth throttling, noisy neighbors, or spot instance replacement)
//! is separated from real code changes.
//!
//! Drift bands:
//! - `<= 5%` on all three probes with matching `arch` and `kernel_tier`: [`DriftStatus::Ok`]
//!   (exit 0).
//! - `> 5%` and `<= 15%`: [`DriftStatus::Warn`] (marked `host-drift`, stderr warning, exit 0).
//! - `> 15%`, or mismatched `arch` or `kernel_tier`: [`DriftStatus::Fail`] (marked `host-drift`,
//!   exit 2 unless `--allow-host-drift`).

use std::fmt;
use std::path::Path;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Current JSON schema version for [`HostCalibration`].
pub const SCHEMA_VERSION: u32 = 1;

/// Maximum relative drift percent treated as clean (`<= 5%`).
pub const WARN_DRIFT_PCT: f64 = 5.0;

/// Maximum relative drift percent treated as warning-only (`<= 15%`). Above this fails.
pub const FAIL_DRIFT_PCT: f64 = 15.0;

/// Upper bound on a calibration JSON file read from disk (1 MiB).
pub const MAX_CALIBRATION_BYTES: u64 = 1024 * 1024;

/// Tolerance for floating-point consistency checks inside [`RunCalibration::validate`].
const DRIFT_FLOAT_TOL: f64 = 1e-9;

/// Validation, parsing, or I/O errors for host calibration files.
#[derive(Debug, Error)]
pub enum CalibrationError {
    /// Reading a calibration file failed.
    #[error("{path}: {source}")]
    Io {
        /// File path.
        path: String,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },
    /// File exceeded [`MAX_CALIBRATION_BYTES`].
    #[error("{path}: file size {bytes} bytes exceeds limit {limit}")]
    FileTooLarge {
        /// File path.
        path: String,
        /// Observed size in bytes.
        bytes: u64,
        /// Maximum allowed size in bytes.
        limit: u64,
    },
    /// JSON decoding failed.
    #[error("invalid host calibration JSON: {0}")]
    Json(#[from] serde_json::Error),
    /// `schema_version` does not match [`SCHEMA_VERSION`].
    #[error("unsupported host calibration schema_version {found} (expected {expected})")]
    UnsupportedSchemaVersion {
        /// Version found in the input.
        found: u32,
        /// Version supported by this binary.
        expected: u32,
    },
    /// A required or present string metadata field was empty or whitespace-only.
    #[error("host calibration field `{field}` must not be empty")]
    EmptyField {
        /// Field name.
        field: &'static str,
    },
    /// `vcpus` was zero.
    #[error("host calibration field `vcpus` must be at least 1")]
    InvalidVcpus,
    /// A numeric throughput reading was non-finite or non-positive.
    #[error("host calibration metric `{metric}` must be finite and > 0, got {value}")]
    InvalidMetric {
        /// Metric name.
        metric: &'static str,
        /// Observed invalid value.
        value: f64,
    },
    /// Embedded [`DriftReport`] disagrees with [`compare`] on `before` and `after`.
    #[error("inconsistent host calibration drift report: {detail}")]
    InconsistentDrift {
        /// First mismatch found between the embedded and recomputed drift reports.
        detail: String,
    },
}

/// One point-in-time host calibration reading from the 3-probe harness.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostCalibration {
    /// Schema version; must equal [`SCHEMA_VERSION`] (`1`).
    pub schema_version: u32,
    /// Target CPU architecture (`std::env::consts::ARCH`, e.g. `aarch64`, `x86_64`).
    pub arch: String,
    /// Active SIMD kernel tier the workspace reports (`scalar`, `neon`, `avx512`).
    pub kernel_tier: String,
    /// CPU model string detected from the host, or `"unknown"`.
    pub cpu_model: String,
    /// Available logical CPU count (`>= 1`).
    pub vcpus: u32,
    /// Integer CRC-32C throughput over a 64 KiB L1-resident buffer, in GB/s (`1e9` bytes/s).
    pub int_crc_gbps: f64,
    /// SIMD `dot_f32` throughput over 1,024-dim L1-resident slices, in GFLOPS (`1e9` FLOPs/s).
    pub simd_dot_gflops: f64,
    /// Sequential `u64` stream throughput over a non-zero 128 MiB buffer, in GB/s (`1e9` bytes/s).
    pub mem_stream_gbps: f64,
    /// Optional cloud instance type (e.g. `c8g.4xlarge`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_type: Option<String>,
    /// Optional cloud instance id (e.g. `i-0123456789abcdef0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    /// Optional cloud availability zone (e.g. `us-east-1a`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub az: Option<String>,
    /// Optional operating system kernel string.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_kernel: Option<String>,
}

impl HostCalibration {
    /// Validates every field of this calibration reading.
    ///
    /// # Errors
    ///
    /// Returns a [`CalibrationError`] when the schema version is unsupported, a required or
    /// present string field is blank, `vcpus` is zero, or any probe throughput is non-finite or
    /// not strictly positive.
    pub fn validate(&self) -> Result<(), CalibrationError> {
        if self.schema_version != SCHEMA_VERSION {
            return Err(CalibrationError::UnsupportedSchemaVersion {
                found: self.schema_version,
                expected: SCHEMA_VERSION,
            });
        }
        for (field, value) in [
            ("arch", self.arch.as_str()),
            ("kernel_tier", self.kernel_tier.as_str()),
            ("cpu_model", self.cpu_model.as_str()),
        ] {
            if value.trim().is_empty() {
                return Err(CalibrationError::EmptyField { field });
            }
        }
        for (field, value) in [
            ("instance_type", self.instance_type.as_deref()),
            ("instance_id", self.instance_id.as_deref()),
            ("az", self.az.as_deref()),
            ("os_kernel", self.os_kernel.as_deref()),
        ] {
            if let Some(text) = value
                && text.trim().is_empty()
            {
                return Err(CalibrationError::EmptyField { field });
            }
        }
        if self.vcpus == 0 {
            return Err(CalibrationError::InvalidVcpus);
        }
        for (metric, value) in [
            ("int_crc_gbps", self.int_crc_gbps),
            ("simd_dot_gflops", self.simd_dot_gflops),
            ("mem_stream_gbps", self.mem_stream_gbps),
        ] {
            if !value.is_finite() || value <= 0.0 {
                return Err(CalibrationError::InvalidMetric { metric, value });
            }
        }
        Ok(())
    }

    /// Parses and validates a [`HostCalibration`] from a JSON string.
    ///
    /// # Errors
    ///
    /// Returns [`CalibrationError::Json`] on invalid JSON or unknown fields, or a validation error.
    pub fn parse_json(text: &str) -> Result<Self, CalibrationError> {
        let reading: Self = serde_json::from_str(text)?;
        reading.validate()?;
        Ok(reading)
    }

    /// Reads, bounds-checks, parses, and validates a [`HostCalibration`] JSON file.
    ///
    /// # Errors
    ///
    /// Returns [`CalibrationError::Io`], [`CalibrationError::FileTooLarge`],
    /// [`CalibrationError::Json`], or a validation error.
    pub fn read_file(path: &Path) -> Result<Self, CalibrationError> {
        use std::io::Read as _;

        let io = |source: std::io::Error| CalibrationError::Io {
            path: path.display().to_string(),
            source,
        };
        let file = std::fs::File::open(path).map_err(io)?;
        let meta = file.metadata().map_err(io)?;
        if meta.len() > MAX_CALIBRATION_BYTES {
            return Err(CalibrationError::FileTooLarge {
                path: path.display().to_string(),
                bytes: meta.len(),
                limit: MAX_CALIBRATION_BYTES,
            });
        }
        let mut bytes = Vec::new();
        file.take(MAX_CALIBRATION_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(io)?;
        let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if len > MAX_CALIBRATION_BYTES {
            return Err(CalibrationError::FileTooLarge {
                path: path.display().to_string(),
                bytes: len,
                limit: MAX_CALIBRATION_BYTES,
            });
        }
        let text = String::from_utf8(bytes)
            .map_err(|e| io(std::io::Error::new(std::io::ErrorKind::InvalidData, e)))?;
        Self::parse_json(&text)
    }

    /// Renders a stable single-line summary for logs, result files, and shell comparators.
    #[must_use]
    pub fn summary_line(&self) -> String {
        let sanitize = |s: &str| s.replace(['\n', '\r', '"'], " ");
        let mut line = format!(
            "host-probe schema={} arch={} kernel_tier={} vcpus={} int_crc_gbps={:.3} simd_dot_gflops={:.3} mem_stream_gbps={:.3} cpu_model=\"{}\"",
            self.schema_version,
            sanitize(&self.arch),
            sanitize(&self.kernel_tier),
            self.vcpus,
            self.int_crc_gbps,
            self.simd_dot_gflops,
            self.mem_stream_gbps,
            sanitize(&self.cpu_model),
        );
        if let Some(ref v) = self.instance_type {
            line.push_str(" instance_type=");
            line.push_str(&sanitize(v));
        }
        if let Some(ref v) = self.instance_id {
            line.push_str(" instance_id=");
            line.push_str(&sanitize(v));
        }
        if let Some(ref v) = self.az {
            line.push_str(" az=");
            line.push_str(&sanitize(v));
        }
        if let Some(ref v) = self.os_kernel {
            line.push_str(" os_kernel=\"");
            line.push_str(&sanitize(v));
            line.push('"');
        }
        line
    }
}

/// Overall drift classification between two [`HostCalibration`] readings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DriftStatus {
    /// All probes within `<= 5%` on matching `arch` and `kernel_tier`.
    Ok,
    /// At least one probe drifted `> 5%` and `<= 15%` (marked `host-drift`, warn + exit 0).
    Warn,
    /// At least one probe drifted `> 15%`, or `arch` / `kernel_tier` changed (marked `host-drift`,
    /// exit 2 unless `--allow-host-drift`).
    Fail,
}

impl DriftStatus {
    /// Fixed label for reports and diagnostics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Fail => "fail",
        }
    }
}

impl fmt::Display for DriftStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Per-probe drift breakdown.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetricDrift {
    /// Metric key (`int_crc_gbps`, `simd_dot_gflops`, or `mem_stream_gbps`).
    pub metric: String,
    /// Value from the `before` reading.
    pub before: f64,
    /// Value from the `after` reading.
    pub after: f64,
    /// Signed percent change: `(after - before) / before * 100.0`.
    pub delta_pct: f64,
    /// Absolute percent change: `|delta_pct|`.
    pub abs_drift_pct: f64,
    /// Classification for this single metric.
    pub status: DriftStatus,
}

/// Full comparison result between `before` and `after` [`HostCalibration`] readings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DriftReport {
    /// Overall drift status across host identity and all three probes.
    pub status: DriftStatus,
    /// True whenever `status != DriftStatus::Ok` (marked `host-drift`).
    pub host_drift: bool,
    /// Maximum `abs_drift_pct` across the three probes.
    pub max_drift_pct: f64,
    /// True when `before.arch != after.arch`.
    pub arch_mismatch: bool,
    /// True when `before.kernel_tier != after.kernel_tier`.
    pub kernel_tier_mismatch: bool,
    /// Per-probe drift metrics in fixed order: `int_crc_gbps`, `simd_dot_gflops`,
    /// `mem_stream_gbps`.
    pub metrics: [MetricDrift; 3],
}

impl DriftReport {
    /// True when the comparison is marked `host-drift` (`Warn` or `Fail`).
    #[must_use]
    pub const fn is_host_drift(&self) -> bool {
        self.host_drift
    }

    /// Formats a compact human- and script-readable summary of the drift comparison.
    #[must_use]
    pub fn summary_line(&self) -> String {
        let mut reasons = Vec::new();
        if self.arch_mismatch {
            reasons.push("arch-mismatch".to_owned());
        }
        if self.kernel_tier_mismatch {
            reasons.push("kernel-tier-mismatch".to_owned());
        }
        for m in &self.metrics {
            reasons.push(format!("{}={:+.2}%", m.metric, m.delta_pct));
        }
        let tag = if self.host_drift { "host-drift" } else { "ok" };
        format!(
            "{tag} status={} max_drift_pct={:.2}% ({})",
            self.status,
            self.max_drift_pct,
            reasons.join(", ")
        )
    }
}

/// Before-and-after host calibration pair recorded inside benchmark JSON reports.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunCalibration {
    /// Calibration captured immediately before the measured workload.
    pub before: HostCalibration,
    /// Calibration captured immediately after the measured workload.
    pub after: HostCalibration,
    /// Comparison of `after` against `before`.
    pub drift: DriftReport,
}

impl RunCalibration {
    /// Builds a validated [`RunCalibration`] from a before/after pair.
    ///
    /// # Errors
    ///
    /// Returns a [`CalibrationError`] if either reading fails validation.
    pub fn from_pair(
        before: HostCalibration,
        after: HostCalibration,
    ) -> Result<Self, CalibrationError> {
        let drift = compare(&before, &after)?;
        Ok(Self {
            before,
            after,
            drift,
        })
    }

    /// Validates both readings and verifies that the embedded drift summary is consistent.
    ///
    /// # Errors
    ///
    /// Returns a [`CalibrationError`] when either reading is invalid or when `drift` disagrees
    /// with [`compare`]`(&self.before, &self.after)` ([`CalibrationError::InconsistentDrift`]).
    pub fn validate(&self) -> Result<(), CalibrationError> {
        let expected = compare(&self.before, &self.after)?;
        let inconsistent = |detail: String| Err(CalibrationError::InconsistentDrift { detail });
        if self.drift.status != expected.status {
            return inconsistent(format!(
                "status is {} but expected {}",
                self.drift.status, expected.status
            ));
        }
        if self.drift.host_drift != expected.host_drift {
            return inconsistent(format!(
                "host_drift is {} but expected {}",
                self.drift.host_drift, expected.host_drift
            ));
        }
        if self.drift.arch_mismatch != expected.arch_mismatch {
            return inconsistent(format!(
                "arch_mismatch is {} but expected {}",
                self.drift.arch_mismatch, expected.arch_mismatch
            ));
        }
        if self.drift.kernel_tier_mismatch != expected.kernel_tier_mismatch {
            return inconsistent(format!(
                "kernel_tier_mismatch is {} but expected {}",
                self.drift.kernel_tier_mismatch, expected.kernel_tier_mismatch
            ));
        }
        if !approx_eq(self.drift.max_drift_pct, expected.max_drift_pct) {
            return inconsistent(format!(
                "max_drift_pct is {} but expected {}",
                self.drift.max_drift_pct, expected.max_drift_pct
            ));
        }
        for (actual_m, expected_m) in self.drift.metrics.iter().zip(&expected.metrics) {
            if actual_m.metric != expected_m.metric {
                return inconsistent(format!(
                    "metric name is {:?} but expected {:?}",
                    actual_m.metric, expected_m.metric
                ));
            }
            if actual_m.status != expected_m.status {
                return inconsistent(format!(
                    "metric `{}` status is {} but expected {}",
                    expected_m.metric, actual_m.status, expected_m.status
                ));
            }
            for (field, actual_v, expected_v) in [
                ("before", actual_m.before, expected_m.before),
                ("after", actual_m.after, expected_m.after),
                ("delta_pct", actual_m.delta_pct, expected_m.delta_pct),
                (
                    "abs_drift_pct",
                    actual_m.abs_drift_pct,
                    expected_m.abs_drift_pct,
                ),
            ] {
                if !approx_eq(actual_v, expected_v) {
                    return inconsistent(format!(
                        "metric `{}` {field} is {actual_v} but expected {expected_v}",
                        expected_m.metric
                    ));
                }
            }
        }
        Ok(())
    }
}

fn approx_eq(actual: f64, expected: f64) -> bool {
    actual.is_finite() && expected.is_finite() && (actual - expected).abs() <= DRIFT_FLOAT_TOL
}

fn classify_pct(abs_drift_pct: f64) -> DriftStatus {
    if abs_drift_pct > FAIL_DRIFT_PCT {
        DriftStatus::Fail
    } else if abs_drift_pct > WARN_DRIFT_PCT {
        DriftStatus::Warn
    } else {
        DriftStatus::Ok
    }
}

fn metric_drift(metric: &'static str, before: f64, after: f64) -> MetricDrift {
    let delta_pct = ((after - before) / before) * 100.0;
    let abs_drift_pct = delta_pct.abs();
    MetricDrift {
        metric: metric.to_owned(),
        before,
        after,
        delta_pct,
        abs_drift_pct,
        status: classify_pct(abs_drift_pct),
    }
}

/// Compares two [`HostCalibration`] readings and classifies host drift.
///
/// # Errors
///
/// Returns a [`CalibrationError`] if either `before` or `after` fails [`HostCalibration::validate`].
pub fn compare(
    before: &HostCalibration,
    after: &HostCalibration,
) -> Result<DriftReport, CalibrationError> {
    before.validate()?;
    after.validate()?;

    let arch_mismatch = before.arch != after.arch;
    let kernel_tier_mismatch = before.kernel_tier != after.kernel_tier;
    let metrics = [
        metric_drift("int_crc_gbps", before.int_crc_gbps, after.int_crc_gbps),
        metric_drift(
            "simd_dot_gflops",
            before.simd_dot_gflops,
            after.simd_dot_gflops,
        ),
        metric_drift(
            "mem_stream_gbps",
            before.mem_stream_gbps,
            after.mem_stream_gbps,
        ),
    ];

    let max_drift_pct = metrics
        .iter()
        .map(|m| m.abs_drift_pct)
        .fold(0.0_f64, f64::max);

    let status = if arch_mismatch
        || kernel_tier_mismatch
        || metrics.iter().any(|m| m.status == DriftStatus::Fail)
    {
        DriftStatus::Fail
    } else if metrics.iter().any(|m| m.status == DriftStatus::Warn) {
        DriftStatus::Warn
    } else {
        DriftStatus::Ok
    };

    Ok(DriftReport {
        status,
        host_drift: status != DriftStatus::Ok,
        max_drift_pct,
        arch_mismatch,
        kernel_tier_mismatch,
        metrics,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    fn sample() -> HostCalibration {
        HostCalibration {
            schema_version: SCHEMA_VERSION,
            arch: "aarch64".to_owned(),
            kernel_tier: "neon".to_owned(),
            cpu_model: "Neoverse-V2".to_owned(),
            vcpus: 8,
            int_crc_gbps: 20.0,
            simd_dot_gflops: 40.0,
            mem_stream_gbps: 50.0,
            instance_type: Some("c8g.2xlarge".to_owned()),
            instance_id: Some("i-0123456789abcdef0".to_owned()),
            az: Some("us-east-1a".to_owned()),
            os_kernel: Some("Linux 6.8.0".to_owned()),
        }
    }

    #[test]
    fn readings_two_percent_apart_do_not_mark_host_drift() {
        let before = sample();
        let mut after = sample();
        after.int_crc_gbps = 20.4; // +2.0%
        after.simd_dot_gflops = 39.2; // -2.0%
        after.mem_stream_gbps = 51.0; // +2.0%

        let report = compare(&before, &after).unwrap();
        assert_eq!(report.status, DriftStatus::Ok);
        assert!(!report.is_host_drift());
        assert!(!report.arch_mismatch);
        assert!(!report.kernel_tier_mismatch);
        assert!((report.max_drift_pct - 2.0).abs() < 1e-9, "{report:?}");
        assert!(report.summary_line().starts_with("ok "));
    }

    #[test]
    fn readings_ten_percent_apart_mark_host_drift_warn() {
        let before = sample();
        let mut after = sample();
        after.mem_stream_gbps = 45.0; // -10.0%

        let report = compare(&before, &after).unwrap();
        assert_eq!(report.status, DriftStatus::Warn);
        assert!(report.is_host_drift());
        assert!((report.max_drift_pct - 10.0).abs() < 1e-9, "{report:?}");
        assert_eq!(report.metrics[0].status, DriftStatus::Ok);
        assert_eq!(report.metrics[1].status, DriftStatus::Ok);
        assert_eq!(report.metrics[2].status, DriftStatus::Warn);
        assert!(report.summary_line().starts_with("host-drift status=warn"));
    }

    #[test]
    fn boundary_thresholds_classify_five_and_fifteen_percent_precisely() {
        let before = sample();

        // Exactly +5.0% and -5.0% are Ok.
        let mut at_five = sample();
        at_five.int_crc_gbps = 21.0; // +5.0%
        at_five.simd_dot_gflops = 38.0; // -5.0%
        let r = compare(&before, &at_five).unwrap();
        assert_eq!(r.status, DriftStatus::Ok);
        assert!(!r.is_host_drift());

        // Just over 5% is Warn.
        let mut over_five = sample();
        over_five.int_crc_gbps = 21.02; // +5.1%
        let r = compare(&before, &over_five).unwrap();
        assert_eq!(r.status, DriftStatus::Warn);
        assert!(r.is_host_drift());

        // Exactly +15.0% and -15.0% are Warn.
        let mut at_fifteen = sample();
        at_fifteen.int_crc_gbps = 23.0; // +15.0%
        at_fifteen.simd_dot_gflops = 34.0; // -15.0%
        let r = compare(&before, &at_fifteen).unwrap();
        assert_eq!(r.status, DriftStatus::Warn);
        assert!(r.is_host_drift());

        // Just over 15% is Fail.
        let mut over_fifteen = sample();
        over_fifteen.simd_dot_gflops = 33.96; // -15.1%
        let r = compare(&before, &over_fifteen).unwrap();
        assert_eq!(r.status, DriftStatus::Fail);
        assert!(r.is_host_drift());
        assert!(r.summary_line().starts_with("host-drift status=fail"));
    }

    #[test]
    fn arch_and_kernel_tier_mismatch_fail_even_with_identical_metrics() {
        let before = sample();

        let mut diff_arch = sample();
        diff_arch.arch = "x86_64".to_owned();
        let r = compare(&before, &diff_arch).unwrap();
        assert_eq!(r.status, DriftStatus::Fail);
        assert!(r.is_host_drift());
        assert!(r.arch_mismatch);
        assert!(!r.kernel_tier_mismatch);
        assert!(r.summary_line().contains("arch-mismatch"));

        let mut diff_tier = sample();
        diff_tier.kernel_tier = "scalar".to_owned();
        let r = compare(&before, &diff_tier).unwrap();
        assert_eq!(r.status, DriftStatus::Fail);
        assert!(r.is_host_drift());
        assert!(!r.arch_mismatch);
        assert!(r.kernel_tier_mismatch);
        assert!(r.summary_line().contains("kernel-tier-mismatch"));
    }

    #[test]
    fn minimal_json_schema_round_trips_and_unknown_fields_are_refused() {
        let raw = r#"{
            "schema_version": 1,
            "arch": "x86_64",
            "kernel_tier": "avx512",
            "cpu_model": "AMD EPYC",
            "vcpus": 16,
            "int_crc_gbps": 25.5,
            "simd_dot_gflops": 80.25,
            "mem_stream_gbps": 60.0
        }"#;
        let parsed = HostCalibration::parse_json(raw).unwrap();
        assert_eq!(parsed.instance_type, None);
        assert_eq!(parsed.instance_id, None);
        assert_eq!(parsed.az, None);
        assert_eq!(parsed.os_kernel, None);

        let serialized = serde_json::to_string(&parsed).unwrap();
        assert!(!serialized.contains("instance_type"), "{serialized}");
        let again = HostCalibration::parse_json(&serialized).unwrap();
        assert_eq!(parsed, again);

        let extra = raw.replacen("\"vcpus\": 16,", "\"vcpus\": 16, \"extra\": 1,", 1);
        assert!(matches!(
            HostCalibration::parse_json(&extra),
            Err(CalibrationError::Json(_))
        ));
    }

    #[test]
    fn validation_refuses_bad_version_empty_fields_zero_vcpus_and_bad_metrics() {
        type Mutate = fn(&mut HostCalibration);
        let mut bad_ver = sample();
        bad_ver.schema_version = 2;
        assert!(matches!(
            bad_ver.validate(),
            Err(CalibrationError::UnsupportedSchemaVersion {
                found: 2,
                expected: 1
            })
        ));

        let empty_cases: [(Mutate, &str); 7] = [
            (|c| c.arch = "   ".to_owned(), "arch"),
            (|c| c.kernel_tier.clear(), "kernel_tier"),
            (|c| c.cpu_model = "\t".to_owned(), "cpu_model"),
            (|c| c.instance_type = Some(" ".to_owned()), "instance_type"),
            (|c| c.instance_id = Some(String::new()), "instance_id"),
            (|c| c.az = Some(" ".to_owned()), "az"),
            (|c| c.os_kernel = Some(String::new()), "os_kernel"),
        ];
        for (mutate, field) in empty_cases {
            let mut c = sample();
            mutate(&mut c);
            assert!(
                matches!(c.validate(), Err(CalibrationError::EmptyField { field: f }) if f == field),
                "expected EmptyField({field})"
            );
        }

        let mut zero_vcpu = sample();
        zero_vcpu.vcpus = 0;
        assert!(matches!(
            zero_vcpu.validate(),
            Err(CalibrationError::InvalidVcpus)
        ));

        for bad_val in [0.0, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut c = sample();
            c.int_crc_gbps = bad_val;
            assert!(matches!(
                c.validate(),
                Err(CalibrationError::InvalidMetric {
                    metric: "int_crc_gbps",
                    ..
                })
            ));
            let mut c = sample();
            c.simd_dot_gflops = bad_val;
            assert!(matches!(
                c.validate(),
                Err(CalibrationError::InvalidMetric {
                    metric: "simd_dot_gflops",
                    ..
                })
            ));
            let mut c = sample();
            c.mem_stream_gbps = bad_val;
            assert!(matches!(
                c.validate(),
                Err(CalibrationError::InvalidMetric {
                    metric: "mem_stream_gbps",
                    ..
                })
            ));
        }
    }

    #[test]
    fn read_file_refuses_oversized_files_and_loads_valid_json() {
        let dir = crate::tempdir::TempDir::with_prefix("gatekit-host-cal").unwrap();
        let ok_path = dir.path().join("ok.json");
        let json = serde_json::to_string_pretty(&sample()).unwrap();
        let mut f = std::fs::File::create(&ok_path).unwrap();
        f.write_all(json.as_bytes()).unwrap();
        let loaded = HostCalibration::read_file(&ok_path).unwrap();
        assert_eq!(loaded, sample());

        let big_path = dir.path().join("big.json");
        let big = std::fs::File::create(&big_path).unwrap();
        big.set_len(MAX_CALIBRATION_BYTES + 1).unwrap();
        assert!(matches!(
            HostCalibration::read_file(&big_path),
            Err(CalibrationError::FileTooLarge { .. })
        ));

        assert!(matches!(
            HostCalibration::read_file(&dir.path().join("missing.json")),
            Err(CalibrationError::Io { .. })
        ));
    }

    #[test]
    fn summary_line_contains_all_three_metrics_and_host_facts() {
        let line = sample().summary_line();
        for token in [
            "host-probe",
            "schema=1",
            "arch=aarch64",
            "kernel_tier=neon",
            "vcpus=8",
            "int_crc_gbps=20.000",
            "simd_dot_gflops=40.000",
            "mem_stream_gbps=50.000",
            "cpu_model=\"Neoverse-V2\"",
            "instance_type=c8g.2xlarge",
            "instance_id=i-0123456789abcdef0",
            "az=us-east-1a",
            "os_kernel=\"Linux 6.8.0\"",
        ] {
            assert!(line.contains(token), "missing {token} in {line}");
        }
    }

    #[test]
    fn run_calibration_validate_rejects_forged_or_inconsistent_drift() {
        let base = RunCalibration::from_pair(sample(), sample()).unwrap();
        base.validate().unwrap();

        // Forged arch change while leaving drift Ok.
        let mut forged_arch = base.clone();
        forged_arch.after.arch = "x86_64".to_owned();
        assert!(matches!(
            forged_arch.validate(),
            Err(CalibrationError::InconsistentDrift { .. })
        ));

        // Forged -80% memory drop while leaving drift Ok.
        let mut forged_drop = base.clone();
        forged_drop.after.mem_stream_gbps = 10.0;
        assert!(matches!(
            forged_drop.validate(),
            Err(CalibrationError::InconsistentDrift { .. })
        ));

        // Tampered drift booleans, max_drift_pct (including NaN), and metric fields.
        let mut cases: Vec<(&str, RunCalibration)> = Vec::new();
        let mut bad_host_drift = base.clone();
        bad_host_drift.drift.host_drift = true;
        cases.push(("host_drift", bad_host_drift));

        let mut bad_arch_flag = base.clone();
        bad_arch_flag.drift.arch_mismatch = true;
        cases.push(("arch_mismatch", bad_arch_flag));

        let mut bad_tier_flag = base.clone();
        bad_tier_flag.drift.kernel_tier_mismatch = true;
        cases.push(("kernel_tier_mismatch", bad_tier_flag));

        let mut bad_max = base.clone();
        bad_max.drift.max_drift_pct = 1.0;
        cases.push(("max_drift_pct", bad_max));

        let mut nan_max = base.clone();
        nan_max.drift.max_drift_pct = f64::NAN;
        cases.push(("nan_max_drift_pct", nan_max));

        let mut bad_metric_name = base.clone();
        bad_metric_name.drift.metrics[0].metric = "wrong".to_owned();
        cases.push(("metric_name", bad_metric_name));

        let mut bad_metric_status = base.clone();
        bad_metric_status.drift.metrics[1].status = DriftStatus::Warn;
        cases.push(("metric_status", bad_metric_status));

        let mut bad_metric_delta = base.clone();
        bad_metric_delta.drift.metrics[2].delta_pct = 0.5;
        cases.push(("metric_delta_pct", bad_metric_delta));

        let mut bad_metric_before = base;
        bad_metric_before.drift.metrics[0].before = 19.0;
        cases.push(("metric_before", bad_metric_before));

        for (label, cal) in cases {
            assert!(
                matches!(
                    cal.validate(),
                    Err(CalibrationError::InconsistentDrift { .. })
                ),
                "expected InconsistentDrift for {label}"
            );
        }
    }

    #[test]
    fn read_file_enforces_byte_cap_on_fifo_and_rejects_bad_utf8() {
        let dir = crate::tempdir::TempDir::with_prefix("gatekit-host-cal-bounded").unwrap();
        let bad_utf8 = dir.path().join("bad-utf8.json");
        std::fs::File::create(&bad_utf8)
            .unwrap()
            .write_all(&[0xFF, 0xFE, 0xFD])
            .unwrap();
        assert!(matches!(
            HostCalibration::read_file(&bad_utf8),
            Err(CalibrationError::Io { ref source, .. })
                if source.kind() == std::io::ErrorKind::InvalidData
        ));

        #[cfg(unix)]
        {
            // A finite FIFO writing MAX_CALIBRATION_BYTES + 64 bytes has metadata().len() == 0
            // and must fail with FileTooLarge (not Json after reading unboundedly).
            let fifo = dir.path().join("stream.json");
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap();
            assert!(status.success(), "mkfifo failed: {status:?}");
            let writer_path = fifo.clone();
            let writer = std::thread::spawn(move || {
                if let Ok(mut f) = std::fs::OpenOptions::new().write(true).open(&writer_path) {
                    let chunk = vec![b' '; 8192];
                    let mut remaining =
                        usize::try_from(MAX_CALIBRATION_BYTES + 64).unwrap_or(usize::MAX);
                    while remaining > 0 {
                        let n = remaining.min(chunk.len());
                        if f.write_all(&chunk[..n]).is_err() {
                            break;
                        }
                        remaining -= n;
                    }
                }
            });
            let res = HostCalibration::read_file(&fifo);
            writer.join().unwrap();
            assert!(
                matches!(
                    res,
                    Err(CalibrationError::FileTooLarge { bytes, limit, .. })
                        if bytes == MAX_CALIBRATION_BYTES + 1 && limit == MAX_CALIBRATION_BYTES
                ),
                "expected FileTooLarge on FIFO, got {res:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn read_file_enforces_byte_cap_on_dev_zero() {
        // /dev/zero has metadata().len() == 0 and would read forever without Read::take.
        assert!(matches!(
            HostCalibration::read_file(Path::new("/dev/zero")),
            Err(CalibrationError::FileTooLarge { bytes, limit, .. })
                if bytes == MAX_CALIBRATION_BYTES + 1 && limit == MAX_CALIBRATION_BYTES
        ));
    }
}
