//! Finds promises in the text of a message ("I'll send it by Friday", "wyślę do piątku", "ich schicke es bis
//! Freitag") and reads the date they name. Pattern based and deliberately plain: it proposes, the assistant and the
//! user decide.

use chrono::{Datelike, Duration, NaiveDate};
use serde::{Deserialize, Serialize};

use crate::dates::{Tz, local_day};

// Constant patterns that need lookaround (fancy-regex); a match error (backtrack limit) counts as no match.
macro_rules! fancy {
    ($pattern:expr) => {{
        static RE: std::sync::LazyLock<fancy_regex::Regex> =
            // INFALLIBLE: constant pattern, covered by the tests below.
            std::sync::LazyLock::new(|| {
                fancy_regex::Regex::new($pattern).expect("valid constant regex")
            });
        &*RE
    }};
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitmentCandidate {
    pub sentence: String,
    /// Date the sentence names (YYYY-MM-DD), when it names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due: Option<String>,
}

fn is(pattern: &fancy_regex::Regex, text: &str) -> bool {
    pattern.is_match(text).unwrap_or(false)
}

fn captures<'t>(
    pattern: &fancy_regex::Regex,
    text: &'t str,
) -> Option<fancy_regex::Captures<'t, str>> {
    pattern.captures(text).ok().flatten()
}

// \b does not work next to ś, ę, ü and the like, so word edges are letter lookarounds.
fn promises() -> [&'static fancy_regex::Regex; 3] {
    [
        fancy!(
            r"(?i)(?<!\p{L})(?:i['’]ll|i will|i['’]m going to|i can send|we['’]ll|we will|let me (?:send|check|get|look)|will send|will get back|get back to you)(?!\p{L})"
        ),
        fancy!(
            r"(?i)(?<!\p{L})(?:wyślę|wyślemy|prześlę|prześlemy|odpiszę|odpiszemy|zrobię|zrobimy|dam znać|damy znać|przygotuję|przygotujemy|sprawdzę|sprawdzimy|oddzwonię|zadzwonię|załatwię|doślę|odezwę się)(?!\p{L})"
        ),
        fancy!(
            r"(?i)(?<!\p{L})(?:ich schicke|ich sende|ich melde mich|ich werde|ich kümmere mich|wir schicken|wir senden|wir melden uns|ich gebe bescheid)(?!\p{L})"
        ),
    ]
}

// Exact word forms: a stem with \p{L}* also matched "środowisko" (environment) as Wednesday. Sunday is 0.
fn weekdays() -> [(&'static fancy_regex::Regex, u32); 7] {
    [
        (
            fancy!(
                r"(?i)(?<!\p{L})(sunday|niedziela|niedzielę|niedzieli|niedzielą|sonntag)(?!\p{L})"
            ),
            0,
        ),
        (
            fancy!(
                r"(?i)(?<!\p{L})(monday|poniedziałek|poniedziałku|poniedziałkiem|montag)(?!\p{L})"
            ),
            1,
        ),
        (
            fancy!(r"(?i)(?<!\p{L})(tuesday|wtorek|wtorku|wtorkiem|dienstag)(?!\p{L})"),
            2,
        ),
        (
            fancy!(r"(?i)(?<!\p{L})(wednesday|środa|środę|środy|środzie|środą|mittwoch)(?!\p{L})"),
            3,
        ),
        (
            fancy!(r"(?i)(?<!\p{L})(thursday|czwartek|czwartku|czwartkiem|donnerstag)(?!\p{L})"),
            4,
        ),
        (
            fancy!(r"(?i)(?<!\p{L})(friday|piątek|piątku|piątkiem|freitag)(?!\p{L})"),
            5,
        ),
        (
            fancy!(
                r"(?i)(?<!\p{L})(saturday|sobota|sobotę|soboty|sobocie|sobotą|samstag)(?!\p{L})"
            ),
            6,
        ),
    ]
}

fn iso(date: NaiveDate) -> String {
    format!("{:04}-{:02}-{:02}", date.year(), date.month(), date.day())
}

// A date only counts when it exists: 31.02 and 2026-13-45 are not dates.
fn valid_date(year: i64, month: i64, day: i64) -> Option<String> {
    NaiveDate::from_ymd_opt(
        i32::try_from(year).ok()?,
        u32::try_from(month).ok()?,
        u32::try_from(day).ok()?,
    )
    .map(iso)
}

const MONTHS: [(&str, u32); 12] = [
    ("january|jan|stycznia|styczeń|januar|jänner", 1),
    ("february|feb|lutego|luty|februar", 2),
    ("march|mar|marca|marzec|märz|maerz", 3),
    ("april|apr|kwietnia|kwiecień|kwiecien", 4),
    ("may|maja|maj|mai", 5),
    ("june|jun|czerwca|czerwiec|juni", 6),
    ("july|jul|lipca|lipiec|juli", 7),
    ("august|aug|sierpnia|sierpień|sierpien", 8),
    ("september|sept|sep|września|wrzesień|wrzesnia", 9),
    (
        "october|oct|października|październik|pazdziernika|oktober|okt",
        10,
    ),
    ("november|nov|listopada|listopad", 11),
    ("december|dec|grudnia|grudzień|grudzien|dezember|dez", 12),
];

fn month_alternation() -> String {
    MONTHS.map(|(names, _)| names).join("|")
}

fn month_number(name: &str) -> u32 {
    let lower = name.to_lowercase();
    MONTHS
        .iter()
        .find(|(names, _)| names.split('|').any(|n| n == lower))
        .map_or(0, |(_, number)| *number)
}

// "16 October 2026", "October 16", "16 października", "16. Oktober": without a year, the next such day. Like JS
// Date.UTC, a day past the month's end rolls over into the next month.
fn named_month_date(sentence: &str, day: NaiveDate) -> Option<String> {
    let day_month = fancy!(&format!(
        r"(?i)(?<![0-9])([0-9]{{1,2}})(?:st|nd|rd|th)?\.?\s+(?:of\s+)?({})\.?(?:,?\s+([0-9]{{4}}))?(?!\p{{L}})",
        month_alternation()
    ));
    let month_day = fancy!(&format!(
        r"(?i)(?<!\p{{L}})({})\.?\s+([0-9]{{1,2}})(?:st|nd|rd|th)?(?![0-9])(?:,?\s+([0-9]{{4}}))?",
        month_alternation()
    ));
    let (found, swapped) = match captures(day_month, sentence) {
        Some(found) => (found, false),
        None => (captures(month_day, sentence)?, true),
    };
    let (day_index, month_index) = if swapped { (2, 1) } else { (1, 2) };
    let day_of_month: u32 = found.get(day_index)?.as_str().parse().ok()?;
    let month = month_number(found.get(month_index)?.as_str());
    if month == 0 || !(1..=31).contains(&day_of_month) {
        return None;
    }
    let explicit_year: Option<i32> = found.get(3).and_then(|m| m.as_str().parse().ok());
    let rolled = |year: i32| {
        NaiveDate::from_ymd_opt(year, month, 1)
            .map(|first| first + Duration::days(i64::from(day_of_month) - 1))
    };
    let mut candidate = rolled(explicit_year.unwrap_or(day.year()))?;
    if explicit_year.is_none() && candidate < day {
        candidate = rolled(day.year() + 1)?;
    }
    Some(iso(candidate))
}

/// The date a sentence names, counted from the day of `now` (ms) in `zone` (`None`: this computer's). Weekday names
/// mean the next such day after it.
pub fn parse_due(sentence: &str, now: i64, zone: Option<Tz>) -> Option<String> {
    let day = NaiveDate::parse_from_str(&local_day(now, zone), "%Y-%m-%d").ok()?;
    if let Some(full) = captures(
        fancy!(r"(?<![0-9-])([0-9]{4})-([0-9]{2})-([0-9]{2})(?![0-9-])"),
        sentence,
    ) {
        let number = |index: usize| {
            full.get(index)
                .and_then(|m| m.as_str().parse::<i64>().ok())
                .unwrap_or(0)
        };
        if let Some(exact) = valid_date(number(1), number(2), number(3)) {
            return Some(exact);
        }
    }
    if let Some(named) = named_month_date(sentence, day) {
        return Some(named);
    }
    // 5.11. / 05.11.2026 / 5/11: not a version number or a decimal ("version 2.3", "1.5 hours"), so without a year it
    // must follow a word that introduces a date ("by", "do", "bis").
    if let Some(dotted) = captures(
        fancy!(r"(?<![0-9.,])([0-9]{1,2})[./]([0-9]{1,2})(?:[./]([0-9]{2,4}))?(?![0-9]|[./][0-9])"),
        sentence,
    ) {
        let start = dotted.get(0).map_or(0, |m| m.start());
        let introduced = is(
            fancy!(r"(?i)(?<!\p{L})(by|until|before|on|due|do|na|przed|bis|am|vor|dnia)\s+$"),
            &sentence[..start],
        );
        let explicit = dotted.get(3).and_then(|m| m.as_str().parse::<i64>().ok());
        if explicit.is_some() || introduced {
            let mut year = explicit.unwrap_or(i64::from(day.year()));
            if year < 100 {
                year += 2000;
            }
            let number = |index: usize| {
                dotted
                    .get(index)
                    .and_then(|m| m.as_str().parse::<i64>().ok())
                    .unwrap_or(0)
            };
            if let Some(exact) = valid_date(year, number(2), number(1)) {
                if explicit.is_some() || exact >= iso(day) {
                    return Some(exact);
                }
                return valid_date(year + 1, number(2), number(1));
            }
        }
    }
    if is(
        fancy!(r"(?i)(?<!\p{L})(today|dzisiaj|dziś|heute|eod|end of (?:the )?day)(?!\p{L})"),
        sentence,
    ) {
        return Some(iso(day));
    }
    if is(
        fancy!(r"(?i)(?<!\p{L})(tomorrow|jutro|morgen)(?!\p{L})"),
        sentence,
    ) {
        return Some(iso(day + Duration::days(1)));
    }
    let today = day.weekday().num_days_from_sunday();
    for (pattern, weekday) in weekdays() {
        if is(pattern, sentence) {
            let ahead = match (weekday + 7 - today) % 7 {
                0 => 7,
                ahead => ahead,
            };
            return Some(iso(day + Duration::days(i64::from(ahead))));
        }
    }
    None
}

/// The sentences of `text` that promise something, with the date each names. At most `max` (the reference's
/// default is 5).
pub fn extract_commitments(
    text: &str,
    now: i64,
    zone: Option<Tz>,
    max: usize,
) -> Vec<CommitmentCandidate> {
    let mut found = Vec::new();
    // A quoted earlier message is somebody else's promise.
    let own = regex!(r"\n(?:>|On .+ wrote:|W dniu .+ napisał|Am .+ schrieb)")
        .split(text)
        .next()
        .unwrap_or(text);
    // A mail is hard-wrapped: a line that does not end a sentence continues on the next one.
    let joined = fancy!(r"([^.!?:\n])\n(?![\n>])").replace_all(own, "$1 ");
    for raw in fancy!(r"(?<=[.!?])\s+|\n+")
        .split(&joined)
        .filter_map(Result::ok)
    {
        let sentence = regex!(r"\s+").replace_all(raw, " ").trim().to_owned();
        let length = crate::js::utf16_len(&sentence);
        if !(12..=300).contains(&length) || sentence.starts_with('>') {
            continue;
        }
        if !promises().iter().any(|pattern| is(pattern, &sentence)) {
            continue;
        }
        let due = parse_due(&sentence, now, zone);
        found.push(CommitmentCandidate { sentence, due });
        if found.len() >= max {
            break;
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    // Wednesday 21 October 2026, 10:00 in UTC.
    const WEDNESDAY: i64 = 1_792_576_800_000;

    fn due(sentence: &str) -> Option<String> {
        parse_due(sentence, WEDNESDAY, Some(Tz::UTC))
    }

    #[test]
    fn the_test_clock_is_a_wednesday() {
        assert_eq!(
            crate::js::iso_from_millis(WEDNESDAY).as_deref(),
            Some("2026-10-21T10:00:00.000Z")
        );
    }

    #[test]
    fn dates_in_english_polish_and_german() {
        for (sentence, expected) in [
            ("I'll send it by Friday.", Some("2026-10-23")),
            ("Wyślę to do piątku.", Some("2026-10-23")),
            ("Ich schicke es bis Freitag.", Some("2026-10-23")),
            ("tomorrow", Some("2026-10-22")),
            ("Odpiszę jutro", Some("2026-10-22")),
            ("by 05.11.", Some("2026-11-05")),
            ("by 3.1.", Some("2027-01-03")),
            ("due 2026-12-24", Some("2026-12-24")),
            ("Zrobię to w środę", Some("2026-10-28")),
            ("dziś wieczorem", Some("2026-10-21")),
            ("when I can", None),
            ("by Wednesday", Some("2026-10-28")),
        ] {
            assert_eq!(due(sentence).as_deref(), expected, "{sentence}");
        }
    }

    #[test]
    fn promises_are_found_and_quoted_text_is_not() {
        let text = "Hi Pat,\nThanks for the call. I'll send the revised offer by Friday.\nWyślę też umowę jutro.\nThe weather is nice.\n> On Monday Pat wrote:\n> I will call you back.\n";
        let found: Vec<(String, Option<String>)> =
            extract_commitments(text, WEDNESDAY, Some(Tz::UTC), 5)
                .into_iter()
                .map(|c| (c.sentence, c.due))
                .collect();
        assert_eq!(
            found,
            [
                (
                    "I'll send the revised offer by Friday.".to_owned(),
                    Some("2026-10-23".to_owned())
                ),
                (
                    "Wyślę też umowę jutro.".to_owned(),
                    Some("2026-10-22".to_owned())
                ),
            ]
        );
    }

    #[test]
    fn named_months_wrapped_lines_and_well() {
        assert_eq!(
            due("I will send you my comments by 16 October 2026, as agreed.").as_deref(),
            Some("2026-10-16")
        );
        assert_eq!(due("do 5 listopada").as_deref(), Some("2026-11-05"));
        assert_eq!(due("bis 3. Dezember").as_deref(), Some("2026-12-03"));
        assert_eq!(due("by October 30th").as_deref(), Some("2026-10-30"));
        assert_eq!(due("I may stay"), None);
        assert!(
            extract_commitments(
                "It went well and we need to adjust ours as well.",
                WEDNESDAY,
                Some(Tz::UTC),
                5
            )
            .is_empty()
        );
        let wrapped = extract_commitments(
            "We'll check the dates and\nsend the new plan by Friday.\n",
            WEDNESDAY,
            Some(Tz::UTC),
            5,
        );
        assert_eq!(wrapped.len(), 1);
        assert_eq!(
            wrapped[0].sentence,
            "We'll check the dates and send the new plan by Friday."
        );
        assert_eq!(wrapped[0].due.as_deref(), Some("2026-10-23"));
    }

    #[test]
    fn things_that_look_like_dates_but_are_not() {
        for text in [
            "in 1.5 hours",
            "version 2.3 is out",
            "by 31.02",
            "2026-13-45",
            "środowisko",
            "I will send 1.5 pages",
        ] {
            assert_eq!(due(text), None, "{text}");
        }
        assert_eq!(due("w środę").as_deref(), Some("2026-10-28"));
    }
}
