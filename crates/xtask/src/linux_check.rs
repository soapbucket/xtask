//! `cargo xtask check linux [pr|batch]`: the per-PR or batch gate inside the builder image.
//!
//! The wrapper builds `docker/Dockerfile.builder` under a tag derived from every build input and
//! then runs `scripts/factory-env.sh cargo xtask check <tier>` in a container that mounts the
//! repository at `/work` and one named volume at `/work/target`. The named volume keeps Linux
//! artifacts out of the host `target/`.
//!
//! Network policy: the container uses Docker's default network. Cargo needs it on the first run
//! to fetch the locked crates, the same as a cloud session after `scripts/setup.sh`. No test and
//! no `check pr` step needs Docker or the network; this wrapper is manual only.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

use thiserror::Error;

use crate::container_common::{ContainerError, context_files, input_digest};

/// The gate tier the container runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinuxTier {
    /// `check pr`, the default.
    Pr,
    /// `check batch`.
    Batch,
}

impl LinuxTier {
    /// The word that follows `cargo xtask check` in the container.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pr => "pr",
            Self::Batch => "batch",
        }
    }

    /// Parses `pr` or `batch`; anything else is refused with its own value named.
    ///
    /// # Errors
    ///
    /// Returns [`LinuxCheckError::UnsupportedTier`] for `heavy` and every other value.
    pub fn parse(value: &str) -> Result<Self, LinuxCheckError> {
        match value {
            "pr" => Ok(Self::Pr),
            "batch" => Ok(Self::Batch),
            other => Err(LinuxCheckError::UnsupportedTier {
                value: other.to_owned(),
            }),
        }
    }
}

/// The argv vectors one `check linux` run executes, build first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinuxPlan {
    /// `docker build` arguments.
    pub build: Vec<String>,
    /// `docker run` arguments.
    pub run: Vec<String>,
}

/// Why `check linux` cannot start or run.
#[derive(Debug, Error)]
pub enum LinuxCheckError {
    /// The tier is not `pr` or `batch`.
    #[error("unsupported linux tier `{value}`: use pr or batch")]
    UnsupportedTier {
        /// The refused value.
        value: String,
    },
    /// A build input cannot be read.
    #[error(transparent)]
    Input(#[from] ContainerError),
    /// The checkout path would break the `-v <repo>:/work` mount spec.
    #[error("repository path contains `:`, which docker cannot mount: {path}")]
    UnmountablePath {
        /// The refused path.
        path: String,
    },
    /// Docker is not installed.
    #[error("docker not found on PATH; install Docker, then retry")]
    MissingDocker,
    /// Docker itself failed.
    #[error("{program}: {source}")]
    Run {
        /// The program that failed.
        program: String,
        /// The underlying error.
        #[source]
        source: std::io::Error,
    },
    /// Docker exited non-zero.
    #[error("docker {} exited with {code}", argv.get(1).cloned().unwrap_or_default())]
    Exit {
        /// The argv that failed.
        argv: Vec<String>,
        /// The exit code, or 2 when a signal ended it.
        code: u8,
    },
}

/// The builder image's Dockerfile: the manifest's `paths.dockerfile`.
fn dockerfile() -> String {
    crate::config::active()
        .paths
        .dockerfile
        .clone()
        .unwrap_or_else(|| "Dockerfile".to_owned())
}

/// The build context: the Dockerfile's directory.
fn context_dir(dockerfile: &str) -> String {
    Path::new(dockerfile)
        .parent()
        .and_then(Path::to_str)
        .filter(|dir| !dir.is_empty())
        .unwrap_or(".")
        .to_owned()
}

/// The `docker build` and `docker run` argv for one plan. Pure: no test needs Docker.
#[must_use]
pub fn linux_plan(repo: &Path, tier: LinuxTier, tag: &str) -> LinuxPlan {
    let config = crate::config::active();
    let name = config
        .repo
        .env_prefix
        .to_ascii_lowercase()
        .replace('_', "-");
    let image = format!("{name}-builder:{tag}");
    let volume = format!("{name}-linux-target:/work/target");
    let dockerfile = dockerfile();
    let context = format!("{}/", context_dir(&dockerfile));
    let factory_env = config.paths.factory_env.as_deref().unwrap_or("env");
    let build = ["docker", "build", "-f", &dockerfile, "-t", &image, &context]
        .map(str::to_owned)
        .to_vec();
    let run = [
        "docker",
        "run",
        "--rm",
        "-v",
        &format!("{}:/work", repo.display()),
        "-v",
        &volume,
        "-w",
        "/work",
        &image,
        factory_env,
        "cargo",
        "xtask",
        "check",
        tier.as_str(),
    ]
    .map(str::to_owned)
    .to_vec();
    LinuxPlan { build, run }
}

/// The image tag for `root`: the first 12 hex characters of the `container_common` input digest over every file in
/// the `docker/` build context plus `scripts/factory-env.sh`, `rust-toolchain.toml` and
/// `.config/tools.toml`. The hashed names are relative to `root`, so two checkouts of the same
/// content share a tag and only a content change rebuilds.
///
/// # Errors
///
/// Returns [`ContainerError`] when a context file cannot be read, a symlink appears in the
/// context, or a length does not fit.
pub fn image_tag(root: &Path) -> Result<String, ContainerError> {
    let config = crate::config::active();
    let mut files: Vec<PathBuf> = Vec::new();
    for file in context_files(&root.join(context_dir(&dockerfile())))? {
        let Ok(relative) = file.strip_prefix(root) else {
            return Err(ContainerError::OutsideRoot {
                path: file,
                root: root.to_path_buf(),
            });
        };
        files.push(relative.to_path_buf());
    }
    files.extend(config.paths.factory_env.iter().map(PathBuf::from));
    files.push(PathBuf::from("rust-toolchain.toml"));
    files.push(PathBuf::from(&config.paths.tools));
    let digest = input_digest(root, &files)?;
    Ok(digest.get(..12).unwrap_or(&digest).to_owned())
}

/// True when `program` is an executable file on `path`.
#[must_use]
pub fn on_path(program: &str, path: Option<&OsStr>) -> bool {
    let Some(path) = path else {
        return false;
    };
    std::env::split_paths(path).any(|dir| {
        let candidate = dir.join(program);
        candidate.is_file()
            && std::fs::metadata(&candidate).is_ok_and(|m| {
                use std::os::unix::fs::PermissionsExt as _;
                m.permissions().mode() & 0o111 != 0
            })
    })
}

/// Runs the plan, stopping before the container when Docker is absent. The tag is computed from
/// `root` and the repository is mounted into `/work`, so a run from a subtree still mounts the
/// whole checkout.
///
/// # Errors
///
/// Returns [`LinuxCheckError`] when the tag cannot be computed, Docker is missing, or a Docker
/// command fails.
pub fn execute(root: &Path, tier: LinuxTier, path: Option<&OsStr>) -> Result<(), LinuxCheckError> {
    if !on_path("docker", path) {
        return Err(LinuxCheckError::MissingDocker);
    }
    let repo = root.canonicalize().map_err(|source| LinuxCheckError::Run {
        program: "docker".to_owned(),
        source,
    })?;
    if repo.to_string_lossy().contains(':') {
        return Err(LinuxCheckError::UnmountablePath {
            path: repo.display().to_string(),
        });
    }
    let tag = image_tag(&repo)?;
    let plan = linux_plan(&repo, tier, &tag);
    for argv in [&plan.build, &plan.run] {
        run_command(&repo, argv)?;
    }
    Ok(())
}

/// Runs `argv` from `dir`, so the relative `-f` and context arguments resolve against the
/// repository the inputs were hashed from.
fn run_command(dir: &Path, argv: &[String]) -> Result<(), LinuxCheckError> {
    let (program, rest) = argv.split_first().ok_or_else(|| LinuxCheckError::Run {
        program: "docker".to_owned(),
        source: std::io::Error::new(std::io::ErrorKind::InvalidInput, "empty argv"),
    })?;
    let status = Command::new(program)
        .args(rest)
        .current_dir(dir)
        .status()
        .map_err(|source| LinuxCheckError::Run {
            program: program.clone(),
            source,
        })?;
    if status.success() {
        return Ok(());
    }
    Err(LinuxCheckError::Exit {
        argv: argv.to_vec(),
        code: status
            .code()
            .and_then(|c| u8::try_from(c).ok())
            .unwrap_or(2),
    })
}

/// Parses `[pr|batch]`, defaults to `pr`, and runs the plan. Returns the process exit code, 0
/// when both Docker commands succeed.
///
/// # Errors
///
/// Returns [`LinuxCheckError`] for an unsupported tier, a build input that cannot be hashed, a
/// missing Docker or a failed Docker command.
pub fn run(args: &[String], root: &Path) -> Result<u8, LinuxCheckError> {
    let tier = match args {
        [] => LinuxTier::Pr,
        [value] => LinuxTier::parse(value)?,
        _ => {
            return Err(LinuxCheckError::UnsupportedTier {
                value: args.join(" "),
            });
        }
    };
    execute(root, tier, std::env::var_os("PATH").as_deref())?;
    Ok(0)
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "tests write scratch files synchronously, outside any Tokio worker"
)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    #[test]
    fn tiers_parse_only_pr_and_batch() {
        assert!(matches!(LinuxTier::parse("pr"), Ok(LinuxTier::Pr)));
        assert!(matches!(LinuxTier::parse("batch"), Ok(LinuxTier::Batch)));
        for value in ["heavy", "", "Pr", "batch --all"] {
            let error = LinuxTier::parse(value).expect_err("refused");
            assert!(
                matches!(
                    &error,
                    LinuxCheckError::UnsupportedTier { value: named } if named == value
                ),
                "{error}"
            );
        }
    }

    #[test]
    fn the_path_lookup_needs_an_executable_file() {
        let dir = crate::tempdir::TempDir::with_prefix("path").expect("temp dir");
        let program = dir.path().join("docker");
        std::fs::write(&program, "#!/bin/sh\nexit 0\n").expect("write stub");
        assert!(
            !on_path("docker", Some(dir.path().as_os_str())),
            "not executable"
        );
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        assert!(on_path("docker", Some(dir.path().as_os_str())));
        assert!(!on_path("podman", Some(dir.path().as_os_str())));
        assert!(!on_path("docker", None));
        assert!(!on_path("docker", Some(OsStr::new(""))));
    }
}
