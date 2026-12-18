//! Reading libtest's summary line, shared by every step that must prove tests actually ran.

/// Counts from a libtest `test result:` line: passed, failed, ignored.
pub fn parse_libtest(output: &str) -> Option<(u64, u64, u64)> {
    let line = output.lines().find(|l| l.starts_with("test result:"))?;
    let count = |word: &str| {
        let head = line.split(word).next()?;
        head.split_whitespace().next_back()?.parse::<u64>().ok()
    };
    Some((count(" passed")?, count(" failed")?, count(" ignored")?))
}

/// Counts summed over every `test result:` line: a workspace run prints one per test binary, and
/// the binaries that match nothing print zeros.
pub fn parse_libtest_sum(output: &str) -> Option<(u64, u64, u64)> {
    let mut total: Option<(u64, u64, u64)> = None;
    for line in output.lines().filter(|l| l.starts_with("test result:")) {
        let (p, f, i) = parse_libtest(line)?;
        let (tp, tf, ti) = total.unwrap_or_default();
        total = Some((tp + p, tf + f, ti + i));
    }
    total
}
