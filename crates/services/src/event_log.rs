//! What happened on an account while nobody was asking: new mail, a snooze that woke, a reply that came due, a send
//! that went out or failed, a rule or autoresponder that acted, a plan that was applied. An append-only JSONL file per
//! account (`events.jsonl`, rotated to `events.1.jsonl`), shared by every server process on the data directory through
//! the file lock. It holds no message bodies: a type, a time, an id, and the sender and subject cut short and stripped
//! of anything invisible or that could end the line.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use chrono::{DateTime, Utc};
use pmb_core::account_identity::ensure_account_identity_matches;
use pmb_core::dates::parse_js_date;
use pmb_core::file_lock::with_file_lock;
use pmb_core::helpers::JS_SPACE;
use pmb_core::js::{iso_string, now_millis};
use pmb_core::logger::logger;
use pmb_core::regex;
use pmb_core::regular_file::read_regular_file;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::Result;
use crate::store::create_private_dir;

const SOURCE: &str = "EventLogService";

pub const EVENT_TYPES: [&str; 15] = [
    "mail.new",
    "mail.new_overflow",
    "snooze.woke",
    "snooze.failed",
    "reply_reminder.due",
    "send.sent",
    "send.failed",
    "rule.acted",
    "autoresponder.replied",
    "autoresponder.drafted",
    "autoresponder.failed",
    "plan.applied",
    "plan.undone",
    "delegation.used",
    "watch.matched",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EventType {
    #[serde(rename = "mail.new")]
    MailNew,
    #[serde(rename = "mail.new_overflow")]
    MailNewOverflow,
    #[serde(rename = "snooze.woke")]
    SnoozeWoke,
    #[serde(rename = "snooze.failed")]
    SnoozeFailed,
    #[serde(rename = "reply_reminder.due")]
    ReplyReminderDue,
    #[serde(rename = "send.sent")]
    SendSent,
    #[serde(rename = "send.failed")]
    SendFailed,
    #[serde(rename = "rule.acted")]
    RuleActed,
    #[serde(rename = "autoresponder.replied")]
    AutoresponderReplied,
    #[serde(rename = "autoresponder.drafted")]
    AutoresponderDrafted,
    #[serde(rename = "autoresponder.failed")]
    AutoresponderFailed,
    #[serde(rename = "plan.applied")]
    PlanApplied,
    #[serde(rename = "plan.undone")]
    PlanUndone,
    #[serde(rename = "delegation.used")]
    DelegationUsed,
    /// New mail matched a mail watch (`ref_id` is the watch, `detail` its name).
    #[serde(rename = "watch.matched")]
    WatchMatched,
}

impl EventType {
    pub fn as_str(self) -> &'static str {
        // Variants are declared in the order of EVENT_TYPES.
        EVENT_TYPES[self as usize]
    }

    pub fn parse(text: &str) -> Option<Self> {
        serde_json::from_value(Value::String(text.to_owned())).ok()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewEvent {
    pub event_type: EventType,
    /// The message the event is about, as the account's own email id.
    pub email_id: Option<String>,
    /// Sender address (mail-derived).
    pub from: Option<String>,
    /// Subject (mail-derived).
    pub subject: Option<String>,
    /// The snooze, queued send, reminder, rule or plan the event is about.
    pub ref_id: Option<String>,
    /// A few words of non-mail context: what a rule did, why a send failed.
    pub detail: Option<String>,
    /// An event with the same key already in the log is not added again.
    pub key: Option<String>,
}

impl NewEvent {
    pub fn new(event_type: EventType) -> Self {
        Self {
            event_type,
            email_id: None,
            from: None,
            subject: None,
            ref_id: None,
            detail: None,
            key: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredEvent {
    /// Position in this account's log: increases by one per event, also across restarts and rotations.
    pub seq: i64,
    pub at: String,
    /// The type as written; any string is kept, as in the reference.
    #[serde(rename = "type")]
    pub event_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ref_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Set when `from`, `subject` or `detail` may carry text somebody else wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub untrusted: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Keys this version does not know, and known keys holding a value of the wrong type, kept as they were.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

const MAX_EVENTS_PER_FILE: usize = 1000;
const MAX_BYTES_PER_FILE: usize = 512 * 1024;
const SUBJECT_MAX: usize = 160;
const ADDRESS_MAX: usize = 254;
const ID_MAX: usize = 300;
const DETAIL_MAX: usize = 300;
const HOUR_MS: i64 = 60 * 60 * 1000;
// A sender, or a burst of spam, must not fill the log: mail.new is limited per hour (the excess is counted in one
// mail.new_overflow event), and the newest events of the important types are kept through rotation.
const MAIL_NEW_PER_SENDER_PER_HOUR: usize = 50;
const MAIL_NEW_PER_HOUR: usize = 200;
const OVERFLOW_PER_HOUR: usize = 20;
const KEEP_PER_IMPORTANT_TYPE: usize = 200;
const IMPORTANT_TYPES: [&str; 9] = [
    "send.sent",
    "send.failed",
    "delegation.used",
    "plan.applied",
    "plan.undone",
    "rule.acted",
    "reply_reminder.due",
    "snooze.woke",
    "snooze.failed",
];
const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

fn is_important(event_type: &str) -> bool {
    IMPORTANT_TYPES.contains(&event_type)
}

/// Text from a message made safe to keep on one line and show: no control, invisible or direction-changing
/// character, one space between words, cut at `max` characters.
pub fn clean_event_text(value: Option<&str>, max: usize) -> Option<String> {
    let value = value?;
    let breaks = regex!(r"[\t\n\r\x0B\x0C\x{85}\x{2028}\x{2029}]");
    // Controls, soft hyphen, bidi marks and overrides/isolates, zero-width and word-joiner characters, the BOM, the
    // interlinear anchors.
    let invisible = regex!(
        r"[\x00-\x1F\x7F-\x{9F}\x{AD}\x{61C}\x{180E}\x{200B}-\x{200F}\x{202A}-\x{202E}\x{2060}-\x{206F}\x{FEFF}\x{FFF9}-\x{FFFB}]"
    );
    static SPACES: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        // INFALLIBLE: constant pattern built from a constant class.
        regex::Regex::new(&format!("{JS_SPACE}+")).expect("valid constant regex")
    });
    let cleaned = breaks.replace_all(value, " ");
    let cleaned = invisible.replace_all(&cleaned, "");
    let cleaned = SPACES.replace_all(&cleaned, " ");
    let cleaned = cleaned.trim_matches(' ');
    if cleaned.is_empty() {
        return None;
    }
    let characters: Vec<char> = cleaned.chars().collect();
    Some(if characters.len() > max {
        let mut cut: String = characters[..max - 1].iter().collect();
        cut.push('…');
        cut
    } else {
        cleaned.to_owned()
    })
}

fn safe_seq(value: &Value) -> Option<i64> {
    let seq = value.as_i64().or_else(|| {
        value
            .as_f64()
            .filter(|f| f.fract() == 0.0 && f.abs() <= MAX_SAFE_INTEGER as f64)
            .map(|f| f as i64)
    })?;
    (seq.abs() <= MAX_SAFE_INTEGER).then_some(seq)
}

fn parse_events(text: &str) -> Vec<StoredEvent> {
    let mut events = Vec::new();
    for line in text.split('\n') {
        if line.trim().is_empty() {
            continue;
        }
        // A line cut short by a crash does not parse: skipped.
        let Ok(Value::Object(mut map)) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(seq) = map.get("seq").and_then(safe_seq) else {
            continue;
        };
        if !map.get("type").is_some_and(Value::is_string)
            || !map.get("at").is_some_and(Value::is_string)
        {
            continue;
        }
        map.insert("seq".into(), json!(seq));
        // The reference checks only seq, type and at; any other field of an unexpected type is carried along as is.
        let mut displaced = Vec::new();
        for field in [
            "emailId",
            "from",
            "subject",
            "refId",
            "detail",
            "key",
            "untrusted",
        ] {
            let fits = match map.get(field) {
                None => true,
                Some(Value::Bool(_)) => field == "untrusted",
                Some(Value::String(_)) => field != "untrusted",
                Some(_) => false,
            };
            if !fits && let Some(value) = map.shift_remove(field) {
                displaced.push((field.to_owned(), value));
            }
        }
        if let Ok(mut event) = serde_json::from_value::<StoredEvent>(Value::Object(map)) {
            event.extra.extend(displaced);
            events.push(event);
        }
    }
    events
}

/// The events of `older` that stay when it is dropped: those still among the newest KEEP_PER_IMPORTANT_TYPE of their
/// type once `newer` is counted.
fn important_to_keep(older: &[StoredEvent], newer: &[StoredEvent]) -> Vec<StoredEvent> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for event in newer {
        if is_important(&event.event_type) {
            *counts.entry(&event.event_type).or_default() += 1;
        }
    }
    let mut kept = Vec::new();
    for event in older.iter().rev() {
        let count = counts.get(event.event_type.as_str()).copied().unwrap_or(0);
        if !is_important(&event.event_type) || count >= KEEP_PER_IMPORTANT_TYPE {
            continue;
        }
        counts.insert(&event.event_type, count + 1);
        kept.push(event.clone());
    }
    kept.reverse();
    kept
}

fn jsonl(events: &[StoredEvent]) -> String {
    events
        .iter()
        .map(|event| format!("{}\n", serde_json::to_string(event).unwrap_or_default()))
        .collect()
}

fn write_owner_only(path: &Path, append: bool, text: &str) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true);
    if append {
        options.append(true);
    } else {
        options.write(true).truncate(true);
    }
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()
}

pub type AppendListener = Arc<dyn Fn(&[StoredEvent]) + Send + Sync>;

pub struct EventLogService {
    data_dir: PathBuf,
    account_email: String,
    path: PathBuf,
    rotated_path: PathBuf,
    identity_checked: AtomicBool,
    pending: Mutex<Vec<NewEvent>>,
    listeners: Mutex<Vec<(u64, AppendListener)>>,
    next_listener: AtomicU64,
}

impl EventLogService {
    pub fn new(data_dir: impl Into<PathBuf>, account_email: impl Into<String>) -> Self {
        let data_dir = data_dir.into();
        Self {
            path: data_dir.join("events.jsonl"),
            rotated_path: data_dir.join("events.1.jsonl"),
            data_dir,
            account_email: account_email.into(),
            identity_checked: AtomicBool::new(false),
            pending: Mutex::new(Vec::new()),
            listeners: Mutex::new(Vec::new()),
            next_listener: AtomicU64::new(0),
        }
    }

    /// Where the current file is, for a caller that wants to see whether another process has appended.
    pub fn file_path(&self) -> &Path {
        &self.path
    }

    /// Called with each batch appended by this process. Returns the id `off` removes it with.
    pub fn on_append(&self, listener: AppendListener) -> u64 {
        let id = self.next_listener.fetch_add(1, Ordering::Relaxed);
        self.listeners
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((id, listener));
        id
    }

    pub fn off(&self, id: u64) {
        self.listeners
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|(known, _)| *known != id);
    }

    /// What the services call: never fails. It appends in the calling thread (the reference queued it on the event
    /// loop); events emitted while another thread is appending join the next batch.
    pub fn emit(&self, event: NewEvent) {
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(event);
        self.flush();
    }

    /// Appends everything emitted so far.
    pub fn flush(&self) {
        let batch =
            std::mem::take(&mut *self.pending.lock().unwrap_or_else(PoisonError::into_inner));
        if batch.is_empty() {
            return;
        }
        let count = batch.len();
        if let Err(error) = self.append(batch, Utc::now()) {
            logger().warn(
                "Could not record events",
                SOURCE,
                Some(json!({ "count": count, "error": error.to_string() })),
            );
        }
    }

    pub fn append(&self, events: Vec<NewEvent>, now: DateTime<Utc>) -> Result<Vec<StoredEvent>> {
        let stored = self.with_lock(|| self.append_locked(events, now))?;
        if !stored.is_empty() {
            let listeners: Vec<AppendListener> = self
                .listeners
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .map(|(_, listener)| listener.clone())
                .collect();
            for listener in listeners {
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| listener(&stored)))
                    .is_err()
                {
                    logger().warn("An event listener failed", SOURCE, None);
                }
            }
        }
        Ok(stored)
    }

    fn append_locked(&self, events: Vec<NewEvent>, now: DateTime<Utc>) -> Result<Vec<StoredEvent>> {
        let mut current = self.read_text(&self.path)?;
        let existing = parse_events(&current);
        let rotating = existing.len() >= MAX_EVENTS_PER_FILE || current.len() >= MAX_BYTES_PER_FILE;
        // The file before is read only when it can matter: the last seq of a just-rotated log, keys, the mail.new
        // quota and rotating.
        let rotated = if rotating
            || existing.is_empty()
            || events
                .iter()
                .any(|event| event.key.is_some() || event.event_type == EventType::MailNew)
        {
            parse_events(&self.read_text(&self.rotated_path)?)
        } else {
            Vec::new()
        };
        let mut last_seq = existing
            .last()
            .or(rotated.last())
            .map_or_else(|| now_millis() - 1, |event| event.seq);
        let mut seen: HashSet<String> = rotated
            .iter()
            .chain(&existing)
            .filter_map(|event| event.key.clone().filter(|key| !key.is_empty()))
            .collect();

        let window_start = now.timestamp_millis() - HOUR_MS;
        let mut mail_this_hour = 0;
        let mut overflow_this_hour = 0;
        let mut per_sender: HashMap<String, usize> = HashMap::new();
        for event in rotated.iter().chain(&existing) {
            if !parse_js_date(&event.at).is_some_and(|at| at.timestamp_millis() > window_start) {
                continue;
            }
            if event.event_type == "mail.new" {
                mail_this_hour += 1;
                *per_sender
                    .entry(event.from.clone().unwrap_or_default())
                    .or_default() += 1;
            } else if event.event_type == "mail.new_overflow" {
                overflow_this_hour += 1;
            }
        }
        let mut dropped = 0;
        let at = iso_string(now);

        let mut stored = Vec::new();
        for event in events {
            let key = event.key.as_deref().filter(|key| !key.is_empty());
            if key.is_some_and(|key| seen.contains(key)) {
                continue;
            }
            let from = clean_event_text(event.from.as_deref(), ADDRESS_MAX)
                .map(|from| from.to_lowercase());
            let sender = from.clone().unwrap_or_default();
            if event.event_type == EventType::MailNew {
                if mail_this_hour >= MAIL_NEW_PER_HOUR
                    || per_sender.get(&sender).copied().unwrap_or(0) >= MAIL_NEW_PER_SENDER_PER_HOUR
                {
                    dropped += 1;
                    continue;
                }
                mail_this_hour += 1;
                *per_sender.entry(sender).or_default() += 1;
            } else if event.event_type == EventType::MailNewOverflow {
                overflow_this_hour += 1;
            }
            let subject = clean_event_text(event.subject.as_deref(), SUBJECT_MAX);
            let detail = event
                .detail
                .as_deref()
                .filter(|detail| !detail.is_empty())
                .and_then(|detail| clean_event_text(Some(detail), DETAIL_MAX));
            let non_empty = |value: &Option<String>| {
                value
                    .as_deref()
                    .filter(|v| !v.is_empty())
                    .map(str::to_owned)
            };
            last_seq += 1;
            // The overflow note is the one detail nobody else wrote.
            let untrusted = from.is_some()
                || subject.is_some()
                || (detail.is_some() && event.event_type != EventType::MailNewOverflow);
            let entry = StoredEvent {
                seq: last_seq,
                at: at.clone(),
                event_type: event.event_type.as_str().to_owned(),
                email_id: non_empty(&event.email_id)
                    .and_then(|id| clean_event_text(Some(&id), ID_MAX)),
                from,
                subject,
                ref_id: non_empty(&event.ref_id).and_then(|id| clean_event_text(Some(&id), ID_MAX)),
                detail,
                untrusted: untrusted.then_some(true),
                key: key.and_then(|key| clean_event_text(Some(key), ID_MAX)),
                extra: serde_json::Map::new(),
            };
            if let Some(key) = key {
                seen.insert(key.to_owned());
            }
            stored.push(entry);
        }
        if dropped > 0 && overflow_this_hour < OVERFLOW_PER_HOUR {
            last_seq += 1;
            stored.push(StoredEvent {
                seq: last_seq,
                at: at.clone(),
                event_type: "mail.new_overflow".into(),
                email_id: None,
                from: None,
                subject: None,
                ref_id: None,
                detail: Some(format!(
                    "{dropped} more new messages not listed (too many in an hour)"
                )),
                untrusted: None,
                key: None,
                extra: serde_json::Map::new(),
            });
        }
        if stored.is_empty() {
            return Ok(stored);
        }

        create_private_dir(&self.data_dir)?;
        if rotating {
            // The newest events are always in the current file or the one before it; the oldest generation is
            // dropped, except the newest events of the important types, which move on with the current file.
            let keep = important_to_keep(&rotated, &existing);
            if keep.is_empty() {
                std::fs::rename(&self.path, &self.rotated_path)?;
            } else {
                let mut temporary = self.rotated_path.clone().into_os_string();
                temporary.push(".tmp");
                let mut all = keep;
                all.extend(existing);
                write_owner_only(Path::new(&temporary), false, &jsonl(&all))?;
                std::fs::rename(&temporary, &self.rotated_path)?;
                match std::fs::remove_file(&self.path) {
                    Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                        return Err(error.into());
                    }
                    _ => {}
                }
            }
            current.clear();
        }
        // A file that does not end in a newline was cut short by a crash: the next event must not join its last line.
        let separator = if !current.is_empty() && !current.ends_with('\n') {
            "\n"
        } else {
            ""
        };
        write_owner_only(&self.path, true, &format!("{separator}{}", jsonl(&stored)))?;
        Ok(stored)
    }

    /// Every retained event, oldest first (the rotated file, then the current one).
    pub fn read_all(&self) -> Result<Vec<StoredEvent>> {
        self.with_lock(|| {
            let older = parse_events(&self.read_text(&self.rotated_path)?);
            let current = parse_events(&self.read_text(&self.path)?);
            // A crash while rotating can leave the current events in both files for a moment.
            let newest: HashSet<i64> = current.iter().map(|event| event.seq).collect();
            let mut all: Vec<StoredEvent> = older
                .into_iter()
                .filter(|event| !newest.contains(&event.seq))
                .collect();
            all.extend(current);
            Ok(all)
        })
    }

    fn read_text(&self, path: &Path) -> Result<String> {
        match read_regular_file(path, None) {
            Ok(text) => Ok(text),
            Err(error) if error.is_not_found() => Ok(String::new()),
            Err(error) => Err(error.into()),
        }
    }

    fn with_lock<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        if !self.identity_checked.load(Ordering::Acquire) {
            ensure_account_identity_matches(&self.data_dir, &self.account_email)?;
            self.identity_checked.store(true, Ordering::Release);
        }
        create_private_dir(&self.data_dir)?;
        with_file_lock(&self.path, f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_type_names_match_the_list() {
        for name in EVENT_TYPES {
            assert_eq!(EventType::parse(name).unwrap().as_str(), name);
        }
        assert_eq!(EventType::parse("nope"), None);
    }

    #[test]
    fn clean_event_text_cuts_by_code_point_and_strips_invisibles() {
        assert_eq!(
            clean_event_text(Some("  a\n\tb\u{202E}c\u{200B} "), 10).as_deref(),
            Some("a bc")
        );
        assert_eq!(clean_event_text(Some("\u{202E}\u{200B}\u{0}"), 10), None);
        assert_eq!(clean_event_text(Some("😀😀😀"), 2).as_deref(), Some("😀…"));
        assert_eq!(
            clean_event_text(Some("é\u{3000}é"), 10).as_deref(),
            Some("é é")
        );
        assert_eq!(clean_event_text(None, 10), None);
    }

    #[test]
    fn parse_events_skips_cut_lines_and_unsafe_seqs() {
        let text = "{\"seq\":1,\"at\":\"x\",\"type\":\"a\"}\n{\"seq\":1.5,\"at\":\"x\",\"type\":\"a\"}\n{\"seq\":2,\"at\":\"x\"}\n{\"seq\":3,\"type\":\"a\",\"at\":\"20";
        let events = parse_events(text);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].seq, 1);
    }
}
