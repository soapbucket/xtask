//! One replaceable lint payload. Only the stable sibling lock grants access.
//! Losing the owner does not establish that its Cargo descendants have exited.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::{
    DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _,
};
use std::path::{Path, PathBuf};
use std::process::Command;

use sha2::{Digest as _, Sha256};

const LIMIT: u64 = 16 * 1024 * 1024 * 1024;

/// The retained-size bound: `[gate] lint_cache_gib` when set, else [`LIMIT`].
fn limit_for(gib: Option<u64>) -> u64 {
    gib.map_or(LIMIT, |gib| gib.saturating_mul(1024 * 1024 * 1024))
}

fn digest(parts: &[&[u8]]) -> String {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update(part.len().to_le_bytes());
        hash.update(part);
    }
    hash.finalize().iter().fold(String::new(), |mut hex, byte| {
        use std::fmt::Write as _;
        let _written = write!(hex, "{byte:02x}");
        hex
    })
}

fn identity(root: &Path, target: &Path) -> Option<String> {
    let version = |tool: &std::ffi::OsStr, args: &[&str]| {
        let output = Command::new(tool)
            .current_dir(root)
            .args(args)
            .output()
            .ok()?;
        (output.status.success() && !output.stdout.is_empty()).then_some(output.stdout)
    };
    let rustc = std::env::var_os("RUSTC")
        .or_else(|| std::env::var_os("CARGO_BUILD_RUSTC"))
        .unwrap_or_else(|| "rustc".into());
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let compiler = version(&rustc, &["-vV"])?;
    if !String::from_utf8_lossy(&compiler)
        .lines()
        .any(|line| line.starts_with("host: "))
    {
        return None;
    }
    Some(digest(&[
        fs::read_to_string(root.join("rust-toolchain.toml"))
            .ok()?
            .as_bytes(),
        &compiler,
        &version(&cargo, &["--version"])?,
        &version(&cargo, &["clippy", "--version"])?,
        root.as_os_str().as_encoded_bytes(),
        target.as_os_str().as_encoded_bytes(),
    ]))
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid lint cache entry")
}

// Boot IDs identify recovery epochs only on local storage. A peer on a shared mount
// could otherwise mistake an active writer on another host for a previous boot.
fn local_home(home: &Path) -> bool {
    let Ok(mounts) = fs::read_to_string("/proc/self/mountinfo") else {
        return false;
    };
    mounts
        .lines()
        .filter_map(|line| {
            let (fields, kind) = line.split_once(" - ")?;
            let mount = fields
                .split_whitespace()
                .nth(4)?
                .replace(r"\040", " ")
                .replace(r"\011", "\t")
                .replace(r"\012", "\n")
                .replace(r"\134", "\\");
            home.starts_with(&mount)
                .then_some((mount.len(), kind.split_whitespace().next()?))
        })
        .max_by_key(|(len, _)| *len)
        .is_some_and(|(_, kind)| {
            matches!(kind, "ext4" | "xfs" | "btrfs" | "overlay" | "tmpfs" | "zfs")
        })
}

fn check_parents(slot: &Path, uid: u32) -> io::Result<()> {
    if !slot.is_absolute() {
        return Err(invalid());
    }
    for parent in slot.ancestors().skip(1) {
        let meta = parent.symlink_metadata()?;
        if !meta.is_dir()
            || (meta.uid() != uid && meta.uid() != 0)
            || (meta.mode() & 0o022 != 0 && meta.mode() & 0o1000 == 0)
        {
            return Err(invalid());
        }
    }
    Ok(())
}

fn private_slot(slot: &Path, uid: u32) -> io::Result<()> {
    check_parents(slot, uid)?;
    match fs::DirBuilder::new().mode(0o700).create(slot) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let meta = slot.symlink_metadata()?;
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o077 != 0 {
        return Err(invalid());
    }
    Ok(())
}

fn regular(path: &Path, uid: u32) -> io::Result<bool> {
    match path.symlink_metadata() {
        Ok(meta)
            if meta.is_file()
                && meta.uid() == uid
                && meta.nlink() == 1
                && meta.mode().trailing_zeros() >= 6 =>
        {
            Ok(true)
        }
        Ok(_) => Err(invalid()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn publish(slot: &Path, value: &str) -> io::Result<()> {
    let tmp = slot.join("pending");
    // A lost rename can leave a partial temporary file. Never follow it.
    match fs::remove_file(&tmp) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(value.as_bytes())?;
    file.sync_all()?;
    fs::rename(tmp, slot.join("state"))?;
    File::open(slot)?.sync_all()
}

/// None means incomplete, oversized or invalid. A scan error leaves the payload untouched.
fn retained(payload: &Path, limit: u64) -> io::Result<Option<u64>> {
    if !payload.symlink_metadata()?.is_dir() {
        return Ok(None);
    }
    let mut dirs = Vec::new();
    for entry in fs::read_dir(payload)? {
        let entry = entry?;
        if !matches!(entry.file_name().to_str(), Some("target" | "build"))
            || !entry.file_type()?.is_dir()
        {
            return Ok(None);
        }
        dirs.push(entry.path());
    }
    if dirs.len() != 2 {
        return Ok(None);
    }
    let mut bytes = 0_u64;
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let meta = entry.metadata()?;
            if meta.is_dir() {
                dirs.push(entry.path());
            } else if meta.is_file() {
                let Some(total) = bytes.checked_add(meta.len()).filter(|n| *n <= limit) else {
                    return Ok(None);
                };
                bytes = total;
            } else {
                return Ok(None);
            }
        }
    }
    Ok(Some(bytes))
}

fn discard(payload: &Path) -> io::Result<()> {
    match payload.symlink_metadata() {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(payload),
        Ok(_) => fs::remove_file(payload),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn valid_boot(boot: &str) -> bool {
    boot.len() == 36
        && boot.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

const SCRATCH_LOCK: &str = ".xtask-lint-owner";

fn try_lock(file: &File) -> io::Result<()> {
    file.try_lock().map_err(|e| match e {
        fs::TryLockError::WouldBlock => {
            io::Error::new(io::ErrorKind::WouldBlock, "lint lock held by another gate")
        }
        fs::TryLockError::Error(error) => error,
    })
}

// A dead gate can leave a compiler writing to its directory for the rest of this boot.
fn sweep_scratch(parent: &Path, uid: u32, boot: &str, root: &Path, targets: &[PathBuf]) {
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !entry
            .file_name()
            .as_encoded_bytes()
            .starts_with(b"xtask-train-lint-")
            || !disjoint(&path, root, targets)
            || !path.symlink_metadata().is_ok_and(|meta| {
                meta.is_dir() && meta.uid() == uid && meta.mode().trailing_zeros() >= 6
            })
        {
            continue;
        }
        let lock = path.join(SCRATCH_LOCK);
        if !matches!(regular(&lock, uid), Ok(true)) {
            continue;
        }
        let Ok(guard) = File::open(&lock) else {
            continue;
        };
        if guard.try_lock().is_err() || !local_home(&path) {
            continue;
        }
        let mut previous = String::new();
        if (&guard).take(37).read_to_string(&mut previous).is_ok()
            && valid_boot(&previous)
            && previous != boot
        {
            drop(fs::remove_dir_all(path));
        }
    }
}

pub(super) fn guard_scratch(path: &Path, root: &Path, targets: &[PathBuf]) -> io::Result<File> {
    let uid = fs::metadata("/proc/self")?.uid();
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    let boot = boot.trim();
    if !valid_boot(boot) || !local_home(path) {
        return Err(invalid());
    }
    check_parents(path, uid)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    let mut guard = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path.join(SCRATCH_LOCK))?;
    try_lock(&guard)?;
    guard.write_all(boot.as_bytes())?;
    sweep_scratch(path.parent().ok_or_else(invalid)?, uid, boot, root, targets);
    Ok(guard)
}

pub(super) struct Lease {
    _guard: File,
    slot: PathBuf,
    key: String,
    pub(super) payload: PathBuf,
    pub(super) hit: Option<u64>,
    /// The retained-size bound this lease checks again at the end.
    limit: u64,
}

impl Lease {
    pub(super) fn acquire(root: &Path, targets: &[PathBuf]) -> io::Result<Self> {
        let target = targets.first().ok_or_else(invalid)?;
        let uid = fs::metadata("/proc/self")?.uid();
        let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
        let home = PathBuf::from(
            std::env::var_os("HOME").ok_or_else(|| io::Error::other("HOME is unset"))?,
        );
        if home.canonicalize()? != home || home.metadata()?.uid() != uid {
            return Err(io::Error::other("HOME is aliased or owned by another user"));
        }
        let slot = home.join(".xtask-lint");
        if !disjoint(&slot, root, targets) || !local_home(&slot) {
            return Err(io::Error::other(
                "lint slot is not isolated on local storage",
            ));
        }
        let key = identity(root, target)
            .ok_or_else(|| io::Error::other("toolchain identity unavailable"))?;
        Self::open(
            &slot,
            uid,
            boot.trim(),
            &key,
            limit_for(crate::config::active().gate.lint_cache_gib),
        )
    }

    fn open(slot: &Path, uid: u32, boot: &str, key: &str, limit: u64) -> io::Result<Self> {
        if !valid_boot(boot) {
            return Err(invalid());
        }
        private_slot(slot, uid)?;
        let lock = slot.join("lock");
        regular(&lock, uid)?;
        let guard = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&lock)?;
        try_lock(&guard)?;
        let state = slot.join("state");
        let value = if regular(&state, uid)? {
            fs::read_to_string(state)?
        } else {
            "empty".to_owned()
        };
        if let Some(previous) = value.strip_prefix("busy ") {
            if !valid_boot(previous) || previous == boot {
                return Err(io::Error::other("lint writers may still be alive"));
            }
        } else if value != "empty" && !value.starts_with("clean ") {
            return Err(invalid());
        }
        let payload = slot.join("payload");
        let hit = if value == format!("clean {key}") && payload.try_exists()? {
            retained(&payload, limit)?
        } else {
            None
        };
        if hit.is_none() {
            // Invalidate the old key before pruning, including across a crash mid-removal.
            publish(slot, "empty")?;
            discard(&payload)?;
            fs::create_dir(&payload)?;
            for name in ["target", "build"] {
                fs::create_dir(payload.join(name))?;
            }
        }
        publish(slot, &format!("busy {boot}"))?;
        Ok(Self {
            _guard: guard,
            slot: slot.to_owned(),
            key: key.to_owned(),
            payload,
            hit,
            limit,
        })
    }

    /// A supervised nonzero exit releases the slot without blessing partial artifacts.
    pub(super) fn invalidate(self) -> io::Result<()> {
        publish(&self.slot, "empty")?;
        discard(&self.payload)
    }

    /// Called only after successful, supervised lint exits. An uncertain exit leaves "busy".
    pub(super) fn finish(self) -> io::Result<Option<u64>> {
        let limit = self.limit;
        self.finish_with_limit(limit)
    }

    fn finish_with_limit(self, limit: u64) -> io::Result<Option<u64>> {
        let bytes = retained(&self.payload, limit)?;
        if bytes.is_some() {
            publish(&self.slot, &format!("clean {}", self.key))?;
        } else {
            publish(&self.slot, "empty")?;
            discard(&self.payload)?;
        }
        Ok(bytes)
    }
}

pub(super) fn disjoint(path: &Path, root: &Path, targets: &[PathBuf]) -> bool {
    std::iter::once(root)
        .chain(targets.iter().map(PathBuf::as_path))
        .all(|other| !path.starts_with(other) && !other.starts_with(path))
}

#[cfg(test)]
mod tests {
    use super::{Lease, digest, fs, io, publish, retained};
    use crate::tempdir::TempDir;
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};
    use std::path::{Path, PathBuf};
    use std::process::Command;

    const BOOT: &str = "00000000-0000-0000-0000-000000000001";
    const REBOOT: &str = "00000000-0000-0000-0000-000000000002";

    fn private_home() -> io::Result<TempDir> {
        let home = TempDir::new()?;
        fs::set_permissions(home.path(), fs::Permissions::from_mode(0o700))?;
        Ok(home)
    }

    fn put(path: impl AsRef<Path>, data: impl AsRef<[u8]>) -> io::Result<()> {
        io::Write::write_all(&mut fs::File::create(path)?, data.as_ref())
    }

    fn open(slot: &Path, boot: &str, key: &str) -> io::Result<Lease> {
        let uid = slot.parent().unwrap().metadata()?.uid();
        Lease::open(slot, uid, boot, key, 16)
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[expect(
        clippy::panic_in_result_fn,
        reason = "propagate scratch fixture I/O errors and assert ownership before deletion"
    )]
    fn scratch_sweep_requires_an_unlocked_previous_boot() -> io::Result<()> {
        let home = private_home()?;
        let parent = home.path().canonicalize()?;
        if !super::local_home(&parent) {
            return Ok(());
        }
        let path = parent.join("xtask-train-lint-123-0-0");
        fs::create_dir(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        let lock = path.join(super::SCRATCH_LOCK);
        put(&lock, BOOT)?;
        fs::set_permissions(&lock, fs::Permissions::from_mode(0o600))?;
        let guard = fs::File::open(&lock)?;
        super::try_lock(&guard)?;
        let uid = path.metadata()?.uid();
        let root = parent.join("workspace");
        super::sweep_scratch(&parent, uid, REBOOT, &root, &[]);
        assert!(path.is_dir());
        drop(guard);
        super::sweep_scratch(&parent, uid, BOOT, &root, &[]);
        assert!(path.is_dir());
        super::sweep_scratch(&parent, uid, REBOOT, &root, std::slice::from_ref(&path));
        assert!(path.is_dir());
        super::sweep_scratch(&parent, uid, REBOOT, &root, &[]);
        assert!(!path.exists());
        Ok(())
    }

    #[test]
    #[expect(
        clippy::panic_in_result_fn,
        reason = "propagate peer I/O errors and assert lease contention and reuse"
    )]
    fn exclusive_lease_survives_contention_and_restart() -> io::Result<()> {
        const PEER: &str = "XTASK_LINT_TEST_PEER";
        if let Some(path) = std::env::var_os(PEER) {
            let slot = PathBuf::from(path);
            if std::env::var_os("XTASK_LINT_TEST_BUSY").is_some() {
                assert_eq!(
                    open(&slot, BOOT, "different").err().unwrap().kind(),
                    io::ErrorKind::WouldBlock
                );
                put(slot.join("observed"), "blocked")?;
            } else {
                let lease = open(&slot, BOOT, "first")?;
                assert_eq!(lease.hit, Some(4));
                put(lease.payload.join("target/peer"), "ok")?;
                lease.finish()?;
            }
            return Ok(());
        }
        let tmp = private_home()?;
        let slot = tmp.path().canonicalize()?.join("slot");
        let peer = |busy| -> io::Result<()> {
            let mut command = Command::new(std::env::current_exe()?);
            command
                .args([
                    "--exact",
                    "check::lint_cache::tests::exclusive_lease_survives_contention_and_restart",
                ])
                .env(PEER, &slot);
            if busy {
                command.env("XTASK_LINT_TEST_BUSY", "1");
            }
            assert!(command.status()?.success());
            Ok(())
        };
        let lease = open(&slot, BOOT, "first")?;
        let sentinel = lease.payload.join("build/sentinel");
        put(&sentinel, "live")?;
        let inode = slot.join("lock").metadata()?.ino();
        peer(true)?;
        assert_eq!(fs::read_to_string(slot.join("observed"))?, "blocked");
        assert_eq!(fs::read_to_string(&sentinel)?, "live");
        lease.finish()?;
        peer(false)?;
        assert_eq!(fs::read_to_string(slot.join("payload/target/peer"))?, "ok");
        assert_eq!(slot.join("lock").metadata()?.ino(), inode);
        Ok(())
    }

    #[test]
    #[expect(
        clippy::panic_in_result_fn,
        reason = "propagate fixture I/O errors and assert cache hits and misses"
    )]
    fn reuse_requires_matching_identity_and_size() -> io::Result<()> {
        let tmp = private_home()?;
        let root = tmp.path().canonicalize()?;
        let slot = root.join("slot");
        let key = |compiler: &str, workspace: &str, target: &str| {
            digest(&[
                b"pin",
                compiler.as_bytes(),
                b"cargo",
                b"clippy",
                workspace.as_bytes(),
                target.as_bytes(),
            ])
        };
        let mut id = key("v1", "repo", "target");
        let lease = open(&slot, BOOT, &id)?;
        assert_eq!(lease.hit, None);
        let file = lease.payload.join("target/artifact");
        put(&file, "1234")?;
        put(lease.payload.join("build/input"), "5678")?;
        lease.finish()?;
        let lease = open(&slot, BOOT, &id)?;
        assert_eq!(lease.hit, Some(8));
        lease.finish()?;
        for changed in [
            key("v2", "repo", "target"),
            key("v2", "other", "target"),
            key("v2", "other", "new"),
        ] {
            assert_ne!(changed, id);
            let lease = open(&slot, BOOT, &changed)?;
            assert!(lease.hit.is_none() && !file.exists());
            put(&file, "old")?;
            lease.finish()?;
            id = changed;
        }
        put(&file, [0; 17])?;
        let lease = open(&slot, BOOT, &id)?;
        assert_eq!(lease.hit, None);
        put(&file, [0; 9])?;
        put(lease.payload.join("build/extra"), [0; 8])?;
        assert_eq!(lease.finish_with_limit(16)?, None);
        assert!(!slot.join("payload").exists());
        let external = root.join("external");
        put(&external, "keep")?;
        let lease = open(&slot, BOOT, &id)?;
        lease.finish()?;
        symlink(&external, &file)?;
        let lease = open(&slot, BOOT, &id)?;
        assert!(lease.hit.is_none() && !file.exists());
        assert_eq!(fs::read_to_string(external)?, "keep");
        fs::remove_dir_all(&lease.payload)?;
        retained(&lease.payload, 16).unwrap_err();
        lease.finish().unwrap_err();
        assert!(open(&slot, BOOT, &id).is_err());
        Ok(())
    }

    #[test]
    #[expect(
        clippy::panic_in_result_fn,
        reason = "propagate I/O errors and assert the cache heals at each crash point"
    )]
    fn lease_crash_sweep() -> io::Result<()> {
        let tmp = private_home()?;
        let root = tmp.path().canonicalize()?;
        let shared = root.join("shared");
        fs::create_dir(&shared)?;
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o775))?;
        let slot = shared.join("slot");
        assert_eq!(
            open(&slot, BOOT, "key").err().unwrap().kind(),
            io::ErrorKind::InvalidData
        );
        assert!(!slot.try_exists()?);
        let external = root.join("keep");
        put(&external, "other")?;
        let alias = root.join("alias");
        symlink(&root, &alias)?;
        assert!(open(&alias, BOOT, "key").is_err());
        let partial = root.join("partial");
        let clean = open(&partial, BOOT, "key")?;
        clean.finish()?;
        put(partial.join("state"), "busy incomplete")?;
        assert!(open(&partial, REBOOT, "key").is_err());
        assert_eq!(
            fs::read_to_string(partial.join("state"))?,
            "busy incomplete"
        );
        for phase in [
            "lock", "prune", "mark", "child", "scan", "rename", "release",
        ] {
            let slot = root.join(phase);
            let lease = open(&slot, BOOT, "key")?;
            let writer = lease.payload.join("build/live");
            assert!(open(&slot, REBOOT, "peer").is_err());
            match phase {
                "lock" | "prune" => {
                    publish(&slot, "empty")?;
                    if phase == "prune" {
                        fs::remove_dir(lease.payload.join("build"))?;
                    }
                    drop(lease);
                }
                "child" => {
                    use std::io::{BufRead as _, BufReader, Write as _};
                    use std::process::Stdio;

                    // Keep a real writer open across owner loss. The two pipes are barriers,
                    // so the peer attempts recovery while the writer can still mutate data.
                    let mut child = Command::new("sh")
                        .args([
                            "-c",
                            r#"exec 3>>"$1" || exit 1
echo ready
read -r signal || exit 1
printf live >&3"#,
                            "wisp",
                        ])
                        .arg(&writer)
                        .stdin(Stdio::piped())
                        .stdout(Stdio::piped())
                        .spawn()?;
                    let mut ready = String::new();
                    BufReader::new(child.stdout.take().unwrap()).read_line(&mut ready)?;
                    assert_eq!(ready.trim(), "ready");
                    drop(lease);
                    let refused = open(&slot, BOOT, "peer").is_err();
                    child.stdin.take().unwrap().write_all(b"write\n")?;
                    assert!(child.wait()?.success());
                    assert!(refused);
                    assert_eq!(fs::read_to_string(&writer)?, "live");
                }
                "release" => {
                    lease.finish()?;
                    let next = open(&slot, BOOT, "key")?;
                    assert_eq!(next.hit, Some(0));
                    next.finish()?;
                }
                _ => {
                    put(&writer, "live")?;
                    if phase == "scan" {
                        fs::rename(&lease.payload, slot.join("moved"))?;
                        lease.finish().unwrap_err();
                        fs::rename(slot.join("moved"), slot.join("payload"))?;
                    } else if phase == "rename" {
                        fs::create_dir(slot.join("pending"))?;
                        lease.finish().unwrap_err();
                        fs::remove_dir(slot.join("pending"))?;
                    } else {
                        drop(lease);
                    }
                    // An open writer can survive the lock owner, even after a partial publication.
                    let mut orphan = fs::OpenOptions::new().append(true).open(&writer)?;
                    put(slot.join("pending"), "clean k")?;
                    assert!(open(&slot, BOOT, "peer").is_err());
                    io::Write::write_all(&mut orphan, b"!")?;
                    assert_eq!(fs::read_to_string(&writer)?, "live!");
                    drop(orphan);
                }
            }
            let recovered = open(&slot, REBOOT, "peer")?;
            assert!(recovered.hit.is_none() && !writer.exists());
            assert_eq!(recovered.finish_with_limit(16)?, Some(0));
            assert_eq!(fs::read_to_string(&external)?, "other");
        }
        Ok(())
    }
}
