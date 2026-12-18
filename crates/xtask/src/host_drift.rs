//! `cargo xtask host-drift <before.json> <after.json> [--allow-host-drift]` (#4055): compares two
//! [`HostCalibration`] readings and classifies host drift.
//!
//! Exit codes:
//! - `0`: all probes within `<= 5%` on matching `arch` and `kernel_tier`, OR `> 5%` and `<= 15%`
//!   (with a stderr warning marking `host-drift`), OR `> 15%` / host mismatch when
//!   `--allow-host-drift` is passed (with a stderr warning).
//! - `2`: any probe `> 15%` or mismatched `arch` / `kernel_tier` without `--allow-host-drift`,
//!   or any usage, file, JSON, or schema validation error.

use std::io::Write;
use std::path::PathBuf;

use gatekit::host_calibration::{DriftStatus, HostCalibration, compare};

const USAGE: &str = "usage: cargo xtask host-drift <before.json> <after.json> [--allow-host-drift]";

/// Parsed CLI options for `cargo xtask host-drift`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    /// Calibration captured before the measured run (or reference run).
    pub before: PathBuf,
    /// Calibration captured after the measured run (or candidate run).
    pub after: PathBuf,
    /// Downgrade `> 15%` drift or `arch`/`kernel_tier` mismatch from exit 2 to warning + exit 0.
    pub allow_host_drift: bool,
}

/// Parses arguments after `host-drift`.
///
/// # Errors
///
/// Returns the usage line on missing, extra, duplicate, or unknown arguments.
pub fn parse(args: &[String]) -> Result<Options, String> {
    let mut positional: Vec<PathBuf> = Vec::new();
    let mut allow_host_drift = false;
    for arg in args {
        match arg.as_str() {
            "--allow-host-drift" => {
                if allow_host_drift {
                    return Err(format!("duplicate --allow-host-drift; {USAGE}"));
                }
                allow_host_drift = true;
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown flag {other}; {USAGE}"));
            }
            path => positional.push(PathBuf::from(path)),
        }
    }
    let mut iter = positional.into_iter();
    let Some(before) = iter.next() else {
        return Err(USAGE.to_owned());
    };
    let Some(after) = iter.next() else {
        return Err(USAGE.to_owned());
    };
    if iter.next().is_some() {
        return Err(format!("too many arguments; {USAGE}"));
    }
    Ok(Options {
        before,
        after,
        allow_host_drift,
    })
}

/// Runs `host-drift` on `args`, writing human- and script-readable output to `out` and
/// warnings/errors to `err`. Returns the process exit code (`0` or `2`).
pub fn run(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> u8 {
    let opts = match parse(args) {
        Ok(opts) => opts,
        Err(message) => {
            drop(writeln!(err, "host-drift: {message}"));
            return 2;
        }
    };
    let before = match HostCalibration::read_file(&opts.before) {
        Ok(cal) => cal,
        Err(error) => {
            drop(writeln!(err, "host-drift: {error}"));
            return 2;
        }
    };
    let after = match HostCalibration::read_file(&opts.after) {
        Ok(cal) => cal,
        Err(error) => {
            drop(writeln!(err, "host-drift: {error}"));
            return 2;
        }
    };
    let report = match compare(&before, &after) {
        Ok(report) => report,
        Err(error) => {
            drop(writeln!(err, "host-drift: {error}"));
            return 2;
        }
    };
    let summary = report.summary_line();
    match report.status {
        DriftStatus::Ok => {
            drop(writeln!(out, "host-drift: {summary}"));
            0
        }
        DriftStatus::Warn => {
            drop(writeln!(
                err,
                "host-drift: warning: {summary} (exceeds 5% band; do not count as a repeat)"
            ));
            drop(writeln!(out, "host-drift: {summary}"));
            0
        }
        DriftStatus::Fail if opts.allow_host_drift => {
            drop(writeln!(
                err,
                "host-drift: warning: {summary} (allowed by --allow-host-drift)"
            ));
            drop(writeln!(out, "host-drift: {summary} (allowed)"));
            0
        }
        DriftStatus::Fail => {
            drop(writeln!(
                err,
                "host-drift: error: {summary} (exceeds 15% limit or host mismatch; pass --allow-host-drift to override)"
            ));
            2
        }
    }
}

/// [`run`] on the process streams.
#[must_use]
pub fn exit_code(args: &[String]) -> u8 {
    run(args, &mut std::io::stdout(), &mut std::io::stderr())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gatekit::host_calibration::SCHEMA_VERSION;

    fn sample(crc: f64, dot: f64, mem: f64, arch: &str, tier: &str) -> HostCalibration {
        HostCalibration {
            schema_version: SCHEMA_VERSION,
            arch: arch.to_owned(),
            kernel_tier: tier.to_owned(),
            cpu_model: "Neoverse-V2".to_owned(),
            vcpus: 8,
            int_crc_gbps: crc,
            simd_dot_gflops: dot,
            mem_stream_gbps: mem,
            instance_type: None,
            instance_id: None,
            az: None,
            os_kernel: None,
        }
    }

    fn write_json(path: &std::path::Path, cal: &HostCalibration) {
        let mut f = std::fs::File::create(path).unwrap();
        let text = serde_json::to_string_pretty(cal).unwrap();
        f.write_all(text.as_bytes()).unwrap();
    }

    fn invoke(args: &[String]) -> (u8, String, String) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run(args, &mut out, &mut err);
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    #[test]
    fn drift_bands_return_expected_exit_codes_and_streams() {
        let dir = gatekit::tempdir::TempDir::new().unwrap();
        let before = dir.path().join("before.json");
        let ok_after = dir.path().join("ok.json");
        let warn_after = dir.path().join("warn.json");
        let fail_after = dir.path().join("fail.json");
        let arch_after = dir.path().join("arch.json");
        let tier_after = dir.path().join("tier.json");

        write_json(&before, &sample(20.0, 40.0, 50.0, "aarch64", "neon"));
        write_json(&ok_after, &sample(20.4, 39.2, 51.0, "aarch64", "neon")); // 2%
        write_json(&warn_after, &sample(20.0, 40.0, 45.0, "aarch64", "neon")); // 10%
        write_json(&fail_after, &sample(20.0, 40.0, 40.0, "aarch64", "neon")); // 20%
        write_json(&arch_after, &sample(20.0, 40.0, 50.0, "x86_64", "neon"));
        write_json(&tier_after, &sample(20.0, 40.0, 50.0, "aarch64", "scalar"));

        let s = |p: &std::path::Path| p.display().to_string();

        // <= 5% (2%): exit 0, stdout ok, stderr empty.
        let (code, out, err) = invoke(&[s(&before), s(&ok_after)]);
        assert_eq!(code, 0, "{out}{err}");
        assert!(out.contains("host-drift: ok "), "{out}");
        assert!(err.is_empty(), "{err}");

        // > 5% and <= 15% (10%): exit 0, stderr warning naming host-drift.
        let (code, out, err) = invoke(&[s(&before), s(&warn_after)]);
        assert_eq!(code, 0, "{out}{err}");
        assert!(out.contains("host-drift status=warn"), "{out}");
        assert!(
            err.contains("warning:") && err.contains("host-drift"),
            "{err}"
        );

        // > 15% (20%): exit 2 without flag.
        let (code, out, err) = invoke(&[s(&before), s(&fail_after)]);
        assert_eq!(code, 2, "{out}{err}");
        assert!(out.is_empty(), "{out}");
        assert!(
            err.contains("error:") && err.contains("--allow-host-drift"),
            "{err}"
        );

        // > 15% with --allow-host-drift: exit 0 with stderr warning.
        let (code, out, err) =
            invoke(&[s(&before), s(&fail_after), "--allow-host-drift".to_owned()]);
        assert_eq!(code, 0, "{out}{err}");
        assert!(out.contains("(allowed)"), "{out}");
        assert!(
            err.contains("warning:") && err.contains("--allow-host-drift"),
            "{err}"
        );

        // arch mismatch: exit 2, overridable with --allow-host-drift.
        let (code, _, err) = invoke(&[s(&before), s(&arch_after)]);
        assert_eq!(code, 2);
        assert!(err.contains("arch-mismatch"), "{err}");
        let (code, _, err) = invoke(&["--allow-host-drift".to_owned(), s(&before), s(&arch_after)]);
        assert_eq!(code, 0, "{err}");

        // kernel_tier mismatch: exit 2, overridable with --allow-host-drift.
        let (code, _, err) = invoke(&[s(&before), s(&tier_after)]);
        assert_eq!(code, 2);
        assert!(err.contains("kernel-tier-mismatch"), "{err}");
    }

    #[test]
    fn parse_refuses_bad_arguments() {
        for bad in [
            &[][..],
            &["a.json"][..],
            &["a.json", "b.json", "c.json"][..],
            &["a.json", "b.json", "--bogus"][..],
            &[
                "a.json",
                "b.json",
                "--allow-host-drift",
                "--allow-host-drift",
            ][..],
        ] {
            let args: Vec<String> = bad.iter().map(|s| (*s).to_owned()).collect();
            assert!(parse(&args).is_err(), "{bad:?}");
        }
    }
}
