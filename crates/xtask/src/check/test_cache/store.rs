//! A private local directory. No path or authority is supplied by a checkout.
use std::fs::{self, File, OpenOptions};
use std::io::{Read as _, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, FileExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

use super::evidence::{Key, Record};
#[cfg(test)]
use std::os::unix::fs::PermissionsExt as _;

/// The manifest's test cache, when the host is set up for one.
fn setup() -> Option<&'static crate::config::TestCache> {
    crate::config::active().repo.test_cache.as_ref()
}
const LIMIT: u64 = 512 * 1024 * 1024;
const MAX_RECORD: u64 = 8 * 1024 * 1024;
const MAX_ENTRIES: usize = 65536;

/// Whether `label` is the enforcing profile of the manifest's test cache launcher.
fn standalone(label: &str) -> bool {
    setup()
        .and_then(|cache| Path::new(&cache.launcher).file_name())
        .and_then(|name| name.to_str())
        .is_some_and(|name| label.trim_end() == format!("{name} (enforce)"))
}

fn private(path: &Path, uid: u32, dir: bool) -> bool {
    path.symlink_metadata().is_ok_and(|m| {
        m.uid() == uid
            && if dir {
                m.is_dir() && m.mode() & 0o7777 == 0o700
            } else {
                m.is_file() && m.nlink() == 1 && m.mode() & 0o7777 == 0o600
            }
    })
}

fn local(mounts: &str) -> Option<bool> {
    let mut best = None;
    let mut length = 0;
    for line in mounts.lines() {
        let (left, right) = line.split_once(" - ")?;
        let path = Path::new(left.split_whitespace().nth(4)?);
        let cache = Path::new(&setup()?.dir);
        if path.starts_with(cache) {
            return Some(false);
        }
        if cache.starts_with(path) && path.as_os_str().len() >= length {
            length = path.as_os_str().len();
            best = Some(matches!(
                right.split_whitespace().next()?,
                "ext4" | "xfs" | "btrfs"
            ));
        }
    }
    best
}

// Only the operator's immutable launcher may enter this enforcing profile.
// Its mandatory child transitions deny the directory to every exec, even
// under the same uid. A shared or unconfined worker is never a launcher.
fn authority() -> Option<u32> {
    if !cfg!(target_os = "linux")
        || !standalone(&fs::read_to_string("/proc/self/attr/apparmor/current").ok()?)
    {
        return None;
    }
    let cache = setup()?;
    let uid = fs::metadata("/proc/self").ok()?.uid();
    let passwd = fs::read_to_string("/etc/passwd").ok()?;
    if uid == 0
        || !passwd.lines().any(|l| {
            l.starts_with(&format!("{}:", cache.user))
                && l.split(':').nth(2).and_then(|s| s.parse().ok()) == Some(uid)
        })
    {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    if exe != Path::new(&cache.launcher) {
        return None;
    }
    for component in exe
        .ancestors()
        .chain(Path::new(&cache.dir).ancestors().skip(1))
    {
        let meta = component.symlink_metadata().ok()?;
        if meta.uid() != 0 || meta.mode() & 0o022 != 0 || meta.is_symlink() {
            return None;
        }
    }
    if !local(&fs::read_to_string("/proc/self/mountinfo").ok()?)? {
        return None;
    }
    Some(uid)
}

pub(super) struct Store {
    root: PathBuf,
    uid: u32,
    // Only one standalone invocation owns the local execution slot.
    lease: Option<File>,
}

fn directory(path: &Path, uid: u32) -> Option<()> {
    if !path.try_exists().ok()? {
        fs::DirBuilder::new().mode(0o700).create(path).ok()?;
    }
    private(path, uid, true).then_some(())
}

fn locked(path: &Path, uid: u32) -> Option<File> {
    if path.symlink_metadata().is_ok() && !private(path, uid, false) {
        return None;
    }
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .ok()?;
    file.try_lock().ok()?;
    private(path, uid, false).then_some(file)
}

fn hex(name: &str, n: usize) -> bool {
    name.len() == n
        && name
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

impl Store {
    pub(super) fn open(work: &Path) -> Option<Self> {
        let uid = authority()?;
        Self::open_private(work, uid)
            .inspect_err(|why| {
                crate::check::drive::stderr_line(&format!("test-cache: disabled ({why})"));
            })
            .ok()
    }

    fn open_private(work: &Path, uid: u32) -> Result<Self, &'static str> {
        let root = PathBuf::from(&setup().ok_or("no test cache set up")?.dir);
        if !private(&root, uid, true) || root.starts_with(work) || work.starts_with(&root) {
            return Err("invalid private directory or checkout overlap");
        }
        for key in ["CARGO_TARGET_DIR", "CARGO_BUILD_BUILD_DIR", "SCCACHE_DIR"] {
            if let Some(path) = std::env::var_os(key) {
                let path = work
                    .join(path)
                    .canonicalize()
                    .map_err(|_error| "unresolved build directory")?;
                if path.starts_with(&root) || root.starts_with(path) {
                    return Err("build directory overlaps cache");
                }
            }
        }
        let lease =
            locked(&root.join("runner.lock"), uid).ok_or("runner lock busy or unavailable")?;
        if let Some(reason) = previous_failure(&lease) {
            crate::check::drive::stderr_line(&format!(
                "test-cache: previous publication failed ({reason})"
            ));
        }
        Ok(Self {
            root,
            uid,
            lease: Some(lease),
        })
    }

    #[cfg(test)]
    pub(super) fn fixture(root: &Path) -> Option<Self> {
        fs::set_permissions(root, fs::Permissions::from_mode(0o700)).ok()?;
        Some(Self {
            root: root.to_owned(),
            uid: root.metadata().ok()?.uid(),
            lease: None,
        })
    }

    fn lock(&self) -> Option<File> {
        locked(&self.root.join("publish.lock"), self.uid)
    }

    fn revision(&self) -> PathBuf {
        self.root.join(format!("v{}", super::key::REVISION))
    }

    fn path(&self, key: &Key) -> Option<PathBuf> {
        if !hex(&key.digest, 64) {
            return None;
        }
        Some(
            self.revision()
                .join(key.digest.get(..2)?)
                .join(format!("{}.json", key.digest)),
        )
    }

    pub(super) fn read(&self, key: &Key) -> Option<Record> {
        let path = self.path(key)?;
        if !private(&self.root, self.uid, true)
            || !private(&self.revision(), self.uid, true)
            || !private(path.parent()?, self.uid, true)
            || !private(&path, self.uid, false)
        {
            return None;
        }
        let file = File::open(&path).ok()?;
        let meta = file.metadata().ok()?;
        if meta.len() > MAX_RECORD
            || !meta.is_file()
            || meta.uid() != self.uid
            || meta.nlink() != 1
            || meta.mode() & 0o7777 != 0o600
        {
            return None;
        }
        let mut bytes = Vec::new();
        if file.take(MAX_RECORD + 1).read_to_end(&mut bytes).ok()?
            != usize::try_from(meta.len()).ok()?
        {
            return None;
        }
        let record: Record = serde_json::from_slice(&bytes).ok()?;
        record.valid(key).then_some(record)
    }

    fn scan_revision(
        &self,
        revision: &Path,
        scanned: &mut usize,
        mut visit: impl FnMut(PathBuf) -> Option<()>,
    ) -> Option<()> {
        for (i, item) in fs::read_dir(revision).ok()?.enumerate() {
            if i >= 256 {
                return None;
            }
            let dir = item.ok()?.path();
            let prefix = dir.file_name()?.to_str()?;
            if !hex(prefix, 2) || !private(&dir, self.uid, true) {
                return None;
            }
            for item in fs::read_dir(&dir).ok()? {
                *scanned += 1;
                if *scanned > MAX_ENTRIES {
                    return None;
                }
                let path = item.ok()?.path();
                if !private(&path, self.uid, false) {
                    return None;
                }
                let name = path.file_name()?.to_str()?;
                if let Some((digest, pid)) =
                    name.strip_suffix(".tmp").and_then(|s| s.split_once('.'))
                    && hex(digest, 64)
                    && digest.starts_with(prefix)
                    && pid.parse::<u32>().is_ok()
                {
                    fs::remove_file(path).ok()?;
                    continue;
                }
                let digest = name.strip_suffix(".json")?;
                if !hex(digest, 64) || !digest.starts_with(prefix) {
                    return None;
                }
                visit(path)?;
            }
            if revision != self.revision() {
                fs::remove_dir(dir).ok()?;
            }
        }
        Some(())
    }

    // Bound both work and memory even when the directory contains debris.
    fn maintain(&self, reserve: u64, count: usize) -> Option<()> {
        let mut scanned = 0;
        for (i, item) in fs::read_dir(&self.root).ok()?.enumerate() {
            if i >= MAX_ENTRIES {
                return None;
            }
            let old = item.ok()?.path();
            if let Some(version) = old.file_name()?.to_str()?.strip_prefix('v')
                && let Ok(n) = version.parse::<u32>()
                && (1..super::key::REVISION).contains(&n)
                && version == n.to_string()
                && private(&old, self.uid, true)
            {
                self.scan_revision(&old, &mut scanned, |path| fs::remove_file(path).ok())?;
                fs::remove_dir(old).ok()?;
            }
        }
        let mut size = reserve;
        let mut records = Vec::new();
        self.scan_revision(&self.revision(), &mut scanned, |path| {
            let meta = path.metadata().ok()?;
            size = size.checked_add(meta.len())?;
            records.push((meta.modified().ok()?, path, meta.len()));
            Some(())
        })?;
        records.sort_unstable();
        let mut remaining = records.len() + count;
        for (_, path, len) in records {
            if size <= LIMIT && remaining <= MAX_ENTRIES {
                break;
            }
            fs::remove_file(path).ok()?;
            size = size.checked_sub(len)?;
            remaining -= 1;
        }
        (size <= LIMIT && remaining <= MAX_ENTRIES).then_some(())
    }

    fn save(&self, record: &Record, limit: u64) -> Option<()> {
        let path = self.path(&record.key)?;
        directory(path.parent()?, self.uid)?;
        if self.read(&record.key).is_some() {
            return Some(());
        }
        let bytes = serde_json::to_vec(record).ok()?;
        if u64::try_from(bytes.len()).ok()? > limit {
            return None;
        }
        let temp = path.with_extension(format!("{}.tmp", std::process::id()));
        let mut out = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)
            .ok()?;
        out.write_all(&bytes).ok()?;
        out.sync_all().ok()?;
        drop(out);
        fs::rename(temp, path).ok()
    }

    pub(super) fn publish(&self, records: &[Record]) -> Option<()> {
        match self.try_publish(records) {
            Ok(()) => Some(()),
            Err(failure) => {
                self.remember(failure);
                None
            }
        }
    }

    fn try_publish(&self, records: &[Record]) -> Result<(), PublicationFailure> {
        if records.is_empty() {
            return Ok(());
        }
        if !private(&self.root, self.uid, true)
            || (self.lease.is_some() && authority() != Some(self.uid))
        {
            return Err(PublicationFailure::Authority);
        }
        let _guard = self.lock().ok_or(PublicationFailure::Lock)?;
        directory(&self.revision(), self.uid).ok_or(PublicationFailure::Directory)?;
        let mut reserve = 0_u64;
        for record in records {
            if !record.valid(&record.key) {
                return Err(PublicationFailure::Evidence);
            }
            let bytes =
                serde_json::to_vec(record).map_err(|_error| PublicationFailure::Evidence)?;
            let len = u64::try_from(bytes.len()).map_err(|_error| PublicationFailure::Capacity)?;
            if len > MAX_RECORD {
                return Err(PublicationFailure::Capacity);
            }
            reserve = reserve
                .checked_add(len)
                .ok_or(PublicationFailure::Capacity)?;
        }
        if reserve > LIMIT || records.len() > MAX_ENTRIES {
            return Err(PublicationFailure::Capacity);
        }
        self.maintain(reserve, records.len())
            .ok_or(PublicationFailure::Maintenance)?;
        for record in records {
            self.save(record, MAX_RECORD)
                .ok_or(PublicationFailure::Write)?;
        }
        Ok(())
    }

    fn remember(&self, failure: PublicationFailure) {
        if let Some(lease) = &self.lease {
            let _written = lease.write_at(&[failure as u8], 0);
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
#[repr(u8)]
enum PublicationFailure {
    Authority = 1,
    Lock = 2,
    Directory = 3,
    Evidence = 4,
    Capacity = 5,
    Maintenance = 6,
    Write = 7,
}

// Publication follows the terminal result. Reserve one byte in the private
// lease so even a full disk can leave a diagnostic for the next launch.
fn previous_failure(lease: &File) -> Option<&'static str> {
    let mut status = [0];
    lease.read_at(&mut status, 0).ok()?;
    lease.write_all_at(&[0], 0).ok()?;
    match status {
        [1] => Some("runner authority lost"),
        [2] => Some("publication lock busy or unavailable"),
        [3] => Some("revision directory unavailable"),
        [4] => Some("invalid evidence"),
        [5] => Some("record or cache size limit"),
        [6] => Some("maintenance or eviction failed"),
        [7] => Some("record write failed, check disk space and permissions"),
        _ => None,
    }
}
#[cfg(test)]
mod tests {
    use super::super::evidence::fixture;
    use super::*;

    #[test]
    fn private_local_records_require_runner_authority() {
        let tmp = crate::tempdir::TempDir::with_prefix("private").unwrap();
        let other = crate::tempdir::TempDir::with_prefix("other").unwrap();
        let store = Store::fixture(tmp.path()).unwrap();
        let record = fixture();
        assert!(store.publish(std::slice::from_ref(&record)).is_some());
        assert!(store.read(&record.key).is_some());
        assert!(
            Store::fixture(other.path())
                .unwrap()
                .read(&record.key)
                .is_none()
        );
        assert!(!private(tmp.path(), store.uid.wrapping_add(1), true));
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!private(tmp.path(), store.uid, true));
        assert!(store.read(&record.key).is_none());
        assert!(!standalone("fixture-agent (enforce)"));
        assert!(!standalone("fixture-standalone (complain)"));
        assert!(standalone("fixture-standalone (enforce)"));
        assert_eq!(local("1 0 0:0 / / rw - ext4 /dev/local rw"), Some(true));
        assert_eq!(local("1 0 0:0 / / rw - nfs shared rw"), Some(false));
        assert_eq!(
            local(
                "1 0 0:0 / / rw - ext4 /dev/local rw\n2 1 0:1 / /var/lib/fixture/xtask-test-cache/v1 rw - tmpfs tmpfs rw"
            ),
            Some(false)
        );
    }

    #[test]
    fn publication_retires_only_private_older_revisions() {
        let tmp = crate::tempdir::TempDir::with_prefix("revisions").unwrap();
        let mut store = Store::fixture(tmp.path()).unwrap();
        let record = fixture();
        let records = std::slice::from_ref(&record);
        store.publish(records).unwrap();
        let old = tmp.path().join("v1");
        fs::rename(store.revision(), &old).unwrap();
        let future = tmp.path().join("v999");
        directory(&future, store.uid).unwrap();
        let lock = store.lock().unwrap();
        let lease = locked(&tmp.path().join("runner.lock"), store.uid).unwrap();
        assert!(previous_failure(&lease).is_none());
        // A contended publication cannot evict or replace anything.
        let failure = store.try_publish(records).unwrap_err();
        assert_eq!(failure, PublicationFailure::Lock);
        assert!(old.exists());
        store.lease = Some(lease);
        store.remember(failure);
        let lease = store.lease.take().unwrap();
        assert_eq!(
            previous_failure(&lease),
            Some("publication lock busy or unavailable")
        );
        assert!(previous_failure(&lease).is_none());
        drop(lock);
        store.publish(records).unwrap();
        assert!(!old.exists());
        assert!(future.exists());
        assert!(store.read(&record.key).is_some());
    }

    #[test]
    fn interrupted_or_invalid_records_are_misses() {
        let tmp = crate::tempdir::TempDir::with_prefix("interrupted").unwrap();
        let store = Store::fixture(tmp.path()).unwrap();
        let record = fixture();
        let key = &record.key;
        let lock = store.lock().unwrap();
        assert!(store.publish(std::slice::from_ref(&record)).is_none());
        drop(lock);
        assert!(store.publish(std::slice::from_ref(&record)).is_some());
        let path = store.path(key).unwrap();
        let temp = path.with_extension("tmp");
        fs::rename(&path, &temp).unwrap();
        assert!(store.read(key).is_none());
        std::os::unix::fs::symlink(&temp, &path).unwrap();
        assert!(store.read(key).is_none());
        fs::remove_file(&path).unwrap();
        fs::rename(temp, &path).unwrap();
        let bytes = fs::read_to_string(&path).unwrap();
        for broken in [
            "{".to_owned(),
            bytes.replace("fable", "changed"),
            bytes.replace("passed", "failed"),
        ] {
            File::create(&path)
                .unwrap()
                .write_all(broken.as_bytes())
                .unwrap();
            assert!(store.read(key).is_none());
        }
        assert!(store.save(&record, 1).is_none());
        assert!(store.read(key).is_none());
    }
}
