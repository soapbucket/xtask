//! A unique temporary directory that removes itself on drop, for the tests of this crate, which
//! may not depend on a workspace crate.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// A unique directory, under [`std::env::temp_dir`] unless created with
/// [`TempDir::with_prefix_in`], removed with its contents on drop.
#[derive(Debug)]
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    /// Creates a directory whose name starts with `prefix`.
    ///
    /// # Errors
    ///
    /// Any I/O error from creating the directory.
    pub fn with_prefix(prefix: &str) -> io::Result<Self> {
        Self::with_prefix_in(&std::env::temp_dir(), prefix)
    }

    /// Creates a directory whose name starts with `prefix` under `base`, creating `base` first.
    ///
    /// # Errors
    ///
    /// Any I/O error from creating the directory.
    pub fn with_prefix_in(base: &Path, prefix: &str) -> io::Result<Self> {
        std::fs::create_dir_all(base)?;
        let pid = std::process::id();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        for _ in 0..64 {
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("{prefix}-{pid}-{nanos:x}-{seq:x}"));
            match std::fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "temp dir exhausted",
        ))
    }

    /// Creates a directory with the `xtask` prefix.
    ///
    /// # Errors
    ///
    /// Any I/O error from creating the directory.
    pub fn new() -> io::Result<Self> {
        Self::with_prefix("xtask")
    }

    /// The directory.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl AsRef<Path> for TempDir {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        // Best effort: a directory that cannot be removed is left to the system temp cleaner.
        drop(std::fs::remove_dir_all(&self.path));
    }
}
