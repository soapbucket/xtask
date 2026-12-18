#![expect(clippy::disallowed_methods, reason = "synchronous fixture setup")]

//! `cargo xtask check linux`: the docker argv stays pure and testable, the image tag follows every
//! build input, and a missing Docker is a clean exit 2. No test needs Docker.

use std::path::{Path, PathBuf};
use std::process::Command;

use xtask::linux_check::{LinuxCheckError, LinuxTier, image_tag, linux_plan};

fn names(values: &[&str]) -> Vec<String> {
    values.iter().map(|v| (*v).to_owned()).collect()
}

fn repo() -> PathBuf {
    super::root()
}

#[test]
fn plan_carries_the_exact_build_and_run_argv() {
    let repo = Path::new("/work/repo");
    let pr = linux_plan(repo, LinuxTier::Pr, "0123456789ab");
    assert_eq!(
        pr.build,
        names(&[
            "docker",
            "build",
            "-f",
            "docker/Dockerfile.builder",
            "-t",
            "fixture-builder:0123456789ab",
            "docker/",
        ])
    );
    assert_eq!(
        pr.run,
        names(&[
            "docker",
            "run",
            "--rm",
            "-v",
            "/work/repo:/work",
            "-v",
            "fixture-linux-target:/work/target",
            "-w",
            "/work",
            "fixture-builder:0123456789ab",
            "scripts/factory-env.sh",
            "cargo",
            "xtask",
            "check",
            "pr",
        ])
    );
    let batch = linux_plan(repo, LinuxTier::Batch, "0123456789ab");
    assert_eq!(batch.run.last().map(String::as_str), Some("batch"));
    assert_eq!(batch.build, pr.build);
    // The run argv carries no `-e`, so no environment value reaches the container.
    assert!(!pr.run.iter().any(|arg| arg == "-e"), "{:?}", pr.run);
}

#[test]
fn heavy_and_unknown_tiers_are_refused_with_their_value() {
    for value in ["heavy", "fuzz", "Pr", ""] {
        let error = LinuxTier::parse(value).expect_err("refused");
        assert!(
            matches!(&error, LinuxCheckError::UnsupportedTier { value: named } if named == value),
            "{error}"
        );
    }
}

/// A small root with the four kinds of build input.
fn fixture_in(prefix: &str) -> xtask::tempdir::TempDir {
    let dir = xtask::tempdir::TempDir::with_prefix(prefix).expect("temp dir");
    for (path, body) in [
        ("docker/Dockerfile.builder", "FROM scratch\n"),
        ("docker/compose.yaml", "services: {}\n"),
        ("scripts/factory-env.sh", "echo ok\n"),
        ("rust-toolchain.toml", "[toolchain]\nchannel = \"1.99.1\"\n"),
        (".config/tools.toml", "[pr]\ncargo-vet = \"0.10.3\"\n"),
    ] {
        let full = dir.path().join(path);
        std::fs::create_dir_all(full.parent().expect("parent")).expect("mkdir");
        std::fs::write(full, body).expect("write");
    }
    dir
}

fn fixture() -> xtask::tempdir::TempDir {
    fixture_in("linux")
}

#[test]
fn the_tag_follows_content_not_the_checkout_path() {
    // Two roots of identical content, with different directory names, share a tag: only an input
    // change may rebuild. A rename inside `docker/` changes the tag, because the path is hashed.
    let one = fixture_in("linux-one");
    let two = fixture_in("linux-two");
    assert_eq!(
        image_tag(one.path()).expect("tag"),
        image_tag(two.path()).expect("tag")
    );
    let before = image_tag(one.path()).expect("tag");
    std::fs::rename(
        one.path().join("docker/compose.yaml"),
        one.path().join("docker/compose-renamed.yaml"),
    )
    .expect("rename");
    assert_ne!(image_tag(one.path()).expect("tag"), before);
}

#[test]
fn the_tag_covers_every_build_input() {
    let dir = fixture();
    let base = image_tag(dir.path()).expect("tag");
    assert_eq!(base.len(), 12);
    assert!(base.chars().all(|c| c.is_ascii_hexdigit()));

    for path in [
        "docker/Dockerfile.builder",
        "docker/compose.yaml",
        "scripts/factory-env.sh",
        "rust-toolchain.toml",
        ".config/tools.toml",
    ] {
        let full = dir.path().join(path);
        let before = image_tag(dir.path()).expect("tag");
        std::fs::write(&full, format!("{path} changed\n")).expect("write");
        let after = image_tag(dir.path()).expect("tag");
        assert_ne!(before, after, "{path} must change the tag");
        std::fs::write(&full, format!("{path}\n")).expect("restore");
    }
    // A new file in the context changes the tag too, because `docker build` can see it.
    std::fs::write(dir.path().join("docker/extra"), "new\n").expect("write");
    assert_ne!(image_tag(dir.path()).expect("tag"), base);
}

#[test]
fn a_symlink_in_the_context_is_refused() {
    let dir = fixture();
    std::os::unix::fs::symlink(
        dir.path().join("docker/Dockerfile.builder"),
        dir.path().join("docker/link"),
    )
    .expect("symlink");
    let error = image_tag(dir.path()).expect_err("refused");
    assert!(error.to_string().contains("symlink"), "{error}");
}

#[test]
fn a_missing_docker_exits_two_with_a_hint() {
    let empty = xtask::tempdir::TempDir::with_prefix("nodocker").expect("temp dir");
    let out = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(["check", "linux", "pr"])
        .current_dir(repo())
        .env("PATH", empty.path())
        .output()
        .expect("run xtask");
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(said.contains("docker not found"), "{said}");
    assert!(said.contains("install"), "{said}");
}

#[test]
fn a_checkout_path_with_a_colon_is_refused_before_docker_runs() {
    use std::os::unix::fs::PermissionsExt as _;
    let bin = xtask::tempdir::TempDir::with_prefix("fakebin").expect("temp dir");
    let docker = bin.path().join("docker");
    std::fs::write(&docker, "#!/bin/sh\nexit 0\n").expect("write");
    std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let colon = fixture_in("a:b");
    let error =
        xtask::linux_check::execute(colon.path(), LinuxTier::Pr, Some(bin.path().as_os_str()))
            .expect_err("refused");
    assert!(
        matches!(error, LinuxCheckError::UnmountablePath { .. }),
        "{error}"
    );
}
