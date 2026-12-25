#![forbid(unsafe_code)]
//! Points in time as search logs have them: RFC 3339 in UTC with milliseconds.

use std::fmt;
use std::ops::{Range, RangeInclusive, RangeTo};
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Serialize, Serializer};

#[expect(
    clippy::redundant_pub_crate,
    reason = "pub(crate) satisfies rustc unreachable_pub inside private binary module"
)]
pub(crate) const MS_PER_DAY: u64 = 86_400_000;
/// Days from the start of March of the year 0, where the calendar repeats every 400 years, to 1970.
const DAYS_BEFORE_1970: u64 = 719_468;
const DAYS_PER_400_YEARS: u64 = 146_097;

/// Milliseconds since 1970.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[expect(
    clippy::redundant_pub_crate,
    reason = "pub(crate) satisfies rustc unreachable_pub inside private binary module"
)]
pub(crate) struct Timestamp(pub(crate) u64);

impl Timestamp {
    pub(crate) fn now() -> Self {
        let elapsed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        Self(u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
    }

    /// Returns the milliseconds from `earlier` to this, or `0` if it was later.
    pub(crate) const fn ms_since(self, earlier: Self) -> u64 {
        self.0.saturating_sub(earlier.0)
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (year, month, day) = date_of(self.0 / MS_PER_DAY);
        let ms = self.0 % MS_PER_DAY;
        let (seconds, ms) = (ms / 1_000, ms % 1_000);
        let (hour, minute, second) = (seconds / 3_600, seconds / 60 % 60, seconds % 60);
        write!(
            f,
            "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{ms:03}Z"
        )
    }
}

impl Serialize for Timestamp {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

/// The text is not a time from 1970 on in the format of RFC 3339.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::redundant_pub_crate,
    reason = "pub(crate) satisfies rustc unreachable_pub inside private binary module"
)]
pub(crate) struct InvalidTimestamp;

/// Reads any precision and any offset, because logs of other programs and exports have them.
impl FromStr for Timestamp {
    type Err = InvalidTimestamp;

    fn from_str(text: &str) -> Result<Self, InvalidTimestamp> {
        parse(text).ok_or(InvalidTimestamp)
    }
}

fn parse(text: &str) -> Option<Timestamp> {
    let separators = [4, 7, 10, 13, 16].map(|at| text.as_bytes().get(at).copied().unwrap_or(0));
    if !matches!(separators, [b'-', b'-', b'T' | b't' | b' ', b':', b':']) {
        return None;
    }
    let number = |digits: Range<usize>, allowed: RangeInclusive<u64>| -> Option<u64> {
        let digits = text.get(digits)?;
        let is_number = digits.bytes().all(|byte| byte.is_ascii_digit());
        let number = digits.parse().ok().filter(|_| is_number)?;
        allowed.contains(&number).then_some(number)
    };
    let (year, month, day) = (
        number(0..4, 1_970..=9_999)?,
        number(5..7, 1..=12)?,
        number(8..10, 1..=31)?,
    );
    // A leap second counts as the first one after it.
    let (hour, minute, second) = (
        number(11..13, 0..=23)?,
        number(14..16, 0..=59)?,
        number(17..19, 0..=60)?,
    );

    let rest = text.get(19..)?;
    let (ms, zone) = rest.strip_prefix('.').map_or(Some((0, rest)), |rest| {
        let end = rest.find(|ch: char| !ch.is_ascii_digit())?;
        let (fraction, zone) = rest.split_at_checked(end)?;
        let digits = fraction.get(..3).unwrap_or(fraction);
        let scale = [1_000_u64, 100, 10, 1].get(digits.len())?;
        Some((digits.parse::<u64>().ok()?.checked_mul(*scale)?, zone))
    })?;

    let seconds = hour
        .checked_mul(3_600)?
        .checked_add(minute.checked_mul(60)?)?
        .checked_add(second)?;
    let local = days_until(year, month, day)?
        .checked_mul(MS_PER_DAY)?
        .checked_add(seconds.checked_mul(1_000)?)?
        .checked_add(ms)?;
    // Local time is ahead of UTC with `+`.
    let offset_ms = parse_offset(zone)?.checked_neg()?;
    local.checked_add_signed(offset_ms).map(Timestamp)
}

/// Returns the milliseconds by which `zone`, such as `Z` or `+09:00`, is ahead of UTC.
fn parse_offset(zone: &str) -> Option<i64> {
    let (sign, zone) = match zone.split_at_checked(1)? {
        ("Z" | "z", "") => return Some(0),
        ("+", zone) => (1, zone),
        ("-", zone) => (-1, zone),
        _ => return None,
    };
    let (hours, minutes) = zone.split_once(':')?;
    let hours = hours.parse::<u32>().ok().filter(|hours| *hours < 24)?;
    let minutes = minutes.parse::<u32>().ok().filter(|min| *min < 60)?;
    let minutes = hours.checked_mul(60)?.checked_add(minutes)?;
    i64::from(minutes).checked_mul(60_000)?.checked_mul(sign)
}

/// Difference between the time that people use and UTC.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[expect(
    clippy::redundant_pub_crate,
    reason = "pub(crate) satisfies rustc unreachable_pub inside private binary module"
)]
pub(crate) struct UtcOffset {
    ms: i64,
}

impl FromStr for UtcOffset {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        parse_offset(text)
            .map(|ms| Self { ms })
            .ok_or("not an offset like +09:00, -05:00, or Z")
    }
}

impl fmt::Display for UtcOffset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let minutes = self.ms.unsigned_abs() / 60_000;
        match self.ms {
            0 => write!(f, "UTC"),
            ms => {
                let sign = if ms < 0 { '-' } else { '+' };
                write!(f, "UTC{sign}{:02}:{:02}", minutes / 60, minutes % 60)
            }
        }
    }
}

impl UtcOffset {
    /// Returns the time at which clocks with this offset show `local`.
    pub(crate) const fn to_utc(self, local: Timestamp) -> Timestamp {
        Timestamp(local.0.saturating_add_signed(self.ms.saturating_neg()))
    }

    /// Returns the date of `time`, such as `2026-12-25`.
    pub(crate) fn day(self, time: Timestamp) -> String {
        self.text(time, ..10)
    }

    /// Returns the date and the time of day, such as `2026-12-25 12:55`.
    pub(crate) fn minute(self, time: Timestamp) -> String {
        self.text(time, ..16).replace('T', " ")
    }

    fn text(self, time: Timestamp, part: RangeTo<usize>) -> String {
        let local = Timestamp(time.0.saturating_add_signed(self.ms)).to_string();
        local.get(part).unwrap_or(&local).to_owned()
    }
}

/// Returns the year, the month, and the day that is `days` after the first one of 1970.
///
/// Years are counted from March, so that the leap day is the last one. The algorithm is
/// `civil_from_days` by Howard Hinnant.
const fn date_of(days: u64) -> (u64, u64, u64) {
    let days = days.saturating_add(DAYS_BEFORE_1970);
    let day_of_era = days % DAYS_PER_400_YEARS;
    let leap_days = (day_of_era / 1_460)
        .saturating_add(day_of_era / 146_096)
        .saturating_sub(day_of_era / 36_524);
    let year_of_era = day_of_era.saturating_sub(leap_days) / 365;
    let day_of_year = day_of_era.saturating_sub(days_of_years(year_of_era));
    let shifted_month = day_of_year.saturating_mul(5).saturating_add(2) / 153;
    let day = day_of_year
        .saturating_sub(days_of_months(shifted_month))
        .saturating_add(1);
    let year = (days / DAYS_PER_400_YEARS)
        .saturating_mul(400)
        .saturating_add(year_of_era);
    if shifted_month < 10 {
        (year, shifted_month.saturating_add(3), day)
    } else {
        (year.saturating_add(1), shifted_month.saturating_sub(9), day)
    }
}

/// Returns the number of days from the first one of 1970 to a date, which must not be before that.
fn days_until(year: u64, month: u64, day: u64) -> Option<u64> {
    let (year, shifted_month) = if month > 2 {
        (year, month.checked_sub(3)?)
    } else {
        (year.checked_sub(1)?, month.checked_add(9)?)
    };
    let days = (year / 400)
        .checked_mul(DAYS_PER_400_YEARS)?
        .checked_add(days_of_years(year % 400))?
        .checked_add(days_of_months(shifted_month))?
        .checked_add(day.checked_sub(1)?)?
        .checked_sub(DAYS_BEFORE_1970)?;
    // The 31st of a shorter month would be a day of the next one.
    (date_of(days).2 == day).then_some(days)
}

/// Returns the number of days in the first `years` years of an era.
const fn days_of_years(years: u64) -> u64 {
    years
        .saturating_mul(365)
        .saturating_add(years / 4)
        .saturating_sub(years / 100)
}

/// Returns the number of days in the first `months` months from March on.
const fn days_of_months(months: u64) -> u64 {
    months.saturating_mul(153).saturating_add(2) / 5
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_and_reads_known_times() {
        for (ms, text) in [
            (0, "1970-01-01T00:00:00.000Z"),
            (951_782_400_000, "2000-02-29T00:00:00.000Z"),
            (951_868_799_999, "2000-02-29T23:59:59.999Z"),
            (1_709_251_200_000, "2024-03-01T00:00:00.000Z"),
            (1_798_156_799_123, "2026-12-24T23:59:59.123Z"),
            (4_107_542_400_000, "2100-03-01T00:00:00.000Z"),
        ] {
            assert_eq!(Timestamp(ms).to_string(), text);
            assert_eq!(text.parse(), Ok(Timestamp(ms)));
        }
        // Every day for 400 years, after which the calendar repeats.
        for day in 0..DAYS_PER_400_YEARS {
            let noon = Timestamp(day * MS_PER_DAY + MS_PER_DAY / 2);
            assert_eq!(noon.to_string().parse(), Ok(noon));
        }
    }

    #[test]
    fn reads_other_precisions_and_offsets() {
        let expected = Ok(Timestamp(1_798_156_799_120));
        for text in [
            "2026-12-24T23:59:59.12Z",
            "2026-12-24T23:59:59.120999999Z",
            "2026-12-25T08:59:59.12+09:00",
            "2026-12-24 18:59:59.12-05:00",
        ] {
            assert_eq!(text.parse(), expected, "{text}");
        }
        assert_eq!("1970-01-01T00:00:01Z".parse(), Ok(Timestamp(1_000)));
        for wrong in [
            "",
            "2026-12-24",
            "2026-12-24T23:59:59",
            "2026-02-29T00:00:00Z",
            "2026-13-01T00:00:00Z",
            "2026-12-24T24:00:00Z",
            "2026-12-24T23:59:59.Zz",
            "2026-12-24T23:59:59+0900",
            "1969-12-31T23:59:59Z",
            "26-12-24T23:59:59Z",
            "2026-1２-24T23:59:59Z",
        ] {
            assert_eq!(wrong.parse::<Timestamp>(), Err(InvalidTimestamp), "{wrong}");
        }
    }
}
