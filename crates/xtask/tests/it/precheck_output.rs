//! `Tee` line handling and the `precheck` exit-code mapping.

use std::io::{self, Write};
use std::sync::{Arc, Mutex};

use xtask::check::PRECHECK_USAGE;
use xtask::precheck_output::{Tee, precheck_exit};

/// A sink that records what it was given and how often it was flushed; clones share one record.
#[derive(Clone, Default)]
struct Sink(Arc<Mutex<Record>>);

#[derive(Default)]
struct Record {
    written: Vec<u8>,
    flushes: usize,
}

impl Sink {
    fn written(&self) -> Vec<u8> {
        self.lock().written.clone()
    }

    fn flushes(&self) -> usize {
        self.lock().flushes
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Record> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Write for Sink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.lock().written.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.lock().flushes += 1;
        Ok(())
    }
}

/// A sink whose writes always fail with the named message.
struct Full(&'static str);

impl Write for Full {
    fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
        Err(io::Error::other(self.0))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn tee_holds_a_partial_line_until_its_newline() -> io::Result<()> {
    let out = Sink::default();
    let mut tee = Tee::new(out.clone(), Sink::default());
    tee.write_all(b"pre")?;
    assert_eq!(out.written(), Vec::<u8>::new());
    tee.write_all(b"check\n")?;
    assert_eq!(out.written(), b"precheck\n");
    Ok(())
}

#[test]
fn tee_copies_only_precheck_failed_lines_to_err() -> io::Result<()> {
    let out = Sink::default();
    let err = Sink::default();
    let mut tee = Tee::new(out.clone(), err.clone());
    tee.write_all(b"fmt ok\nprecheck failed: fmt\n")?;
    assert_eq!(out.written(), b"fmt ok\nprecheck failed: fmt\n");
    assert_eq!(err.written(), b"precheck failed: fmt\n");
    Ok(())
}

#[test]
fn tee_flush_reaches_both_sinks() -> io::Result<()> {
    let out = Sink::default();
    let err = Sink::default();
    let mut tee = Tee::new(out.clone(), err.clone());
    tee.flush()?;
    assert_eq!(out.flushes(), 1);
    assert_eq!(err.flushes(), 1);
    Ok(())
}

#[test]
fn tee_propagates_an_out_write_error() -> io::Result<()> {
    let mut tee = Tee::new(Full("full"), Sink::default());
    let error = tee
        .write(b"x\n")
        .err()
        .ok_or_else(|| io::Error::other("write succeeded"))?;
    assert_eq!(error.to_string(), "full");
    Ok(())
}

#[test]
fn tee_propagates_an_err_write_error() -> io::Result<()> {
    let mut tee = Tee::new(Sink::default(), Full("full"));
    let error = tee
        .write(b"precheck failed: x\n")
        .err()
        .ok_or_else(|| io::Error::other("write succeeded"))?;
    assert_eq!(error.to_string(), "full");
    Ok(())
}

#[test]
fn precheck_exit_maps_pass_to_zero_without_stderr() -> io::Result<()> {
    let mut err = Sink::default();
    assert_eq!(precheck_exit(Ok(true), &mut err)?, 0);
    assert_eq!(err.written(), Vec::<u8>::new());
    Ok(())
}

#[test]
fn precheck_exit_maps_a_failed_step_to_one_without_stderr() -> io::Result<()> {
    let mut err = Sink::default();
    assert_eq!(precheck_exit(Ok(false), &mut err)?, 1);
    assert_eq!(err.written(), Vec::<u8>::new());
    Ok(())
}

#[test]
fn precheck_exit_maps_an_error_to_two_and_names_it() -> io::Result<()> {
    let mut err = Sink::default();
    assert_eq!(precheck_exit(Err("boom".to_owned()), &mut err)?, 2);
    assert_eq!(err.written(), b"xtask: boom\n");
    Ok(())
}

#[test]
fn precheck_exit_returns_a_stderr_write_error() -> io::Result<()> {
    let error = precheck_exit(Err("boom".to_owned()), &mut Full("full"))
        .err()
        .ok_or_else(|| io::Error::other("write succeeded"))?;
    assert_eq!(error.to_string(), "full");
    Ok(())
}

#[test]
fn precheck_bogus_flag_exits_two_with_the_usage_text() -> io::Result<()> {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let logs = xtask::tempdir::TempDir::with_prefix("precheck-log")?;
    let log = logs.path().join("run.jsonl");
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_xtask"))
        .current_dir(&root)
        .args(["precheck", "--bogus"])
        .env("FIXTURE_RUN_LOG", &log)
        .output()?;
    assert_eq!(output.status.code(), Some(2));
    // The run log is named first; the setup error still ends it with a result line.
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "xtask: run log {}\nxtask: {PRECHECK_USAGE}\n",
            log.display()
        )
    );
    let text = std::fs::read_to_string(&log)?;
    assert!(
        text.lines().last().is_some_and(
            |line| line.contains(r#""kind":"result""#) && line.contains(r#""exit_code":2"#)
        ),
        "{text}"
    );
    Ok(())
}
