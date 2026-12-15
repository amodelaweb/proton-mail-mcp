//! An automatic reply for one address, plus a note that address appends to what it sends. It sends mail without anyone
//! looking, so every default is the cautious one: off, only to a human sender who wrote to this address, once per
//! sender for a number of days, never to a list or an automatic message, never for mail that arrived before it was
//! switched on, never to someone you have already answered, and a cap per day. A reply is recorded before it is sent,
//! so a crash cannot cause a second one.
//!
//! Beyond a plain away message: rules (first match wins: another text, a draft, or nothing); a DRAFT instead of
//! sending; only outside working hours, in a time zone; placeholders ({senderName}, {senderFirstName}, {subject},
//! {startsAt}, {endsAt}, {returnDate}, {backupContact}); the sender's language (en, pl, de), dates included; drafts
//! that open and close the way you do (style profile); known vs unknown senders; a log; and `preview`.

use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};

use chrono::{Datelike, Timelike};
use chrono_tz::{TZ_VARIANTS, Tz};
use pmb_core::dates::{
    is_zoneless_date_time, local_day, parse_when, start_of_day, used_today, wall_clock,
};
use pmb_core::file_lock::acquire_file_lock;
use pmb_core::helpers::JS_SPACE;
use pmb_core::js::{iso_from_millis, now_millis, utf16_len, utf16_prefix};
use pmb_core::logger::logger;
use pmb_core::mail_security::{AssessInput, SecurityLevel, assess_mail};
use pmb_core::regex;
use pmb_core::style_profile::{
    STYLE_LANGUAGES, StyleProfile, detect_language, greeting_and_closing, has_closing, has_greeting,
};
use pmb_core::types::{EmailSummary, ProtonMailConfig};
use serde::de::Deserializer;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::error::{Result, ServiceError};
use crate::rules::{
    Counter, Entry, as_integer, counter, entries, last_n, load_state, object_map, parse_millis,
    save_state, truthy, typed,
};
use crate::store::create_private_dir;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AutoresponderAction {
    Reply,
    Draft,
    Skip,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Known {
    Yes,
    No,
}

/// One rule of the list; fields in the order the validation writes them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoresponderMatchRule {
    pub action: AutoresponderAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Addresses, "*@example.com" / "@example.com" for a whole domain, or "tag:vip" for people with that contact tag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<Vec<String>>,
    /// The subject contains any of these (case-insensitive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject_contains: Option<Vec<String>>,
    /// Yes: the sender is someone you have written to; no: you have not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub known: Option<Known>,
    /// Overrides the rule's subject / body for this match.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    /// Keys this version does not know, kept as they were.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReplyMode {
    Send,
    Draft,
}

/// Active only OUTSIDE these hours (days 0=Sunday..6, times HH:MM).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutsideHours {
    pub days: Vec<u8>,
    pub from: String,
    pub to: String,
    /// Keys this version does not know, kept as they were.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AutoresponderRule {
    pub enabled: bool,
    /// Subject of the reply; {subject} is replaced by the subject of the message answered.
    pub subject: String,
    pub body: String,
    /// Subject and body by language code (en, pl, de), used when the message answered is in that language.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subjects: Option<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bodies: Option<BTreeMap<String, String>>,
    /// Plain text for {returnDate} (a YYYY-MM-DD date is written out in the reply's language) and {backupContact}.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub return_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup_contact: Option<String>,
    /// Only mail that arrived inside this window is answered, and the outgoing note shows only inside it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub starts_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ends_at: Option<String>,
    /// The bound as given when it had no UTC offset, so a later time zone change reads it again.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub starts_at_clock: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ends_at_clock: Option<String>,
    /// A sender gets at most one reply in this many days.
    pub reply_every_days: u32,
    /// Appended to every mail sent from this address while the rule is active.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outgoing_note: Option<String>,
    pub updated_at: String,
    /// When the rule was last switched on; mail from before that moment is never answered.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activated_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<ReplyMode>,
    /// IANA time zone for outsideHours and for dates in the text. Default: the server's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outside_hours: Option<OutsideHours>,
    /// At most this many replies and drafts a day (default 50).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub daily_limit: Option<u32>,
    /// Do not answer a sender you have already written to since their message (default true).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skip_if_answered: Option<bool>,
    /// Checked in order; the first that matches decides.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rules: Option<Vec<AutoresponderMatchRule>>,
    /// Keys this version does not know, kept as they were.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogOutcome {
    Replied,
    Drafted,
    Skipped,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoresponderLogEntry {
    pub at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    pub id: String,
    pub from: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    pub outcome: LogOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule: Option<String>,
    /// Keys this version does not know, kept as they were.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// `autoresponder.json`, read as the reference reads it: a field of the wrong shape is empty, other keys and values
/// are kept as written, and a save keeps the key order of the file it read.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AutoresponderState {
    pub version: Value,
    /// A stored rule that does not read as one stays in `extra` (the reference kept it as it was).
    #[serde(
        skip_serializing_if = "Option::is_none",
        deserialize_with = "rule_or_none"
    )]
    pub rule: Option<AutoresponderRule>,
    /// Last reply per sender address (lower case).
    #[serde(deserialize_with = "object_map")]
    pub replies: Map<String, Value>,
    /// Message-Ids already dealt with, newest last.
    #[serde(deserialize_with = "strings_only")]
    pub handled: Vec<String>,
    #[serde(deserialize_with = "counter")]
    pub daily: Counter,
    pub sent_total: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drafted_total: Option<Value>,
    #[serde(deserialize_with = "entries")]
    pub log: Vec<Entry<AutoresponderLogEntry>>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
    /// The file as read, for its key order.
    #[serde(skip)]
    pub original: Option<Value>,
}

impl Default for AutoresponderState {
    fn default() -> Self {
        Self {
            version: Value::from(2),
            rule: None,
            replies: Map::new(),
            handled: Vec::new(),
            daily: Counter::default(),
            sent_total: Value::from(0),
            drafted_total: None,
            log: Vec::new(),
            extra: Map::new(),
            original: None,
        }
    }
}

fn rule_or_none<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<AutoresponderRule>, D::Error> {
    Ok(serde_json::from_value(Value::deserialize(deserializer)?).ok())
}

fn strings_only<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Vec<String>, D::Error> {
    Ok(match Value::deserialize(deserializer)? {
        Value::Array(items) => items
            .into_iter()
            .filter_map(|item| match item {
                Value::String(text) => Some(text),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    })
}

pub const AUTORESPONDER_MAX_PER_DAY: u32 = 50;
const MAX_DAILY_LIMIT: u32 = 200;
const MAX_RULES: usize = 20;
const HANDLED_LIMIT: usize = 2000;
const LOG_LIMIT: usize = 200;
const DEFAULT_SUBJECT: &str = "Automatic reply: {subject}";
const DAY_MS: i64 = 24 * 60 * 60 * 1000;
const SOURCE: &str = "AutoresponderService";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AutoresponderSkipReason {
    NotActive,
    WrongFolder,
    BeforeActivation,
    OutsideWindow,
    NotHuman,
    Suspicious,
    NoSender,
    OwnAddress,
    NoReplySender,
    NotAddressedToUs,
    AlreadyHandled,
    RepliedRecently,
    DailyLimit,
    RuleSkip,
    AnsweredAlready,
    NoText,
    CannotSendOrDraft,
    LookupFailed,
}

impl AutoresponderSkipReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotActive => "not-active",
            Self::WrongFolder => "wrong-folder",
            Self::BeforeActivation => "before-activation",
            Self::OutsideWindow => "outside-window",
            Self::NotHuman => "not-human",
            Self::Suspicious => "suspicious",
            Self::NoSender => "no-sender",
            Self::OwnAddress => "own-address",
            Self::NoReplySender => "no-reply-sender",
            Self::NotAddressedToUs => "not-addressed-to-us",
            Self::AlreadyHandled => "already-handled",
            Self::RepliedRecently => "replied-recently",
            Self::DailyLimit => "daily-limit",
            Self::RuleSkip => "rule-skip",
            Self::AnsweredAlready => "answered-already",
            Self::NoText => "no-text",
            Self::CannotSendOrDraft => "cannot-send-or-draft",
            Self::LookupFailed => "lookup-failed",
        }
    }

    /// Skips that will not change on a later sync: the message is marked dealt with, so it is not judged again.
    fn is_permanent(self) -> bool {
        matches!(
            self,
            Self::NotHuman
                | Self::NoSender
                | Self::OwnAddress
                | Self::NoReplySender
                | Self::NotAddressedToUs
                | Self::RepliedRecently
                | Self::RuleSkip
                | Self::AnsweredAlready
                | Self::NoText
                | Self::CannotSendOrDraft
        )
    }

    /// Skips that are the ordinary case on every sync and are neither returned nor logged.
    fn is_quiet(self) -> bool {
        matches!(
            self,
            Self::NotActive
                | Self::WrongFolder
                | Self::BeforeActivation
                | Self::AlreadyHandled
                | Self::OutsideWindow
        )
    }
}

/// An IANA zone by name, case-insensitively as `Intl` reads it.
pub fn zone_of(name: &str) -> Option<Tz> {
    TZ_VARIANTS
        .iter()
        .copied()
        .find(|zone| zone.name().eq_ignore_ascii_case(name))
}

fn zone(timezone: Option<&str>) -> Option<Tz> {
    timezone.and_then(zone_of)
}

fn iso(ms: i64) -> String {
    iso_from_millis(ms).unwrap_or_default()
}

// A stored value that is the start of a day keeps meaning that day when the rule's time zone changes.
fn move_start_of_day(
    iso_value: Option<String>,
    from: Option<&str>,
    to: Option<&str>,
) -> Option<String> {
    let text = iso_value.as_deref().filter(|text| !text.is_empty())?;
    let Some(at) = parse_millis(text) else {
        return iso_value;
    };
    let date = local_day(at, zone(from));
    match start_of_day(&date, zone(from)) {
        Some(start) if start.timestamp_millis() == at => {
            start_of_day(&date, zone(to)).map(|s| iso(s.timestamp_millis()))
        }
        _ => iso_value,
    }
}

fn parse_date(value: Option<&str>, name: &str, timezone: Option<&str>) -> Result<Option<String>> {
    let Some(text) = value.map(str::trim).filter(|text| !text.is_empty()) else {
        return Ok(None);
    };
    match parse_when(text, zone(timezone)) {
        Some(time) => Ok(Some(iso(time.timestamp_millis()))),
        None => Err(ServiceError::invalid(format!(
            "{name} must be a date, for example 2026-12-24 or 2026-12-24T18:00:00+01:00."
        ))),
    }
}

fn minutes_of(time: &str) -> i64 {
    let mut parts = time.split(':').map(|part| part.parse::<i64>().unwrap_or(0));
    parts.next().unwrap_or(0) * 60 + parts.next().unwrap_or(0)
}

/// The weekday (0=Sunday) and minutes since midnight at `now` in `timezone`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalClock {
    pub day: u32,
    pub minutes: u32,
}

pub fn local_clock(now: i64, timezone: Option<&str>) -> LocalClock {
    let wall = chrono::DateTime::from_timestamp_millis(wall_clock(now, zone(timezone)))
        .unwrap_or_default();
    LocalClock {
        day: wall.weekday().num_days_from_sunday(),
        minutes: wall.hour() * 60 + wall.minute(),
    }
}

/// True when `now` falls inside the working hours (so an outsideHours rule is not active).
pub fn inside_working_hours(hours: &OutsideHours, now: i64, timezone: Option<&str>) -> bool {
    let LocalClock { day, minutes } = local_clock(now, timezone);
    if !hours.days.iter().any(|d| u32::from(*d) == day) {
        return false;
    }
    let minutes = i64::from(minutes);
    let (from, to) = (minutes_of(&hours.from), minutes_of(&hours.to));
    if from <= to {
        minutes >= from && minutes < to
    } else {
        minutes >= from || minutes < to
    }
}

pub fn is_active(rule: Option<&AutoresponderRule>, now: i64) -> bool {
    let Some(rule) = rule.filter(|rule| rule.enabled) else {
        return false;
    };
    if truthy(rule.starts_at.as_deref())
        .and_then(parse_millis)
        .is_some_and(|start| now < start)
    {
        return false;
    }
    if truthy(rule.ends_at.as_deref())
        .and_then(parse_millis)
        .is_some_and(|end| now > end)
    {
        return false;
    }
    if let Some(hours) = &rule.outside_hours
        && inside_working_hours(hours, now, rule.timezone.as_deref())
    {
        return false;
    }
    true
}

#[derive(Debug, Clone, Copy, Default)]
pub struct AutoresponderChecks {
    /// The activation / window / "not active" checks are skipped (a preview judges mail as if the rule were on).
    pub ignore_activation: bool,
}

fn arrival(email: &EmailSummary) -> Option<i64> {
    crate::rules::arrival(email)
}

fn no_reply_sender(sender: &str) -> bool {
    regex!(r"(?i)(^|[._+-])(no[-_.]?reply|do[-_.]?not[-_.]?reply|donotreply|mailer[-_.]?daemon|postmaster|bounces?|notifications?|alerts?|automated?|daemon)([._+-]|@)").is_match(sender)
}

/// Why a message must not get a reply, or `None` when it may. Pure: nothing is recorded here.
pub fn skip_reason(
    email: &EmailSummary,
    state: &AutoresponderState,
    own_addresses: &[String],
    now: i64,
    checks: AutoresponderChecks,
) -> Option<AutoresponderSkipReason> {
    use AutoresponderSkipReason as R;
    let Some(rule) = &state.rule else {
        return Some(R::NotActive);
    };
    if !checks.ignore_activation && !is_active(Some(rule), now) {
        return Some(R::NotActive);
    }
    if email.folder.to_uppercase() != "INBOX" {
        return Some(R::WrongFolder);
    }
    // Judged once: a message already dealt with (answered, or skipped for good) is not judged or logged again.
    if email
        .message_id
        .as_ref()
        .is_some_and(|id| state.handled.contains(id))
    {
        return Some(R::AlreadyHandled);
    }
    let arrived = arrival(email);
    let ge = |bound: &str| matches!((arrived, parse_millis(bound)), (Some(a), Some(b)) if a >= b);
    let lt = |bound: &str| matches!((arrived, parse_millis(bound)), (Some(a), Some(b)) if a < b);
    let gt = |bound: &str| matches!((arrived, parse_millis(bound)), (Some(a), Some(b)) if a > b);
    if !checks.ignore_activation && truthy(rule.activated_at.as_deref()).is_some_and(|at| !ge(at)) {
        return Some(R::BeforeActivation);
    }
    if truthy(rule.starts_at.as_deref()).is_some_and(lt)
        || truthy(rule.ends_at.as_deref()).is_some_and(gt)
    {
        return Some(R::OutsideWindow);
    }
    // Only a message positively known to be from a person: automatic and list mail, and mail whose headers were not
    // read, are left alone.
    if email.is_automated != Some(false) {
        return Some(R::NotHuman);
    }
    let sender = email
        .from
        .first()
        .and_then(|entry| entry.address.as_deref())
        .map(|address| address.trim().to_lowercase())
        .filter(|sender| sender.contains('@'));
    let Some(sender) = sender else {
        return Some(R::NoSender);
    };
    let own: HashSet<String> = own_addresses
        .iter()
        .map(|address| address.trim().to_lowercase())
        .collect();
    if own.contains(&sender) {
        return Some(R::OwnAddress);
    }
    if no_reply_sender(&sender) {
        return Some(R::NoReplySender);
    }
    let direct = email
        .to
        .iter()
        .chain(&email.cc)
        .filter_map(|entry| entry.address.as_deref())
        .any(|address| !address.is_empty() && own.contains(&address.trim().to_lowercase()));
    let delivered = truthy(email.delivered_to.as_deref())
        .is_some_and(|to| own.contains(&to.trim().to_lowercase()));
    if !direct && !delivered {
        return Some(R::NotAddressedToUs);
    }
    if let Some(last) =
        truthy(state.replies.get(&sender).and_then(Value::as_str)).and_then(parse_millis)
        && now - last < i64::from(rule.reply_every_days) * DAY_MS
    {
        return Some(R::RepliedRecently);
    }
    let limit = rule.daily_limit.unwrap_or(AUTORESPONDER_MAX_PER_DAY);
    if used_today(&state.daily.day, now, zone(rule.timezone.as_deref())) >= u64::from(limit) {
        return Some(R::DailyLimit);
    }
    None
}

fn matches_address(pattern: &str, address: &str, tags: &[String]) -> bool {
    let p = pattern.trim().to_lowercase();
    if p.is_empty() {
        return false;
    }
    if let Some(tag) = p.strip_prefix("tag:") {
        return tags.iter().any(|entry| entry == tag.trim());
    }
    if p.starts_with("*@") || p.starts_with('@') {
        return p.find('@').is_some_and(|at| address.ends_with(&p[at..]));
    }
    address == p
}

fn is_tag_pattern(pattern: &str) -> bool {
    pattern.trim().to_lowercase().starts_with("tag:")
}

fn clean_name(display: Option<&str>) -> String {
    regex!(r#"["<>]"#)
        .replace_all(display.unwrap_or(""), "")
        .trim()
        .to_owned()
}

fn first_name(display: Option<&str>, address: &str) -> String {
    let name = clean_name(display);
    if !name.is_empty() && !name.contains('@') {
        let spaces = regex!(&format!("{JS_SPACE}+"));
        return spaces.split(&name).next().unwrap_or("").to_owned();
    }
    let local = address.split('@').next().unwrap_or("");
    regex!(r"[._+-]")
        .split(local)
        .next()
        .unwrap_or("")
        .to_owned()
}

fn strip_reply_prefix(subject: &str) -> String {
    let prefix = regex!(&format!(r"(?i)^(re|aw|odp){JS_SPACE}*:{JS_SPACE}*"));
    let stripped = prefix.replace(subject, "").trim().to_owned();
    if stripped.is_empty() {
        "(no subject)".into()
    } else {
        stripped
    }
}

const EN_MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];
// Polish writes the month of a date in the genitive.
const PL_MONTHS: [&str; 12] = [
    "stycznia",
    "lutego",
    "marca",
    "kwietnia",
    "maja",
    "czerwca",
    "lipca",
    "sierpnia",
    "września",
    "października",
    "listopada",
    "grudnia",
];
const DE_MONTHS: [&str; 12] = [
    "Januar",
    "Februar",
    "März",
    "April",
    "Mai",
    "Juni",
    "Juli",
    "August",
    "September",
    "Oktober",
    "November",
    "Dezember",
];

fn is_plain_date(value: &str) -> bool {
    regex!(r"^[0-9]{4}-[0-9]{2}-[0-9]{2}$").is_match(value)
}

/// What `Intl.DateTimeFormat(en-GB | pl-PL | de-DE, {day, month: "long", year})` writes; an unreadable date or zone
/// falls back to the first ten characters, as the reference does when `Intl` throws.
fn format_date(iso_value: Option<&str>, timezone: Option<&str>, language: Option<&str>) -> String {
    let Some(text) = truthy(iso_value) else {
        return String::new();
    };
    let fallback = || utf16_prefix(text, 10).to_owned();
    let Some(at) = parse_millis(text) else {
        return fallback();
    };
    let zone = match timezone {
        Some(name) => match zone_of(name) {
            Some(zone) => Some(zone),
            None => return fallback(),
        },
        None => None,
    };
    let Ok(day) = chrono::NaiveDate::parse_from_str(&local_day(at, zone), "%Y-%m-%d") else {
        return fallback();
    };
    let month = day.month0() as usize;
    match language {
        Some("pl") => format!("{} {} {}", day.day(), PL_MONTHS[month], day.year()),
        Some("de") => format!("{}. {} {}", day.day(), DE_MONTHS[month], day.year()),
        _ => format!("{} {} {}", day.day(), EN_MONTHS[month], day.year()),
    }
}

/// Fills {subject}, {senderName}, {senderFirstName}, {senderAddress}, {startsAt}, {endsAt}, {returnDate},
/// {backupContact}; other braces stay as written. Values are inserted as they are, never read as a template.
/// `language` writes the dates in that language (default English).
pub fn render_text(
    template: &str,
    rule: &AutoresponderRule,
    email: &EmailSummary,
    language: Option<&str>,
) -> String {
    let sender = email.from.first();
    let address = sender
        .and_then(|entry| entry.address.as_deref())
        .unwrap_or("");
    let display = sender.and_then(|entry| entry.name.as_deref());
    let return_date = rule.return_date.as_deref().unwrap_or("");
    let name = clean_name(display);
    let value = |key: &str| -> String {
        match key {
            "subject" => strip_reply_prefix(&email.subject),
            "senderName" => {
                if name.is_empty() {
                    address.to_owned()
                } else {
                    name.clone()
                }
            }
            "senderFirstName" => first_name(display, address),
            "senderAddress" => address.to_owned(),
            "startsAt" => format_date(
                rule.starts_at.as_deref(),
                rule.timezone.as_deref(),
                language,
            ),
            "endsAt" => format_date(rule.ends_at.as_deref(), rule.timezone.as_deref(), language),
            // A plain date names a day, not a moment, so it is not shifted by a time zone.
            "returnDate" if is_plain_date(return_date) => format_date(
                Some(&format!("{return_date}T00:00:00Z")),
                Some("UTC"),
                language,
            ),
            "returnDate" => return_date.to_owned(),
            _ => rule.backup_contact.clone().unwrap_or_default(),
        }
    };
    regex!(r"\{(subject|senderName|senderFirstName|senderAddress|startsAt|endsAt|returnDate|backupContact)\}")
        .replace_all(template, |caps: &regex::Captures<'_>| value(&caps[1]))
        .into_owned()
}

pub fn reply_subject(
    rule: &AutoresponderRule,
    original: &str,
    email: Option<&EmailSummary>,
    language: Option<&str>,
) -> String {
    let template = if rule.subject.is_empty() {
        DEFAULT_SUBJECT
    } else {
        &rule.subject
    };
    let subject = match email {
        Some(email) => {
            let email = EmailSummary {
                subject: original.to_owned(),
                ..email.clone()
            };
            render_text(template, rule, &email, language)
        }
        None => template.replace("{subject}", &strip_reply_prefix(original)),
    };
    let one_line = regex!(r"[\r\n]+").replace_all(&subject, " ");
    utf16_prefix(&one_line, 200).to_owned()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoresponderReply {
    pub to: String,
    pub subject: String,
    pub body: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
    pub headers: BTreeMap<String, String>,
    /// The id of the message this answers, for a draft's source.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_email_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule: Option<String>,
}

/// What the server around the service can do and know. Every lookup returns `None` when it is not wired up (then the
/// rules that need it do not match), `Some(Err)` when it failed.
pub trait AutoresponderDeps: Sync {
    /// Whether the runtime lets this server send (a reply then degrades to a draft) and write drafts.
    fn can_send(&self) -> bool {
        true
    }
    fn can_draft(&self) -> bool {
        true
    }
    fn send(
        &self,
        _reply: &AutoresponderReply,
    ) -> impl Future<Output = Option<Result<(), String>>> + Send {
        async { None }
    }
    fn draft(
        &self,
        _reply: &AutoresponderReply,
    ) -> impl Future<Output = Option<Result<(), String>>> + Send {
        async { None }
    }
    fn is_known_contact(
        &self,
        _address: &str,
    ) -> impl Future<Output = Option<Result<bool, String>>> + Send {
        async { None }
    }
    fn has_answered_since(
        &self,
        _address: &str,
        _since_iso: &str,
    ) -> impl Future<Output = Option<Result<bool, String>>> + Send {
        async { None }
    }
    /// The contact tags of an address, for "tag:vip" in a rule's from.
    fn contact_tags(
        &self,
        _address: &str,
    ) -> impl Future<Output = Option<Result<Vec<String>, String>>> + Send {
        async { None }
    }
    /// Your style profile, if one was made; a draft then opens and closes the way you do.
    fn style_profile(
        &self,
    ) -> impl Future<Output = Option<Result<Option<StyleProfile>, String>>> + Send {
        async { None }
    }
}

/// Nothing wired up.
impl AutoresponderDeps for () {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DecisionOutcome {
    Reply,
    Draft,
    Skip,
}

/// Where the text came from: the matching rule's own text, the text for the sender's language, or the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TextFrom {
    Rule,
    Language,
    Default,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoresponderDecision {
    pub id: String,
    pub from: String,
    pub subject: String,
    pub outcome: DecisionOutcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<AutoresponderSkipReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply: Option<AutoresponderReply>,
    /// The language the message answered is in, when it could be told.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_from: Option<TextFrom>,
    /// A draft given your greeting and closing from the style profile.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub styled: Option<bool>,
}

fn rule_label(candidate: &AutoresponderMatchRule, index: usize) -> String {
    candidate
        .name
        .clone()
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| format!("rule {}", index + 1))
}

/// Judges one message. Pure apart from the lookups in `deps`; records nothing.
pub async fn decide<D: AutoresponderDeps>(
    email: &EmailSummary,
    state: &AutoresponderState,
    own_addresses: &[String],
    now: i64,
    deps: &D,
    checks: AutoresponderChecks,
) -> AutoresponderDecision {
    let sender = email
        .from
        .first()
        .and_then(|entry| entry.address.as_deref())
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let skip = |reason: AutoresponderSkipReason, rule: Option<String>| AutoresponderDecision {
        id: email.id.clone(),
        from: sender.clone(),
        subject: email.subject.clone(),
        outcome: DecisionOutcome::Skip,
        reason: Some(reason),
        rule,
        reply: None,
        language: None,
        text_from: None,
        styled: None,
    };
    if let Some(reason) = skip_reason(email, state, own_addresses, now, checks) {
        return skip(reason, None);
    }
    let Some(rule) = &state.rule else {
        return skip(AutoresponderSkipReason::NotActive, None);
    };
    // A reply to mail written to steer an AI would confirm that the address is read.
    let assessment = assess_mail(&AssessInput {
        from: &email.from,
        reply_to: &email.reply_to,
        subject: Some(&email.subject),
        text: email.preview.as_deref(),
        automated: email.is_automated,
        ..AssessInput::default()
    });
    if assessment.level == SecurityLevel::High {
        return skip(AutoresponderSkipReason::Suspicious, None);
    }

    // Rules, in order.
    let mut action = if rule.mode == Some(ReplyMode::Draft) {
        AutoresponderAction::Draft
    } else {
        AutoresponderAction::Reply
    };
    let mut subject_template = rule.subject.clone();
    let mut body_template = rule.body.clone();
    let mut rule_name: Option<String> = None;
    let (mut rule_subject, mut rule_body) = (false, false);
    let candidates = rule.rules.as_deref().unwrap_or(&[]);
    // A lookup that fails is not an answer: a rule that depends on it cannot be judged, so it must not be skipped over.
    let needs_known = candidates.iter().any(|candidate| candidate.known.is_some());
    let (known, known_failed) = if needs_known {
        match deps.is_known_contact(&sender).await {
            Some(Ok(known)) => (Some(known), false),
            Some(Err(_)) => (Some(false), true),
            None => (None, false),
        }
    } else {
        (None, false)
    };
    let needs_tags = candidates.iter().any(|candidate| {
        candidate
            .from
            .as_ref()
            .is_some_and(|from| from.iter().any(|p| is_tag_pattern(p)))
    });
    let (tags, tags_failed) = if needs_tags {
        match deps.contact_tags(&sender).await {
            Some(Ok(tags)) => (tags, false),
            Some(Err(_)) => (Vec::new(), true),
            None => (Vec::new(), false),
        }
    } else {
        (Vec::new(), false)
    };
    for (index, candidate) in candidates.iter().enumerate() {
        let mut unsure = false;
        if let Some(from) = candidate.from.as_ref().filter(|from| !from.is_empty())
            && !from
                .iter()
                .any(|pattern| matches_address(pattern, &sender, &tags))
        {
            if tags_failed && from.iter().any(|p| is_tag_pattern(p)) {
                unsure = true;
            } else {
                continue;
            }
        }
        if let Some(texts) = candidate
            .subject_contains
            .as_ref()
            .filter(|texts| !texts.is_empty())
        {
            let subject = email.subject.to_lowercase();
            if !texts
                .iter()
                .any(|text| subject.contains(&text.to_lowercase()))
            {
                continue;
            }
        }
        if let Some(wanted) = candidate.known {
            if known_failed {
                unsure = true;
            } else if known.is_none_or(|known| (wanted == Known::Yes) != known) {
                continue;
            }
        }
        // Whatever this rule says cannot be told, and the default reply is not what its author meant.
        if unsure {
            return skip(
                AutoresponderSkipReason::LookupFailed,
                Some(rule_label(candidate, index)),
            );
        }
        action = candidate.action;
        rule_name = Some(rule_label(candidate, index));
        if let Some(subject) = &candidate.subject {
            (subject_template, rule_subject) = (subject.clone(), true);
        }
        if let Some(body) = &candidate.body {
            (body_template, rule_body) = (body.clone(), true);
        }
        break;
    }
    if action == AutoresponderAction::Skip {
        return skip(AutoresponderSkipReason::RuleSkip, rule_name);
    }

    // The sender's language picks the text where the matching rule has none of its own.
    let sample = format!(
        "{}\n{}",
        email.subject,
        email.preview.as_deref().unwrap_or("")
    );
    let language = detect_language(utf16_prefix(&sample, 2000));
    let mut text_from = if rule_body {
        TextFrom::Rule
    } else {
        TextFrom::Default
    };
    let mut body_language: Option<&str> = None;
    let mut subject_language: Option<&str> = None;
    if let Some(language) = language {
        if !rule_body
            && let Some(text) = rule
                .bodies
                .as_ref()
                .and_then(|b| b.get(language))
                .filter(|t| !t.is_empty())
        {
            (body_template, body_language, text_from) =
                (text.clone(), Some(language), TextFrom::Language);
        }
        if !rule_subject
            && let Some(text) = rule
                .subjects
                .as_ref()
                .and_then(|s| s.get(language))
                .filter(|t| !t.is_empty())
        {
            (subject_template, subject_language) = (text.clone(), Some(language));
        }
    }
    if body_template.trim().is_empty() {
        return skip(AutoresponderSkipReason::NoText, rule_name);
    }

    // What the server may do: a reply it may not send becomes a draft; with neither, nothing.
    if action == AutoresponderAction::Reply && !deps.can_send() {
        action = AutoresponderAction::Draft;
    }
    if action == AutoresponderAction::Draft && !deps.can_draft() {
        return skip(AutoresponderSkipReason::CannotSendOrDraft, rule_name);
    }

    if rule.skip_if_answered != Some(false) {
        let since = email
            .internal_date
            .clone()
            .or_else(|| email.date.clone())
            .unwrap_or_else(|| iso(now));
        // A lookup that fails is not "no": the sender may already have been answered, so wait for the next sync.
        match deps.has_answered_since(&sender, &since).await {
            Some(Err(_)) => return skip(AutoresponderSkipReason::LookupFailed, rule_name),
            Some(Ok(true)) => return skip(AutoresponderSkipReason::AnsweredAlready, rule_name),
            Some(Ok(false)) | None => {}
        }
    }

    let mut body = render_text(&body_template, rule, email, body_language);
    let mut styled = false;
    // Only a draft: it is read before it goes, while a sent reply carries exactly the text that was set.
    let reply_language = body_language.or_else(|| detect_language(&body));
    if action == AutoresponderAction::Draft
        && let Some(reply_language) = reply_language
        && let Some(Ok(Some(profile))) = deps.style_profile().await
    {
        let (greeting, closing) = greeting_and_closing(&profile, &sender, reply_language);
        let open = match greeting {
            Some(greeting) if !has_greeting(&body) => {
                let first = email.from.first();
                let name = first_name(
                    first.and_then(|entry| entry.name.as_deref()),
                    first
                        .and_then(|entry| entry.address.as_deref())
                        .unwrap_or(&sender),
                );
                format!("{}\n\n", greeting.replacen("{name}", &name, 1))
            }
            _ => String::new(),
        };
        let close = match closing {
            Some(closing) if !has_closing(&body) => format!("\n\n{closing}"),
            _ => String::new(),
        };
        if !open.is_empty() || !close.is_empty() {
            body = format!("{open}{body}{close}");
            styled = true;
        }
    }

    let subject_rule = AutoresponderRule {
        subject: subject_template,
        ..rule.clone()
    };
    let mut references = email.references.clone().unwrap_or_default();
    references.extend(email.message_id.clone());
    let reply = AutoresponderReply {
        to: sender.clone(),
        subject: reply_subject(&subject_rule, &email.subject, Some(email), subject_language),
        body,
        in_reply_to: email.message_id.clone(),
        references,
        headers: BTreeMap::from([
            ("Auto-Submitted".to_owned(), "auto-replied".to_owned()),
            ("Precedence".to_owned(), "bulk".to_owned()),
            ("X-Auto-Response-Suppress".to_owned(), "All".to_owned()),
        ]),
        source_email_id: Some(email.id.clone()),
        rule: rule_name.clone(),
    };
    AutoresponderDecision {
        id: email.id.clone(),
        from: sender,
        subject: email.subject.clone(),
        outcome: if action == AutoresponderAction::Draft {
            DecisionOutcome::Draft
        } else {
            DecisionOutcome::Reply
        },
        reason: None,
        rule: rule_name,
        reply: Some(reply),
        language: language.map(str::to_owned),
        text_from: Some(text_from),
        styled: styled.then_some(true),
    }
}

fn invalid(text: impl Into<String>) -> ServiceError {
    ServiceError::invalid(text)
}

fn validate_rules(rules: &Value) -> Result<Vec<AutoresponderMatchRule>> {
    let Some(rules) = rules.as_array() else {
        return Err(invalid("rules must be a list."));
    };
    if rules.len() > MAX_RULES {
        return Err(invalid(format!("At most {MAX_RULES} rules.")));
    }
    rules
        .iter()
        .enumerate()
        .map(|(index, raw)| {
            let at = format!("rules[{index}]");
            let Some(rule) = raw.as_object() else {
                return Err(invalid(format!("{at} must be an object.")));
            };
            let action = match rule.get("action").and_then(Value::as_str) {
                Some("reply") => AutoresponderAction::Reply,
                Some("draft") => AutoresponderAction::Draft,
                Some("skip") => AutoresponderAction::Skip,
                _ => {
                    return Err(invalid(format!(
                        "{at}.action must be \"reply\", \"draft\" or \"skip\"."
                    )));
                }
            };
            let strings = |key: &str, max: usize| -> Result<Option<Vec<String>>> {
                let Some(value) = rule.get(key) else {
                    return Ok(None);
                };
                let list: Option<Vec<&str>> = value
                    .as_array()
                    .filter(|list| list.len() <= max)
                    .and_then(|list| {
                        list.iter()
                            .map(|entry| {
                                entry
                                    .as_str()
                                    .filter(|s| !s.trim().is_empty() && utf16_len(s) <= 200)
                            })
                            .collect()
                    });
                list.map(|list| Some(list.into_iter().map(|s| s.trim().to_owned()).collect()))
                    .ok_or_else(|| {
                        invalid(format!(
                            "{at}.{key} must be a list of up to {max} non-empty strings."
                        ))
                    })
            };
            let mut out = AutoresponderMatchRule {
                extra: Map::new(),
                action,
                name: rule
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .map(|name| utf16_prefix(name, 80).to_owned()),
                from: strings("from", 50)?,
                subject_contains: strings("subjectContains", 20)?,
                known: None,
                subject: None,
                body: None,
            };
            if let Some(known) = rule.get("known") {
                out.known = Some(match known.as_str() {
                    Some("yes") => Known::Yes,
                    Some("no") => Known::No,
                    _ => return Err(invalid(format!("{at}.known must be \"yes\" or \"no\"."))),
                });
            }
            if let Some(subject) = rule.get("subject") {
                match subject.as_str().filter(|s| utf16_len(s) <= 200) {
                    Some(subject) => out.subject = Some(subject.to_owned()),
                    None => {
                        return Err(invalid(format!(
                            "{at}.subject must be text up to 200 characters."
                        )));
                    }
                }
            }
            if let Some(body) = rule.get("body") {
                match body.as_str().filter(|s| utf16_len(s) <= 4000) {
                    Some(body) => out.body = Some(body.trim().to_owned()),
                    None => {
                        return Err(invalid(format!(
                            "{at}.body must be text up to 4000 characters."
                        )));
                    }
                }
            }
            Ok(out)
        })
        .collect()
}

fn validate_outside_hours(value: &Value) -> Result<Option<OutsideHours>> {
    if value.is_null() {
        return Ok(None);
    }
    let Some(hours) = value.as_object() else {
        return Err(invalid(
            "outsideHours must be {days:[1,2,3,4,5], from:\"09:00\", to:\"17:00\"}, or null to remove it.",
        ));
    };
    let days: Option<Vec<u8>> = hours
        .get("days")
        .and_then(Value::as_array)
        .filter(|days| !days.is_empty())
        .and_then(|days| {
            days.iter()
                .map(|day| {
                    as_integer(day)
                        .filter(|d| (0.0..=6.0).contains(d))
                        .map(|d| d as u8)
                })
                .collect()
        });
    let Some(mut days) = days else {
        return Err(invalid(
            "outsideHours.days must be a list of weekdays 0 (Sunday) to 6 (Saturday).",
        ));
    };
    let time = |key: &str| {
        hours
            .get(key)
            .and_then(Value::as_str)
            .filter(|t| regex!(r"^([01][0-9]|2[0-3]):[0-5][0-9]$").is_match(t))
            .map(str::to_owned)
    };
    let (Some(from), Some(to)) = (time("from"), time("to")) else {
        return Err(invalid(
            "outsideHours.from and .to must be times like \"09:00\".",
        ));
    };
    days.sort_unstable();
    days.dedup();
    Ok(Some(OutsideHours {
        days,
        from,
        to,
        extra: Map::new(),
    }))
}

// Only the languages the detector can tell apart: a text for any other could never be chosen.
fn validate_language_texts(
    value: &Value,
    name: &str,
    max: usize,
) -> Result<Option<BTreeMap<String, String>>> {
    if value.is_null() {
        return Ok(None);
    }
    let Some(texts) = value.as_object() else {
        return Err(invalid(format!(
            "{name} must be an object keyed by language code ({}), or null to remove it.",
            STYLE_LANGUAGES.join(", ")
        )));
    };
    let mut out = BTreeMap::new();
    for (key, text) in texts {
        let code = key.trim().to_lowercase();
        if !STYLE_LANGUAGES.contains(&code.as_str()) {
            return Err(invalid(format!(
                "{name}: \"{}\" is not a language that can be recognised; use {}.",
                utf16_prefix(key, 20),
                STYLE_LANGUAGES.join(", ")
            )));
        }
        let Some(text) = text.as_str().filter(|t| utf16_len(t) <= max) else {
            return Err(invalid(format!(
                "{name}.{code} must be text up to {max} characters."
            )));
        };
        if !text.trim().is_empty() {
            out.insert(code, text.trim().to_owned());
        }
    }
    Ok((!out.is_empty()).then_some(out))
}

fn validate_line(value: &str, name: &str, max: usize) -> Result<Option<String>> {
    if utf16_len(value) > max || value.contains(['\r', '\n']) {
        return Err(invalid(format!(
            "{name} must be one line of up to {max} characters."
        )));
    }
    Ok(Some(value.trim().to_owned()).filter(|text| !text.is_empty()))
}

/// `Some(Value::Null)` for an explicit null, so "remove it" differs from "not given".
fn present<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

/// A set_autoresponder call. Values the reference typed `unknown` stay raw and are validated by `set`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AutoresponderPatch {
    pub enabled: Option<bool>,
    pub subject: Option<String>,
    pub body: Option<String>,
    /// Replace the whole map ({} or null clears it); an empty text removes that language.
    #[serde(deserialize_with = "present")]
    pub subjects: Option<Value>,
    #[serde(deserialize_with = "present")]
    pub bodies: Option<Value>,
    /// Empty string removes it.
    pub return_date: Option<String>,
    pub backup_contact: Option<String>,
    pub starts_at: Option<String>,
    pub ends_at: Option<String>,
    pub reply_every_days: Option<f64>,
    pub outgoing_note: Option<String>,
    pub mode: Option<String>,
    pub timezone: Option<String>,
    /// null removes it.
    #[serde(deserialize_with = "present")]
    pub outside_hours: Option<Value>,
    pub daily_limit: Option<f64>,
    pub skip_if_answered: Option<bool>,
    /// Replaces the whole list; [] clears it.
    #[serde(deserialize_with = "present")]
    pub rules: Option<Value>,
}

/// What the rule becomes when `patch` is applied to `before`. Pure: nothing is stored.
fn merge_patch(
    before: Option<&AutoresponderRule>,
    patch: &AutoresponderPatch,
    now: i64,
) -> Result<AutoresponderRule> {
    let mut next = match before {
        // A new record, as the reference builds it: keys it does not know are not carried over.
        Some(before) => AutoresponderRule {
            updated_at: iso(now),
            extra: Map::new(),
            ..before.clone()
        },
        None => AutoresponderRule {
            subject: DEFAULT_SUBJECT.into(),
            reply_every_days: 7,
            updated_at: iso(now),
            ..AutoresponderRule::default()
        },
    };
    if let Some(enabled) = patch.enabled {
        next.enabled = enabled;
    }
    if let Some(subject) = &patch.subject {
        if utf16_len(subject) > 200 {
            return Err(invalid("subject is limited to 200 characters."));
        }
        next.subject = Some(subject.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_SUBJECT)
            .to_owned();
    }
    if let Some(body) = &patch.body {
        if utf16_len(body) > 4000 {
            return Err(invalid("body is limited to 4000 characters."));
        }
        next.body = body.trim().to_owned();
    }
    if let Some(subjects) = &patch.subjects {
        next.subjects = validate_language_texts(subjects, "subjects", 200)?;
    }
    if let Some(bodies) = &patch.bodies {
        next.bodies = validate_language_texts(bodies, "bodies", 4000)?;
    }
    if let Some(return_date) = &patch.return_date {
        next.return_date = validate_line(return_date, "returnDate", 100)?;
        if let Some(date) = next.return_date.as_deref().filter(|d| is_plain_date(d))
            && chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").is_err()
        {
            return Err(invalid(format!(
                "returnDate \"{date}\" is not a real date."
            )));
        }
    }
    if let Some(contact) = &patch.backup_contact {
        next.backup_contact = validate_line(contact, "backupContact", 200)?;
    }
    if let Some(days) = patch.reply_every_days {
        if days.fract() != 0.0 || !(1.0..=90.0).contains(&days) {
            return Err(invalid(
                "replyEveryDays must be a whole number from 1 to 90.",
            ));
        }
        next.reply_every_days = days as u32;
    }
    if let Some(note) = &patch.outgoing_note {
        if utf16_len(note) > 1000 {
            return Err(invalid("outgoingNote is limited to 1000 characters."));
        }
        next.outgoing_note = Some(note.trim().to_owned()).filter(|n| !n.is_empty());
    }
    if let Some(mode) = &patch.mode {
        next.mode = Some(match mode.as_str() {
            "send" => ReplyMode::Send,
            "draft" => ReplyMode::Draft,
            _ => return Err(invalid("mode must be \"send\" or \"draft\".")),
        });
    }
    if let Some(timezone) = &patch.timezone {
        if timezone.is_empty() {
            next.timezone = None;
        } else if zone_of(timezone).is_some() {
            next.timezone = Some(timezone.clone());
        } else {
            return Err(invalid(format!(
                "timezone must be an IANA name such as Europe/Warsaw (got \"{timezone}\")."
            )));
        }
    }
    // After the time zone, which a date or time without an offset is read in.
    let before_zone = before.and_then(|rule| rule.timezone.as_deref());
    if next.timezone.as_deref() != before_zone {
        let to = next.timezone.clone();
        next.starts_at = match next.starts_at_clock.clone() {
            Some(clock) => parse_date(Some(&clock), "startsAt", to.as_deref())?,
            None => move_start_of_day(next.starts_at.take(), before_zone, to.as_deref()),
        };
        next.ends_at = match next.ends_at_clock.clone() {
            Some(clock) => parse_date(Some(&clock), "endsAt", to.as_deref())?,
            None => move_start_of_day(next.ends_at.take(), before_zone, to.as_deref()),
        };
    }
    if let Some(starts_at) = &patch.starts_at {
        next.starts_at = parse_date(Some(starts_at), "startsAt", next.timezone.as_deref())?;
        next.starts_at_clock =
            is_zoneless_date_time(starts_at).then(|| starts_at.trim().to_owned());
    }
    if let Some(ends_at) = &patch.ends_at {
        next.ends_at = parse_date(Some(ends_at), "endsAt", next.timezone.as_deref())?;
        next.ends_at_clock = is_zoneless_date_time(ends_at).then(|| ends_at.trim().to_owned());
    }
    if let Some(hours) = &patch.outside_hours {
        next.outside_hours = validate_outside_hours(hours)?;
    }
    if let Some(limit) = patch.daily_limit {
        if limit.fract() != 0.0 || !(1.0..=f64::from(MAX_DAILY_LIMIT)).contains(&limit) {
            return Err(invalid(format!(
                "dailyLimit must be a whole number from 1 to {MAX_DAILY_LIMIT}."
            )));
        }
        next.daily_limit = Some(limit as u32);
    }
    if let Some(skip) = patch.skip_if_answered {
        next.skip_if_answered = Some(skip);
    }
    if let Some(rules) = &patch.rules {
        next.rules = Some(validate_rules(rules)?);
    }
    if next.rules.as_ref().is_some_and(Vec::is_empty) {
        next.rules = None;
    }
    if let (Some(start), Some(end)) = (
        truthy(next.starts_at.as_deref()).and_then(parse_millis),
        truthy(next.ends_at.as_deref()).and_then(parse_millis),
    ) && end <= start
    {
        return Err(invalid("endsAt must be after startsAt."));
    }
    let has_text = !next.body.is_empty()
        || next.bodies.is_some()
        || next.outgoing_note.is_some()
        || next.rules.as_ref().is_some_and(|rules| {
            rules.iter().any(|rule| {
                rule.action != AutoresponderAction::Skip
                    && rule.body.as_ref().is_some_and(|b| !b.is_empty())
            })
        });
    if next.enabled && !has_text {
        return Err(invalid(
            "Give a body (the reply), a rule with a body, or an outgoingNote before switching the autoresponder on.",
        ));
    }
    if next.enabled && !before.is_some_and(|rule| rule.enabled) {
        next.activated_at = Some(iso(now));
    }
    Ok(next)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoresponderSummary {
    pub replied: usize,
    pub drafted: usize,
    pub skipped: usize,
    pub failed: usize,
    pub skipped_by_reason: BTreeMap<String, usize>,
    pub senders: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoresponderOverview {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule: Option<AutoresponderRule>,
    pub active: bool,
    pub sent_total: u64,
    pub drafted_total: u64,
    pub replied_senders: usize,
    pub sent_today: u64,
    pub summary: AutoresponderSummary,
    pub recent: Vec<AutoresponderLogEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SkippedMessage {
    pub id: String,
    pub reason: AutoresponderSkipReason,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FailedMessage {
    pub id: String,
    pub error: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ProcessOutcome {
    pub replied: Vec<String>,
    pub drafted: Vec<String>,
    pub skipped: Vec<SkippedMessage>,
    pub failed: Vec<FailedMessage>,
}

struct CachedRule {
    rule: Option<AutoresponderRule>,
    loaded_at: i64,
}

/// The approval check `set` runs on what it is about to store.
pub type VerifyAutoresponder = dyn Fn(&AutoresponderRule) -> Result<()>;

pub struct AutoresponderService {
    data_dir: PathBuf,
    store_path: PathBuf,
    // A mail is built synchronously, so the rule the outgoing note comes from is kept in memory and re-read now and
    // then (another process, such as the CLI, may have changed the file).
    cache: Mutex<Option<CachedRule>>,
}

fn arrival_or_min(email: &EmailSummary) -> i64 {
    // shortcut: undated mail sorts first (oldest-first) or last (newest-first); the reference's NaN order is unspecified.
    arrival(email).unwrap_or(i64::MIN)
}

impl AutoresponderService {
    pub fn new(config: &ProtonMailConfig) -> Self {
        let data_dir = PathBuf::from(&config.data_dir);
        Self {
            store_path: data_dir.join("autoresponder.json"),
            data_dir,
            cache: Mutex::new(None),
        }
    }

    fn cache_rule(&self, rule: Option<AutoresponderRule>) {
        *self.cache.lock().unwrap_or_else(PoisonError::into_inner) = Some(CachedRule {
            rule,
            loaded_at: now_millis(),
        });
    }

    /// The note for a mail built right now, from the cached rule; a cache older than 30 s is read again first.
    pub fn outgoing_note_now(&self, now: Option<i64>) -> Option<String> {
        let now = now.unwrap_or_else(now_millis);
        let stale = self
            .cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .is_none_or(|cache| now - cache.loaded_at > 30_000);
        if stale {
            self.cache_rule(self.load().ok().and_then(|state| state.rule));
        }
        let cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        let rule = cache.as_ref().and_then(|cache| cache.rule.as_ref());
        if is_active(rule, now) {
            rule.and_then(|rule| rule.outgoing_note.clone())
        } else {
            None
        }
    }

    /// The note a mail sent at `now` carries (reads the file).
    pub fn outgoing_note(&self, now: Option<i64>) -> Result<Option<String>> {
        let state = self.load()?;
        let now = now.unwrap_or_else(now_millis);
        Ok(if is_active(state.rule.as_ref(), now) {
            state.rule.and_then(|rule| rule.outgoing_note)
        } else {
            None
        })
    }

    pub fn get(&self) -> Result<AutoresponderOverview> {
        let state = self.load()?;
        let now = now_millis();
        let since = state
            .rule
            .as_ref()
            .and_then(|rule| truthy(rule.activated_at.as_deref()))
            .map_or(Some(0), parse_millis);
        let log = typed(&state.log);
        let in_window: Vec<&AutoresponderLogEntry> = log
            .iter()
            .filter(|entry| matches!((parse_millis(&entry.at), since), (Some(at), Some(since)) if at >= since))
            .collect();
        let count = |outcome: LogOutcome| {
            in_window
                .iter()
                .filter(|entry| entry.outcome == outcome)
                .count()
        };
        let mut skipped_by_reason: BTreeMap<String, usize> = BTreeMap::new();
        for entry in in_window
            .iter()
            .filter(|entry| entry.outcome == LogOutcome::Skipped)
        {
            *skipped_by_reason
                .entry(entry.reason.clone().unwrap_or_else(|| "other".into()))
                .or_default() += 1;
        }
        let mut senders: Vec<String> = Vec::new();
        for entry in &in_window {
            if !senders.contains(&entry.from) {
                senders.push(entry.from.clone());
            }
        }
        let mut recent = typed(&last_n(state.log.clone(), 20));
        recent.reverse();
        Ok(AutoresponderOverview {
            active: is_active(state.rule.as_ref(), now),
            sent_total: state.sent_total.as_u64().unwrap_or(0),
            drafted_total: state
                .drafted_total
                .as_ref()
                .and_then(Value::as_u64)
                .unwrap_or(0),
            replied_senders: state.replies.len(),
            sent_today: used_today(
                &state.daily.day,
                now,
                zone(state.rule.as_ref().and_then(|r| r.timezone.as_deref())),
            ),
            summary: AutoresponderSummary {
                replied: count(LogOutcome::Replied),
                drafted: count(LogOutcome::Drafted),
                skipped: count(LogOutcome::Skipped),
                failed: count(LogOutcome::Failed),
                skipped_by_reason,
                senders: last_n(senders, 30),
            },
            recent,
            rule: state.rule,
        })
    }

    /// The rule as it would be after `set(patch)`, without storing anything (what a question to the person describes).
    pub fn preview_set(
        &self,
        patch: &AutoresponderPatch,
        now: Option<i64>,
    ) -> Result<AutoresponderRule> {
        merge_patch(
            self.load()?.rule.as_ref(),
            patch,
            now.unwrap_or_else(now_millis),
        )
    }

    /// Create or change the rule. Switching it on (from off) restarts "mail from before this moment is not answered".
    /// `verify` sees the rule before it is stored (the approval check).
    pub fn set(
        &self,
        patch: &AutoresponderPatch,
        now: Option<i64>,
        verify: Option<&VerifyAutoresponder>,
    ) -> Result<AutoresponderRule> {
        let now = now.unwrap_or_else(now_millis);
        let _guard = self.lock()?;
        let mut state = self.load()?;
        let next = merge_patch(state.rule.as_ref(), patch, now)?;
        if let Some(verify) = verify {
            verify(&next)?;
        }
        // A rule that did not read as one is replaced.
        state.extra.shift_remove("rule");
        state.rule = Some(next.clone());
        self.save(&state)?;
        self.cache_rule(Some(next.clone()));
        Ok(next)
    }

    /// What it would do with `emails`, judged as if the rule were on now. Records nothing and sends nothing.
    pub async fn preview<D: AutoresponderDeps>(
        &self,
        emails: &[EmailSummary],
        own_addresses: &[String],
        deps: &D,
        now: Option<i64>,
    ) -> Result<Vec<AutoresponderDecision>> {
        let now = now.unwrap_or_else(now_millis);
        let state = self.load()?;
        if state.rule.is_none() {
            return Ok(Vec::new());
        }
        let mut ordered: Vec<&EmailSummary> = emails.iter().collect();
        ordered.sort_by_key(|email| std::cmp::Reverse(arrival_or_min(email)));
        let mut out = Vec::new();
        for email in ordered {
            out.push(
                decide(
                    email,
                    &state,
                    own_addresses,
                    now,
                    deps,
                    AutoresponderChecks {
                        ignore_activation: true,
                    },
                )
                .await,
            );
        }
        Ok(out)
    }

    /// Answers what may be answered among `emails`. A reply or draft is recorded before it is made. Returns what
    /// happened to each message; a failing send is reported and not retried.
    pub async fn process<D: AutoresponderDeps>(
        &self,
        emails: &[EmailSummary],
        own_addresses: &[String],
        deps: &D,
        now: Option<i64>,
    ) -> Result<ProcessOutcome> {
        let now = now.unwrap_or_else(now_millis);
        let mut outcome = ProcessOutcome::default();
        // Oldest first, so the daily limit and "once per sender" favour the first message of a burst.
        let mut ordered: Vec<&EmailSummary> = emails.iter().collect();
        ordered.sort_by_key(|email| arrival_or_min(email));
        for email in ordered {
            let entry = |verdict: &AutoresponderDecision,
                         outcome: LogOutcome,
                         reason: Option<String>| AutoresponderLogEntry {
                extra: Map::new(),
                at: iso(now),
                message_id: email.message_id.clone(),
                id: email.id.clone(),
                from: verdict.from.clone(),
                subject: Some(utf16_prefix(&email.subject, 120).to_owned()),
                outcome,
                reason,
                rule: verdict.rule.clone(),
            };
            let decision = {
                let _guard = self.lock()?;
                let mut state = self.load()?;
                let verdict = decide(
                    email,
                    &state,
                    own_addresses,
                    now,
                    deps,
                    AutoresponderChecks::default(),
                )
                .await;
                let mark_handled = |state: &mut AutoresponderState| {
                    if let Some(id) = &email.message_id {
                        state.handled.push(id.clone());
                        state.handled = last_n(std::mem::take(&mut state.handled), HANDLED_LIMIT);
                    }
                };
                match verdict.reply.clone().filter(|_| verdict.reason.is_none()) {
                    None => {
                        let reason = verdict.reason.unwrap_or(AutoresponderSkipReason::NotActive);
                        if !reason.is_quiet() {
                            outcome.skipped.push(SkippedMessage {
                                id: email.id.clone(),
                                reason,
                            });
                            if reason.is_permanent() {
                                mark_handled(&mut state);
                                state.log.push(Entry::Typed(entry(
                                    &verdict,
                                    LogOutcome::Skipped,
                                    Some(reason.as_str().into()),
                                )));
                                state.log = last_n(std::mem::take(&mut state.log), LOG_LIMIT);
                                self.save(&state)?;
                            }
                        }
                        None
                    }
                    Some(reply) => {
                        state
                            .replies
                            .insert(verdict.from.clone(), Value::from(iso(now)));
                        mark_handled(&mut state);
                        let zone = zone(
                            state
                                .rule
                                .as_ref()
                                .and_then(|rule| rule.timezone.as_deref()),
                        );
                        state.daily = state.daily.add(1, now, zone);
                        let logged = if verdict.outcome == DecisionOutcome::Reply {
                            state.sent_total =
                                Value::from(state.sent_total.as_u64().unwrap_or(0) + 1);
                            LogOutcome::Replied
                        } else {
                            state.drafted_total = Some(Value::from(
                                state
                                    .drafted_total
                                    .as_ref()
                                    .and_then(Value::as_u64)
                                    .unwrap_or(0)
                                    + 1,
                            ));
                            LogOutcome::Drafted
                        };
                        state.log.push(Entry::Typed(entry(&verdict, logged, None)));
                        state.log = last_n(std::mem::take(&mut state.log), LOG_LIMIT);
                        self.save(&state)?;
                        Some((verdict, reply))
                    }
                }
            };
            let Some((verdict, reply)) = decision else {
                continue;
            };
            let result = if verdict.outcome == DecisionOutcome::Reply {
                deps.send(&reply)
                    .await
                    .unwrap_or_else(|| Err("no way to send".into()))
            } else {
                deps.draft(&reply)
                    .await
                    .unwrap_or_else(|| Err("no way to make a draft".into()))
            };
            match result {
                Ok(()) if verdict.outcome == DecisionOutcome::Reply => {
                    outcome.replied.push(email.id.clone())
                }
                Ok(()) => outcome.drafted.push(email.id.clone()),
                Err(message) => {
                    outcome.failed.push(FailedMessage {
                        id: email.id.clone(),
                        error: message.clone(),
                    });
                    logger().warn(
                        "Autoresponder reply could not be made",
                        SOURCE,
                        Some(json!({ "id": email.id, "error": message })),
                    );
                    let _guard = self.lock()?;
                    let mut state = self.load()?;
                    state.log.push(Entry::Typed(entry(
                        &verdict,
                        LogOutcome::Failed,
                        Some(message),
                    )));
                    state.log = last_n(std::mem::take(&mut state.log), LOG_LIMIT);
                    self.save(&state)?;
                }
            }
        }
        Ok(outcome)
    }

    fn lock(&self) -> Result<pmb_core::file_lock::FileLockGuard> {
        create_private_dir(&self.data_dir)?;
        Ok(acquire_file_lock(&self.store_path)?)
    }

    fn load(&self) -> Result<AutoresponderState> {
        let (mut state, original): (AutoresponderState, _) =
            load_state(&self.store_path, SOURCE, "replies")?;
        // A rule the reference would have kept as written, though it does not read as one here.
        if state.rule.is_none()
            && let Some(raw) = original.as_ref().and_then(|file| file.get("rule"))
        {
            state.extra.insert("rule".into(), raw.clone());
        }
        state.original = original;
        Ok(state)
    }

    fn save(&self, state: &AutoresponderState) -> Result<()> {
        save_state(&self.store_path, state, state.original.as_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_are_written_in_the_reply_language() {
        let day = Some("2027-01-04T00:00:00Z");
        assert_eq!(format_date(day, Some("UTC"), None), "4 January 2027");
        assert_eq!(format_date(day, Some("UTC"), Some("pl")), "4 stycznia 2027");
        assert_eq!(format_date(day, Some("UTC"), Some("de")), "4. Januar 2027");
        assert_eq!(format_date(day, Some("Mars/Olympus"), None), "2027-01-04");
        assert_eq!(format_date(Some("garbage"), Some("UTC"), None), "garbage");
    }

    #[test]
    fn zones_are_found_without_regard_to_case() {
        assert_eq!(zone_of("europe/warsaw"), Some(Tz::Europe__Warsaw));
        assert_eq!(zone_of("Mars/Olympus"), None);
    }
}
