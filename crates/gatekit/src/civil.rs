//! Calendar arithmetic for run timestamps: `YYYYMMDD` dates and `YYYYMMDDTHHMMSSZ` stamps, UTC.
//! The one place the tooling turns a clock reading into a date and back.

/// Days since 1970-01-01 of a `YYYYMMDD` date (the first eight characters of a run timestamp),
/// or `None` when it is not a date.
#[must_use]
pub fn day_number(date: &str) -> Option<i64> {
    // The fields are ASCII digits: `parse` alone would take a sign, so `2026+1+1` would read
    // as a date. A stamp is longer and is read by its first eight characters.
    let digits = date.get(..8)?;
    if !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let part = |from: usize, to: usize| digits.get(from..to)?.parse::<i64>().ok();
    let (y, m, d) = (part(0, 4)?, part(4, 6)?, part(6, 8)?);
    let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    let days_in_month = match m {
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        _ => return None,
    };
    if !(1..=days_in_month).contains(&d) {
        return None;
    }
    // Howard Hinnant's `days_from_civil`.
    let y = if m <= 2 { y - 1 } else { y };
    let (era, yoe) = (y.div_euclid(400), y.rem_euclid(400));
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    Some(era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468)
}

/// `(year, month, day)` of `days` after 1970-01-01 (Howard Hinnant's `civil_from_days`).
fn civil(days: u64) -> (u64, u64, u64) {
    let z = days + 719_468;
    let (era, doe) = (z / 146_097, z % 146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (day, month) = (
        doy - (153 * mp + 2) / 5 + 1,
        if mp < 10 { mp + 3 } else { mp - 9 },
    );
    (yoe + era * 400 + u64::from(month <= 2), month, day)
}

/// `YYYYMMDD` of `secs` after the Unix epoch.
#[must_use]
pub fn date_of(secs: u64) -> String {
    let (year, month, day) = civil(secs / 86_400);
    format!("{year:04}{month:02}{day:02}")
}

/// `secs` after the Unix epoch as a run timestamp, `20261118T031500Z`.
#[must_use]
pub fn stamp(secs: u64) -> String {
    let rest = secs % 86_400;
    format!(
        "{}T{:02}{:02}{:02}Z",
        date_of(secs),
        rest / 3_600,
        rest % 3_600 / 60,
        rest % 60
    )
}

/// Whether `text` is a run timestamp: `YYYYMMDDTHHMMSSZ` with a real date and time of day.
#[must_use]
pub fn is_stamp(text: &str) -> bool {
    let part = |from: usize, to: usize| text.get(from..to)?.parse::<u32>().ok();
    let shaped = text.len() == 16
        && text.char_indices().all(|(i, c)| match i {
            8 => c == 'T',
            15 => c == 'Z',
            _ => c.is_ascii_digit(),
        });
    let timed = part(9, 11).is_some_and(|h| h < 24)
        && part(11, 13).is_some_and(|m| m < 60)
        && part(13, 15).is_some_and(|s| s < 60);
    shaped && timed && day_number(text).is_some()
}

/// Days since 1970-01-01 of a dashed `YYYY-MM-DD` date, or `None` when it is not one.
#[must_use]
pub fn dashed_day(date: &str) -> Option<i64> {
    let mut parts = date.split('-');
    let (y, m, d) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || y.len() != 4 || m.len() != 2 || d.len() != 2 {
        return None;
    }
    day_number(&format!("{y}{m}{d}"))
}
