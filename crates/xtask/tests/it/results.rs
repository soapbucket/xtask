//! Result manifests (`[results]`): `results record`, `results fetch`, `results check`, the
//! `fetch_results` step key and the manifest keys. Every name here is made up.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use xtask::config::{Config, ResultsConfig};
use xtask::results::{self, Fetched, Manifest};
use xtask::tempdir::TempDir;

/// The covered folder every test records.
const FOLDER: &str = "labs/alpha/results";

fn put(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    std::fs::File::create(path)
        .and_then(|mut file| file.write_all(bytes))
        .map_err(|e| format!("{}: {e}", path.display()))
}

fn bytes(path: &Path) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    std::fs::File::open(path)
        .and_then(|mut file| std::io::Read::read_to_end(&mut file, &mut out))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(out)
}

/// Every byte value, then a run long enough to cross a read buffer boundary.
fn payload() -> Vec<u8> {
    let mut out: Vec<u8> = (0..=255).collect();
    out.extend((0..3_000_000_u32).map(|i| u8::try_from(i % 251).unwrap_or(0)));
    out
}

/// A workspace root and a file store beside it, with two data files in [`FOLDER`].
struct Fixture {
    dir: TempDir,
    config: ResultsConfig,
}

impl Fixture {
    fn new() -> Result<Self, String> {
        let dir = TempDir::with_prefix("xtask-results").map_err(|e| e.to_string())?;
        let config = ResultsConfig {
            manifest: "results.toml".to_owned(),
            store: Some(format!("file://{}", dir.path().join("vault").display())),
            covered: vec!["labs/*/results".to_owned()],
        };
        let fixture = Self { dir, config };
        std::fs::create_dir_all(fixture.root()).map_err(|e| e.to_string())?;
        put(&fixture.data("run-1/out.bin"), &payload())?;
        put(&fixture.data("summary.csv"), b"cell,ns\nwarm,12\n")?;
        put(&fixture.root().join("labs/alpha/src/lib.rs"), b"\n")?;
        Ok(fixture)
    }

    fn root(&self) -> PathBuf {
        self.dir.path().join("repo")
    }

    fn data(&self, relative: &str) -> PathBuf {
        self.root().join(FOLDER).join(relative)
    }

    fn store(&self) -> PathBuf {
        self.dir.path().join("vault")
    }

    fn manifest(&self) -> Result<Manifest, String> {
        let text = std::fs::read_to_string(self.data("results.toml")).map_err(|e| e.to_string())?;
        Manifest::parse(&text, "results.toml")
    }
}

fn git(root: &Path, args: &[&str]) -> Result<(), String> {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(root)
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        ))
    }
}

#[test]
fn results_keys_parse_and_default_off() -> Result<(), String> {
    let none =
        Config::parse("schema = 1\n[[step]]\nname = \"a\"\ntier = [\"pr\"]\ncmd = [\"true\"]\n")?;
    assert_eq!(none.results, ResultsConfig::default());
    assert_eq!(none.results.manifest, "results.toml");
    assert_eq!(none.results.store, None);
    assert_eq!(none.results.covered, Vec::<String>::new());
    assert!(none.steps.iter().all(|step| !step.fetch_results));
    // With no covered folder, the check reads nothing and passes, even outside a repository.
    assert_eq!(
        results::check(Path::new("/nonexistent"), &none.results),
        Ok(Vec::new())
    );

    let set = Config::parse(
        "schema = 1\n[results]\nmanifest = \"MANIFEST.toml\"\nstore = \"s3://bucket-name/runs\"\n\
         covered = [\"labs/*/results\"]\n\
         [[step]]\nname = \"a\"\ntier = [\"pr\"]\ncmd = [\"true\"]\nfetch_results = true\n",
    )?;
    assert_eq!(set.results.manifest, "MANIFEST.toml");
    assert_eq!(set.results.store.as_deref(), Some("s3://bucket-name/runs"));
    assert_eq!(set.results.covered, ["labs/*/results"]);
    assert!(set.steps.iter().all(|step| step.fetch_results));

    for (text, key) in [
        ("[results]\nmanifest = \"a/b.toml\"\n", "results.manifest"),
        ("[results]\nstore = \"ftp://host/x\"\n", "results.store"),
        ("[results]\nstore = \"s3://\"\n", "results.store"),
        ("[results]\ncovered = [\"../up\"]\n", "results.covered"),
        ("[results]\ncoverd = []\n", "coverd"),
    ] {
        let error = Config::parse(&format!("schema = 1\n{text}"))
            .err()
            .ok_or_else(|| format!("{text} loaded"))?;
        assert!(error.contains(key), "{text}: {error}");
    }
    Ok(())
}

#[test]
fn record_then_fetch_round_trips() -> Result<(), String> {
    let fixture = Fixture::new()?;
    let root = fixture.root();
    let recorded = results::record(&root, &fixture.config, "alpha")?;
    assert_eq!(recorded.folder, FOLDER);
    assert_eq!(recorded.files, 2);
    assert_eq!(recorded.uploaded, 2);

    let manifest = fixture.manifest()?;
    let paths: Vec<&str> = manifest.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, ["run-1/out.bin", "summary.csv"]);
    let out = manifest.files.first().ok_or("the manifest lists no file")?;
    assert_eq!(out.size, u64::try_from(payload().len()).unwrap_or(0));
    assert_eq!(out.key, format!("sha256/{}", out.sha256));
    assert_eq!(
        manifest.store,
        format!("file://{}", fixture.store().display())
    );

    std::fs::remove_dir_all(fixture.data("run-1")).map_err(|e| e.to_string())?;
    std::fs::remove_file(fixture.data("summary.csv")).map_err(|e| e.to_string())?;
    let fetched = results::fetch(&root, &fixture.config, FOLDER, false)?;
    assert_eq!(
        fetched,
        Fetched {
            downloaded: 2,
            present: 0
        }
    );
    assert!(bytes(&fixture.data("run-1/out.bin"))? == payload());
    assert_eq!(bytes(&fixture.data("summary.csv"))?, b"cell,ns\nwarm,12\n");

    // A second fetch finds both files in place, and a second record stores nothing new.
    let again = results::fetch_all(&root, &fixture.config, false)?;
    assert_eq!(
        again,
        Fetched {
            downloaded: 0,
            present: 2
        }
    );
    assert_eq!(results::record(&root, &fixture.config, FOLDER)?.uploaded, 0);
    Ok(())
}

#[test]
fn fetch_refuses_a_sha256_mismatch() -> Result<(), String> {
    let fixture = Fixture::new()?;
    let root = fixture.root();
    results::record(&root, &fixture.config, "alpha")?;
    let manifest = fixture.manifest()?;
    let summary = manifest
        .files
        .iter()
        .find(|f| f.path == "summary.csv")
        .ok_or("summary.csv is not listed")?;
    // Same size, other bytes: only the digest can tell.
    put(&fixture.store().join(&summary.key), b"cell,ns\nwarm,99\n")?;
    std::fs::remove_file(fixture.data("summary.csv")).map_err(|e| e.to_string())?;

    let error = results::fetch(&root, &fixture.config, "alpha", false)
        .err()
        .ok_or("the fetch passed")?;
    assert!(error.contains("sha256 mismatch"), "{error}");
    assert!(error.contains("summary.csv"), "{error}");
    assert!(!fixture.data("summary.csv").exists());
    let left: Vec<String> = std::fs::read_dir(fixture.root().join(FOLDER))
        .map_err(|e| e.to_string())?
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        left.iter().all(|name| !name.contains("partial")),
        "{left:?}"
    );

    // A local file that differs from its entry is kept unless the fetch is forced.
    put(&fixture.data("summary.csv"), b"edited locally\n")?;
    let kept = results::fetch(&root, &fixture.config, "alpha", false)
        .err()
        .ok_or("the fetch replaced a local edit")?;
    assert!(kept.contains("differs from the manifest"), "{kept}");
    assert_eq!(bytes(&fixture.data("summary.csv"))?, b"edited locally\n");
    Ok(())
}

#[test]
fn committed_result_file_fails_check() -> Result<(), String> {
    let fixture = Fixture::new()?;
    let root = fixture.root();
    results::record(&root, &fixture.config, "alpha")?;
    put(
        &fixture.data(".gitignore"),
        b"*\n!results.toml\n!.gitignore\n",
    )?;
    git(&root, &["init", "-q"])?;
    git(&root, &["add", "-A"])?;
    assert_eq!(
        results::check(&root, &fixture.config)?,
        Vec::<String>::new()
    );

    git(&root, &["add", "-f", &format!("{FOLDER}/summary.csv")])?;
    git(&root, &["commit", "-qm", "fixture"])?;
    let problems = results::check(&root, &fixture.config)?;
    assert_eq!(problems.len(), 1, "{problems:?}");
    let problem = problems.first().ok_or("no problem")?;
    assert!(
        problem.starts_with(&format!("{FOLDER}/summary.csv: a committed data file")),
        "{problem}"
    );

    git(
        &root,
        &["rm", "-q", "--cached", &format!("{FOLDER}/summary.csv")],
    )?;
    put(
        &fixture.data("results.toml"),
        b"store = \"file:///x\"\n[[file]]\npath = \"../escape\"\nsize = 1\nsha256 = \"00\"\nkey = \"k\"\n",
    )?;
    let problems = results::check(&root, &fixture.config)?;
    assert_eq!(problems.len(), 1, "{problems:?}");
    let problem = problems.first().ok_or("no problem")?;
    assert!(problem.contains("malformed manifest"), "{problem}");
    assert!(problem.contains("file[0]"), "{problem}");
    Ok(())
}

/// A workspace the built binary runs in: a toolchain file, the manifest `xtask_toml` and
/// [`FOLDER`] with one data file.
fn workspace(dir: &Path, xtask_toml: &str) -> Result<PathBuf, String> {
    let root = dir.join("repo");
    put(&root.join(".config/xtask.toml"), xtask_toml.as_bytes())?;
    put(
        &root.join("rust-toolchain.toml"),
        b"[toolchain]\nchannel = \"stable\"\n",
    )?;
    put(&root.join(FOLDER).join("out.bin"), &payload())?;
    Ok(root)
}

fn xtask(root: &Path, args: &[&str], env: &[(&str, &Path)]) -> Result<(bool, String), String> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_xtask"));
    command
        .args(args)
        .current_dir(root)
        .env_remove("TESTSLOT")
        .env_remove("XTASK_MANIFEST");
    for (name, value) in env {
        command.env(name, value);
    }
    let out = command.output().map_err(|e| e.to_string())?;
    Ok((
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    ))
}

/// A stand-in for `aws s3 cp --only-show-errors <from> <to>` that keeps `s3://` objects under
/// `$STUB_S3`, or fails with an access error when `$STUB_S3_DENY` is set.
const STUB_AWS: &str = r#"#!/bin/sh
if [ -n "$STUB_S3_DENY" ]; then
  echo "upload failed: An error occurred (AccessDenied) when calling the PutObject operation: User: arn:aws:iam::123456789012:user/gate is not authorized" >&2
  exit 1
fi
[ "$1 $2 $3" = "s3 cp --only-show-errors" ] || exit 9
map() { case "$1" in s3://*) printf '%s/%s' "$STUB_S3" "${1#s3://}" ;; *) printf '%s' "$1" ;; esac; }
to=$(map "$5")
mkdir -p "$(dirname "$to")" && cp "$(map "$4")" "$to"
"#;

#[test]
fn an_s3_store_runs_aws_cp_and_masks_account_details() -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = TempDir::with_prefix("xtask-results-s3").map_err(|e| e.to_string())?;
    let root = workspace(
        dir.path(),
        "schema = 1\n[results]\nstore = \"s3://made-up-bucket/runs\"\ncovered = [\"labs/*/results\"]\n",
    )?;
    let stub = dir.path().join("aws");
    put(&stub, STUB_AWS.as_bytes())?;
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755))
        .map_err(|e| e.to_string())?;
    let objects = dir.path().join("objects");
    let env = [("XTASK_RESULTS_AWS", stub.as_path()), ("STUB_S3", &objects)];

    let (ok, out) = xtask(&root, &["results", "record", "alpha"], &env)?;
    assert!(ok, "{out}");
    assert!(out.contains("1 files"), "{out}");
    std::fs::remove_file(root.join(FOLDER).join("out.bin")).map_err(|e| e.to_string())?;
    let (ok, out) = xtask(&root, &["results", "fetch", "--all"], &env)?;
    assert!(ok, "{out}");
    assert!(bytes(&root.join(FOLDER).join("out.bin"))? == payload());
    let stored = std::fs::read_dir(objects.join("made-up-bucket/runs/sha256"))
        .map_err(|e| e.to_string())?
        .count();
    assert_eq!(stored, 1);

    let deny = [
        ("XTASK_RESULTS_AWS", stub.as_path()),
        ("STUB_S3_DENY", Path::new("1")),
    ];
    let (ok, out) = xtask(&root, &["results", "record", "alpha"], &deny)?;
    assert!(!ok, "{out}");
    assert!(out.contains("AccessDenied"), "{out}");
    assert!(!out.contains("123456789012"), "{out}");
    assert!(out.contains("<arn>"), "{out}");
    Ok(())
}

#[test]
fn the_results_command_checks_and_names_its_usage() -> Result<(), String> {
    let dir = TempDir::with_prefix("xtask-results-cli").map_err(|e| e.to_string())?;
    let root = workspace(
        dir.path(),
        "schema = 1\n[results]\ncovered = [\"labs/*/results\"]\n",
    )?;
    git(&root, &["init", "-q"])?;
    git(&root, &["add", "-A"])?;
    let (ok, out) = xtask(&root, &["results", "check"], &[])?;
    assert!(!ok, "{out}");
    assert!(
        out.contains("labs/alpha/results/out.bin: a committed data file"),
        "{out}"
    );
    let (ok, out) = xtask(&root, &["results", "record", "alpha"], &[])?;
    assert!(!ok && out.contains("results.store is not set"), "{out}");
    let (ok, out) = xtask(&root, &["results", "sync"], &[])?;
    assert!(!ok && out.contains("usage: cargo xtask results"), "{out}");
    Ok(())
}

#[test]
fn a_fetch_results_step_runs_after_the_fetch() -> Result<(), String> {
    let dir = TempDir::with_prefix("xtask-results-gate").map_err(|e| e.to_string())?;
    let store = dir.path().join("vault");
    let root = workspace(
        dir.path(),
        &format!(
            "schema = 1\n[results]\nstore = \"file://{}\"\ncovered = [\"labs/*/results\"]\n\
             [[step]]\nname = \"readback\"\ntier = [\"pr\"]\nlane = \"detached\"\n\
             cmd = [\"cmp\", \"labs/alpha/results/out.bin\", \"{}\"]\nfetch_results = true\n",
            store.display(),
            dir.path().join("expected.bin").display()
        ),
    )?;
    put(&dir.path().join("expected.bin"), &payload())?;
    put(&root.join("crates/.keep"), b"")?;
    let (ok, out) = xtask(&root, &["results", "record", "alpha"], &[])?;
    assert!(ok, "{out}");
    put(&root.join(FOLDER).join(".gitignore"), b"out.bin\n")?;
    git(&root, &["init", "-q"])?;
    git(&root, &["add", "-A"])?;
    git(&root, &["commit", "-qm", "fixture"])?;
    git(&root, &["update-ref", "refs/remotes/origin/main", "HEAD"])?;
    put(&root.join("crates/.touched"), b"")?;
    git(&root, &["add", "-A"])?;
    git(&root, &["commit", "-qm", "change"])?;

    std::fs::remove_file(root.join(FOLDER).join("out.bin")).map_err(|e| e.to_string())?;
    let (ok, out) = xtask(&root, &["check", "pr"], &[])?;
    assert!(ok, "{out}");
    assert!(out.contains("step readback: ok"), "{out}");

    // A store copy that no longer matches its entry fails the step before it starts.
    std::fs::remove_file(root.join(FOLDER).join("out.bin")).map_err(|e| e.to_string())?;
    let manifest = std::fs::read_to_string(root.join(FOLDER).join("results.toml"))
        .map_err(|e| e.to_string())?;
    let key = Manifest::parse(&manifest, "results.toml")?
        .files
        .first()
        .map(|f| f.key.clone())
        .ok_or("no entry")?;
    put(&store.join(key), b"other bytes")?;
    let (ok, out) = xtask(&root, &["check", "pr"], &[])?;
    assert!(!ok, "{out}");
    assert!(out.contains("sha256 mismatch"), "{out}");
    assert!(!root.join(FOLDER).join("out.bin").exists());
    Ok(())
}
