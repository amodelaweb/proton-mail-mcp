//! One reading of dates and times: a value with a UTC offset is that instant; anything without one (a date, a
//! date-time, "today", a daily cap) is the clock of `time_zone`, or of this computer when none is given.
//!
//! Instants are `DateTime<Utc>` or JS-style milliseconds since the epoch. A zone is `Option<Tz>`: callers parse the
//! zone name first (the reference threw RangeError for an unknown zone at the same point).

use chrono::{DateTime, Datelike, Local, NaiveDate, Offset, TimeZone, Utc};
pub use chrono_tz::Tz;
use serde::{Deserialize, Serialize};

use crate::js::{iso_from_millis, iso_string};

const DAY_MS: i64 = 86_400_000;

fn date_only() -> &'static regex::Regex {
    regex!(r"^([0-9]{4})(?:-([0-9]{2})(?:-([0-9]{2}))?)?$")
}

fn zoneless() -> &'static regex::Regex {
    regex!(
        r"(?i)^([0-9]{4})-([0-9]{2})-([0-9]{2})[T ]([0-9]{2}):([0-9]{2})(?::([0-9]{2})(?:\.([0-9]+))?)?$"
    )
}

fn offset_seconds_at(time: i64, zone: Option<Tz>) -> i64 {
    let offset = match zone {
        Some(tz) => tz
            .timestamp_millis_opt(time)
            .single()
            .map(|at| at.offset().fix().local_minus_utc()),
        None => Local
            .timestamp_millis_opt(time)
            .single()
            .map(|at| at.offset().fix().local_minus_utc()),
    };
    i64::from(offset.unwrap_or(0))
}

/// The clock reading in `zone` at `time`, written as if it were UTC (milliseconds).
pub fn wall_clock(time: i64, zone: Option<Tz>) -> i64 {
    time + offset_seconds_at(time, zone) * 1000
}

/// The instant at which `zone` shows `wall`. A time that happens twice is the earlier one; a time the clocks skip
/// moves forward by the length of the gap, so a skipped midnight is the first instant of that day.
pub fn instant_of(wall: i64, zone: Option<Tz>) -> i64 {
    let candidate = |shift: i64| wall - (wall_clock(wall + shift, zone) - (wall + shift));
    let (before, after) = (candidate(-DAY_MS), candidate(DAY_MS));
    [before, after]
        .into_iter()
        .filter(|time| wall_clock(*time, zone) == wall)
        .min()
        .unwrap_or(before)
}

pub fn is_date_only(value: &str) -> bool {
    date_only().is_match(value.trim()) || !regex!(r"[0-9]:[0-9]").is_match(value)
}

pub fn is_zoneless_date_time(value: &str) -> bool {
    zoneless().is_match(value.trim())
}

fn millis(time: i64) -> Option<DateTime<Utc>> {
    Utc.timestamp_millis_opt(time).single()
}

fn utc_wall(
    year: i32,
    month: u32,
    day: u32,
    hour: i64,
    minute: i64,
    second: i64,
    ms: i64,
) -> Option<i64> {
    let date = NaiveDate::from_ymd_opt(year, month, day)?;
    let midnight = date.and_hms_opt(0, 0, 0)?.and_utc().timestamp_millis();
    Some(midnight + ((hour * 60 + minute) * 60 + second) * 1000 + ms)
}

/// A caller's date or date-time as an instant; `None` when it is not a real one.
pub fn parse_when(value: &str, zone: Option<Tz>) -> Option<DateTime<Utc>> {
    let text = value.trim();
    if let Some(calendar) = regex!(r"^([0-9]{4})-([0-9]{2})-([0-9]{2})").captures(text) {
        let number = |index: usize| calendar[index].parse::<u32>().unwrap_or(0);
        // A date such as 2026-02-30 is not one (JS Date would roll it into March).
        NaiveDate::from_ymd_opt(calendar[1].parse().unwrap_or(0), number(2), number(3))?;
    }
    if let Some(parts) = date_only()
        .captures(text)
        .or_else(|| zoneless().captures(text))
    {
        let get = |index: usize, default: &str| {
            parts
                .get(index)
                .map_or(default.to_owned(), |m| m.as_str().to_owned())
        };
        let num = |index: usize, default: &str| get(index, default).parse::<i64>().unwrap_or(-1);
        let (year, month, day) = (num(1, "0"), num(2, "01"), num(3, "01"));
        let (hour, minute, second) = (num(4, "00"), num(5, "00"), num(6, "00"));
        if !(1..=12).contains(&month)
            || !(1..=31).contains(&day)
            || hour > 24
            || minute > 59
            || second > 59
        {
            return None;
        }
        if hour == 24 && (minute > 0 || second > 0) {
            return None;
        }
        let fraction = format!("{:0<3}", get(7, ""));
        let ms = fraction[..3].parse::<i64>().unwrap_or(0);
        let wall = utc_wall(
            i32::try_from(year).ok()?,
            month as u32,
            day as u32,
            hour,
            minute,
            second,
            ms,
        )?;
        return millis(instant_of(wall, zone));
    }
    let parsed = parse_js_date(text)?;
    // Other spellings ("March 5 2026") are read as this computer's time; carry that clock into `zone`.
    let has_offset = regex!(r"(?i)(?:Z|GMT|UTC|[+-][0-9]{2}:?[0-9]{2})(?-u:\b)").is_match(text);
    match zone {
        Some(_) if !has_offset => millis(instant_of(
            wall_clock(parsed.timestamp_millis(), None),
            zone,
        )),
        _ => Some(parsed),
    }
}

const MONTHS: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];
const WEEKDAYS: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];

/// `new Date(text)`: ISO forms (a bare date is UTC, a date-time without offset is local time), RFC 2822, and the
/// common legacy spellings V8 reads ("March 5 2026", "5 Mar 2026 10:00", "3/5/2026", "Mar 5, 2026 10:00 GMT+0100").
pub fn parse_js_date(value: &str) -> Option<DateTime<Utc>> {
    let text = value.trim();
    if text.is_empty() {
        return None;
    }
    if let Some(parts) =
        regex!(r"^([+-][0-9]{6}|[0-9]{4})(?:-([0-9]{2})(?:-([0-9]{2}))?)?$").captures(text)
    {
        let year: i32 = parts[1].parse().ok()?;
        let month = parts.get(2).map_or(Some(1), |m| m.as_str().parse().ok())?;
        let day = parts.get(3).map_or(Some(1), |m| m.as_str().parse().ok())?;
        return millis(utc_wall(year, month, day, 0, 0, 0, 0)?);
    }
    let iso = regex!(
        r"(?i)^([0-9]{4})-([0-9]{2})-([0-9]{2})[T ]([0-9]{2}):([0-9]{2})(?::([0-9]{2})(?:\.([0-9]+))?)?\s*(Z|[+-][0-9]{2}:?[0-9]{2})?$"
    );
    if let Some(parts) = iso.captures(text) {
        let num = |index: usize| {
            parts
                .get(index)
                .map_or(0, |m| m.as_str().parse::<i64>().unwrap_or(-1))
        };
        let (hour, minute, second) = (num(4), num(5), num(6));
        if hour > 24 || minute > 59 || second > 59 || (hour == 24 && minute + second > 0) {
            return None;
        }
        let fraction = format!("{:0<3}", parts.get(7).map_or("", |m| m.as_str()));
        let ms = fraction[..3].parse::<i64>().unwrap_or(0);
        let wall = utc_wall(
            num(1) as i32,
            num(2) as u32,
            num(3) as u32,
            hour,
            minute,
            second,
            ms,
        )?;
        return match parts.get(8) {
            Some(zone) => millis(wall - offset_text_seconds(zone.as_str())? * 1000),
            None => millis(instant_of(wall, None)),
        };
    }
    if let Ok(parsed) = DateTime::parse_from_rfc2822(text) {
        return Some(parsed.with_timezone(&Utc));
    }
    parse_legacy(text)
}

fn offset_text_seconds(text: &str) -> Option<i64> {
    if text.eq_ignore_ascii_case("z") {
        return Some(0);
    }
    let sign = if text.starts_with('-') { -1 } else { 1 };
    let digits: String = text[1..].chars().filter(char::is_ascii_digit).collect();
    let (hours, minutes) = match digits.len() {
        4 => (
            digits[..2].parse::<i64>().ok()?,
            digits[2..].parse::<i64>().ok()?,
        ),
        1 | 2 => (digits.parse::<i64>().ok()?, 0),
        _ => return None,
    };
    Some(sign * (hours * 3600 + minutes * 60))
}

fn parse_legacy(text: &str) -> Option<DateTime<Utc>> {
    let (mut year, mut month, mut day) = (None::<i64>, None::<u32>, None::<i64>);
    let mut numbers: Vec<(i64, usize)> = Vec::new();
    let (mut hour, mut minute, mut second, mut ms) = (0_i64, 0_i64, 0_i64, 0_i64);
    let mut offset: Option<i64> = None;
    let mut meridiem: Option<bool> = None;
    let token_pattern = regex!(
        r"[A-Za-z]+(?:[+-][0-9]{1,2}(?::?[0-9]{2})?)?|[0-9]{1,2}:[0-9]{2}(?::[0-9]{2}(?:\.[0-9]+)?)?|[+-][0-9]{2}:?[0-9]{2}|[0-9]+(?:[/-][0-9]+[/-][0-9]+)?|[,.()\s]+|."
    );
    for token in token_pattern.find_iter(text).map(|m| m.as_str()) {
        let first = token.chars().next()?;
        if first.is_ascii_alphabetic() {
            let split = token.find(['+', '-']).unwrap_or(token.len());
            let (word, rest) = token.split_at(split);
            let lower = word.to_ascii_lowercase();
            if matches!(lower.as_str(), "z" | "gmt" | "utc" | "ut") {
                offset = Some(if rest.is_empty() {
                    0
                } else {
                    offset_text_seconds(rest)?
                });
            } else if !rest.is_empty() {
                return None;
            } else if lower == "am" || lower == "pm" {
                meridiem = Some(lower == "pm");
            } else if lower.len() >= 3 && MONTHS.iter().any(|m| lower.starts_with(m)) {
                month = MONTHS
                    .iter()
                    .position(|m| lower.starts_with(m))
                    .map(|index| index as u32 + 1);
            } else if lower.len() >= 3 && WEEKDAYS.iter().any(|w| lower.starts_with(w)) {
            } else if lower != "t" {
                return None;
            }
        } else if token.contains(':') && first.is_ascii_digit() {
            let mut pieces = token.split([':', '.']);
            hour = pieces.next()?.parse().ok()?;
            minute = pieces.next()?.parse().ok()?;
            second = pieces.next().map_or(Some(0), |s| s.parse().ok())?;
            ms = pieces
                .next()
                .map_or(Some(0), |s| format!("{s:0<3}")[..3].parse().ok())?;
        } else if first == '+' || first == '-' {
            offset = Some(offset_text_seconds(token)?);
        } else if first.is_ascii_digit() && token.contains(['/', '-']) {
            let parts: Vec<i64> = token
                .split(['/', '-'])
                .filter_map(|p| p.parse().ok())
                .collect();
            let [a, b, c] = parts[..] else { return None };
            let a_is_year = token.split(['/', '-']).next().is_some_and(|p| p.len() >= 3);
            let (y, m, d) = if a_is_year { (a, b, c) } else { (c, a, b) };
            year = Some(y);
            month = u32::try_from(m).ok();
            day = Some(d);
        } else if first.is_ascii_digit() {
            numbers.push((token.parse().ok()?, token.len()));
        } else if !token
            .trim_matches(|c: char| {
                c == ',' || c == '.' || c == '(' || c == ')' || c.is_whitespace()
            })
            .is_empty()
        {
            return None;
        }
    }
    for (number, digits) in numbers {
        if year.is_none() && (digits >= 3 || number > 31) {
            year = Some(number);
        } else if day.is_none() {
            day = Some(number);
        } else if year.is_none() {
            year = Some(number);
        } else {
            return None;
        }
    }
    let mut year = year?;
    if year < 50 {
        year += 2000;
    } else if year < 100 {
        year += 1900;
    }
    match meridiem {
        Some(true) if hour < 12 => hour += 12,
        Some(false) if hour == 12 => hour = 0,
        _ => {}
    }
    if hour > 24 || minute > 59 || second > 59 {
        return None;
    }
    let wall = utc_wall(
        i32::try_from(year).ok()?,
        month?,
        u32::try_from(day?).ok()?,
        hour,
        minute,
        second,
        ms,
    )?;
    millis(match offset {
        Some(seconds) => wall - seconds * 1000,
        None => instant_of(wall, None),
    })
}

/// The calendar day (YYYY-MM-DD) that `time` (ms) falls on in `zone`.
pub fn local_day(time: i64, zone: Option<Tz>) -> String {
    millis(wall_clock(time, zone))
        .map(|at| at.format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

/// `day` plus `days` calendar days; `None` when `day` is not a YYYY-MM-DD date.
pub fn add_days(day: &str, days: i64) -> Option<String> {
    let date = NaiveDate::parse_from_str(day, "%Y-%m-%d").ok()?;
    let moved = date.checked_add_signed(chrono::Duration::days(days))?;
    Some(format!(
        "{:04}-{:02}-{:02}",
        moved.year(),
        moved.month(),
        moved.day()
    ))
}

/// The first instant of `day` in `zone`.
pub fn start_of_day(day: &str, zone: Option<Tz>) -> Option<DateTime<Utc>> {
    let date = NaiveDate::parse_from_str(day, "%Y-%m-%d").ok()?;
    millis(instant_of(
        date.and_hms_opt(0, 0, 0)?.and_utc().timestamp_millis(),
        zone,
    ))
}

/// Mail dated `from` or later and earlier than `until`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DateRange {
    pub from: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("Invalid date value: {0}")]
pub struct InvalidDateError(pub String);

/// Both bounds are inclusive: a date takes in its whole local day, a date-time ends at that instant.
pub fn parse_date_range(
    date_from: Option<&str>,
    date_to: Option<&str>,
) -> Result<DateRange, InvalidDateError> {
    let read =
        |value: &str| parse_when(value, None).ok_or_else(|| InvalidDateError(value.to_owned()));
    let mut range = DateRange::default();
    if let Some(from) = date_from.filter(|v| !v.is_empty()) {
        range.from = Some(read(from)?);
    }
    if let Some(to_text) = date_to.filter(|v| !v.is_empty()) {
        let to = read(to_text)?;
        range.until = if is_date_only(to_text) {
            add_days(&local_day(to.timestamp_millis(), None), 1)
                .and_then(|next| start_of_day(&next, None))
        } else {
            millis(to.timestamp_millis() + 1)
        };
    }
    Ok(range)
}

pub fn is_in_range(time: Option<DateTime<Utc>>, range: &DateRange) -> bool {
    let Some(at) = time else { return false };
    range.from.is_none_or(|from| at >= from) && range.until.is_none_or(|until| at < until)
}

/// `is_in_range` for a stored date string (read as `new Date(text)` would).
pub fn is_text_in_range(time: Option<&str>, range: &DateRange) -> bool {
    is_in_range(time.and_then(parse_js_date), range)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DayCount {
    /// The day the count belongs to.
    pub date: String,
    pub count: u64,
    /// When the count last grew. Missing in counts stored by older versions, whose `date` is a UTC day.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
}

/// What a daily counter has used today. An older stored count stays in force if either reading of today matches.
pub fn used_today(counter: &DayCount, now: i64, zone: Option<Tz>) -> u64 {
    let today = local_day(now, zone);
    let same = match &counter.at {
        Some(at) => {
            parse_js_date(at).is_some_and(|at| local_day(at.timestamp_millis(), zone) == today)
        }
        None => counter.date == today || counter.date == local_day(now, Some(Tz::UTC)),
    };
    if same { counter.count } else { 0 }
}

pub fn add_today(counter: &DayCount, add: u64, now: i64, zone: Option<Tz>) -> DayCount {
    if add == 0 {
        return counter.clone();
    }
    DayCount {
        date: local_day(now, zone),
        count: used_today(counter, now, zone) + add,
        at: iso_from_millis(now),
    }
}

/// `toISOString` of an instant, re-exported for callers of this module.
pub fn to_iso(time: DateTime<Utc>) -> String {
    iso_string(time)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(value: &str, zone: &str) -> Option<String> {
        parse_when(value, Some(zone.parse().ok()?)).map(to_iso)
    }

    #[test]
    fn offset_values_are_instants_and_zoneless_values_are_wall_clock() {
        assert_eq!(
            at("2026-03-05T12:00:00+01:00", "Asia/Kolkata").as_deref(),
            Some("2026-03-05T11:00:00.000Z")
        );
        assert_eq!(
            at("2026-03-05T12:00:00Z", "Asia/Kolkata").as_deref(),
            Some("2026-03-05T12:00:00.000Z")
        );
        assert_eq!(
            at("2026-03-05", "Asia/Kolkata").as_deref(),
            Some("2026-03-04T18:30:00.000Z")
        );
        assert_eq!(
            at("2026-03-05 09:00", "Asia/Kolkata").as_deref(),
            Some("2026-03-05T03:30:00.000Z")
        );
        assert_eq!(
            at("2026-03-29T02:30", "Europe/Warsaw").as_deref(),
            Some("2026-03-29T01:30:00.000Z")
        );
        assert_eq!(
            at("2026-10-25T02:30", "Europe/Warsaw").as_deref(),
            Some("2026-10-25T00:30:00.000Z")
        );
        let havana = Some(Tz::America__Havana);
        assert_eq!(
            start_of_day("2026-03-08", havana).map(to_iso).as_deref(),
            Some("2026-03-08T05:00:00.000Z")
        );
        assert_eq!(
            start_of_day("2026-11-01", havana).map(to_iso).as_deref(),
            Some("2026-11-01T04:00:00.000Z")
        );
        for bad in [
            "2026-02-30",
            "2026-02-30T10:00:00Z",
            "2026-13-01",
            "2026-03-05T25:00",
            "soon",
            "",
        ] {
            assert_eq!(parse_when(bad, None), None, "{bad}");
        }
    }

    #[test]
    fn legacy_spellings_follow_the_zone() {
        assert_eq!(
            at("March 5 2026", "Asia/Kolkata").as_deref(),
            Some("2026-03-04T18:30:00.000Z")
        );
        assert_eq!(
            at("Thu, 05 Mar 2026 10:00:00 +0100", "Asia/Kolkata").as_deref(),
            Some("2026-03-05T09:00:00.000Z")
        );
        assert_eq!(
            at("Mar 5, 2026 10:00 GMT+0100", "UTC").as_deref(),
            Some("2026-03-05T09:00:00.000Z")
        );
        assert_eq!(
            at("3/5/2026 1:30 pm", "UTC").as_deref(),
            Some("2026-03-05T13:30:00.000Z")
        );
        assert_eq!(
            parse_js_date("2026-03-05").map(to_iso).as_deref(),
            Some("2026-03-05T00:00:00.000Z")
        );
    }

    #[test]
    fn days_and_ranges() {
        let utc = Some(Tz::UTC);
        let time = parse_when("2026-03-05T23:30:00Z", None)
            .map(|t| t.timestamp_millis())
            .unwrap_or_default();
        assert_eq!(local_day(time, utc), "2026-03-05");
        assert_eq!(local_day(time, Some(Tz::Asia__Tokyo)), "2026-03-06");
        assert_eq!(add_days("2026-02-28", 1).as_deref(), Some("2026-03-01"));
        assert_eq!(add_days("2026-12-31", 2).as_deref(), Some("2027-01-02"));
        assert!(
            is_date_only("2026-03-05")
                && is_date_only("March 5")
                && !is_date_only("2026-03-05T10:00")
        );
        assert!(
            is_zoneless_date_time("2026-03-05 10:00")
                && !is_zoneless_date_time("2026-03-05T10:00Z")
        );
        let range = parse_date_range(None, Some("2026-03-05T12:00:00Z")).unwrap_or_default();
        assert!(is_text_in_range(Some("2026-03-05T12:00:00.000Z"), &range));
        assert!(!is_text_in_range(Some("2026-03-05T12:00:00.001Z"), &range));
        assert!(!is_text_in_range(Some("garbage"), &range));
        assert_eq!(
            parse_date_range(Some("nope"), None).map_err(|e| e.to_string()),
            Err("Invalid date value: nope".into())
        );
    }

    #[test]
    fn daily_counts_reset_at_local_midnight_and_keep_old_utc_counts() {
        let kiritimati = Some(Tz::Pacific__Kiritimati);
        let now = parse_when("2026-11-30T12:00:00Z", None)
            .map(|t| t.timestamp_millis())
            .unwrap_or_default();
        for date in ["2026-11-30", "2026-12-01"] {
            assert_eq!(
                used_today(
                    &DayCount {
                        date: date.into(),
                        count: 1,
                        at: None
                    },
                    now,
                    kiritimati
                ),
                1,
                "{date}"
            );
        }
        assert_eq!(
            used_today(
                &DayCount {
                    date: "2026-11-29".into(),
                    count: 1,
                    at: None
                },
                now,
                kiritimati
            ),
            0
        );
        let before_midnight = DayCount {
            date: "2026-11-30".into(),
            count: 1,
            at: Some("2026-11-30T09:00:00Z".into()),
        };
        assert_eq!(used_today(&before_midnight, now, kiritimati), 0);
        let added = add_today(&before_midnight, 2, now, kiritimati);
        assert_eq!((added.date.as_str(), added.count), ("2026-12-01", 2));
        assert_eq!(added.at.as_deref(), Some("2026-11-30T12:00:00.000Z"));
    }
}
