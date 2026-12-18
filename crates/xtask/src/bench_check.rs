//! `cargo xtask bench-check --body FILE` (#3140): flags benchmark numbers in a PR body that no
//! committed bench output backs.
//!
//! A claim is a number with a time or rate unit (`12.3 ns`, `4 GiB/s`) on a line that says
//! `bench`, `benchmark` or `criterion`. It is backed when a file under the manifest's `paths.bench_outputs`, or
//! an experiment's `results/`, holds
//! the same number, to the precision the body wrote it (`12` matches `12.3`, `12.3` does not
//! match `12.4`). Ratios and percentages are derived, so they are not checked. Every unbacked
//! claim is a warning line; `--strict` makes any of them exit 1.

use std::path::{Path, PathBuf};

const USAGE: &str = "usage: cargo xtask bench-check --body <file> [--root <dir>] [--strict]";

/// Largest output file read; a bigger one is not a bench table.
const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;

/// Units that make a number a measurement, compared in lower case.
const UNITS: [&str; 19] = [
    "ns", "us", "\u{b5}s", "ms", "sec", "seconds", "ns/iter", "ns/op", "mb/s", "gb/s", "mib/s",
    "gib/s", "kb/s", "kib/s", "melem/s", "kelem/s", "ops/s", "qps", "docs/s",
];

/// One benchmark number a body states.
#[derive(Debug, Clone, PartialEq)]
pub struct Claim {
    /// The line it is on, trimmed.
    pub line: String,
    /// The number as written.
    pub text: String,
    /// Its value.
    pub value: f64,
    /// Digits after the decimal point as written.
    pub decimals: usize,
    /// The unit that followed it.
    pub unit: String,
}

fn is_number_char(c: char) -> bool {
    c.is_ascii_digit() || c == '.' || c == ','
}

/// Every number token in `text` as (written form, value, decimals); thousands commas dropped.
fn numbers(text: &str) -> Vec<(String, f64, usize, usize, usize)> {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut found = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let Some(&(start, c)) = chars.get(i) else {
            break;
        };
        let starts = c.is_ascii_digit()
            && !chars
                .get(i.wrapping_sub(1))
                .is_some_and(|(_, p)| p.is_alphanumeric() || *p == '_' || *p == '.')
            || i == 0 && c.is_ascii_digit();
        if !starts {
            i += 1;
            continue;
        }
        let mut j = i;
        while chars.get(j).is_some_and(|(_, ch)| is_number_char(*ch)) {
            j += 1;
        }
        // A trailing separator belongs to the sentence, not the number.
        while chars
            .get(j.wrapping_sub(1))
            .is_some_and(|(_, ch)| *ch == '.' || *ch == ',')
            && j > i + 1
        {
            j -= 1;
        }
        let end = chars.get(j).map_or(text.len(), |(at, _)| *at);
        let written = text.get(start..end).unwrap_or_default();
        let plain = written.replace(',', "");
        if let Ok(value) = plain.parse::<f64>() {
            let decimals = plain.split_once('.').map_or(0, |(_, d)| d.len());
            found.push((written.to_owned(), value, decimals, start, end));
        }
        i = j.max(i + 1);
    }
    found
}

fn unit_after(text: &str, end: usize) -> Option<String> {
    let rest = text.get(end..)?.trim_start_matches(' ');
    let word = rest
        .chars()
        .take_while(|c| c.is_alphabetic() || *c == '/' || *c == '\u{b5}')
        .collect::<String>()
        .to_lowercase();
    UNITS.contains(&word.as_str()).then_some(word)
}

/// The benchmark claims in a PR body.
#[must_use]
pub fn claims(body: &str) -> Vec<Claim> {
    let mut out = Vec::new();
    for line in body.lines() {
        let lower = line.to_lowercase();
        if !(lower.contains("bench") || lower.contains("criterion")) {
            continue;
        }
        for (text, value, decimals, _, end) in numbers(line) {
            if let Some(unit) = unit_after(line, end) {
                out.push(Claim {
                    line: line.trim().to_owned(),
                    text,
                    value,
                    decimals,
                    unit,
                });
            }
        }
    }
    out
}

/// Whether `claim` equals one of `values` to the precision it was written with.
#[must_use]
pub fn backed(claim: &Claim, values: &[f64]) -> bool {
    let decimals = i32::try_from(claim.decimals).unwrap_or(i32::MAX);
    let half = 0.5 * 10_f64.powi(-decimals);
    values
        .iter()
        .any(|v| (v - claim.value).abs() <= half + f64::EPSILON * v.abs())
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            walk(&path, out);
        } else if path.metadata().is_ok_and(|m| m.len() <= MAX_FILE_BYTES) {
            out.push(path);
        }
    }
}

/// Every number in the committed bench output under `root`.
#[must_use]
pub fn output_values(root: &Path) -> Vec<f64> {
    let mut files = Vec::new();
    for dir in &crate::config::active().paths.bench_outputs {
        walk(&root.join(dir), &mut files);
    }
    if let Ok(experiments) = std::fs::read_dir(root.join(crate::experiments::dir())) {
        for entry in experiments.flatten() {
            walk(&entry.path().join("results"), &mut files);
        }
    }
    let mut values = Vec::new();
    for file in files {
        if let Ok(text) = std::fs::read_to_string(&file) {
            values.extend(numbers(&text).into_iter().map(|n| n.1));
        }
    }
    values
}

/// The warning lines for every claim in `body` that `values` do not back.
#[must_use]
pub fn warnings(body: &str, values: &[f64]) -> Vec<String> {
    claims(body)
        .iter()
        .filter(|c| !backed(c, values))
        .map(|c| {
            format!(
                "bench-check: warning: `{} {}` in \"{}\" has no committed bench output behind it; commit the run under {} or {}/<name>/results and cite it",
                c.text,
                c.unit,
                c.line,
                crate::config::active().paths.bench_outputs.join(" or "),
                crate::experiments::dir()
            )
        })
        .collect()
}

/// Runs the command; 1 only with `--strict` and at least one unbacked claim.
///
/// # Errors
///
/// Returns the usage line for a bad argument, or a message when the body cannot be read.
#[expect(clippy::print_stdout, reason = "command output")]
pub fn command(default_root: &Path, args: &[String]) -> Result<u8, String> {
    let (mut body, mut root, mut strict) = (None, default_root.to_path_buf(), false);
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--body" => body = Some(iter.next().ok_or(USAGE)?.clone()),
            "--root" => root = PathBuf::from(iter.next().ok_or(USAGE)?),
            "--strict" => strict = true,
            _ => return Err(USAGE.to_owned()),
        }
    }
    let body = body.ok_or(USAGE)?;
    let text = std::fs::read_to_string(&body).map_err(|e| format!("{body}: {e}"))?;
    let lines = warnings(&text, &output_values(&root));
    for line in &lines {
        println!("{line}");
    }
    println!(
        "bench-check: {} benchmark claims, {} unbacked",
        claims(&text).len(),
        lines.len()
    );
    Ok(u8::from(strict && !lines.is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    fn put(path: impl AsRef<Path>, text: &str) {
        std::fs::File::create(path)
            .and_then(|mut f| f.write_all(text.as_bytes()))
            .unwrap();
    }

    #[test]
    fn claims_need_a_bench_word_and_a_unit() {
        let body = "bench: decode 12.3 ns per row, 4 GiB/s\nthe run took 40 ms\nbench ran 5 s of warmup\nbench took 2 seconds\nbenchmark sample size 100\nbench 3x faster, 15%";
        let got = claims(body);
        let texts: Vec<_> = got
            .iter()
            .map(|c| (c.text.as_str(), c.unit.as_str()))
            .collect();
        assert_eq!(texts, [("12.3", "ns"), ("4", "gib/s"), ("2", "seconds")]);
    }

    #[test]
    fn a_claim_is_backed_to_the_precision_it_was_written_with() {
        let claim = |s: &str| claims(&format!("bench {s} ns")).remove(0);
        assert!(backed(&claim("12.3"), &[12.3]));
        assert!(!backed(&claim("12.3"), &[12.4]));
        assert!(backed(&claim("12"), &[12.3]));
        assert!(!backed(&claim("12"), &[13.2]));
        assert!(backed(&claim("1,200"), &[1200.0]));
    }

    #[test]
    fn only_unbacked_claims_warn() {
        let body = "criterion: 12.3 ns and 99.9 ns";
        let said = warnings(body, &[12.3, 5.0]);
        assert_eq!(said.len(), 1);
        assert!(said[0].contains("99.9 ns"), "{said:?}");
    }

    #[test]
    fn output_is_read_from_the_committed_directories_only() {
        let dir = std::env::temp_dir().join(format!("xtask-bench-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("docs/measurements")).unwrap();
        std::fs::create_dir_all(dir.join("experiments/e1/results")).unwrap();
        std::fs::create_dir_all(dir.join("notes")).unwrap();
        put(
            dir.join("docs/measurements/run.txt"),
            "decode time: 12.3 ns/iter",
        );
        put(dir.join("experiments/e1/results/a.json"), "{\"p50\": 7.5}");
        put(dir.join("notes/other.txt"), "55.5");
        let values = output_values(&dir);
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(values.contains(&12.3) && values.contains(&7.5));
        assert!(!values.contains(&55.5));
    }

    #[test]
    fn strict_exits_1_on_an_unbacked_claim_and_warning_mode_exits_0() {
        let dir = std::env::temp_dir().join(format!("xtask-bench-cmd-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let body = dir.join("body.md");
        put(&body, "bench: 9.9 ns\n");
        let args = |strict: bool| {
            let mut a = vec![
                "--body".to_owned(),
                body.display().to_string(),
                "--root".to_owned(),
                dir.display().to_string(),
            ];
            if strict {
                a.push("--strict".to_owned());
            }
            a
        };
        let warn = command(&dir, &args(false)).unwrap();
        let strict = command(&dir, &args(true)).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!((warn, strict), (0, 1));
    }
}
