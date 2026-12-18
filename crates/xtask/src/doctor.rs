//! `cargo xtask doctor`: the toolchain and the listed tools checked against what is installed.
//! No tool version is pinned (#6163): doctor reports the versions it finds.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

/// Result of one doctor check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// The check passed.
    Ok,
    /// The check failed; doctor exits 1.
    Fail,
    /// The check failed but does not fail doctor.
    Warn,
}

/// One printed line: status, check name, what was found and what was expected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    /// Outcome.
    pub status: Status,
    /// Check name.
    pub check: String,
    /// Value found.
    pub found: String,
    /// Value expected.
    pub expected: String,
}

impl Line {
    fn new(status: Status, check: &str, found: &str, expected: &str) -> Self {
        Self {
            status,
            check: check.to_owned(),
            found: found.to_owned(),
            expected: expected.to_owned(),
        }
    }

    fn compare(check: &str, found: &str, expected: &str) -> Self {
        let status = if found == expected {
            Status::Ok
        } else {
            Status::Fail
        };
        Self::new(status, check, found, expected)
    }

    /// Renders `ok|FAIL|warn <check> <found> <expected>`, without `<expected>` when it is empty.
    #[must_use]
    pub fn render(&self) -> String {
        let word = match self.status {
            Status::Ok => "ok",
            Status::Fail => "FAIL",
            Status::Warn => "warn",
        };
        let line = format!("{word} {} {}", self.check, self.found);
        if self.expected.is_empty() {
            line
        } else {
            format!("{line} {}", self.expected)
        }
    }
}

/// Runs `program args` and returns trimmed stdout, or the failure as text.
fn run(program: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(program)
        .args(args)
        .output()
        .map_err(|e| format!("{program}: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    } else {
        Err(format!("{program} {}: exit {}", args.join(" "), out.status))
    }
}

/// Returns the first `major.minor.patch` token in `text`.
#[must_use]
pub fn first_version(text: &str) -> Option<String> {
    text.split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .find(|t| t.split('.').filter(|p| !p.is_empty()).count() == 3 && !t.starts_with('.'))
        .map(str::to_owned)
}

/// Returns `major.minor` of a version.
#[must_use]
pub fn major_minor(version: &str) -> String {
    version.split('.').take(2).collect::<Vec<_>>().join(".")
}

fn rustc_release(vv: &str) -> String {
    vv.lines()
        .find_map(|l| l.strip_prefix("release: "))
        .unwrap_or("unknown")
        .trim()
        .to_owned()
}

/// The numeric parts of a `major.minor[.patch]` version, a suffix such as `-nightly` ignored;
/// `None` when it is not one.
fn version_parts(version: &str) -> Option<Vec<u64>> {
    let core = version.split(['-', '+', ' ']).next()?;
    core.split('.').map(|part| part.parse().ok()).collect()
}

/// Whether `channel` names an exact `major.minor.patch` release rather than a channel such as
/// `stable` or `nightly`.
#[must_use]
pub fn is_release(channel: &str) -> bool {
    version_parts(channel).is_some_and(|parts| parts.len() == 3)
}

/// Whether the version `found` is at or above `floor` (both `major.minor[.patch]`). Anything that
/// is not a version is below every floor.
#[must_use]
pub fn at_least(found: &str, floor: &str) -> bool {
    match (version_parts(found), version_parts(floor)) {
        (Some(found), Some(floor)) => found >= floor,
        _ => false,
    }
}

/// Whether a `rustup toolchain list` name is the toolchain `name`, with or without the host
/// triple. A host triple never starts with a digit, so a dated nightly such as
/// `nightly-2026-10-13-<triple>` is not the floating `nightly` channel (#6163).
#[must_use]
pub fn toolchain_listed(listed: &str, name: &str) -> bool {
    listed == name
        || listed
            .strip_prefix(name)
            .and_then(|rest| rest.strip_prefix('-'))
            .is_some_and(|triple| triple.starts_with(|c: char| c.is_ascii_alphabetic()))
}

/// Check 1: the first `rustc` on `PATH` comes from the rustup home and is the channel's release,
/// or, for a named channel such as `stable`, at or above the workspace `rust-version` floor.
#[must_use]
pub fn check_rustc(channel: &str, rust_version: &str) -> Vec<Line> {
    let found = run("rustc", &["-vV"]).map_or_else(|e| e, |vv| rustc_release(&vv));
    let release = if is_release(channel) {
        Line::compare("rustc-release", &found, channel)
    } else {
        let status = if at_least(&found, rust_version) {
            Status::Ok
        } else {
            Status::Fail
        };
        Line::new(
            status,
            "rustc-release",
            &found,
            &format!(">={rust_version}"),
        )
    };
    let mut lines = vec![release];
    let home = std::env::var("RUSTUP_HOME")
        .unwrap_or_else(|_| format!("{}/.rustup", std::env::var("HOME").unwrap_or_default()));
    let sysroot = run("rustc", &["--print", "sysroot"]).unwrap_or_else(|e| e);
    let under = Path::new(&sysroot).starts_with(&home);
    let status = if under { Status::Ok } else { Status::Fail };
    lines.push(Line::new(
        status,
        "rustc-sysroot",
        &sysroot,
        &format!("under {home}"),
    ));
    lines
}

/// Check 2: `rust-version` and clippy `msrv` agree, and with a release channel both equal its
/// major.minor. A named channel such as `stable` moves, so it is not compared (#6163).
#[must_use]
pub fn check_msrv(channel: &str, rust_version: &str, msrv: &str) -> Line {
    let want = if is_release(channel) {
        major_minor(channel)
    } else {
        rust_version.to_owned()
    };
    let found = format!("rust-version={rust_version} msrv={msrv}");
    let expected = format!("rust-version={want} msrv={want}");
    Line::compare("msrv", &found, &expected)
}

/// Check 3: the nightly of `.config/nightly-toolchain` is installed with `miri`, `rust-src` and
/// `llvm-tools`. The nightly is a batch need, so none installed at all only warns; an installed
/// one missing a component fails.
#[must_use]
pub fn check_nightly(nightly: &str) -> Vec<Line> {
    let list = run("rustup", &["toolchain", "list"]).unwrap_or_default();
    let installed = list.lines().any(|l| {
        l.split_whitespace()
            .next()
            .is_some_and(|name| toolchain_listed(name, nightly))
    });
    let mut lines = vec![Line::new(
        if installed { Status::Ok } else { Status::Warn },
        "nightly",
        if installed { nightly } else { "missing" },
        nightly,
    )];
    if installed {
        let comps = run(
            "rustup",
            &["component", "list", "--installed", "--toolchain", nightly],
        )
        .unwrap_or_default();
        for want in ["miri", "rust-src", "llvm-tools"] {
            let has = comps.lines().any(|l| l.starts_with(want));
            let status = if has { Status::Ok } else { Status::Fail };
            lines.push(Line::new(
                status,
                &format!("nightly-{want}"),
                if has { want } else { "missing" },
                want,
            ));
        }
    }
    lines
}

/// The command that prints the version of a tool named in `tools.toml`.
#[must_use]
pub fn version_command(tool: &str) -> (String, Vec<String>) {
    let version = "--version".to_owned();
    if let Some(sub) = tool.strip_prefix("cargo-") {
        ("cargo".to_owned(), vec![sub.to_owned(), version])
    } else {
        let bin = tool.strip_suffix("-cli").unwrap_or(tool);
        (bin.to_owned(), vec![version])
    }
}

/// The tiers of `tools.toml`: `check pr` uses `pr`, `check batch` also `batch`, and its
/// `--mutants` and `--fuzz` flags `on-demand`.
pub const TIERS: [&str; 3] = ["pr", "batch", "on-demand"];

/// The entries of `.config/tools.toml`: a tier name to its `tool = "*"` entries, plus any entry
/// written outside a tier section (which fails). The value is kept as written; no version is
/// pinned or compared (#6163).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ToolPins {
    tiers: BTreeMap<String, BTreeMap<String, String>>,
    untiered: BTreeMap<String, String>,
}

impl ToolPins {
    /// The pins of one tier, by tool name.
    #[must_use]
    pub fn tier(&self, tier: &str) -> Option<&BTreeMap<String, String>> {
        self.tiers.get(tier)
    }

    /// Every tier, by tier name.
    #[must_use]
    pub fn tiers(&self) -> &BTreeMap<String, BTreeMap<String, String>> {
        &self.tiers
    }

    /// Top-level pins written outside any tier section.
    #[must_use]
    pub fn untiered(&self) -> &BTreeMap<String, String> {
        &self.untiered
    }
}

/// Parses `.config/tools.toml`: `[pr]`, `[batch]` and `[on-demand]` tables of `tool = "*"`
/// entries. A top-level string is an untiered entry, kept so [`check_tools`] can refuse it.
///
/// # Errors
///
/// Names `.config/tools.toml` and the key when a value is neither a tier table nor a string pin,
/// when a section names an unknown tier, or when a tier holds a non-string pin.
pub fn parse_tools(text: &str) -> Result<ToolPins, String> {
    const FILE: &str = ".config/tools.toml";
    let table = crate::parse_table(FILE, text)?;
    let mut pins = ToolPins::default();
    for (tier, value) in &table {
        if let Some(version) = value.as_str() {
            pins.untiered.insert(tier.clone(), version.to_owned());
            continue;
        }
        let Some(section) = value.as_table() else {
            return Err(format!(
                "{FILE}: {tier} must be a table of pins or a string pin, got {}",
                value.type_str()
            ));
        };
        if !TIERS.contains(&tier.as_str()) {
            return Err(format!("{FILE}: unknown tier [{tier}]"));
        }
        let mut tier_pins = BTreeMap::new();
        for (tool, pin) in section {
            let version = pin.as_str().ok_or_else(|| {
                format!(
                    "{FILE}: {tier}.{tool} must be a version string, got {}",
                    pin.type_str()
                )
            })?;
            tier_pins.insert(tool.clone(), version.to_owned());
        }
        pins.tiers.insert(tier.clone(), tier_pins);
    }
    Ok(pins)
}

/// The `(tool, version)` pins in the `tier` section of `tools_toml`, in name order.
///
/// # Errors
///
/// Returns the [`parse_tools`] error when `tools_toml` is malformed or has a wrong value type.
pub fn tier_pins(tools_toml: &str, tier: &str) -> Result<Vec<(String, String)>, String> {
    let mut pins = parse_tools(tools_toml)?;
    Ok(pins
        .tiers
        .remove(tier)
        .map_or_default(|pins| pins.into_iter().collect()))
}

/// One listed tool: `ok tool-<name> <found>` for any installed version. A missing tool prints
/// its install command, as `FAIL` for a tool in [`crate::check::REQUIRED_TOOLS`] and as `warn`
/// for any other, whose gate step is skipped instead (#6163).
fn check_tool<F: Fn(&str) -> Option<String>>(tier: &str, tool: &str, installed: &F) -> Line {
    let check = format!("tool-{tool}");
    if !TIERS.contains(&tier) {
        return Line::new(
            Status::Fail,
            &check,
            "untiered",
            "a [pr|batch|on-demand] section",
        );
    }
    if let Some(found) = installed(tool) {
        Line::new(Status::Ok, &check, &found, "")
    } else {
        let status = if crate::check::REQUIRED_TOOLS.contains(&tool) {
            Status::Fail
        } else {
            Status::Warn
        };
        Line::new(
            status,
            &check,
            "missing",
            &crate::check::install_command(tool),
        )
    }
}

/// Renders a [`parse_tools`] error as one failing doctor line.
fn tools_parse_error(message: &str) -> Vec<Line> {
    vec![Line::new(
        Status::Fail,
        "tools",
        message,
        "tiered tool list",
    )]
}

/// Check 4: every tool in `tools.toml`, whatever its tier, with the version found (`check_tool`).
/// An entry outside a tier section fails, and so does a missing required tool; any other missing
/// tool only warns. `installed` maps a tool name to its installed version, or `None` when it
/// cannot be run.
pub fn check_tools<F: Fn(&str) -> Option<String>>(tools_toml: &str, installed: F) -> Vec<Line> {
    let pins = match parse_tools(tools_toml) {
        Ok(pins) => pins,
        Err(message) => return tools_parse_error(&message),
    };
    let mut lines: Vec<Line> = pins
        .untiered
        .keys()
        .map(|tool| check_tool("", tool, &installed))
        .collect();
    for (tier, pins) in &pins.tiers {
        lines.extend(pins.keys().map(|tool| check_tool(tier, tool, &installed)));
    }
    lines
}

/// Check 4 for one tier: the lines of the tools in `tier` only.
pub fn check_tools_in<F: Fn(&str) -> Option<String>>(
    tools_toml: &str,
    tier: &str,
    installed: F,
) -> Vec<Line> {
    let pins = match parse_tools(tools_toml) {
        Ok(pins) => pins,
        Err(message) => return tools_parse_error(&message),
    };
    pins.tier(tier).map_or_default(|pins| {
        pins.keys()
            .map(|tool| check_tool(tier, tool, &installed))
            .collect()
    })
}

/// Asks the machine for the installed version of `tool`. A `cargo-x` tool is asked as
/// `cargo x --version` first and as the `cargo-x` binary second, because some tools misread the
/// subcommand word when cargo itself runs them.
#[must_use]
pub fn installed_version(tool: &str) -> Option<String> {
    let (program, args) = version_command(tool);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let first = run(&program, &args).ok().as_deref().and_then(first_version);
    first.or_else(|| {
        tool.starts_with("cargo-")
            .then(|| run(tool, &["--version"]).ok())
            .flatten()
            .as_deref()
            .and_then(first_version)
    })
}

/// Judges the output of `docker info` (`<cpus> <bytes>`) against 4 CPUs and 8 GiB.
#[must_use]
pub fn container_line(info: Result<String, String>) -> Line {
    let Ok(info) = info else {
        return Line::new(
            Status::Warn,
            "container",
            "docker unreachable",
            ">=4 cpu >=8192MiB",
        );
    };
    let mut parts = info.split_whitespace();
    let cpus: u64 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    let bytes: u64 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    let found = format!("{cpus} cpu {}MiB", bytes / (1024 * 1024));
    let status = if cpus >= 4 && bytes >= 8 * 1024 * 1024 * 1024 {
        Status::Ok
    } else {
        Status::Warn
    };
    Line::new(status, "container", &found, ">=4 cpu >=8192MiB")
}

/// Check 5: the container runtime is reachable with at least 4 CPUs and 8 GiB. Warn only.
#[must_use]
pub fn check_container() -> Line {
    container_line(run(
        "docker",
        &["info", "--format", "{{.NCPU}} {{.MemTotal}}"],
    ))
}

/// The `toolchain.channel` of a `rust-toolchain.toml`.
///
/// # Errors
///
/// Returns a message naming the file when the table or the key is missing or not a string.
pub fn toolchain_channel(toolchain: &str) -> Result<String, String> {
    let document = crate::parse_table("rust-toolchain.toml", toolchain)?;
    let toolchain_table = document
        .get("toolchain")
        .ok_or("rust-toolchain.toml: no toolchain.channel")?;
    let toolchain_table = toolchain_table.as_table().ok_or_else(|| {
        format!(
            "rust-toolchain.toml: toolchain must be a table, got {}",
            toolchain_table.type_str()
        )
    })?;
    let channel = toolchain_table
        .get("channel")
        .ok_or("rust-toolchain.toml: no toolchain.channel")?;
    channel.as_str().map(str::to_owned).ok_or_else(|| {
        format!(
            "rust-toolchain.toml: toolchain.channel must be a string, got {}",
            channel.type_str()
        )
    })
}

/// Runs every check against the repository at `root`.
///
/// # Errors
///
/// Returns a message when a pin file is missing or malformed.
pub fn run_all(root: &Path) -> Result<Vec<Line>, String> {
    let channel = toolchain_channel(&crate::read(root, "rust-toolchain.toml")?)?;
    let rust_version = read_pin(root, "Cargo.toml", |file: CargoFile| {
        let package = file.workspace?.package?;
        package.rust_version
    })?
    .ok_or("Cargo.toml has no workspace rust-version")?;
    let msrv = read_pin(root, "clippy.toml", |file: ClippyFile| file.msrv)?
        .ok_or("clippy.toml has no msrv")?;
    let nightly = crate::read(root, &crate::config::active().paths.nightly)?;
    let tools = crate::read(root, &crate::config::active().paths.tools)?;

    let mut lines = check_rustc(&channel, &rust_version);
    lines.push(check_msrv(&channel, &rust_version, &msrv));
    lines.extend(check_nightly(nightly.trim()));
    lines.extend(check_tools(&tools, installed_version));
    lines.push(check_container());
    Ok(lines)
}

/// One pin file, read for a single string value: the other keys in it are ignored, and a wrong
/// type fails deserialization naming the file and key.
#[derive(serde::Deserialize)]
struct CargoFile {
    workspace: Option<CargoWorkspace>,
}

#[derive(serde::Deserialize)]
struct CargoWorkspace {
    package: Option<CargoPackage>,
}

#[derive(serde::Deserialize)]
struct CargoPackage {
    #[serde(rename = "rust-version")]
    rust_version: Option<String>,
}

#[derive(serde::Deserialize)]
struct ClippyFile {
    msrv: Option<String>,
}

/// Reads one string pin out of `relative` under `root`. A file that does not parse or holds a
/// non-string pin is an error naming the file and the key; a missing key gives `None`.
fn read_pin<T, F>(root: &Path, relative: &str, pick: F) -> Result<Option<String>, String>
where
    T: serde::de::DeserializeOwned,
    F: FnOnce(T) -> Option<String>,
{
    let text = crate::read(root, relative)?;
    let file = toml::from_str::<T>(&text).map_err(|e| crate::toml_error(relative, &text, &e))?;
    Ok(pick(file))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_is_found_in_tool_output() {
        assert_eq!(
            first_version("cargo-nextest 0.9.150 (abc 2026-10-01)").as_deref(),
            Some("0.9.150")
        );
        assert_eq!(first_version("no version here"), None);
    }

    #[test]
    fn a_non_string_pin_names_the_tool() {
        let lines = check_tools("[pr]\ncargo-vet = 5\n", |_| Some("5".to_owned()));
        let line = lines.first().unwrap_or_else(|| panic!("no line"));
        assert_eq!(line.status, Status::Fail);
        assert!(line.found.contains("cargo-vet"), "{line:?}");
    }

    #[test]
    fn a_line_that_is_not_a_key_value_pair_is_refused_by_file() {
        let error = parse_tools("garbage\n").unwrap_err();
        assert!(error.contains(".config/tools.toml"), "{error}");
    }

    #[test]
    fn tier_pins_returns_error_on_malformed_tools() {
        let error = tier_pins("garbage\n", "pr").unwrap_err();
        assert!(error.contains(".config/tools.toml"), "{error}");
    }

    #[test]
    fn an_empty_unknown_tier_is_refused() {
        let error = parse_tools("[typo]\n").unwrap_err();
        assert!(error.contains(".config/tools.toml"), "{error}");
        assert!(error.contains("typo"), "{error}");
        let lines = check_tools("[typo]\n", |_| None);
        let line = lines.first().unwrap_or_else(|| panic!("no line"));
        assert_eq!(line.status, Status::Fail);
        assert!(line.found.contains("typo"), "{line:?}");
    }

    #[test]
    fn run_all_refuses_wrong_type_pins() {
        let write = |root: &Path, relative: &str, text: &str| {
            let path = root.join(relative);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::io::Write::write_all(&mut std::fs::File::create(path).unwrap(), text.as_bytes())
                .unwrap();
        };
        let cases = [
            (
                "[toolchain]\nchannel = 3\n",
                "[workspace.package]\nrust-version = \"1.99\"\n",
                "msrv = \"1.99\"\n",
                "rust-toolchain.toml",
                "channel",
            ),
            (
                "[toolchain]\nchannel = \"1.99.0\"\n",
                "[workspace.package]\nrust-version = 123\n",
                "msrv = \"1.99\"\n",
                "Cargo.toml",
                "rust-version",
            ),
            (
                "[toolchain]\nchannel = \"1.99.0\"\n",
                "[workspace.package]\nrust-version = \"1.99\"\n",
                "msrv = 123\n",
                "clippy.toml",
                "msrv",
            ),
        ];
        for (toolchain, cargo, clippy, file, key) in cases {
            let dir = crate::tempdir::TempDir::with_prefix("doctor-pin").unwrap();
            write(dir.path(), "rust-toolchain.toml", toolchain);
            write(dir.path(), "Cargo.toml", cargo);
            write(dir.path(), "clippy.toml", clippy);
            write(
                dir.path(),
                ".config/nightly-toolchain",
                "nightly-2026-01-01\n",
            );
            write(dir.path(), ".config/tools.toml", "[pr]\n");
            let error = run_all(dir.path()).unwrap_err();
            assert!(error.contains(file), "{file}/{key}: {error}");
            assert!(error.contains(key), "{file}/{key}: {error}");
            assert!(
                error.contains("string") && !error.contains("has no"),
                "{file}/{key} must fail as a type error, not missing: {error}"
            );
        }
    }

    #[test]
    fn tool_names_map_to_commands() {
        assert_eq!(version_command("cargo-deny").1, ["deny", "--version"]);
        assert_eq!(version_command("taplo-cli").0, "taplo");
        assert_eq!(version_command("lychee").0, "lychee");
    }
}
