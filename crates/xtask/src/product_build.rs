//! Plans and runs the target-specific product build.

// Slice M (#3269) measured both candidate flag strings against the default target CPU,
// two runs each, on a c7i (x86-64-v4, and x86-64-v4 plus VPOPCNTDQ) and a c8g (neoverse-v2).
// Each was slower than the default on at least one row in both runs, so D334 rejects it and
// both architectures build at the default target CPU. The numbers are in
// docs/measurements/cpu-targets.md. The command and the startup check stay; the check
// follows the declared level of the build, which is none at the default target.
const X86_FLAGS: &str = "";
const ARM_FLAGS: &str = "";

/// Joins the ambient per-target flags and the product flags, skipping empty parts.
fn join_flags(existing: Option<&str>, flags: &str) -> String {
    [existing.unwrap_or(""), flags]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Cargo arguments and environment for a product build.
#[derive(Debug, PartialEq, Eq)]
pub struct Plan {
    /// Arguments passed to Cargo.
    pub args: Vec<String>,
    /// Environment overrides passed to Cargo.
    pub env: Vec<(String, String)>,
}

/// Plans the build, preserving target-specific ambient flags.
///
/// # Errors
/// Returns an error for global flags or an unsupported target.
pub fn plan(target: Option<&str>, env: &dyn Fn(&str) -> Option<String>) -> Result<Plan, String> {
    plan_for_host(target, env, std::env::consts::ARCH, std::env::consts::OS)
}

fn plan_for_host(
    target: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
    arch: &str,
    os: &str,
) -> Result<Plan, String> {
    for key in [
        "RUSTFLAGS",
        "CARGO_ENCODED_RUSTFLAGS",
        "CARGO_BUILD_RUSTFLAGS",
    ] {
        if env(key).is_some() {
            return Err(format!("{key} must not be set for a product build"));
        }
    }
    let host = match (arch, os) {
        ("x86_64", "linux") => "x86_64-unknown-linux-gnu",
        ("aarch64", "linux") => "aarch64-unknown-linux-gnu",
        _ => "",
    };
    let target = match target {
        Some(target) => target,
        None if host.is_empty() => return Err("--target is required on this host".to_owned()),
        None => host,
    };
    let flags = match target {
        "x86_64-unknown-linux-gnu" => X86_FLAGS,
        "aarch64-unknown-linux-gnu" => ARM_FLAGS,
        _ => return Err(format!("unsupported product target: {target:?}")),
    };
    let key = format!(
        "CARGO_TARGET_{}_RUSTFLAGS",
        target.replace('-', "_").to_ascii_uppercase()
    );
    let value = join_flags(env(&key).as_deref(), flags);
    let product = crate::config::active()
        .product
        .as_ref()
        .ok_or_else(|| format!("{}: build product needs a [product]", crate::config::FILE))?;
    Ok(Plan {
        args: [
            "build",
            "--locked",
            "--release",
            "-p",
            &product.package,
            "--bin",
            &product.bin,
            "--target",
            target,
        ]
        .into_iter()
        .map(str::to_owned)
        .collect(),
        env: vec![(key, value)],
    })
}

/// Parses and executes the product build command.
///
/// # Errors
/// Returns a usage, environment, or process launch error.
#[expect(clippy::print_stdout, reason = "command output")]
pub fn command(args: &[String]) -> Result<u8, String> {
    let mut target = None;
    let mut print = false;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--target" if target.is_none() => {
                target = Some(iter.next().ok_or("--target requires a value")?.as_str());
            }
            "--print-flags" if !print => print = true,
            _ => return Err(format!("unknown or repeated build product argument: {arg}")),
        }
    }
    let plan = plan(target, &|key| {
        std::env::var_os(key).map(|v| v.to_string_lossy().into_owned())
    })?;
    if print {
        for (key, value) in &plan.env {
            println!("{key}={value}");
        }
        return Ok(0);
    }
    let status = std::process::Command::new("cargo")
        .args(&plan.args)
        .envs(plan.env)
        .status()
        .map_err(|e| format!("cargo: {e}"))?;
    Ok(status
        .code()
        .and_then(|code| u8::try_from(code).ok())
        .unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use super::{join_flags, plan_for_host};

    #[test]
    fn join_flags_skips_empty_parts() {
        assert_eq!(join_flags(None, ""), "");
        assert_eq!(join_flags(Some(""), ""), "");
        assert_eq!(join_flags(Some("-C a"), ""), "-C a");
        assert_eq!(join_flags(None, "-C b"), "-C b");
        assert_eq!(join_flags(Some(""), "-C b"), "-C b");
        assert_eq!(join_flags(Some("-C a"), "-C b"), "-C a -C b");
    }

    #[test]
    fn unsupported_host_requires_target() {
        assert_eq!(
            plan_for_host(None, &|_| None, "other", "other").unwrap_err(),
            "--target is required on this host"
        );
    }
}
