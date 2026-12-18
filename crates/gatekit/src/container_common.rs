//! Shared inputs for the container checks: a digest over build inputs, the files of a build
//! context, and a shell syntax check. The digest records each path and each file's length, so a
//! rename, a content swap or a split file cannot leave the digest unchanged.

use std::path::{Path, PathBuf};
use std::process::Command;

use sha2::{Digest as _, Sha256};
use thiserror::Error;

/// A container input that cannot be hashed, walked or parsed.
#[derive(Debug, Error)]
pub enum ContainerError {
    /// A file or directory under a build input cannot be read.
    #[error("{path}: {source}")]
    Io {
        /// The path that failed.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: std::io::Error,
    },
    /// A build context holds a symlink, which is refused rather than followed.
    #[error("{path}: symlinks in a build context are refused")]
    Symlink {
        /// The symlink path.
        path: PathBuf,
    },
    /// A build context entry is neither a regular file nor a directory.
    #[error("{path}: not a regular file")]
    NotRegular {
        /// The entry path.
        path: PathBuf,
    },
    /// A walked file does not sit under the root its digest is relative to.
    #[error("{path}: outside the digest root {root}")]
    OutsideRoot {
        /// The file that did not sit under the root.
        path: PathBuf,
        /// The root the caller hashed against.
        root: PathBuf,
    },
    /// A file or directory name is too long to record.
    #[error("{path}: name or content length does not fit in 64 bits")]
    TooLarge {
        /// The offending path.
        path: PathBuf,
    },
    /// A shell script does not parse.
    #[error("{path}: shell syntax check failed: {stderr}")]
    ShellSyntax {
        /// The script that failed.
        path: PathBuf,
        /// The checker's stderr, trimmed.
        stderr: String,
    },
    /// The syntax checker could not be started.
    #[error("{program}: {source}")]
    Command {
        /// The program that failed to start.
        program: &'static str,
        /// The underlying error.
        #[source]
        source: std::io::Error,
    },
}

/// Hashes `files`, each relative to `base`, so the tag never depends on where the caller stood.
/// For each file in sorted path order it hashes a length-prefixed path followed by a
/// length-prefixed content. The path is part of the hash, so two files cannot swap content, a
/// rename changes the digest, and a new or removed file changes it too.
///
/// # Errors
///
/// Returns [`ContainerError`] when a file cannot be read or a length does not fit.
#[expect(
    clippy::disallowed_methods,
    reason = "the container wrapper is a synchronous CLI, off any Tokio worker"
)]
pub fn input_digest(base: &Path, files: &[PathBuf]) -> Result<String, ContainerError> {
    let mut sorted: Vec<&PathBuf> = files.iter().collect();
    sorted.sort_by(|left, right| left.as_os_str().cmp(right.as_os_str()));
    let mut hasher = Sha256::new();
    for file in sorted {
        let path = file.as_os_str().as_encoded_bytes();
        let full = base.join(file);
        let content = std::fs::read(&full).map_err(|source| ContainerError::Io {
            path: full.clone(),
            source,
        })?;
        hasher.update(record(path, &full, &content)?);
    }
    Ok(hex(&hasher.finalize()))
}

/// The bytes one file contributes: a little-endian 64-bit path length, the path, a little-endian
/// 64-bit content length, then the content. Both lengths are required, so no concatenation of
/// paths and contents can be resegmented into a different file list.
fn record(path: &[u8], full: &Path, content: &[u8]) -> Result<Vec<u8>, ContainerError> {
    let too_large = || ContainerError::TooLarge {
        path: full.to_path_buf(),
    };
    let Ok(path_len) = u64::try_from(path.len()) else {
        return Err(too_large());
    };
    let Ok(content_len) = u64::try_from(content.len()) else {
        return Err(too_large());
    };
    let mut out = Vec::with_capacity(16 + path.len() + content.len());
    out.extend_from_slice(&path_len.to_le_bytes());
    out.extend_from_slice(path);
    out.extend_from_slice(&content_len.to_le_bytes());
    out.extend_from_slice(content);
    Ok(out)
}

/// Walks `dir` and returns its regular files in sorted order. A symlink anywhere under the walk
/// is refused with [`ContainerError::Symlink`], so a context never follows a link out of itself.
///
/// # Errors
///
/// Returns [`ContainerError`] when the walk fails, a symlink or another non-file entry appears,
/// or a name does not fit.
pub fn context_files(dir: &Path) -> Result<Vec<PathBuf>, ContainerError> {
    let mut found = Vec::new();
    walk(dir, &mut found)?;
    found.sort();
    Ok(found)
}

fn walk(dir: &Path, found: &mut Vec<PathBuf>) -> Result<(), ContainerError> {
    let entries = std::fs::read_dir(dir).map_err(|source| ContainerError::Io {
        path: dir.to_path_buf(),
        source,
    })?;
    for entry in entries {
        let entry = entry.map_err(|source| ContainerError::Io {
            path: dir.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        let metadata = std::fs::symlink_metadata(&path).map_err(|source| ContainerError::Io {
            path: path.clone(),
            source,
        })?;
        if metadata.file_type().is_symlink() {
            return Err(ContainerError::Symlink { path });
        }
        if metadata.is_dir() {
            walk(&path, found)?;
        } else if metadata.is_file() {
            found.push(path);
        } else {
            return Err(ContainerError::NotRegular { path });
        }
    }
    Ok(())
}

/// Parses `script` with `bash -n`. The safe checker never runs the script.
///
/// # Errors
///
/// Returns [`ContainerError::ShellSyntax`] with the checker's stderr when the script does not
/// parse, or [`ContainerError::Command`] when the checker cannot start.
pub fn shell_syntax_ok(script: &Path) -> Result<(), ContainerError> {
    let out = Command::new("bash")
        .arg("-n")
        .arg(script)
        .output()
        .map_err(|source| ContainerError::Command {
            program: "bash",
            source,
        })?;
    if out.status.success() {
        return Ok(());
    }
    Err(ContainerError::ShellSyntax {
        path: script.to_path_buf(),
        stderr: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
    })
}

fn hex(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        // A nibble is at most 15, so both lookups always succeed.
        if let (Some(high), Some(low)) = (
            char::from_digit(u32::from(byte >> 4), 16),
            char::from_digit(u32::from(byte & 0x0f), 16),
        ) {
            text.push(high);
            text.push(low);
        }
    }
    text
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "tests write scratch files synchronously, outside any Tokio worker"
)]
mod tests {
    use super::*;

    fn write(base: &Path, name: &str, content: &str) {
        let path = base.join(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create fixture directory");
        }
        std::fs::write(&path, content).expect("write fixture");
    }

    #[test]
    fn content_swaps_renames_and_splits_change_the_digest() {
        let dir = crate::tempdir::TempDir::with_prefix("digest").expect("temp dir");
        write(dir.path(), "docker/a", "one");
        write(dir.path(), "docker/b", "two");
        let files = [
            PathBuf::from("docker/a"),
            PathBuf::from("docker/b"),
            PathBuf::from("docker/c"),
        ];
        write(dir.path(), "docker/c", "three");
        let before = input_digest(dir.path(), &files[..2]).expect("digest");
        write(dir.path(), "docker/a", "two");
        write(dir.path(), "docker/b", "one");
        let swapped = input_digest(dir.path(), &files[..2]).expect("digest");
        assert_ne!(before, swapped, "swapped content must change the digest");
        write(dir.path(), "docker/a", "one");
        write(dir.path(), "docker/b", "two");
        // A rename with the same bytes changes the digest only because the path is hashed.
        std::fs::rename(dir.path().join("docker/b"), dir.path().join("docker/z")).expect("rename");
        let renamed = input_digest(
            dir.path(),
            &[PathBuf::from("docker/a"), PathBuf::from("docker/z")],
        )
        .expect("digest");
        assert_ne!(before, renamed, "a rename must change the digest");
        std::fs::rename(dir.path().join("docker/z"), dir.path().join("docker/b")).expect("rename");
        let split = input_digest(dir.path(), &files).expect("digest");
        assert_ne!(before, split, "a new file must change the digest");
    }

    #[test]
    fn a_record_carries_both_length_prefixes() {
        // The exact bytes, so dropping either prefix is a test failure rather than a hash that
        // happens to differ on these fixtures.
        let mut want = Vec::new();
        want.extend_from_slice(&2_u64.to_le_bytes());
        want.extend_from_slice(b"ab");
        want.extend_from_slice(&1_u64.to_le_bytes());
        want.extend_from_slice(b"x");
        assert_eq!(record(b"ab", Path::new("ab"), b"x").ok(), Some(want));
        // A one-byte path with content `b` is not the same record as a two-byte path `ab` with
        // empty content, so the path length cannot be dropped.
        assert_ne!(
            record(b"a", Path::new("a"), b"b").ok(),
            record(b"ab", Path::new("ab"), b"").ok()
        );
        // An empty content still contributes a zero length, so empty and one byte differ.
        let mut empty = Vec::new();
        empty.extend_from_slice(&1_u64.to_le_bytes());
        empty.extend_from_slice(b"a");
        empty.extend_from_slice(&0_u64.to_le_bytes());
        assert_eq!(record(b"a", Path::new("a"), b"").ok(), Some(empty));
    }

    #[test]
    fn context_walks_sorted_and_refuses_symlinks() {
        let dir = crate::tempdir::TempDir::with_prefix("context").expect("temp dir");
        write(dir.path(), "docker/b", "b");
        write(dir.path(), "docker/a/nested", "a");
        let files = context_files(&dir.path().join("docker")).expect("walk");
        let names: Vec<String> = files
            .iter()
            .map(|p| {
                p.strip_prefix(dir.path())
                    .expect("under base")
                    .display()
                    .to_string()
            })
            .collect();
        assert_eq!(names, ["docker/a/nested", "docker/b"]);

        std::os::unix::fs::symlink(dir.path().join("docker/b"), dir.path().join("docker/link"))
            .expect("symlink");
        let error = context_files(&dir.path().join("docker")).expect_err("refused");
        assert!(matches!(error, ContainerError::Symlink { .. }), "{error}");
    }

    #[test]
    fn a_missing_directory_is_an_io_error_naming_it() {
        let dir = crate::tempdir::TempDir::with_prefix("missing").expect("temp dir");
        let missing = dir.path().join("no-such-context");
        let error = context_files(&missing).expect_err("refused");
        assert!(
            matches!(&error, ContainerError::Io { path, .. } if path.ends_with("no-such-context")),
            "{error}"
        );
        // A path that is a file, not a directory, is refused too, never silently empty.
        std::fs::write(&missing, "x").expect("write");
        assert!(matches!(
            context_files(&missing).expect_err("refused"),
            ContainerError::Io { .. }
        ));
    }

    #[test]
    fn shell_syntax_refuses_a_broken_script() {
        let dir = crate::tempdir::TempDir::with_prefix("syntax").expect("temp dir");
        let good = dir.path().join("good.sh");
        let bad = dir.path().join("bad.sh");
        std::fs::write(&good, "case x in x) echo ok ;; esac\n").expect("write");
        std::fs::write(&bad, "if then\n").expect("write");
        shell_syntax_ok(&good).expect("good script parses");
        let error = shell_syntax_ok(&bad).expect_err("bad script refused");
        assert!(
            matches!(error, ContainerError::ShellSyntax { .. }),
            "{error}"
        );
    }
}
