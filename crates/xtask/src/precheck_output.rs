//! The output plumbing for `cargo xtask precheck`: the line tee and the exit-code mapping.

use std::io::Write;

/// Streams `precheck` output to stdout line by line and copies each `precheck failed:` line to
/// stderr.
///
/// A write error loses the line being written (it is already drained from the buffer), so a
/// caller must treat the error as final rather than retry the same bytes.
#[derive(Debug)]
pub struct Tee<O: Write, E: Write> {
    out: O,
    err: E,
    line: Vec<u8>,
}

impl<O: Write, E: Write> Tee<O, E> {
    /// A tee that writes every line to `out` and each `precheck failed: ` line to `err`.
    pub fn new(out: O, err: E) -> Self {
        Self {
            out,
            err,
            line: Vec::new(),
        }
    }
}

impl Default for Tee<std::io::Stdout, std::io::Stderr> {
    fn default() -> Self {
        Self::new(std::io::stdout(), std::io::stderr())
    }
}

impl<O: Write, E: Write> Write for Tee<O, E> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.line.extend_from_slice(buf);
        while let Some(end) = self.line.iter().position(|b| *b == b'\n') {
            let text: Vec<u8> = self.line.drain(..=end).collect();
            let text = String::from_utf8_lossy(&text);
            self.out.write_all(text.as_bytes())?;
            if text.starts_with("precheck failed: ") {
                self.err.write_all(text.as_bytes())?;
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.out.flush()?;
        self.err.flush()
    }
}

/// The exit code for a command result: the code on `Ok`, and `2` on an error, which it also
/// writes to `err` as `xtask: ` followed by the message.
///
/// # Errors
///
/// Returns the write error when the message cannot reach `err`.
pub fn exit_code(result: Result<u8, String>, err: &mut dyn Write) -> std::io::Result<u8> {
    match result {
        Ok(code) => Ok(code),
        Err(message) => {
            writeln!(err, "xtask: {message}")?;
            Ok(2)
        }
    }
}

/// The exit code for a `precheck` result: `0` on a pass, `1` on a failed step, and `2` on an
/// error (see [`exit_code`]).
///
/// # Errors
///
/// Returns the write error when the message cannot reach `err`.
pub fn precheck_exit(result: Result<bool, String>, err: &mut dyn Write) -> std::io::Result<u8> {
    exit_code(result.map(|passed| u8::from(!passed)), err)
}
