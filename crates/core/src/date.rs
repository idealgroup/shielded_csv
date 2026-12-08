//! Calendar dates in UTC, as configuration and services name them
//! (`YYYY-MM-DD`), counted as days since the Unix epoch. Plain arithmetic on
//! the proleptic Gregorian calendar, with no clock and no time zone data, so
//! it builds wherever the core does.

/// Seconds in a day.
pub const DAY_SECS: u64 = 86_400;

/// The day `now` (Unix seconds) falls on, in UTC.
pub fn day_of(now: u64) -> u32 {
    u32::try_from(now / DAY_SECS).unwrap_or(u32::MAX)
}

/// The day of an RFC 3339 timestamp, or of a bare `YYYY-MM-DD`: its date,
/// read as UTC, which is at most a day from the instant it names. Only the
/// first ten characters are read, and a day of month is checked against 31,
/// not its month's length; [`parse_date`] is the strict reading.
pub fn day_of_date(at: &str) -> Option<u32> {
    let date = at.get(..10)?.as_bytes();
    if date[4] != b'-' || date[7] != b'-' {
        return None;
    }
    let number = |digits: &[u8]| std::str::from_utf8(digits).ok()?.parse::<i64>().ok();
    let (year, month, day) = (
        number(&date[..4])?,
        number(&date[5..7])?,
        number(&date[8..])?,
    );
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // Days from the civil date, the year counted from March.
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let of_era = year.rem_euclid(400);
    let of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let days = era * 146_097 + of_era * 365 + of_era / 4 - of_era / 100 + of_year - 719_468;
    u32::try_from(days).ok()
}

/// `day` as `YYYY-MM-DD`.
pub fn date_of_day(day: u32) -> String {
    let z = i64::from(day) + 719_468;
    let (era, of_era) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let year_of_era = (of_era - of_era / 1_460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let from_march = (5 * of_year + 2) / 153;
    let day = of_year - (153 * from_march + 2) / 5 + 1;
    let month = (from_march + 2) % 12 + 1;
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

/// The day `date` names, if it is exactly a `YYYY-MM-DD` date that exists
/// (no time, no 31 November).
pub fn parse_date(date: &str) -> Option<u32> {
    if date.len() != 10 || !date.bytes().all(|b| b.is_ascii_digit() || b == b'-') {
        return None;
    }
    day_of_date(date).filter(|&day| date_of_day(day) == date)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_date_is_read_as_its_utc_day() {
        assert_eq!(day_of_date("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(day_of_date("2000-02-29T23:59:59Z"), Some(11_016));
        assert_eq!(day_of_date("2026-11-15T08:30:00.000Z"), Some(20_772));
        assert_eq!(day_of_date("2025-01-01"), Some(20_089));
        for malformed in [
            "",
            "2026-11",
            "2026/11/15",
            "2026-13-01",
            "2026-11-00",
            "yesterday!",
        ] {
            assert_eq!(day_of_date(malformed), None, "{malformed}");
        }
    }

    #[test]
    fn a_day_and_its_date_round_trip() {
        for day in [0, 11_016, 20_089, 20_772, 20_811, 20_818, 40_000] {
            assert_eq!(parse_date(&date_of_day(day)), Some(day));
        }
        assert_eq!(date_of_day(20_812), "2026-12-25");
        assert_eq!(day_of(20_812 * DAY_SECS), 20_812);
        assert_eq!(day_of(20_813 * DAY_SECS - 1), 20_812);
    }

    #[test]
    fn only_a_whole_existing_date_parses_strictly() {
        assert_eq!(parse_date("2026-12-25"), Some(20_812));
        for malformed in [
            "2026-11-31",
            "2026-02-29",
            "2026-12-25T00:00:00Z",
            "2026-12-5",
            " 2026-12-25",
            "+026-12-25",
        ] {
            assert_eq!(parse_date(malformed), None, "{malformed}");
        }
        assert_eq!(parse_date("2028-02-29"), Some(21_243));
    }
}
