//! Mailbox rules for one account, the way Proton's own filters work but also on mail that is already there, with a
//! scan that PROPOSES rules: newsletters nobody opens, senders whose mail you always file in the same folder, a Trash
//! that has not been emptied. A proposal changes nothing until it is accepted, and a rule that deletes or moves to
//! Trash never runs by itself on new mail: it runs when asked, after a preview.
//!
//! A rule can also forward the message: that sends mail out, so it is held to the same rules as any send and to a few
//! of its own (only mail that arrives after the rule was switched on, once per message, a cap per day, never a list
//! or an automatic message unless the rule says so).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;

use pmb_core::dates::{DayCount, add_today, parse_js_date, used_today};
use pmb_core::file_lock::acquire_file_lock;
use pmb_core::helpers::is_valid_email;
use pmb_core::js::{iso_from_millis, now_millis, utf16_len, utf16_prefix};
use pmb_core::types::{EmailSummary, ProtonMailConfig};
use serde::de::{DeserializeOwned, Deserializer};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::{Result, ServiceError};
use crate::store::{create_private_dir, read_json_store, save_json_store};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuleWhen {
    /// Addresses, or "*@example.com" / "@example.com" for a whole domain. Any of them matches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<Vec<String>>,
    /// The subject contains any of these (case-insensitive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject_contains: Option<Vec<String>>,
    /// The folder the message is in. Default INBOX.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    /// Arrived more than this many days ago.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub older_than_days: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_attachment: Option<bool>,
    /// true: only list/automatic mail (newsletters); false: only mail from people. Unset: both.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automated: Option<bool>,
    /// Only mail that has not been read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unread: Option<bool>,
    /// Keys this version does not know, kept as they were.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// What a rule does. Fields are in the order the validation writes them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuleThen {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mark_read: Option<bool>,
    /// Move to the Archive folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive: Option<bool>,
    /// Move to Trash (recoverable). Runs only when asked, never by itself on new mail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trash: Option<bool>,
    /// Delete for good. Runs only when asked, with confirmation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delete: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub move_to: Option<String>,
    /// Add this label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Text added above the forwarded message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forward_note: Option<String>,
    /// Send a copy to these addresses (at most 3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forward_to: Option<Vec<String>>,
    /// Keys this version does not know, kept as they were.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailRule {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub when: RuleWhen,
    pub actions: RuleThen,
    #[serde(default)]
    pub created_at: String,
    /// When the rule was last switched on; only mail that arrived after it is forwarded or handled automatically.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activated_at: Option<String>,
    /// The proposal this rule came from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Keys this version does not know, kept as they were.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProposalKind {
    NewsletterArchive,
    NewsletterCleanup,
    SenderFolder,
    TrashCleanup,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Risk {
    /// Only moves and marks.
    Low,
    /// Moves to Trash.
    Recoverable,
    /// Deletes for good.
    Permanent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposedRule {
    pub name: String,
    pub when: RuleWhen,
    pub actions: RuleThen,
    /// Keys this version does not know, kept as they were.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Evidence {
    pub messages: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unread_percent: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_seen: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen: Option<String>,
    pub examples: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    /// Keys this version does not know, kept as they were.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuleProposal {
    pub id: String,
    pub kind: ProposalKind,
    pub title: String,
    pub rule: ProposedRule,
    pub evidence: Evidence,
    pub risk: Risk,
    pub created_at: String,
    /// Keys this version does not know, kept as they were.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuleLogEntry {
    pub at: String,
    pub rule_id: String,
    pub rule_name: String,
    pub message_id: String,
    pub from: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    pub did: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Keys this version does not know, kept as they were.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// `rules.json`, read as the reference reads it: a field of the wrong shape is empty, an entry that does not read
/// as a record is kept as written, other keys are kept, and a save keeps the key order of the file it read.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct RulesState {
    version: Value,
    #[serde(deserialize_with = "entries")]
    rules: Vec<Entry<MailRule>>,
    #[serde(deserialize_with = "entries")]
    proposals: Vec<Entry<RuleProposal>>,
    #[serde(deserialize_with = "entries")]
    dismissed: Vec<Entry<String>>,
    /// Message ids a rule has already handled automatically, per rule.
    #[serde(deserialize_with = "object_map")]
    handled: Map<String, Value>,
    #[serde(deserialize_with = "counter")]
    forwarded: Counter,
    #[serde(deserialize_with = "entries")]
    log: Vec<Entry<RuleLogEntry>>,
    #[serde(flatten)]
    extra: Map<String, Value>,
    /// The file as read, for its key order.
    #[serde(skip)]
    original: Option<Value>,
}

impl Default for RulesState {
    fn default() -> Self {
        Self {
            version: Value::from(1),
            rules: Vec::new(),
            proposals: Vec::new(),
            dismissed: Vec::new(),
            handled: Map::new(),
            forwarded: Counter::default(),
            log: Vec::new(),
            extra: Map::new(),
            original: None,
        }
    }
}

/// A list entry kept the way the reference keeps it: one that does not read as `T` stays as written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Entry<T> {
    Typed(T),
    Raw(Value),
}

impl<T> Entry<T> {
    pub fn typed(&self) -> Option<&T> {
        match self {
            Self::Typed(value) => Some(value),
            Self::Raw(_) => None,
        }
    }
}

pub(crate) fn typed<T: Clone>(entries: &[Entry<T>]) -> Vec<T> {
    entries.iter().filter_map(Entry::typed).cloned().collect()
}

/// A daily counter, with any keys the file had beside it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Counter {
    #[serde(flatten)]
    pub day: DayCount,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for Counter {
    fn default() -> Self {
        Self {
            day: DayCount {
                date: String::new(),
                count: 0,
                at: None,
            },
            extra: Map::new(),
        }
    }
}

impl Counter {
    /// `addToday`: a counter that grew is a new record (the reference's other keys go), one that did not is kept.
    pub fn add(&self, count: u64, now: i64, zone: Option<chrono_tz::Tz>) -> Self {
        if count == 0 {
            return self.clone();
        }
        Self {
            day: add_today(&self.day, count, now, zone),
            extra: Map::new(),
        }
    }
}

// The shape checks of the reference's load (`Array.isArray`, `typeof ... === "object"`, `typeof date === "string"`).
pub(crate) fn entries<'de, D: Deserializer<'de>, T: DeserializeOwned>(
    deserializer: D,
) -> std::result::Result<Vec<Entry<T>>, D::Error> {
    Ok(match Value::deserialize(deserializer)? {
        Value::Array(items) => items
            .into_iter()
            .map(|item| serde_json::from_value(item.clone()).unwrap_or(Entry::Raw(item)))
            .collect(),
        _ => Vec::new(),
    })
}

pub(crate) fn object_map<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Map<String, Value>, D::Error> {
    Ok(match Value::deserialize(deserializer)? {
        Value::Object(map) => map,
        _ => Map::new(),
    })
}

// shortcut: a counter whose date is text but whose count is not a number reads as empty (the reference kept the junk).
pub(crate) fn counter<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Counter, D::Error> {
    let value = Value::deserialize(deserializer)?;
    if value.get("date").is_some_and(Value::is_string) {
        Ok(serde_json::from_value(value).unwrap_or_default())
    } else {
        Ok(Counter::default())
    }
}

/// Reads a JSON store as the reference does: no file or unparseable JSON (set aside) is empty, `null` fails the way
/// the reference's first property read fails, any other non-object is empty. Returns the parsed state and the file.
pub(crate) fn load_state<T: DeserializeOwned + Default>(
    path: &std::path::Path,
    source: &str,
    first_field: &str,
) -> Result<(T, Option<Value>)> {
    match read_json_store::<Value>(path, source)? {
        Some(Value::Null) => Err(ServiceError::message(format!(
            "Cannot read properties of null (reading '{first_field}')"
        ))),
        Some(value @ Value::Object(_)) => Ok((serde_json::from_value(value.clone())?, Some(value))),
        _ => Ok((T::default(), None)),
    }
}

/// Writes `state`, its keys in the order of the file it was read from (new keys last).
pub(crate) fn save_state<T: Serialize>(
    path: &std::path::Path,
    state: &T,
    original: Option<&Value>,
) -> Result<()> {
    let value = serde_json::to_value(state)?;
    let value = match original {
        Some(original) => reorder_like(value, original),
        None => value,
    };
    save_json_store(path, &value)
}

pub(crate) fn reorder_like(new: Value, old: &Value) -> Value {
    match (new, old) {
        (Value::Object(mut map), Value::Object(old_map)) => {
            let mut out = Map::new();
            for (key, old_value) in old_map {
                if let Some(value) = map.shift_remove(key) {
                    out.insert(key.clone(), reorder_like(value, old_value));
                }
            }
            out.extend(map);
            Value::Object(out)
        }
        (Value::Array(items), Value::Array(old_items)) => Value::Array(
            items
                .into_iter()
                .enumerate()
                .map(|(index, item)| match old_items.get(index) {
                    Some(old) => reorder_like(item, old),
                    None => item,
                })
                .collect(),
        ),
        (value, _) => value,
    }
}

fn handled_ids(handled: &Map<String, Value>, rule_id: &str) -> Vec<Value> {
    handled
        .get(rule_id)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn holds(list: &[Value], id: &str) -> bool {
    list.iter().any(|entry| entry.as_str() == Some(id))
}

pub const MAX_RULES: usize = 50;
pub const MAX_FORWARD_RECIPIENTS: usize = 3;
pub const FORWARD_DAILY_LIMIT: u64 = 50;
const HANDLED_LIMIT: usize = 2000;
const LOG_LIMIT: usize = 300;
const MAX_PROPOSALS: usize = 20;
const DAY_MS: i64 = 24 * 60 * 60 * 1000;

// ---- matching -------------------------------------------------------------------------------------------------

fn matches_address(pattern: &str, address: &str) -> bool {
    let p = pattern.trim().to_lowercase();
    if p.is_empty() {
        return false;
    }
    if p.starts_with("*@") || p.starts_with('@') {
        return p.find('@').is_some_and(|at| address.ends_with(&p[at..]));
    }
    address == p
}

/// `Date.parse(internalDate ?? date ?? "")`: `None` is NaN.
pub(crate) fn arrival(email: &EmailSummary) -> Option<i64> {
    email
        .internal_date
        .as_deref()
        .or(email.date.as_deref())
        .and_then(parse_js_date)
        .map(|at| at.timestamp_millis())
}

pub(crate) fn sender_of(email: &EmailSummary) -> String {
    email
        .from
        .first()
        .and_then(|entry| entry.address.as_deref())
        .map(|address| address.trim().to_lowercase())
        .unwrap_or_default()
}

pub(crate) fn parse_millis(value: &str) -> Option<i64> {
    parse_js_date(value).map(|at| at.timestamp_millis())
}

/// A string the reference tests for truth: "" counts as absent.
pub(crate) fn truthy(value: Option<&str>) -> Option<&str> {
    value.filter(|text| !text.is_empty())
}

/// `arrival >= Date.parse(at)`, false when either is NaN.
pub(crate) fn arrived_since(email: &EmailSummary, at: &str) -> bool {
    matches!((arrival(email), parse_millis(at)), (Some(a), Some(b)) if a >= b)
}

pub fn rule_matches(when: &RuleWhen, email: &EmailSummary, now: i64) -> bool {
    if email.folder.to_lowercase() != when.folder.as_deref().unwrap_or("INBOX").to_lowercase() {
        return false;
    }
    let sender = sender_of(email);
    if let Some(from) = when.from.as_ref().filter(|list| !list.is_empty())
        && !from.iter().any(|pattern| matches_address(pattern, &sender))
    {
        return false;
    }
    if let Some(texts) = when
        .subject_contains
        .as_ref()
        .filter(|list| !list.is_empty())
    {
        let subject = email.subject.to_lowercase();
        if !texts
            .iter()
            .any(|text| subject.contains(&text.to_lowercase()))
        {
            return false;
        }
    }
    if let Some(days) = when.older_than_days {
        match arrival(email) {
            Some(at) if now - at >= i64::from(days) * DAY_MS => {}
            _ => return false,
        }
    }
    if when
        .has_attachment
        .is_some_and(|wanted| email.has_attachments != wanted)
    {
        return false;
    }
    // Unknown (headers not read) matches neither side of "automated".
    if when.automated.is_some() && email.is_automated != when.automated {
        return false;
    }
    if when.unread == Some(true) && email.is_read {
        return false;
    }
    true
}

/// True when a rule can run by itself on new mail: it neither trashes nor deletes.
pub fn runs_automatically(actions: &RuleThen) -> bool {
    actions.trash != Some(true) && actions.delete != Some(true)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RuleRef {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlannedForward {
    pub to: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub rule_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DispositionKind {
    Archive,
    Move,
    Trash,
    Delete,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Disposition {
    pub kind: DispositionKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    pub rule_id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlannedChange {
    pub email: EmailSummary,
    pub rules: Vec<RuleRef>,
    pub mark_read: bool,
    pub label: Vec<String>,
    pub forward_to: Vec<PlannedForward>,
    /// The one thing that moves or removes the message; the first rule that asks for one decides.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disposition: Option<Disposition>,
}

#[derive(Debug, Clone, Default)]
pub struct PlanOptions<'a> {
    pub automatic: bool,
    pub handled: Option<&'a BTreeMap<String, Vec<String>>>,
    pub own_addresses: &'a [String],
}

/// What the enabled rules would do to each message. `automatic` limits it to new mail that arrived after each rule
/// was switched on, to rules that neither trash nor delete, and to messages a rule has not handled before.
pub fn plan_changes(
    rules: &[MailRule],
    emails: &[EmailSummary],
    now: i64,
    options: &PlanOptions<'_>,
) -> Vec<PlannedChange> {
    let own: HashSet<String> = options
        .own_addresses
        .iter()
        .map(|address| address.trim().to_lowercase())
        .collect();
    let mut planned = Vec::new();
    for email in emails {
        let sender = sender_of(email);
        if own.contains(&sender) {
            continue;
        }
        let mut change = PlannedChange {
            email: email.clone(),
            rules: Vec::new(),
            mark_read: false,
            label: Vec::new(),
            forward_to: Vec::new(),
            disposition: None,
        };
        for rule in rules.iter().filter(|rule| rule.enabled) {
            if options.automatic {
                if !runs_automatically(&rule.actions) {
                    continue;
                }
                if truthy(rule.activated_at.as_deref()).is_some_and(|at| !arrived_since(email, at))
                {
                    continue;
                }
                if let Some(id) = &email.message_id
                    && options
                        .handled
                        .and_then(|handled| handled.get(&rule.id))
                        .is_some_and(|list| list.contains(id))
                {
                    continue;
                }
            }
            if !rule_matches(&rule.when, email, now) {
                continue;
            }
            // Forwarding is only for mail that arrived after the rule was switched on, and by default only from people.
            if let Some(to) = rule.actions.forward_to.as_ref().filter(|to| !to.is_empty()) {
                let fresh =
                    truthy(rule.activated_at.as_deref()).is_none_or(|at| arrived_since(email, at));
                if fresh && (rule.when.automated == Some(true) || email.is_automated == Some(false))
                {
                    change.forward_to.push(PlannedForward {
                        to: to.clone(),
                        note: rule.actions.forward_note.clone(),
                        rule_id: rule.id.clone(),
                    });
                }
            }
            change.rules.push(RuleRef {
                id: rule.id.clone(),
                name: rule.name.clone(),
            });
            if rule.actions.mark_read == Some(true) {
                change.mark_read = true;
            }
            if let Some(label) = &rule.actions.label
                && !change.label.contains(label)
            {
                change.label.push(label.clone());
            }
            if change.disposition.is_none() {
                let actions = &rule.actions;
                let (kind, target) = if actions.delete == Some(true) {
                    (Some(DispositionKind::Delete), None)
                } else if actions.trash == Some(true) {
                    (Some(DispositionKind::Trash), None)
                } else if let Some(target) = &actions.move_to {
                    (Some(DispositionKind::Move), Some(target.clone()))
                } else if actions.archive == Some(true) {
                    (Some(DispositionKind::Archive), None)
                } else {
                    (None, None)
                };
                change.disposition = kind.map(|kind| Disposition {
                    kind,
                    target,
                    rule_id: rule.id.clone(),
                });
            }
        }
        if !change.rules.is_empty() {
            planned.push(change);
        }
    }
    planned
}

// ---- proposals ------------------------------------------------------------------------------------------------

fn sorted_keys(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(String, Value)> = map.into_iter().collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            Value::Object(
                entries
                    .into_iter()
                    .map(|(k, v)| (k, sorted_keys(v)))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(items.into_iter().map(sorted_keys).collect()),
        other => other,
    }
}

// What a rule does, without its name or id: two rules with the same conditions and actions are the same rule.
fn canonical(when: &RuleWhen, actions: &RuleThen) -> String {
    let mut map = Map::new();
    map.insert(
        "when".into(),
        serde_json::to_value(when).unwrap_or_default(),
    );
    map.insert(
        "actions".into(),
        serde_json::to_value(actions).unwrap_or_default(),
    );
    sorted_keys(Value::Object(map)).to_string()
}

fn sha1_hex(text: &str) -> String {
    hex::encode(sha1_smol(text.as_bytes()))
}

// SHA-1 (only for ids, which must equal the reference's): small enough to keep without a dependency.
fn sha1_smol(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    let mut message = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in message.chunks(64) {
        let mut w = [0u32; 80];
        for (i, word) in chunk.chunks(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, word) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        for (slot, value) in h.iter_mut().zip([a, b, c, d, e]) {
            *slot = slot.wrapping_add(value);
        }
    }
    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

pub fn proposal_id(when: &RuleWhen, actions: &RuleThen) -> String {
    format!("p-{}", &sha1_hex(&canonical(when, actions))[..10])
}

fn trash_like(folder: &str) -> bool {
    pmb_core::regex!(r"(?i)^(trash|bin|deleted( items| messages)?)$").is_match(folder)
}

fn spam_like(folder: &str) -> bool {
    pmb_core::regex!(r"(?i)^(spam|junk)$").is_match(folder)
}

#[derive(Debug, Clone, Default)]
pub struct SuggestOptions {
    pub now: Option<i64>,
    pub own_addresses: Vec<String>,
    /// How far back to look, in days (default 90).
    pub days: Option<i64>,
    /// A sender needs at least this many messages in that time to be proposed (default 5).
    pub min_messages: Option<usize>,
}

fn iso_day(ms: i64) -> Option<String> {
    iso_from_millis(ms).map(|iso| iso[..10].to_owned())
}

fn evidence_of(group: &[&EmailSummary], folder: Option<&str>) -> Evidence {
    let mut times: Vec<i64> = group.iter().filter_map(|email| arrival(email)).collect();
    times.sort_unstable();
    let unread = group.iter().filter(|email| !email.is_read).count();
    let mut examples: Vec<String> = Vec::new();
    for subject in group.iter().map(|email| email.subject.trim()) {
        if !subject.is_empty() && !examples.iter().any(|seen| seen == subject) {
            examples.push(subject.to_owned());
        }
    }
    examples.truncate(3);
    Evidence {
        extra: Map::new(),
        messages: group.len(),
        unread_percent: Some(js_round(unread as f64 / group.len() as f64 * 100.0) as u32),
        first_seen: times.first().and_then(|t| iso_day(*t)),
        last_seen: times.last().and_then(|t| iso_day(*t)),
        examples,
        folder: folder.map(str::to_owned),
    }
}

/// `Math.round`: halves go up.
fn js_round(value: f64) -> f64 {
    (value + 0.5).floor()
}

/// Looks through messages already in the index and proposes rules. Pure: nothing is stored or changed here.
pub fn suggest_rules(
    emails: &[EmailSummary],
    existing: &[MailRule],
    dismissed: &[String],
    options: &SuggestOptions,
) -> Vec<RuleProposal> {
    let now = options.now.unwrap_or_else(now_millis);
    let days = options.days.unwrap_or(90);
    let min = options.min_messages.unwrap_or(5);
    let own: HashSet<String> = options
        .own_addresses
        .iter()
        .map(|address| address.trim().to_lowercase())
        .collect();
    let since = now - days * DAY_MS;
    let recent: Vec<&EmailSummary> = emails
        .iter()
        .filter(|email| arrival(email).is_some_and(|at| at >= since))
        .collect();
    let known: HashSet<String> = existing
        .iter()
        .map(|rule| canonical(&rule.when, &rule.actions))
        .collect();
    let created_at = iso_from_millis(now).unwrap_or_default();
    let mut proposals: Vec<RuleProposal> = Vec::new();
    let mut add =
        |kind: ProposalKind, title: String, rule: ProposedRule, evidence: Evidence, risk: Risk| {
            let id = proposal_id(&rule.when, &rule.actions);
            if dismissed.contains(&id)
                || known.contains(&canonical(&rule.when, &rule.actions))
                || proposals.iter().any(|entry| entry.id == id)
            {
                return;
            }
            proposals.push(RuleProposal {
                extra: Map::new(),
                id,
                kind,
                title,
                rule,
                evidence,
                risk,
                created_at: created_at.clone(),
            });
        };

    // By sender, in first-seen order.
    let mut order: Vec<String> = Vec::new();
    let mut by_sender: HashMap<String, Vec<&EmailSummary>> = HashMap::new();
    for email in &recent {
        let sender = sender_of(email);
        if sender.is_empty() || own.contains(&sender) {
            continue;
        }
        if !by_sender.contains_key(&sender) {
            order.push(sender.clone());
        }
        by_sender.entry(sender).or_default().push(email);
    }
    for sender in order {
        let group = &by_sender[&sender];
        if group.len() < min {
            continue;
        }
        let total = group.len() as f64;
        let automated = group
            .iter()
            .filter(|e| e.is_automated == Some(true))
            .count() as f64
            / total;
        let inbox = group
            .iter()
            .filter(|e| e.folder.to_lowercase() == "inbox")
            .count();
        if automated >= 0.8 {
            let unread_share = group.iter().filter(|e| !e.is_read).count() as f64 / total;
            if inbox >= min && unread_share >= 0.8 {
                add(
                    ProposalKind::NewsletterArchive,
                    format!(
                        "Archive and mark as read mail from {sender} ({} messages, {}% never opened)",
                        group.len(),
                        js_round(unread_share * 100.0)
                    ),
                    ProposedRule {
                        extra: Map::new(),
                        name: format!("Archive {sender}"),
                        when: RuleWhen {
                            from: Some(vec![sender.clone()]),
                            automated: Some(true),
                            unread: Some(true),
                            ..RuleWhen::default()
                        },
                        actions: RuleThen {
                            mark_read: Some(true),
                            archive: Some(true),
                            ..RuleThen::default()
                        },
                    },
                    evidence_of(group, None),
                    Risk::Low,
                );
            }
            let oldest = group.iter().filter_map(|e| arrival(e)).min().unwrap_or(now);
            if group.len() >= min + 3 && unread_share >= 0.95 && now - oldest > 60 * DAY_MS {
                add(
                    ProposalKind::NewsletterCleanup,
                    format!(
                        "Move to Trash mail from {sender} older than 30 days ({} messages, almost none opened)",
                        group.len()
                    ),
                    ProposedRule {
                        extra: Map::new(),
                        name: format!("Clean up {sender}"),
                        when: RuleWhen {
                            from: Some(vec![sender.clone()]),
                            automated: Some(true),
                            older_than_days: Some(30),
                            unread: Some(true),
                            ..RuleWhen::default()
                        },
                        actions: RuleThen {
                            trash: Some(true),
                            ..RuleThen::default()
                        },
                    },
                    evidence_of(group, None),
                    Risk::Recoverable,
                );
            }
            continue;
        }
        // Mail from a person that you always file in the same folder: the most used folder, the first seen on a tie.
        let mut by_folder: Vec<(&str, usize)> = Vec::new();
        for email in group {
            match by_folder
                .iter_mut()
                .find(|(folder, _)| *folder == email.folder)
            {
                Some(entry) => entry.1 += 1,
                None => by_folder.push((&email.folder, 1)),
            }
        }
        by_folder.sort_by_key(|entry| std::cmp::Reverse(entry.1));
        let (top_folder, top_count) = by_folder[0];
        if top_folder.to_lowercase() != "inbox"
            && !trash_like(top_folder)
            && !spam_like(top_folder)
            && top_count as f64 / total >= 0.8
        {
            add(
                ProposalKind::SenderFolder,
                format!(
                    "Move mail from {sender} to {top_folder} ({top_count} of {} messages are already there)",
                    group.len()
                ),
                ProposedRule {
                    extra: Map::new(),
                    name: format!("{sender} to {top_folder}"),
                    when: RuleWhen {
                        from: Some(vec![sender.clone()]),
                        automated: Some(false),
                        ..RuleWhen::default()
                    },
                    actions: RuleThen {
                        move_to: Some(top_folder.to_owned()),
                        ..RuleThen::default()
                    },
                },
                evidence_of(group, Some(top_folder)),
                Risk::Low,
            );
        }
    }

    // Trash and Spam that have not been emptied.
    for (pattern, label) in [
        (trash_like as fn(&str) -> bool, "Trash"),
        (spam_like, "Spam"),
    ] {
        let mut folder_names: Vec<&str> = Vec::new();
        for email in emails {
            if pattern(&email.folder) && !folder_names.contains(&email.folder.as_str()) {
                folder_names.push(&email.folder);
            }
        }
        for folder in folder_names {
            let old: Vec<&EmailSummary> = emails
                .iter()
                .filter(|e| {
                    e.folder == folder && arrival(e).is_some_and(|at| now - at > 30 * DAY_MS)
                })
                .collect();
            if old.len() >= 20 {
                add(
                    ProposalKind::TrashCleanup,
                    format!(
                        "Delete for good what has been in {label} for more than 30 days ({} messages)",
                        old.len()
                    ),
                    ProposedRule {
                        extra: Map::new(),
                        name: format!("Empty old {label}"),
                        when: RuleWhen {
                            folder: Some(folder.to_owned()),
                            older_than_days: Some(30),
                            ..RuleWhen::default()
                        },
                        actions: RuleThen {
                            delete: Some(true),
                            ..RuleThen::default()
                        },
                    },
                    evidence_of(&old, Some(folder)),
                    Risk::Permanent,
                );
            }
        }
    }
    proposals.sort_by_key(|p| std::cmp::Reverse(p.evidence.messages));
    proposals.truncate(MAX_PROPOSALS);
    proposals
}

// ---- validation -----------------------------------------------------------------------------------------------

fn invalid(text: impl Into<String>) -> ServiceError {
    ServiceError::invalid(text)
}

fn string_list(value: Option<&Value>, name: &str, max: usize) -> Result<Option<Vec<String>>> {
    let Some(value) = value else {
        return Ok(None);
    };
    let entries = value
        .as_array()
        .filter(|list| !list.is_empty() && list.len() <= max);
    let strings: Option<Vec<&str>> = entries.and_then(|list| {
        list.iter()
            .map(|entry| {
                entry
                    .as_str()
                    .filter(|s| !s.trim().is_empty() && utf16_len(s) <= 200)
            })
            .collect()
    });
    match strings {
        Some(list) => Ok(Some(
            list.into_iter().map(|s| s.trim().to_owned()).collect(),
        )),
        None => Err(invalid(format!(
            "{name} must be a list of 1 to {max} non-empty strings."
        ))),
    }
}

fn as_object(raw: Option<&Value>) -> Option<&Map<String, Value>> {
    raw.and_then(Value::as_object)
}

fn check_known(value: &Map<String, Value>, known: &[&str], what: &str) -> Result<()> {
    let unknown: Vec<&str> = value
        .keys()
        .map(String::as_str)
        .filter(|key| !known.contains(key))
        .collect();
    if unknown.is_empty() {
        return Ok(());
    }
    Err(invalid(format!(
        "Unknown {what} {}. Valid: {}.",
        unknown.join(", "),
        known.join(", ")
    )))
}

/// `Number.isInteger` and the integer it is.
pub(crate) fn as_integer(value: &Value) -> Option<f64> {
    value.as_f64().filter(|n| n.fract() == 0.0 && n.is_finite())
}

pub fn validate_when(raw: Option<&Value>) -> Result<RuleWhen> {
    let Some(value) = as_object(raw) else {
        return Err(invalid(
            "when must be an object, for example {\"from\":[\"news@example.com\"]}.",
        ));
    };
    check_known(
        value,
        &[
            "from",
            "subjectContains",
            "folder",
            "olderThanDays",
            "hasAttachment",
            "automated",
            "unread",
        ],
        "condition",
    )?;
    let mut when = RuleWhen {
        from: string_list(value.get("from"), "when.from", 50)?,
        subject_contains: string_list(value.get("subjectContains"), "when.subjectContains", 20)?,
        ..RuleWhen::default()
    };
    if let Some(folder) = value.get("folder") {
        match folder.as_str().map(str::trim).filter(|f| !f.is_empty()) {
            Some(folder) => when.folder = Some(folder.to_owned()),
            None => return Err(invalid("when.folder must be a folder name.")),
        }
    }
    if let Some(days) = value.get("olderThanDays") {
        match as_integer(days).filter(|d| (1.0..=3650.0).contains(d)) {
            Some(days) => when.older_than_days = Some(days as u32),
            None => {
                return Err(invalid(
                    "when.olderThanDays must be a whole number of days from 1 to 3650.",
                ));
            }
        }
    }
    for (key, slot) in [
        ("hasAttachment", &mut when.has_attachment),
        ("automated", &mut when.automated),
        ("unread", &mut when.unread),
    ] {
        if let Some(flag) = value.get(key) {
            *slot = Some(
                flag.as_bool()
                    .ok_or_else(|| invalid(format!("when.{key} must be true or false.")))?,
            );
        }
    }
    // A rule that names nothing but a folder would touch the whole folder.
    if when.from.is_none()
        && when.subject_contains.is_none()
        && when.older_than_days.is_none()
        && when.has_attachment.is_none()
        && when.automated.is_none()
        && when.unread != Some(true)
    {
        return Err(invalid(
            "A rule needs at least one condition besides the folder: from, subjectContains, olderThanDays, hasAttachment, automated or unread.",
        ));
    }
    Ok(when)
}

pub fn validate_then(raw: Option<&Value>, when: &RuleWhen) -> Result<RuleThen> {
    let Some(value) = as_object(raw) else {
        return Err(invalid(
            "actions must be an object, for example {\"markRead\":true,\"archive\":true}.",
        ));
    };
    check_known(
        value,
        &[
            "markRead",
            "archive",
            "moveTo",
            "label",
            "trash",
            "delete",
            "forwardTo",
            "forwardNote",
        ],
        "action",
    )?;
    let mut actions = RuleThen::default();
    for (key, slot) in [
        ("markRead", &mut actions.mark_read),
        ("archive", &mut actions.archive),
        ("trash", &mut actions.trash),
        ("delete", &mut actions.delete),
    ] {
        if let Some(flag) = value.get(key) {
            let flag = flag
                .as_bool()
                .ok_or_else(|| invalid(format!("actions.{key} must be true or false.")))?;
            if flag {
                *slot = Some(true);
            }
        }
    }
    for (key, max, slot) in [
        ("moveTo", 200, &mut actions.move_to),
        ("label", 200, &mut actions.label),
        ("forwardNote", 1000, &mut actions.forward_note),
    ] {
        if let Some(text) = value.get(key) {
            match text
                .as_str()
                .filter(|t| !t.trim().is_empty() && utf16_len(t) <= max)
            {
                Some(text) => *slot = Some(text.trim().to_owned()),
                None => return Err(invalid(format!("actions.{key} must be non-empty text."))),
            }
        }
    }
    if let Some(to) = value.get("forwardTo") {
        let to =
            string_list(Some(to), "actions.forwardTo", MAX_FORWARD_RECIPIENTS)?.unwrap_or_default();
        if let Some(bad) = to.iter().find(|address| !is_valid_email(address)) {
            return Err(invalid(format!(
                "actions.forwardTo has an invalid address: {bad}."
            )));
        }
        actions.forward_to = Some(to);
    }
    let dispositions = [
        actions.archive.is_some(),
        actions.move_to.is_some(),
        actions.trash.is_some(),
        actions.delete.is_some(),
    ]
    .into_iter()
    .filter(|set| *set)
    .count();
    if dispositions > 1 {
        return Err(invalid(
            "Choose only one of archive, moveTo, trash and delete.",
        ));
    }
    if actions.mark_read.is_none()
        && actions.label.is_none()
        && actions.forward_to.is_none()
        && dispositions == 0
    {
        return Err(invalid(
            "A rule needs an action: markRead, label, archive, moveTo, trash, delete or forwardTo.",
        ));
    }
    if actions.forward_note.is_some() && actions.forward_to.is_none() {
        return Err(invalid("actions.forwardNote needs actions.forwardTo."));
    }
    if actions.forward_to.is_some()
        && when.from.is_none()
        && when.subject_contains.is_none()
        && when.has_attachment.is_none()
    {
        return Err(invalid(
            "A forwarding rule needs a condition on the sender, the subject or an attachment, so that it does not forward everything.",
        ));
    }
    Ok(actions)
}

/// A set_rule call. `when` and `actions` are the raw arguments, validated by `set`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RulePatch {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub when: Option<Value>,
    #[serde(default)]
    pub actions: Option<Value>,
    #[serde(default)]
    pub source: Option<String>,
}

/// What a set_rule patch makes of the stored rule (the rule it changes, if any), before validation: what the person
/// is asked about.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EffectiveRule {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub when: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actions: Option<Value>,
}

pub fn effective_rule(patch: &RulePatch, existing: Option<&MailRule>) -> EffectiveRule {
    EffectiveRule {
        name: patch
            .name
            .as_deref()
            .or(existing.map(|rule| rule.name.as_str()))
            .map(|name| utf16_prefix(name.trim(), 100).to_owned()),
        enabled: patch
            .enabled
            .or(existing.map(|rule| rule.enabled))
            .unwrap_or(true),
        when: patch
            .when
            .clone()
            .or_else(|| existing.and_then(|rule| serde_json::to_value(&rule.when).ok())),
        actions: patch
            .actions
            .clone()
            .or_else(|| existing.and_then(|rule| serde_json::to_value(&rule.actions).ok())),
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RulesOverview {
    pub rules: Vec<MailRule>,
    pub proposals: Vec<RuleProposal>,
    pub recent: Vec<RuleLogEntry>,
    pub dismissed: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Removed {
    Rule,
    Proposal,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ClaimOutcome {
    Claimed,
    Duplicate,
    Limit,
}

/// Which message a rule handled, for `record`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandledMessage {
    pub rule_id: String,
    pub message_id: String,
}

/// The approval check `set` runs on what it is about to store.
pub type VerifyRule = dyn Fn(&EffectiveRule) -> Result<()>;

pub struct RulesService {
    data_dir: PathBuf,
    store_path: PathBuf,
}

const SOURCE: &str = "RulesService";

fn iso(ms: i64) -> String {
    iso_from_millis(ms).unwrap_or_default()
}

pub(crate) fn last_n<T>(mut list: Vec<T>, n: usize) -> Vec<T> {
    if list.len() > n {
        list.drain(..list.len() - n);
    }
    list
}

impl RulesService {
    pub fn new(config: &ProtonMailConfig) -> Self {
        let data_dir = PathBuf::from(&config.data_dir);
        Self {
            store_path: data_dir.join("rules.json"),
            data_dir,
        }
    }

    pub fn get(&self) -> Result<RulesOverview> {
        let state = self.load()?;
        let mut recent = typed(&last_n(state.log, 30));
        recent.reverse();
        Ok(RulesOverview {
            rules: typed(&state.rules),
            proposals: typed(&state.proposals),
            recent,
            dismissed: state.dismissed.len(),
        })
    }

    /// Create a rule, or change the one with `id`. Switching one on (from off) restarts "only mail after this moment".
    /// `verify` sees the effective rule before anything is checked or stored (the approval check).
    pub fn set(
        &self,
        patch: &RulePatch,
        now: Option<i64>,
        verify: Option<&VerifyRule>,
    ) -> Result<MailRule> {
        let now = now.unwrap_or_else(now_millis);
        self.with_lock(|| {
            let mut state = self.load()?;
            let existing = patch
                .id
                .as_ref()
                .and_then(|id| {
                    state
                        .rules
                        .iter()
                        .filter_map(Entry::typed)
                        .find(|rule| &rule.id == id)
                })
                .cloned();
            if let Some(verify) = verify {
                verify(&effective_rule(patch, existing.as_ref()))?;
            }
            if let Some(id) = &patch.id
                && existing.is_none()
            {
                return Err(invalid(format!("No rule with id {id}.")));
            }
            if existing.is_none() && state.rules.len() >= MAX_RULES {
                return Err(invalid(format!("At most {MAX_RULES} rules.")));
            }
            let when = match &patch.when {
                Some(raw) => validate_when(Some(raw))?,
                None => existing
                    .as_ref()
                    .map(|rule| rule.when.clone())
                    .ok_or_else(|| invalid("A new rule needs when."))?,
            };
            let actions = match &patch.actions {
                Some(raw) => validate_then(Some(raw), &when)?,
                None => existing
                    .as_ref()
                    .map(|rule| rule.actions.clone())
                    .ok_or_else(|| invalid("A new rule needs actions."))?,
            };
            // A changed condition must still suit a forwarding action already there.
            validate_then(Some(&serde_json::to_value(&actions)?), &when)?;
            let name = utf16_prefix(
                patch
                    .name
                    .as_deref()
                    .or(existing.as_ref().map(|rule| rule.name.as_str()))
                    .unwrap_or("")
                    .trim(),
                100,
            )
            .to_owned();
            if name.is_empty() {
                return Err(invalid("A rule needs a name."));
            }
            let enabled = patch
                .enabled
                .or(existing.as_ref().map(|rule| rule.enabled))
                .unwrap_or(true);
            let id = existing
                .as_ref()
                .map(|rule| rule.id.clone())
                .unwrap_or_else(|| {
                    let seed = format!("{name}{now}{}", uuid::Uuid::new_v4());
                    format!("r-{}", &sha1_hex(&seed)[..8])
                });
            // A new record, as the reference builds it: keys it does not know are not carried over.
            let mut rule = MailRule {
                id,
                name,
                enabled,
                when,
                actions,
                created_at: existing
                    .as_ref()
                    .map(|rule| rule.created_at.clone())
                    .unwrap_or_else(|| iso(now)),
                activated_at: existing.as_ref().and_then(|rule| rule.activated_at.clone()),
                source: patch
                    .source
                    .clone()
                    .or_else(|| existing.as_ref().and_then(|rule| rule.source.clone())),
                extra: Map::new(),
            };
            if enabled && !existing.as_ref().is_some_and(|rule| rule.enabled) {
                rule.activated_at = Some(iso(now));
            }
            if existing.is_some() {
                for slot in state
                    .rules
                    .iter_mut()
                    .filter(|c| c.typed().is_some_and(|c| c.id == rule.id))
                {
                    *slot = Entry::Typed(rule.clone());
                }
            } else {
                state.rules.push(Entry::Typed(rule.clone()));
            }
            if let Some(source) = &rule.source {
                state
                    .proposals
                    .retain(|p| p.typed().is_none_or(|p| &p.id != source));
            }
            self.save(&state)?;
            Ok(rule)
        })
    }

    /// Delete a rule, or dismiss a proposal (so it is not proposed again).
    pub fn remove(&self, id: &str) -> Result<Removed> {
        self.with_lock(|| {
            let mut state = self.load()?;
            let is_rule = |entry: &Entry<MailRule>| entry.typed().is_some_and(|rule| rule.id == id);
            if state.rules.iter().any(is_rule) {
                state.rules.retain(|entry| !is_rule(entry));
                state.handled.shift_remove(id);
                self.save(&state)?;
                return Ok(Removed::Rule);
            }
            let is_proposal =
                |entry: &Entry<RuleProposal>| entry.typed().is_some_and(|p| p.id == id);
            if state.proposals.iter().any(is_proposal) {
                state.proposals.retain(|entry| !is_proposal(entry));
                if !state
                    .dismissed
                    .iter()
                    .any(|entry| entry.typed().is_some_and(|d| d == id))
                {
                    state.dismissed.push(Entry::Typed(id.to_owned()));
                }
                self.save(&state)?;
                return Ok(Removed::Proposal);
            }
            Ok(Removed::None)
        })
    }

    pub fn find_proposal(&self, id: &str) -> Result<Option<RuleProposal>> {
        Ok(typed(&self.load()?.proposals)
            .into_iter()
            .find(|proposal| proposal.id == id))
    }

    /// Scan `emails` and keep the proposals (replacing the earlier ones that were never accepted) unless `save` is false.
    pub fn suggest(
        &self,
        emails: &[EmailSummary],
        options: &SuggestOptions,
        save: bool,
    ) -> Result<Vec<RuleProposal>> {
        let state = self.load()?;
        let proposals = suggest_rules(
            emails,
            &typed(&state.rules),
            &typed(&state.dismissed),
            options,
        );
        if save {
            self.with_lock(|| {
                let mut fresh = self.load()?;
                fresh.proposals = proposals.iter().cloned().map(Entry::Typed).collect();
                self.save(&fresh)
            })?;
        }
        Ok(proposals)
    }

    pub fn enabled_rules(&self) -> Result<Vec<MailRule>> {
        Ok(typed(&self.load()?.rules)
            .into_iter()
            .filter(|rule| rule.enabled)
            .collect())
    }

    pub fn all_rules(&self) -> Result<Vec<MailRule>> {
        Ok(typed(&self.load()?.rules))
    }

    /// The message ids each rule has handled (entries that are not text are left out).
    pub fn handled_map(&self) -> Result<BTreeMap<String, Vec<String>>> {
        let state = self.load()?;
        Ok(state
            .handled
            .iter()
            .map(|(rule, ids)| {
                let ids = ids
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_owned);
                (rule.clone(), ids.collect())
            })
            .collect())
    }

    /// Record what was done: the messages each rule has handled, the forwards counted against the day, the log.
    pub fn record(
        &self,
        entries: Vec<RuleLogEntry>,
        handled: &[HandledMessage],
        forwards: u64,
        now: Option<i64>,
    ) -> Result<()> {
        let now = now.unwrap_or_else(now_millis);
        self.with_lock(|| {
            let mut state = self.load()?;
            for HandledMessage {
                rule_id,
                message_id,
            } in handled
            {
                let mut list = handled_ids(&state.handled, rule_id);
                if !holds(&list, message_id) {
                    list.push(Value::from(message_id.as_str()));
                }
                state
                    .handled
                    .insert(rule_id.clone(), Value::Array(last_n(list, HANDLED_LIMIT)));
            }
            state.forwarded = state.forwarded.add(forwards, now, None);
            state.log.extend(entries.into_iter().map(Entry::Typed));
            state.log = last_n(std::mem::take(&mut state.log), LOG_LIMIT);
            self.save(&state)
        })
    }

    pub fn forwards_today(&self, now: Option<i64>) -> Result<u64> {
        Ok(used_today(
            &self.load()?.forwarded.day,
            now.unwrap_or_else(now_millis),
            None,
        ))
    }

    /// Reserve forwards against the day's cap before sending; returns how many may go out.
    pub fn reserve_forwards(&self, wanted: u64, now: Option<i64>) -> Result<u64> {
        let now = now.unwrap_or_else(now_millis);
        self.with_lock(|| {
            let mut state = self.load()?;
            let used = used_today(&state.forwarded.day, now, None);
            let allowed = wanted.min(FORWARD_DAILY_LIMIT.saturating_sub(used));
            state.forwarded = state.forwarded.add(allowed, now, None);
            self.save(&state)?;
            Ok(allowed)
        })
    }

    /// Claims one forward of one message by one rule, against the day's cap, in one locked step: the first instance to
    /// ask gets it, a second process on the same data directory is told "duplicate". At most once: a forward that
    /// then fails is not retried.
    pub fn claim_forward(
        &self,
        rule_id: &str,
        message_id: &str,
        now: Option<i64>,
    ) -> Result<ClaimOutcome> {
        let now = now.unwrap_or_else(now_millis);
        self.with_lock(|| {
            let mut state = self.load()?;
            let mut list = handled_ids(&state.handled, rule_id);
            if holds(&list, message_id) {
                return Ok(ClaimOutcome::Duplicate);
            }
            if used_today(&state.forwarded.day, now, None) >= FORWARD_DAILY_LIMIT {
                return Ok(ClaimOutcome::Limit);
            }
            list.push(Value::from(message_id));
            state.handled.insert(
                rule_id.to_owned(),
                Value::Array(last_n(list, HANDLED_LIMIT)),
            );
            state.forwarded = state.forwarded.add(1, now, None);
            self.save(&state)?;
            Ok(ClaimOutcome::Claimed)
        })
    }

    fn with_lock<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        create_private_dir(&self.data_dir)?;
        let _guard = acquire_file_lock(&self.store_path)?;
        f()
    }

    fn load(&self) -> Result<RulesState> {
        let (mut state, original): (RulesState, _) = load_state(&self.store_path, SOURCE, "rules")?;
        state.original = original;
        Ok(state)
    }

    fn save(&self, state: &RulesState) -> Result<()> {
        save_state(&self.store_path, state, state.original.as_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha1_matches_known_vectors() {
        assert_eq!(sha1_hex(""), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(sha1_hex("abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(
            sha1_hex(&"a".repeat(1000)),
            "291e9a6c66994949b57ba5e650361e98fc36b1ba"
        );
    }

    #[test]
    fn canonical_sorts_keys_like_the_reference() {
        let when = RuleWhen {
            from: Some(vec!["a@b.c".into()]),
            automated: Some(true),
            unread: Some(true),
            ..RuleWhen::default()
        };
        let actions = RuleThen {
            mark_read: Some(true),
            archive: Some(true),
            ..RuleThen::default()
        };
        assert_eq!(
            canonical(&when, &actions),
            r#"{"actions":{"archive":true,"markRead":true},"when":{"automated":true,"from":["a@b.c"],"unread":true}}"#
        );
    }

    #[test]
    fn a_wrongly_shaped_field_reads_as_empty() {
        let state: RulesState = serde_json::from_str(
            r#"{"version":1,"rules":"x","handled":[],"forwarded":{"count":3}}"#,
        )
        .unwrap();
        assert!(state.rules.is_empty() && state.handled.is_empty());
        assert_eq!(state.forwarded, Counter::default());
    }
}
