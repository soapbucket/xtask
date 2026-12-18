//! The verified minimum fixed release of an advisory finding (#8): the lowest published,
//! non-yanked release above the locked version that satisfies one of the advisory's patched
//! ranges, read from an index entry fetched during this run. A patched range's lower bound need
//! not be a published release, ranges can be exclusive and there can be several, and a warm local
//! index can be stale, so anything short of a fresh entry that lists the locked version names no
//! release.

use std::cmp::Ordering;
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::Value;

/// The crates.io sparse index; the only registry whose entries this step fetches.
const SPARSE_INDEX: &str = "https://index.crates.io/";

/// The source strings `cargo deny` gives a crates.io package.
const CRATES_IO: [&str; 2] = [
    "registry+https://github.com/rust-lang/crates.io-index",
    "sparse+https://index.crates.io/",
];

/// The longest one index fetch may take, inside the step deadline.
const FETCH_LIMIT: Duration = Duration::from_secs(30);

/// One published release in an index entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Release {
    /// The version as published.
    pub(crate) version: String,
    /// Whether it is yanked.
    pub(crate) yanked: bool,
}

/// A crate's index entry and whether it was fetched from the registry during this run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IndexEntry {
    /// Every release the entry lists.
    pub(crate) releases: Vec<Release>,
    /// Fetched from the registry now, not read from a local cache.
    pub(crate) fresh: bool,
}

/// Reads a crate's index entry.
pub(crate) trait Index {
    /// The entry of crate `name`, within `limit`.
    ///
    /// # Errors
    /// Returns why the entry could not be read.
    fn entry(&mut self, name: &str, limit: Duration) -> Result<IndexEntry, String>;
}

/// What the lookup established.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// The minimum fixed release, verified published, not yanked and fresh.
    Fixed(String),
    /// No release can be named, and why.
    Unverified(String),
}

/// Whether `source` is crates.io.
pub(crate) fn is_crates_io(source: &str) -> bool {
    CRATES_IO.contains(&source)
}

/// The releases of a sparse index entry: one JSON object per line with `vers` and `yanked`.
///
/// # Errors
/// Returns the first line that is not a release.
pub(crate) fn parse_entry(text: &str) -> Result<Vec<Release>, String> {
    let mut releases = Vec::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let value: Value =
            serde_json::from_str(line).map_err(|e| format!("index line is not JSON: {e}"))?;
        let version = value
            .get("vers")
            .and_then(Value::as_str)
            .ok_or("index line has no vers")?;
        let yanked = value
            .get("yanked")
            .and_then(Value::as_bool)
            .ok_or("index line has no yanked flag")?;
        releases.push(Release {
            version: version.to_owned(),
            yanked,
        });
    }
    Ok(releases)
}

/// A release version: numbers, and whether it has a prerelease part. Build metadata is ignored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Version {
    major: u64,
    minor: u64,
    patch: u64,
    pre: bool,
}

impl Version {
    fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let text = text.split_once('+').map_or(text, |(v, _)| v);
        let (core, pre) = match text.split_once('-') {
            Some((core, pre)) if !pre.is_empty() => (core, true),
            Some(_) => return None,
            None => (text, false),
        };
        let mut parts = core.split('.');
        let mut number = || -> Option<u64> {
            let part = parts.next()?;
            (!part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
                .then(|| part.parse().ok())
                .flatten()
        };
        let version = Self {
            major: number()?,
            minor: number()?,
            patch: number()?,
            pre,
        };
        parts.next().is_none().then_some(version)
    }

    fn key(self) -> (u64, u64, u64) {
        (self.major, self.minor, self.patch)
    }
}

/// One comparator of a requirement: its operator and up to three version numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Comparator {
    op: Op,
    major: u64,
    minor: Option<u64>,
    patch: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Exact,
    Greater,
    GreaterEq,
    Less,
    LessEq,
    Tilde,
    Caret,
}

impl Comparator {
    fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let (op, rest) = [
            (">=", Op::GreaterEq),
            ("<=", Op::LessEq),
            (">", Op::Greater),
            ("<", Op::Less),
            ("=", Op::Exact),
            ("~", Op::Tilde),
            ("^", Op::Caret),
        ]
        .iter()
        .find_map(|(prefix, op)| text.strip_prefix(prefix).map(|rest| (*op, rest)))
        .unwrap_or((Op::Caret, text));
        let rest = rest.trim();
        // A prerelease or a wildcard in a patched range is not a form this lookup verifies.
        if rest.contains(['-', '+', '*', 'x', 'X', ' ']) {
            return None;
        }
        let mut parts = rest.split('.');
        let mut number = |required: bool| -> Option<Option<u64>> {
            match parts.next() {
                Some(part) if !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()) => {
                    part.parse().ok().map(Some)
                }
                Some(_) => None,
                None if required => None,
                None => Some(None),
            }
        };
        let major = number(true)??;
        let minor = number(false)?;
        let patch = if minor.is_some() {
            number(false)?
        } else {
            None
        };
        if parts.next().is_some() {
            return None;
        }
        Some(Self {
            op,
            major,
            minor,
            patch,
        })
    }

    /// Whether release `v` (no prerelease) satisfies this comparator, as Cargo reads it.
    fn matches(self, v: (u64, u64, u64)) -> bool {
        let (major, minor, patch) = (self.major, self.minor, self.patch);
        let low = (major, minor.unwrap_or(0), patch.unwrap_or(0));
        let cmp = v.cmp(&low);
        // The bound just above every version the partial comparator names.
        let above = match (minor, patch) {
            (None, _) => (major.saturating_add(1), 0, 0),
            (Some(minor), None) => (major, minor.saturating_add(1), 0),
            (Some(minor), Some(patch)) => (major, minor, patch.saturating_add(1)),
        };
        match self.op {
            Op::Exact => cmp != Ordering::Less && v < above,
            Op::Greater => v >= above,
            Op::GreaterEq => cmp != Ordering::Less,
            Op::Less => cmp == Ordering::Less,
            Op::LessEq => v < above,
            Op::Tilde => {
                let upper = match minor {
                    None => (major.saturating_add(1), 0, 0),
                    Some(minor) => (major, minor.saturating_add(1), 0),
                };
                cmp != Ordering::Less && v < upper
            }
            Op::Caret => {
                let upper = match (major, minor, patch) {
                    (0, Some(0), Some(patch)) => (0, 0, patch.saturating_add(1)),
                    (0, Some(minor), _) => (0, minor.saturating_add(1), 0),
                    (major, _, _) => (major.saturating_add(1), 0, 0),
                };
                cmp != Ordering::Less && v < upper
            }
        }
    }
}

/// A patched range: comparators joined by commas, all of which must hold.
fn parse_range(text: &str) -> Option<Vec<Comparator>> {
    let comparators: Option<Vec<Comparator>> = text.split(',').map(Comparator::parse).collect();
    comparators.filter(|c| !c.is_empty())
}

/// The lowest release in `entry` above `locked` that satisfies one of `ranges`, is published,
/// is not yanked and is not a prerelease, when `entry` is a fresh read that lists `locked`.
pub(crate) fn minimum_fixed(
    locked: &str,
    ranges: &[String],
    entry: Result<IndexEntry, String>,
) -> Verdict {
    let unverified = |why: &str| Verdict::Unverified(why.to_owned());
    let entry = match entry {
        Ok(entry) => entry,
        Err(why) => return Verdict::Unverified(format!("index entry unread ({why})")),
    };
    if !entry.fresh {
        return unverified("index entry not fetched in this run");
    }
    let Some(locked) = Version::parse(locked) else {
        return unverified("locked version unreadable");
    };
    if !entry
        .releases
        .iter()
        .any(|r| Version::parse(&r.version).is_some_and(|v| v.key() == locked.key()))
    {
        return unverified("the index entry does not list the locked version");
    }
    let Some(ranges) = ranges
        .iter()
        .map(|r| parse_range(r))
        .collect::<Option<Vec<_>>>()
    else {
        return unverified("a patched range has a form this check does not verify");
    };
    let best = entry
        .releases
        .iter()
        .filter(|r| !r.yanked)
        .filter_map(|r| Version::parse(&r.version).map(|v| (v, r)))
        .filter(|(v, _)| !v.pre && v.key() > locked.key())
        .filter(|(v, _)| {
            ranges
                .iter()
                .any(|range| range.iter().all(|c| c.matches(v.key())))
        })
        .min_by_key(|(v, _)| v.key());
    match best {
        Some((_, release)) => Verdict::Fixed(release.version.clone()),
        None => unverified("no published, non-yanked release above the locked one is patched"),
    }
}

/// The sparse index path of crate `name`.
fn sparse_path(name: &str) -> String {
    let name = name.to_ascii_lowercase();
    match name.len() {
        1 => format!("1/{name}"),
        2 => format!("2/{name}"),
        3 => format!("3/{}/{name}", name.get(..1).unwrap_or_default()),
        _ => format!(
            "{}/{}/{name}",
            name.get(..2).unwrap_or_default(),
            name.get(2..4).unwrap_or_default()
        ),
    }
}

/// The crates.io sparse index, read with `curl` in this run: an entry it returns is fresh.
pub(crate) struct SparseIndex;

impl Index for SparseIndex {
    fn entry(&mut self, name: &str, limit: Duration) -> Result<IndexEntry, String> {
        if !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(format!("not a crate name: {name}"));
        }
        let secs = limit.min(FETCH_LIMIT).as_secs().max(1);
        let url = format!("{SPARSE_INDEX}{}", sparse_path(name));
        let output = Command::new("curl")
            .args(["-fsS", "--max-time", &secs.to_string(), "--", &url])
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("curl: {e}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!(
                "{url}: {}",
                stderr.lines().next().unwrap_or("failed")
            ));
        }
        Ok(IndexEntry {
            releases: parse_entry(&String::from_utf8_lossy(&output.stdout))?,
            fresh: true,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{IndexEntry, Release, Verdict, minimum_fixed, parse_entry, sparse_path};

    #[expect(
        clippy::unnecessary_wraps,
        reason = "the lookup takes the index read's result, which a fixture supplies"
    )]
    fn entry(releases: &[(&str, bool)], fresh: bool) -> Result<IndexEntry, String> {
        Ok(IndexEntry {
            releases: releases
                .iter()
                .map(|(v, yanked)| Release {
                    version: (*v).to_owned(),
                    yanked: *yanked,
                })
                .collect(),
            fresh,
        })
    }

    fn ranges(list: &[&str]) -> Vec<String> {
        list.iter().map(|r| (*r).to_owned()).collect()
    }

    fn fixed(v: &str) -> Verdict {
        Verdict::Fixed(v.to_owned())
    }

    #[test]
    fn an_inclusive_lower_bound_that_was_never_published_names_the_next_release() {
        let index = entry(
            &[("1.6.0", false), ("1.6.2", false), ("1.7.0", false)],
            true,
        );
        assert_eq!(
            minimum_fixed("1.6.0", &ranges(&[">=1.6.1"]), index),
            fixed("1.6.2")
        );
    }

    #[test]
    fn exclusive_bounds_are_honored() {
        // `>1.2.3` excludes 1.2.3 itself; `<0.3.0` excludes 0.3.0.
        let index = entry(
            &[("1.2.2", false), ("1.2.3", false), ("1.2.4", false)],
            true,
        );
        assert_eq!(
            minimum_fixed("1.2.2", &ranges(&[">1.2.3, <1.3.0"]), index),
            fixed("1.2.4")
        );
        let index = entry(&[("0.2.4", false), ("0.3.0", false)], true);
        assert!(matches!(
            minimum_fixed("0.2.4", &ranges(&[">=0.2.5, <0.3.0"]), index),
            Verdict::Unverified(_)
        ));
    }

    #[test]
    fn multiple_ranges_take_the_lowest_published_upgrade_and_skip_yanked_and_prereleases() {
        let index = entry(
            &[
                ("0.6.14", false),
                ("1.6.0", false),
                ("1.6.1", true),
                ("1.6.2-rc.1", false),
                ("1.6.2", false),
            ],
            true,
        );
        // 0.6.14 is patched but below the locked release, so it is no upgrade.
        assert_eq!(
            minimum_fixed("1.6.0", &ranges(&[">=0.6.14, <1.0.0", ">=1.6.1"]), index),
            fixed("1.6.2")
        );
        let index = entry(
            &[("0.5.0", false), ("0.6.13", false), ("0.6.15", false)],
            true,
        );
        assert_eq!(
            minimum_fixed("0.5.0", &ranges(&[">=0.6.14, <1.0.0", ">=1.6.1"]), index),
            fixed("0.6.15")
        );
    }

    #[test]
    fn a_warm_stale_index_or_an_unread_one_names_no_release() {
        let stale = entry(&[("1.6.0", false), ("1.6.1", false)], false);
        assert_eq!(
            minimum_fixed("1.6.0", &ranges(&[">=1.6.1"]), stale),
            Verdict::Unverified("index entry not fetched in this run".to_owned())
        );
        assert!(matches!(
            minimum_fixed("1.6.0", &ranges(&[">=1.6.1"]), Err("offline".into())),
            Verdict::Unverified(why) if why.contains("offline")
        ));
        // A fresh entry without the locked release is not this crate's registry.
        let other = entry(&[("1.6.1", false)], true);
        assert!(matches!(
            minimum_fixed("1.6.0", &ranges(&[">=1.6.1"]), other),
            Verdict::Unverified(_)
        ));
    }

    #[test]
    fn caret_tilde_and_partial_ranges_follow_cargo() {
        let index =
            |list: &[&str]| entry(&list.iter().map(|v| (*v, false)).collect::<Vec<_>>(), true);
        let all = ["0.3.1", "0.3.2", "0.4.0", "1.0.0", "1.2.0", "2.0.0"];
        for (range, locked, want) in [
            ("^0.3.2", "0.3.1", Some("0.3.2")),
            ("^0.3.2", "0.3.2", None),
            ("0.4", "0.3.1", Some("0.4.0")),
            ("~1.2", "1.0.0", Some("1.2.0")),
            ("=1.2.0", "1.0.0", Some("1.2.0")),
            (">1", "1.0.0", Some("2.0.0")),
            ("<=1.0", "0.3.1", Some("0.3.2")),
        ] {
            let got = minimum_fixed(locked, &ranges(&[range]), index(&all));
            match want {
                Some(v) => assert_eq!(got, fixed(v), "{range} from {locked}"),
                None => assert!(matches!(got, Verdict::Unverified(_)), "{range}: {got:?}"),
            }
        }
        // A form this check does not read names no release.
        assert!(matches!(
            minimum_fixed("0.3.1", &ranges(&[">=0.3.2-alpha"]), index(&all)),
            Verdict::Unverified(_)
        ));
    }

    #[test]
    fn index_entries_and_paths_parse() {
        let text = "{\"name\":\"a\",\"vers\":\"1.0.0\",\"yanked\":false}\n{\"name\":\"a\",\"vers\":\"1.0.1\",\"yanked\":true}\n";
        assert_eq!(
            parse_entry(text).unwrap(),
            [
                Release {
                    version: "1.0.0".into(),
                    yanked: false
                },
                Release {
                    version: "1.0.1".into(),
                    yanked: true
                }
            ]
        );
        let error = parse_entry("{\"vers\":\"1.0.0\"}").unwrap_err();
        assert!(error.contains("yanked"), "{error}");
        for (name, path) in [
            ("a", "1/a"),
            ("ab", "2/ab"),
            ("abc", "3/a/abc"),
            ("SmallVec", "sm/al/smallvec"),
        ] {
            assert_eq!(sparse_path(name), path);
        }
    }
}
