//! Real human approval. `confirmed: true` is an argument, so the model can set it itself. With
//! PROTONMAIL_APPROVAL=elicit|require the server asks the person through the client (MCP elicitation) and only their
//! answer counts. The question is built from what the server knows or will act on (the account, the tool, the
//! recipients the mail will really go to, a stored draft, a plan, the call's own arguments), never from text the model
//! wrote about the action, and every piece of mail text in it is stripped of control and bidi characters and cut
//! short. What is stored (a draft, a plan) is bound to the answer: the handler refuses to act if it is no longer what
//! the person was shown.
//!
//! The reference kept that binding on the argument object under a JS symbol; Rust has no such key, so
//! `apply_approval_policy` returns it as an [`ApprovalBinding`] that the tool layer hands to the handler.

use std::collections::HashSet;
use std::future::Future;
use std::time::Duration;

use pmb_core::config::DEFAULT_APPROVAL_TIMEOUT_SECONDS;
use pmb_core::contact_text::{clean_contact_text, well_formed};
use pmb_core::helpers::{InvalidArgumentError, normalize_boolean};
use pmb_core::js::{utf16_len, utf16_prefix};
use pmb_core::mail_security::{FLAG_TOOLS, adds_deleted_flag, is_gated_action};
use pmb_core::types::{ApprovalMode, DraftRecord, EmailAttachmentInput};
use pmb_core::vcard::{CONTACT_NAME_MAX, CONTACT_NOTES_MAX};
use serde::Serialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::autoresponder::AutoresponderRule;
use crate::contact::{
    ContactImportOutcome, ContactPreview, ImportPreview, ImportRow, PersonView,
    contact_preview_digest, import_preview_digest,
};
use crate::rules::{EffectiveRule, FORWARD_DAILY_LIMIT};

type Args = Map<String, Value>;

// confirmed-gated tools that the taint gate does not list.
const ALSO_APPROVED: [&str; 5] = [
    "approve_plan",
    "send_test_email",
    "delete_draft",
    "delete_template",
    "delete_label",
];

fn is_record(value: Option<&Value>) -> Option<&Map<String, Value>> {
    value.and_then(Value::as_object)
}

/// `String(value ?? "")` for a JSON value.
pub fn value_text(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number
            .as_i64()
            .map_or_else(|| number.to_string(), |n| n.to_string()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match item {
                Value::Null => String::new(),
                other => value_text(Some(other)),
            })
            .collect::<Vec<_>>()
            .join(","),
        Some(Value::Object(_)) => "[object Object]".into(),
        Some(other) => other.to_string(),
    }
}

// An array's items as text, a non-empty string as one item, anything else none.
fn strings(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match item {
                Value::Null => "null".into(),
                other => value_text(Some(other)),
            })
            .collect(),
        Some(Value::String(text)) if !text.is_empty() => vec![text.clone()],
        _ => Vec::new(),
    }
}

/// Whether this call is one a person must approve: what the confirmation gate asks `confirmed` for, plus approve_plan.
pub fn needs_approval(
    name: &str,
    args: &Args,
    declared: &HashSet<String>,
) -> Result<bool, InvalidArgumentError> {
    if ALSO_APPROVED.contains(&name) {
        return Ok(true);
    }
    // What a contact is called decides whom a nickname or a name leads to, so these are asked about every time
    // approval is on: an import, and a set_contact that sets aliases, a name or a merge.
    if name == "import_contacts" {
        return Ok(true);
    }
    if name == "set_contact"
        && (args.contains_key("aliases")
            || args.contains_key("displayName")
            || args
                .get("mergeWith")
                .and_then(Value::as_str)
                .is_some_and(|m| !m.trim().is_empty()))
    {
        return Ok(true);
    }
    // Filing is a preview unless dryRun is false.
    if name == "file_emails" {
        return Ok(!normalize_boolean(args.get("dryRun"), true)?);
    }
    if FLAG_TOOLS.contains(&name) {
        let flags = Value::Array(
            strings(args.get("flagsToAdd"))
                .into_iter()
                .map(Value::String)
                .collect(),
        );
        return Ok(adds_deleted_flag(Some(&flags)));
    }
    if !is_gated_action(name, &Value::Object(args.clone()), declared)? {
        return Ok(false);
    }
    // A rule only sends mail when it forwards. With actions given they decide.
    if name == "set_rule"
        && let Some(actions) = is_record(args.get("actions"))
    {
        return Ok(!strings(actions.get("forwardTo")).is_empty());
    }
    Ok(true)
}

fn prompt_noise() -> &'static regex::Regex {
    pmb_core::regex!(r"[\p{Cc}\p{Cf}\p{Zl}\p{Zp}]")
}

fn is_js_space(c: char) -> bool {
    (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}'
}

/// Mail text on one line, without control, format (bidi, zero-width) or line-separator characters, cut to `max`
/// characters (code points).
pub fn clean_for_prompt(value: &str, max: usize) -> String {
    let text = well_formed(value);
    let replaced = prompt_noise().replace_all(&text, " ");
    let mut text = String::with_capacity(replaced.len());
    let mut in_space = false;
    for c in replaced.chars() {
        if is_js_space(c) {
            if !in_space {
                text.push(' ');
            }
            in_space = true;
        } else {
            text.push(c);
            in_space = false;
        }
    }
    let text = text.trim_matches(is_js_space);
    if text.chars().count() > max {
        let cut: String = text.chars().take(max.saturating_sub(1)).collect();
        format!("{cut}…")
    } else {
        text.to_owned()
    }
}

fn quoted_text(value: &str, max: usize) -> String {
    Value::String(clean_for_prompt(value, max)).to_string()
}

fn quoted(value: Option<&Value>, max: usize) -> String {
    quoted_text(&value_text(value), max)
}

fn address_set(values: &[String]) -> String {
    let mut set: Vec<String> = values.iter().map(|v| v.trim().to_lowercase()).collect();
    set.sort();
    set.dedup();
    set.join("\n")
}

const CHANGED: &str = " (what was given was changed before it is stored: cleaned or duplicates removed; shown as stored)";
const SHOWN_ADDRESSES: usize = 5;
const NOTES_SHOWN: usize = 500;
const NOTES_REMARK_ROOM: usize = 160;
/// The longest an address can be (RFC 5321), shown in full: an address cut short is not the address that will be used.
const ADDRESS_WIDTH: usize = 254;
const MAX_SHOWN_TAGS: usize = 20;
const MAX_SHOWN_ALIASES: usize = 10;
const ORG_WIDTH: usize = 200;

fn listed(values: &[String], max: usize, width: usize) -> String {
    let shown: Vec<String> = values
        .iter()
        .take(max)
        .map(|value| quoted_text(value, width))
        .collect();
    let more = if values.len() > max {
        format!(" and {} more", values.len() - max)
    } else {
        String::new()
    };
    format!("{}{more}", shown.join(", "))
}

/// A stored name with where it came from. Always the store's own result, never worked out here.
fn stored_name(person: Option<&PersonView>) -> String {
    match person.and_then(|p| p.name.as_deref().filter(|n| !n.is_empty()).map(|n| (p, n))) {
        Some((person, name)) => {
            let source = match person.name_source.as_deref() {
                Some("imported") => "imported from a vCard file",
                _ => "set by you",
            };
            format!("{} ({source})", quoted_text(name, CONTACT_NAME_MAX))
        }
        None => "none".into(),
    }
}

/// A person as the store would hold them after the call; the lists are bounded so an effect line cannot grow past the cap.
fn person_text(person: Option<&PersonView>, absent: &str, compact: bool) -> String {
    let Some(person) = person else {
        return absent.to_owned();
    };
    let aliases = if person.aliases.is_empty() {
        "none".into()
    } else {
        listed(
            &person.aliases,
            if compact { 3 } else { MAX_SHOWN_ALIASES },
            80,
        )
    };
    let tags = if person.tags.is_empty() {
        "none".into()
    } else {
        listed(&person.tags, if compact { 3 } else { MAX_SHOWN_TAGS }, 80)
    };
    let org = match person.org.as_deref().filter(|o| !o.is_empty()) {
        Some(org) => format!(", org {}", quoted_text(org, ORG_WIDTH)),
        None => String::new(),
    };
    format!(
        "name {}, aliases {aliases}, tags {tags}{org}, addresses {}",
        stored_name(Some(person)),
        listed(
            &person.addresses,
            if compact { 3 } else { SHOWN_ADDRESSES },
            ADDRESS_WIDTH
        )
    )
}

fn import_row_text(row: &ImportRow) -> String {
    let mut left = Vec::new();
    if let Some(name) = row.name_left_out.as_deref().filter(|n| !n.is_empty()) {
        left.push(format!(
            "name left out because it is an alias of another person: {}",
            quoted_text(name, CONTACT_NAME_MAX)
        ));
    }
    if !row.addresses_left_out.is_empty() {
        left.push(format!(
            "addresses not attached because they belong to another person: {}",
            listed(&row.addresses_left_out, 3, ADDRESS_WIDTH)
        ));
    }
    let left = if left.is_empty() {
        String::new()
    } else {
        format!("; {}", left.join("; "))
    };
    format!(
        "{} - {}{left}",
        person_text(row.person.as_ref(), "nothing is stored for this card", true),
        row.status
    )
}

/// Everything of a stored draft that goes out when it is sent.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DigestableDraft {
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub subject: String,
    pub body: String,
    pub is_html: bool,
    pub priority: Option<String>,
    pub reply_to: Option<String>,
    pub from: Option<String>,
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
    pub attachments: Vec<EmailAttachmentInput>,
}

impl From<&DraftRecord> for DigestableDraft {
    fn from(draft: &DraftRecord) -> Self {
        Self {
            to: draft.to.clone(),
            cc: draft.cc.clone(),
            bcc: draft.bcc.clone(),
            subject: draft.subject.clone(),
            body: draft.body.clone(),
            is_html: draft.is_html,
            priority: draft
                .priority
                .and_then(|p| serde_json::to_value(p).ok())
                .and_then(|p| p.as_str().map(str::to_owned)),
            reply_to: draft.reply_to.clone(),
            from: draft.from.clone(),
            in_reply_to: draft.in_reply_to.clone(),
            references: draft.references.clone().unwrap_or_default(),
            attachments: draft.attachments.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanItemForApproval {
    pub n: u64,
    pub action: String,
    pub subject: String,
    pub email_id: Option<String>,
    pub target: Option<String>,
}

/// Who a reply or a forward really goes to, found the way the tool finds them; `from` and `reply_to` are the original
/// message's.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SendTarget {
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub from: Option<Vec<String>>,
    pub reply_to: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuleOrigin {
    Proposal(String),
    ExistingRule(String),
}

#[derive(Debug, Clone)]
pub struct RuleLookup {
    pub effective: EffectiveRule,
    pub from: Option<RuleOrigin>,
}

#[derive(Debug, Clone)]
pub struct ApplyPlanRule {
    pub name: String,
    pub actions: Value,
    pub matches: u64,
}

#[derive(Debug, Clone)]
pub struct ApplyPlanPreview {
    pub rules: Vec<ApplyPlanRule>,
    pub total: u64,
    pub limit: u64,
}

#[derive(Debug, Clone, Default)]
pub struct MatchPreview {
    /// None when the local index has nothing for the folder.
    pub count: Option<u64>,
    pub subjects: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct UnsubscribeInfo {
    pub mailto: Option<String>,
    pub host: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct InviteInfo {
    pub organizer: Option<String>,
    pub summary: Option<String>,
}

/// What an import would store, card by card, from the contact service's own dry run.
#[derive(Debug, Clone)]
pub struct VcardImportPreview {
    pub cards: u64,
    /// A digest of the file's text (`content_digest`).
    pub digest: String,
    pub rows: Vec<ImportRow>,
    pub total: u64,
    pub outcome: ContactImportOutcome,
}

#[derive(Debug, Clone)]
pub enum VcardLookup {
    /// A mistake the caller can fix (a relative path, the wrong extension, a missing or too large file...).
    Refused(String),
    File(VcardImportPreview),
}

/// What the question is built from. Each lookup returns `None` when it cannot answer (an error counts as no answer);
/// each is given 5 seconds.
pub trait ApprovalLookups: Sync {
    fn account(&self, args: &Args) -> String;
    fn subject(&self, id: &str) -> impl Future<Output = Option<String>> + Send;
    fn target(&self, name: &str, args: &Args) -> impl Future<Output = Option<SendTarget>> + Send;
    /// What a set_contact call would store, from the contact service's own dry run.
    fn contact_preview(&self, args: &Args) -> impl Future<Output = Option<ContactPreview>> + Send;
    fn vcard(&self, path: &str, args: &Args) -> impl Future<Output = Option<VcardLookup>> + Send;
    fn draft(&self, id: &str) -> impl Future<Output = Option<DigestableDraft>> + Send;
    fn plan(
        &self,
        plan_id: &str,
        args: &Args,
    ) -> impl Future<Output = Option<Vec<PlanItemForApproval>>> + Send;
    /// The automatic reply as it would be after the call.
    fn autoresponder(&self, args: &Args) -> impl Future<Output = Option<AutoresponderRule>> + Send;
    /// The rule set_rule would store, and where it comes from.
    fn rule(&self, args: &Args) -> impl Future<Output = Option<RuleLookup>> + Send;
    /// What a real apply_rules would touch, counted per rule.
    fn apply_plan(&self, args: &Args) -> impl Future<Output = Option<ApplyPlanPreview>> + Send;
    /// Messages in the folder that match the call's filter, from the local index.
    fn matches(&self, name: &str, args: &Args)
    -> impl Future<Output = Option<MatchPreview>> + Send;
    fn unsubscribe(&self, email_id: &str) -> impl Future<Output = Option<UnsubscribeInfo>> + Send;
    fn invite(&self, email_id: &str) -> impl Future<Output = Option<InviteInfo>> + Send;
}

fn sha256(value: &str) -> String {
    hex::encode(Sha256::digest(value))
}

/// A digest of a file's text that the question counted (a vCard file to import).
pub fn content_digest(value: &str) -> String {
    sha256(value)
}

/// A digest of whom a send_to_contact_list call reaches: the question and the handler compute it the same way.
pub fn contact_list_digest(target: &SendTarget) -> String {
    sha256(&json!([target.to, target.cc, target.bcc]).to_string())
}

/// A digest of the content of a draft that is sent, scheduled or deleted: the question and the handler compute it the
/// same way.
pub fn draft_approval_digest(draft: &DigestableDraft) -> String {
    let attachments: Vec<Value> = draft
        .attachments
        .iter()
        .map(|file| {
            json!([
                file.filename,
                file.content_type,
                file.cid,
                file.content_disposition,
                sha256(&file.content)
            ])
        })
        .collect();
    sha256(
        &json!([
            draft.to,
            draft.cc,
            draft.bcc,
            draft.subject,
            draft.body,
            draft.is_html,
            draft.priority,
            draft.reply_to,
            draft.from,
            draft.in_reply_to,
            draft.references,
            attachments
        ])
        .to_string(),
    )
}

/// A digest of the changes an approved plan applies (which message, which action, which target).
pub fn plan_approval_digest(items: &[PlanItemForApproval]) -> String {
    let items: Vec<Value> = items
        .iter()
        .map(|item| json!([item.n, item.email_id, item.action, item.target]))
        .collect();
    sha256(&Value::Array(items).to_string())
}

// `localeCompare` order, approximated case-insensitively first: the digest is only ever compared within one process.
fn stable(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_by(|a, b| a.to_lowercase().cmp(&b.to_lowercase()).then(a.cmp(b)));
            Value::Object(
                keys.into_iter()
                    .map(|key| (key.clone(), stable(&map[key])))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(items.iter().map(stable).collect()),
        other => other.clone(),
    }
}

fn to_value<T: Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

/// A digest of an automatic reply as it is stored (not when it was written or switched on).
pub fn autoresponder_approval_digest(rule: &AutoresponderRule) -> String {
    let mut value = to_value(rule);
    if let Some(map) = value.as_object_mut() {
        map.remove("updatedAt");
        map.remove("activatedAt");
    }
    sha256(&stable(&value).to_string())
}

/// A digest of the rule set_rule stores: its name, whether it is on, its conditions and its actions.
pub fn rule_approval_digest(rule: &EffectiveRule) -> String {
    sha256(&stable(&to_value(rule)).to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoundKind {
    Draft,
    Plan,
    Vcard,
    Autoresponder,
    Rule,
    Contact,
    ContactList,
}

impl BoundKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Plan => "plan",
            Self::Vcard => "vcard",
            Self::Autoresponder => "autoresponder",
            Self::Rule => "rule",
            Self::Contact => "contact",
            Self::ContactList => "contact list",
        }
    }
}

/// What the person was shown, for the handler to compare with what it is about to act on. `digest` is `None` when
/// the stored content could not be read for the question; nothing then matches it. `store` (vcard only) is a digest of
/// what the import would store, which the contact service recomputes inside its lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalBinding {
    pub kind: BoundKind,
    pub digest: Option<String>,
    pub store: Option<String>,
}

/// A call the person did not approve, or could not be asked about. The server maps it to InvalidRequest.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0} Do not retry unless the user asks for it.")]
pub struct ApprovalRefusal(pub String);

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ApprovalError {
    #[error(transparent)]
    Refused(#[from] ApprovalRefusal),
    #[error(transparent)]
    InvalidArgument(#[from] InvalidArgumentError),
}

const LOOKUP: Duration = Duration::from_secs(5);

async fn within<T>(work: impl Future<Output = Option<T>>) -> Option<T> {
    tokio::time::timeout(LOOKUP, work).await.ok().flatten()
}

const SHOWN_MESSAGES: usize = 3;
const MAX_MESSAGE_CHARS: usize = 1500;
// These carry a block (the reply text, a rule's conditions and actions) that the person needs to read in full.
const LONG_QUESTIONS: [&str; 4] = [
    "set_autoresponder",
    "set_rule",
    "apply_rules",
    "file_emails",
];
// file_emails: messages listed one by one (subject read from the mailbox) before the rest are only counted.
const SHOWN_FILINGS: usize = 15;
const MAX_LONG_MESSAGE_CHARS: usize = 2500;
// A contact question puts what the call does first and the people it started from last, so a cut only takes the tail.
const MAX_CONTACT_MESSAGE_CHARS: usize = 7000;
const MAX_IMPORT_MESSAGE_CHARS: usize = 5000;

fn when_text(when: Option<&Value>) -> String {
    let Some(when) = is_record(when) else {
        return "no condition".into();
    };
    let mut parts = Vec::new();
    let from = strings(when.get("from"));
    if !from.is_empty() {
        parts.push(format!("from {}", listed(&from, 3, 80)));
    }
    let subject = strings(when.get("subjectContains"));
    if !subject.is_empty() {
        parts.push(format!("subject contains {}", listed(&subject, 3, 80)));
    }
    let folder = when.get("folder").filter(|f| !f.is_null());
    parts.push(format!(
        "in {}",
        folder.map_or_else(|| quoted_text("INBOX", 60), |f| quoted(Some(f), 60))
    ));
    if let Some(days) = when.get("olderThanDays") {
        parts.push(format!("older than {} days", quoted(Some(days), 10)));
    }
    if let Some(attachment) = when.get("hasAttachment") {
        parts.push(
            if attachment == &Value::Bool(true) {
                "with an attachment"
            } else {
                "without an attachment"
            }
            .into(),
        );
    }
    if let Some(automated) = when.get("automated") {
        parts.push(
            if automated == &Value::Bool(true) {
                "list and automatic mail only"
            } else {
                "mail from people only"
            }
            .into(),
        );
    }
    if when.get("unread") == Some(&Value::Bool(true)) {
        parts.push("unread only".into());
    }
    parts.join("; ")
}

fn actions_text(actions: Option<&Value>) -> String {
    let Some(actions) = is_record(actions) else {
        return "nothing".into();
    };
    let mut parts = Vec::new();
    let forward = strings(actions.get("forwardTo"));
    if !forward.is_empty() {
        parts.push(format!("forward to {}", listed(&forward, 3, 80)));
    }
    if let Some(label) = actions.get("label") {
        parts.push(format!("label {}", quoted(Some(label), 40)));
    }
    let on = |key: &str| actions.get(key) == Some(&Value::Bool(true));
    if on("markRead") {
        parts.push("mark read".into());
    }
    if let Some(target) = actions.get("moveTo") {
        parts.push(format!("move to {}", quoted(Some(target), 60)));
    }
    if on("archive") {
        parts.push("archive".into());
    }
    if on("trash") {
        parts.push("move to Trash".into());
    }
    if on("delete") {
        parts.push("delete for good".into());
    }
    if parts.is_empty() {
        "nothing".into()
    } else {
        parts.join("; ")
    }
}

fn truthy_text(value: Option<&Value>) -> bool {
    match value {
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Null) | None => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => true,
    }
}

fn non_empty_list(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_array)
        .is_some_and(|list| !list.is_empty())
}

/// Whether the automatic reply would also go to someone who is not in the user's contacts (never written to).
fn answers_strangers(rule: &Value) -> &'static str {
    if rule.get("enabled") != Some(&Value::Bool(true)) {
        return "no (switched off)";
    }
    let rules = rule
        .get("rules")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let action = |candidate: &Value| {
        candidate
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    };
    if !truthy_text(rule.get("body"))
        && !rule.get("bodies").is_some_and(|b| !b.is_null())
        && !rules
            .iter()
            .any(|c| action(c) != "skip" && truthy_text(c.get("body")))
    {
        return "no (there is no reply text)";
    }
    let mut conditional = false;
    for candidate in &rules {
        if candidate.get("known").and_then(Value::as_str) == Some("yes") {
            continue;
        }
        if !non_empty_list(candidate.get("from"))
            && !non_empty_list(candidate.get("subjectContains"))
        {
            return if action(candidate) != "skip" {
                "yes"
            } else if conditional {
                "only mail matching a rule"
            } else {
                "no"
            };
        }
        if action(candidate) != "skip" {
            conditional = true;
        }
    }
    "yes"
}

fn match_text(matched: Option<&Value>) -> Result<String, InvalidArgumentError> {
    let Some(matched) = is_record(matched) else {
        return Ok("none".into());
    };
    let mut parts = Vec::new();
    for (key, label, width) in [
        ("from", "from", 60),
        ("subject", "subject contains", 60),
        ("text", "text contains", 60),
        ("since", "since", 40),
        ("before", "before", 40),
    ] {
        if let Some(value) = matched.get(key) {
            parts.push(format!("{label} {}", quoted(Some(value), width)));
        }
    }
    if matched.contains_key("isRead") {
        parts.push(
            if normalize_boolean(matched.get("isRead"), false)? {
                "read"
            } else {
                "unread"
            }
            .into(),
        );
    }
    if matched.contains_key("isStarred") {
        parts.push(
            if normalize_boolean(matched.get("isStarred"), false)? {
                "starred"
            } else {
                "not starred"
            }
            .into(),
        );
    }
    if let Some(size) = matched.get("sizeLarger") {
        parts.push(format!("larger than {} bytes", quoted(Some(size), 12)));
    }
    if let Some(size) = matched.get("sizeSmaller") {
        parts.push(format!("smaller than {} bytes", quoted(Some(size), 12)));
    }
    Ok(if parts.is_empty() {
        "none (every message in the folder)".into()
    } else {
        parts.join("; ")
    })
}

struct Question {
    message: String,
    bound: Option<ApprovalBinding>,
    refused: Option<String>,
}

struct Lines(Vec<String>);

impl Lines {
    fn add(&mut self, label: &str, text: impl Into<Option<String>>) {
        if let Some(text) = text.into().filter(|t| !t.is_empty()) {
            self.0.push(format!("{label}: {text}"));
        }
    }

    fn recipients(&mut self, label: &str, values: &[String]) {
        if !values.is_empty() {
            self.add(label, listed(values, 5, 80));
        }
    }

    fn len(&self) -> usize {
        utf16_len(&self.0.join("\n"))
    }
}

/// The text the person sees. Every dynamic piece is a quoted, cleaned, single-line value after a fixed label.
pub async fn build_approval_message(
    name: &str,
    args: &Args,
    lookups: &impl ApprovalLookups,
) -> Result<String, InvalidArgumentError> {
    Ok(build_approval(name, args, lookups).await?.message)
}

fn arg_str<'a>(args: &'a Args, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

fn send_as(args: &Args) -> Option<String> {
    arg_str(args, "from").map(|from| quoted_text(from, 80))
}

async fn add_message(
    lines: &mut Lines,
    lookups: &impl ApprovalLookups,
    label: &str,
    id: Option<&Value>,
) {
    let Some(id) = id.and_then(Value::as_str).filter(|id| !id.is_empty()) else {
        return;
    };
    let subject = within(lookups.subject(id)).await;
    let subject = subject.map_or_else(String::new, |s| {
        format!(" subject {}", quoted_text(&s, 120))
    });
    lines.add(label, format!("{}{subject}", quoted_text(id, 80)));
}

async fn add_messages(lines: &mut Lines, lookups: &impl ApprovalLookups, ids: &[String]) {
    lines.add("Messages", ids.len().to_string());
    for id in ids.iter().take(SHOWN_MESSAGES) {
        add_message(lines, lookups, "Message", Some(&Value::String(id.clone()))).await;
    }
}

// How many messages a filter or a folder covers, from the local index, which may lag behind the mailbox.
async fn add_counted(lines: &mut Lines, lookups: &impl ApprovalLookups, name: &str, args: &Args) {
    let found = within(lookups.matches(name, args)).await;
    lines.add(
        "Messages matched",
        match found.as_ref().and_then(|f| f.count) {
            None => "count unknown (the local index has nothing for this folder)".to_owned(),
            Some(count) => format!("{count} (local index, may be out of date)"),
        },
    );
    if let Some(found) = found.filter(|f| !f.subjects.is_empty()) {
        let subjects: Vec<String> = found.subjects.iter().map(|s| quoted_text(s, 60)).collect();
        lines.add("First subjects (untrusted mail text)", subjects.join(", "));
    }
}

#[allow(clippy::too_many_lines)]
async fn build_approval(
    name: &str,
    args: &Args,
    lookups: &impl ApprovalLookups,
) -> Result<Question, InvalidArgumentError> {
    let mut bound: Option<ApprovalBinding> = None;
    let mut refused: Option<String> = None;
    let mut lines = Lines(vec![
        format!("Approve {name}?"),
        format!("Account: {}", quoted_text(&lookups.account(args), 120)),
    ]);
    let list = |key: &str| strings(args.get(key));
    let permanent = || -> Result<&'static str, InvalidArgumentError> {
        Ok(if normalize_boolean(args.get("permanent"), false)? {
            "yes"
        } else {
            "no"
        })
    };

    match name {
        "send_email" => {
            lines.recipients("To", &list("to"));
            lines.recipients("Cc", &list("cc"));
            lines.recipients("Bcc", &list("bcc"));
            lines.add("Subject", quoted(args.get("subject"), 120));
            lines.add("Send as", send_as(args));
            if non_empty_list(args.get("attachments")) {
                let count = args
                    .get("attachments")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                lines.add("Attachments", count.to_string());
            }
        }
        "send_test_email" => {
            lines.recipients("To", &list("to"));
            lines.add("Send as", send_as(args));
            if let Some(text) = arg_str(args, "customMessage").filter(|t| !t.is_empty()) {
                lines.add("Message", quoted_text(text, 100));
            }
        }
        "reply_to_email" | "reply_all_email" => {
            add_message(&mut lines, lookups, "Replying to", args.get("emailId")).await;
            if let Some(target) = within(lookups.target(name, args)).await {
                lines.recipients("To", &target.to);
                lines.recipients("Cc", &target.cc);
                lines.recipients("Bcc", &target.bcc);
                // Where answers go can be somewhere else than where the mail came from.
                let from = target.from.clone().unwrap_or_default();
                if let Some(reply_to) = target.reply_to.as_ref().filter(|r| !r.is_empty())
                    && address_set(reply_to) != address_set(&from)
                {
                    lines.add(
                        "Reply-To differs from sender",
                        format!(
                            "Reply-To {}, sender {}",
                            listed(reply_to, 5, 80),
                            listed(&from, 5, 80)
                        ),
                    );
                }
            } else {
                lines.add("To", "unknown (the message could not be read)".to_owned());
                lines.recipients("Extra Cc", &list("cc"));
                lines.recipients("Extra Bcc", &list("bcc"));
            }
            lines.add("Send as", send_as(args));
        }
        "forward_email" => {
            add_message(&mut lines, lookups, "Forwarding", args.get("emailId")).await;
            let target = within(lookups.target(name, args)).await;
            match target {
                Some(target) => {
                    lines.recipients("To", &target.to);
                    lines.recipients("Cc", &target.cc);
                    lines.recipients("Bcc", &target.bcc);
                }
                None => {
                    lines.recipients("To", &list("to"));
                    lines.recipients("Cc", &list("cc"));
                    lines.recipients("Bcc", &list("bcc"));
                }
            }
            lines.add("Send as", send_as(args));
        }
        "send_draft" | "schedule_draft" | "delete_draft" => {
            let draft_id = arg_str(args, "draftId").unwrap_or("");
            let draft = if draft_id.is_empty() {
                None
            } else {
                within(lookups.draft(draft_id)).await
            };
            bound = Some(ApprovalBinding {
                kind: BoundKind::Draft,
                digest: draft.as_ref().map(draft_approval_digest),
                store: None,
            });
            lines.add("Draft", quoted_text(draft_id, 80));
            if let Some(draft) = &draft {
                lines.recipients("To", &draft.to);
                lines.recipients("Cc", &draft.cc);
                lines.recipients("Bcc", &draft.bcc);
                lines.add("Subject", quoted_text(&draft.subject, 120));
            }
            if name == "schedule_draft" {
                lines.add("Send at", quoted(args.get("sendAt"), 40));
            }
        }
        "respond_to_invite" => {
            add_message(&mut lines, lookups, "Invitation", args.get("emailId")).await;
            lines.add("Response", quoted(args.get("response"), 40));
            let invite = match arg_str(args, "emailId") {
                Some(id) => within(lookups.invite(id)).await,
                None => None,
            };
            match invite {
                Some(invite) => {
                    lines.add(
                        "Organiser (from the invitation, untrusted)",
                        invite
                            .organizer
                            .filter(|o| !o.is_empty())
                            .map_or_else(|| "unknown".to_owned(), |o| quoted_text(&o, 80)),
                    );
                    lines.add(
                        "Event (from the invitation, untrusted)",
                        invite
                            .summary
                            .filter(|s| !s.is_empty())
                            .map(|s| quoted_text(&s, 80)),
                    );
                }
                None => lines.add(
                    "Organiser",
                    "unknown (the invitation could not be read)".to_owned(),
                ),
            }
        }
        "unsubscribe_sender" => {
            add_message(&mut lines, lookups, "Message", args.get("emailId")).await;
            let info = match arg_str(args, "emailId") {
                Some(id) => within(lookups.unsubscribe(id)).await,
                None => None,
            };
            let text = match info {
                None => "unknown (the message could not be read)".to_owned(),
                Some(UnsubscribeInfo {
                    mailto: Some(mailto),
                    ..
                }) if !mailto.is_empty() => {
                    format!(
                        "mail to {} (from the message, untrusted)",
                        quoted_text(&mailto, 80)
                    )
                }
                Some(UnsubscribeInfo {
                    host: Some(host), ..
                }) if !host.is_empty() => format!(
                    "a link on {}, which this server does not open (from the message, untrusted)",
                    quoted_text(&host, 80)
                ),
                Some(_) => "nothing: the message has no List-Unsubscribe header".to_owned(),
            };
            lines.add("Unsubscribe by", text);
        }
        "trash_email" | "delete_email" => {
            add_message(&mut lines, lookups, "Message", args.get("emailId")).await;
        }
        "delete_thread" => {
            add_message(&mut lines, lookups, "Thread of", args.get("messageId")).await;
            lines.add("Permanently", permanent()?.to_owned());
        }
        "bulk_delete" | "batch_email_action" => {
            let ids = list("emailIds");
            if !ids.is_empty() {
                add_messages(&mut lines, lookups, &ids).await;
            } else if name == "bulk_delete" && is_record(args.get("match")).is_some() {
                lines.add("Folder", quoted(args.get("folder"), 80));
                lines.add("Filter", match_text(args.get("match"))?);
                add_counted(&mut lines, lookups, name, args).await;
            } else {
                lines.add("Messages", "chosen by a filter".to_owned());
            }
            if name == "batch_email_action" {
                lines.add("Action", quoted(args.get("action"), 40));
            } else {
                lines.add("Permanently", permanent()?.to_owned());
            }
        }
        "apply_thread_action" => {
            add_message(&mut lines, lookups, "Thread of", args.get("threadId")).await;
            lines.add("Action", quoted(args.get("action"), 40));
        }
        "empty_folder" => {
            lines.add("Empty folder", quoted(args.get("folder"), 80));
            add_counted(&mut lines, lookups, name, args).await;
        }
        "delete_folder" => {
            lines.add("Delete folder", quoted(args.get("path"), 80));
            add_counted(&mut lines, lookups, name, args).await;
        }
        "delete_label" => lines.add("Delete label", quoted(args.get("name"), 80)),
        "delete_template" => lines.add("Delete template", quoted(args.get("id"), 80)),
        "set_rule" => {
            let found = within(lookups.rule(args)).await;
            bound = Some(ApprovalBinding {
                kind: BoundKind::Rule,
                digest: found.as_ref().map(|f| rule_approval_digest(&f.effective)),
                store: None,
            });
            match found {
                None => {
                    let named = ["name", "id", "proposalId"]
                        .into_iter()
                        .find_map(|key| arg_str(args, key))
                        .map(|text| quoted_text(text, 80));
                    lines.add("Rule", named);
                    lines.add(
                        "Effect",
                        "may forward mail to another address (the stored rule or proposal could not be read)".to_owned(),
                    );
                }
                Some(found) => {
                    let effective = to_value(&found.effective);
                    lines.add(
                        "Rule",
                        effective
                            .get("name")
                            .and_then(Value::as_str)
                            .filter(|n| !n.is_empty())
                            .map_or_else(|| "unnamed".to_owned(), |n| quoted_text(n, 80)),
                    );
                    if let Some(origin) = &found.from {
                        let (kind, id) = match origin {
                            RuleOrigin::Proposal(id) => ("proposal", id),
                            RuleOrigin::ExistingRule(id) => ("existing rule", id),
                        };
                        lines.add("From", format!("{kind} {}", quoted_text(id, 80)));
                    }
                    lines.add("When", when_text(effective.get("when")));
                    lines.add("Actions", actions_text(effective.get("actions")));
                    if is_record(effective.get("actions"))
                        .is_some_and(|actions| !strings(actions.get("forwardTo")).is_empty())
                    {
                        lines.add(
                            "Forwarding",
                            format!(
                                "at most {FORWARD_DAILY_LIMIT} messages a day; it sends them by itself without asking each time, only mail that arrives after it is switched on"
                            ),
                        );
                    }
                    let enabled = truthy_text(effective.get("enabled"));
                    lines.add("Switched on", if enabled { "yes" } else { "no" }.to_owned());
                }
            }
        }
        "set_autoresponder" => {
            let rule = within(lookups.autoresponder(args)).await;
            bound = Some(ApprovalBinding {
                kind: BoundKind::Autoresponder,
                digest: rule.as_ref().map(autoresponder_approval_digest),
                store: None,
            });
            match rule {
                None => lines.add(
                    "Effect",
                    "changes the automatic reply, which can send mail by itself (the result could not be worked out)".to_owned(),
                ),
                Some(rule) => autoresponder_lines(&mut lines, &to_value(&rule)),
            }
        }
        "apply_rules" => {
            lines.add(
                "Rule",
                arg_str(args, "ruleId")
                    .map_or_else(|| "all enabled rules".to_owned(), |id| quoted_text(id, 80)),
            );
            match within(lookups.apply_plan(args)).await {
                None => lines.add(
                    "Effect",
                    "applies them to the mailbox now (the matches could not be counted)".to_owned(),
                ),
                Some(plan) => {
                    lines.add("Messages matched", plan.total.to_string());
                    if plan.total > plan.limit {
                        lines.add("This run covers", format!("the first {}", plan.limit));
                    }
                    for (index, rule) in plan.rules.iter().take(5).enumerate() {
                        lines.add(
                            &format!("Rule {}", index + 1),
                            format!(
                                "{} matches {} messages: {}",
                                quoted_text(&rule.name, 40),
                                rule.matches,
                                actions_text(Some(&rule.actions))
                            ),
                        );
                    }
                }
            }
        }
        "set_contact" => {
            let (b, r) = set_contact_lines(&mut lines, args, lookups).await?;
            bound = b;
            refused = r;
        }
        "import_contacts" => {
            let path = arg_str(args, "path").unwrap_or("");
            let looked = if path.is_empty() {
                None
            } else {
                within(lookups.vcard(path, args)).await
            };
            let (fixable, file) = match looked {
                Some(VcardLookup::Refused(reason)) => (Some(reason), None),
                Some(VcardLookup::File(file)) => (None, Some(file)),
                None => (None, None),
            };
            bound = Some(ApprovalBinding {
                kind: BoundKind::Vcard,
                digest: file.as_ref().map(|f| f.digest.clone()),
                store: file.as_ref().map(|f| {
                    import_preview_digest(&ImportPreview {
                        outcome: f.outcome.clone(),
                        rows: f.rows.clone(),
                    })
                }),
            });
            let base = path.rsplit(['/', '\\']).next().unwrap_or("");
            lines.add("File", quoted_text(base, 80));
            lines.add(
                "Cards",
                file.as_ref().map_or_else(
                    || "unknown (the file could not be read)".to_owned(),
                    |f| f.cards.to_string(),
                ),
            );
            match file {
                None => {
                    refused = Some(fixable.unwrap_or_else(|| {
                        "the file could not be read in time, or what it would add to the contacts could not be worked out, so there is nothing to show you and nothing was imported.".to_owned()
                    }));
                }
                Some(file) => {
                    lines.add(
                        "Effect",
                        format!(
                            "adds {} people, adds to {} existing ones, leaves {} cards as they are",
                            file.outcome.added, file.outcome.updated, file.outcome.unchanged
                        ),
                    );
                    let rows: Vec<String> = file
                        .rows
                        .iter()
                        .enumerate()
                        .map(|(index, row)| {
                            format!("Person {}: {}", index + 1, import_row_text(row))
                        })
                        .collect();
                    let mut room = MAX_IMPORT_MESSAGE_CHARS as i64 - lines.len() as i64 - 120;
                    let mut shown = 0;
                    for row in &rows {
                        let need = utf16_len(row) as i64 + 1;
                        if room < need {
                            break;
                        }
                        room -= need;
                        shown += 1;
                    }
                    if file.total > shown as u64 {
                        lines.add(
                            "More",
                            format!(
                                "and {} more cards after the first {shown}",
                                file.total - shown as u64
                            ),
                        );
                    }
                    lines.0.extend(rows.into_iter().take(shown));
                }
            }
        }
        "create_contact_list" | "update_contact_list" | "delete_contact_list" => {
            let key = if name == "create_contact_list" {
                "name"
            } else {
                "list"
            };
            lines.add("List", quoted(args.get(key), 100));
            if name == "update_contact_list" {
                lines.add("New name", args.get("name").map(|v| quoted(Some(v), 100)));
            }
            lines.recipients("Members", &list("members"));
            lines.recipients("Add members", &list("addMembers"));
            lines.recipients("Remove members", &list("removeMembers"));
            if name == "delete_contact_list" {
                lines.add("Effect", "deletes the list (the contacts stay)".to_owned());
            }
        }
        "send_to_contact_list" => {
            let target = within(lookups.target(name, args)).await;
            bound = Some(ApprovalBinding {
                kind: BoundKind::ContactList,
                digest: target.as_ref().map(contact_list_digest),
                store: None,
            });
            lines.add("Contact list", quoted(args.get("list"), 100));
            lines.add(
                "Mode",
                if arg_str(args, "mode") == Some("individual") {
                    "one message per member"
                } else {
                    "one message, members in Bcc"
                }
                .to_owned(),
            );
            match target {
                // Every recipient, not the first few: a list is capped at 100 members, which fits the question.
                Some(target) => {
                    lines.add(
                        "Recipients",
                        (target.to.len() + target.cc.len() + target.bcc.len()).to_string(),
                    );
                    lines.add("To", listed(&target.to, usize::MAX, 80));
                    lines.add("Bcc", listed(&target.bcc, usize::MAX, 80));
                }
                None => {
                    refused = Some(
                        "the contact list could not be read, or has no member with an address, so there is nothing to show you and nothing was sent.".to_owned(),
                    );
                }
            }
            lines.add("Subject", quoted(args.get("subject"), 120));
            if non_empty_list(args.get("attachments")) {
                let count = args
                    .get("attachments")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                lines.add("Attachments", count.to_string());
            }
        }
        "approve_plan" => {
            let plan_id = arg_str(args, "planId").unwrap_or("");
            lines.add("Plan", quoted_text(plan_id, 80));
            let items = if plan_id.is_empty() {
                None
            } else {
                within(lookups.plan(plan_id, args)).await
            };
            bound = Some(ApprovalBinding {
                kind: BoundKind::Plan,
                digest: items.as_deref().map(plan_approval_digest),
                store: None,
            });
            if let Some(items) = items {
                lines.add("Changes", items.len().to_string());
                for item in items.iter().take(SHOWN_MESSAGES) {
                    lines.add(
                        "Change",
                        format!(
                            "{} {}",
                            quoted_text(&item.action, 40),
                            quoted_text(&item.subject, 120)
                        ),
                    );
                }
            }
        }
        "file_emails" => {
            lines.add(
                "Criteria (from the assistant)",
                quoted(args.get("criteria"), 200),
            );
            let decisions: Vec<&Map<String, Value>> = args
                .get("decisions")
                .and_then(Value::as_array)
                .map(|list| list.iter().filter_map(Value::as_object).collect())
                .unwrap_or_default();
            lines.add("Messages", decisions.len().to_string());
            let changes = |decision: &Map<String, Value>| -> Vec<String> {
                let mut out: Vec<String> = Vec::new();
                for label in strings(decision.get("addLabels")) {
                    out.push(format!("add label {}", quoted_text(&label, 60)));
                }
                for label in strings(decision.get("removeLabels")) {
                    out.push(format!("remove label {}", quoted_text(&label, 60)));
                }
                if let Some(folder) = decision
                    .get("moveTo")
                    .and_then(Value::as_str)
                    .filter(|f| !f.trim().is_empty())
                {
                    out.push(format!("move to {}", quoted_text(folder, 60)));
                }
                out
            };
            // Every change, counted, first: the whole effect is shown even when the list below is cut.
            let mut totals: Vec<(String, usize)> = Vec::new();
            for decision in &decisions {
                for change in changes(decision) {
                    match totals.iter_mut().find(|(seen, _)| *seen == change) {
                        Some((_, count)) => *count += 1,
                        None => totals.push((change, 1)),
                    }
                }
            }
            for (change, count) in &totals {
                lines.add("Change", format!("{change}: {count} message(s)"));
            }
            for decision in decisions.iter().take(SHOWN_FILINGS) {
                let id = decision
                    .get("emailId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let subject = if id.is_empty() {
                    None
                } else {
                    within(lookups.subject(id)).await
                };
                let subject = subject
                    .map_or_else(String::new, |s| format!(" subject {}", quoted_text(&s, 80)));
                lines.add(
                    "Message",
                    format!(
                        "{}{subject}: {}",
                        quoted_text(id, 60),
                        changes(decision).join(", ")
                    ),
                );
            }
            if decisions.len() > SHOWN_FILINGS {
                lines.add(
                    "More",
                    format!(
                        "and {} more messages, counted above",
                        decisions.len() - SHOWN_FILINGS
                    ),
                );
            }
        }
        _ => {
            // update_message_flags, bulk_update_flags, flag_thread: only reached when \Deleted is added.
            lines.add("Flags to add", listed(&list("flagsToAdd"), 5, 80));
            if args.get("emailId").is_some_and(Value::is_string) {
                add_message(&mut lines, lookups, "Message", args.get("emailId")).await;
            } else if args.get("messageId").is_some_and(Value::is_string) {
                add_message(&mut lines, lookups, "Thread of", args.get("messageId")).await;
            } else {
                let ids = list("emailIds");
                if !ids.is_empty() {
                    add_messages(&mut lines, lookups, &ids).await;
                }
            }
        }
    }
    let text = lines.0.join("\n");
    let cap = match name {
        "import_contacts" => MAX_IMPORT_MESSAGE_CHARS,
        "set_contact" | "send_to_contact_list" => MAX_CONTACT_MESSAGE_CHARS,
        _ if LONG_QUESTIONS.contains(&name) => MAX_LONG_MESSAGE_CHARS,
        _ => MAX_MESSAGE_CHARS,
    };
    let message = if utf16_len(&text) > cap {
        format!("{}…", utf16_prefix(&text, cap - 1))
    } else {
        text
    };
    Ok(Question {
        message,
        bound,
        refused,
    })
}

fn autoresponder_lines(lines: &mut Lines, rule: &Value) {
    let text = |key: &str| {
        rule.get(key)
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
    };
    lines.add(
        "Automatic reply",
        if rule.get("enabled") == Some(&Value::Bool(true)) {
            "on"
        } else {
            "off"
        }
        .to_owned(),
    );
    lines.add("Mode", text("mode").unwrap_or("send").to_owned());
    lines.add(
        "Answers people outside your contacts",
        answers_strangers(rule).to_owned(),
    );
    lines.add("Reply subject", quoted(rule.get("subject"), 120));
    lines.add(
        "Reply text",
        text("body").map_or_else(|| "none".to_owned(), |body| quoted_text(body, 300)),
    );
    if let Some(bodies) = rule.get("bodies").and_then(Value::as_object) {
        for (language, body) in bodies.iter().take(5) {
            lines.add(
                &format!("Text in {}", clean_for_prompt(language, 10)),
                quoted(Some(body), 100),
            );
        }
    }
    let (starts, ends) = (text("startsAt"), text("endsAt"));
    if starts.is_some() || ends.is_some() {
        let zone = text("timezone")
            .map_or_else(String::new, |zone| format!(" ({})", quoted_text(zone, 40)));
        lines.add(
            "Window",
            format!(
                "from {} to {}{zone}",
                starts.map_or_else(|| "now".to_owned(), |s| quoted_text(s, 40)),
                ends.map_or_else(|| "no end".to_owned(), |e| quoted_text(e, 40)),
            ),
        );
    }
    if let Some(hours) = rule.get("outsideHours").filter(|h| !h.is_null()) {
        lines.add(
            "Only outside hours",
            format!(
                "days {}, {} to {}",
                strings(hours.get("days")).join(","),
                quoted(hours.get("from"), 10),
                quoted(hours.get("to"), 10)
            ),
        );
    }
    let daily = rule
        .get("dailyLimit")
        .filter(|d| !d.is_null())
        .map_or_else(|| "50".to_owned(), |d| value_text(Some(d)));
    lines.add(
        "Limits",
        format!(
            "each sender at most once in {} days; at most {daily} a day",
            value_text(rule.get("replyEveryDays"))
        ),
    );
    if let Some(note) = text("outgoingNote") {
        lines.add("Note added to every mail sent", quoted_text(note, 100));
    }
    let rules = rule
        .get("rules")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !rules.is_empty() {
        lines.add("Rules", rules.len().to_string());
    }
    for (index, candidate) in rules.iter().take(5).enumerate() {
        let mut parts = vec![value_text(candidate.get("action"))];
        let from = strings(candidate.get("from"));
        if !from.is_empty() {
            parts.push(format!("from {}", listed(&from, 3, 80)));
        }
        let subject = strings(candidate.get("subjectContains"));
        if !subject.is_empty() {
            parts.push(format!("subject contains {}", listed(&subject, 3, 80)));
        }
        if let Some(known) = candidate
            .get("known")
            .and_then(Value::as_str)
            .filter(|k| !k.is_empty())
        {
            parts.push(
                if known == "yes" {
                    "people you have written to"
                } else {
                    "people you have not written to"
                }
                .into(),
            );
        }
        lines.add(
            &format!("Rule {}", index + 1),
            format!("{} {}", quoted(candidate.get("name"), 40), parts.join(", ")),
        );
    }
}

#[allow(clippy::too_many_lines)]
async fn set_contact_lines(
    lines: &mut Lines,
    args: &Args,
    lookups: &impl ApprovalLookups,
) -> Result<(Option<ApprovalBinding>, Option<String>), InvalidArgumentError> {
    let mut refused = None;
    lines.add("Address", quoted(args.get("address"), ADDRESS_WIDTH));
    for (label, key) in [("Add tags", "addTags"), ("Remove tags", "removeTags")] {
        let tags = strings(args.get(key));
        if !tags.is_empty() {
            lines.add(label, listed(&tags, 5, 80));
        }
    }
    let merge_with = arg_str(args, "mergeWith").filter(|m| !m.trim().is_empty());
    if let Some(merge) = merge_with {
        lines.add("Merge with", quoted_text(merge, ADDRESS_WIDTH));
    }
    // Everything below is what the contact store itself says it would store: the same code as the call, run on a copy.
    let preview = within(lookups.contact_preview(args)).await;
    let bound = Some(ApprovalBinding {
        kind: BoundKind::Contact,
        digest: preview
            .as_ref()
            .filter(|p| p.refused.is_none())
            .map(contact_preview_digest),
        store: None,
    });
    let unmerge = normalize_boolean(args.get("unmerge"), false)?;
    // The notes come after the effect lines and before the people the call started from; they get what is left of the cap.
    let mut notes_added = false;
    let mut add_notes = |lines: &mut Lines| {
        if notes_added || !args.contains_key("notes") {
            return;
        }
        notes_added = true;
        let notes = match args.get("notes") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) if text.is_empty() => None,
            other => Some(value_text(other)),
        };
        let Some(notes) = notes else {
            lines.add("Notes", "cleared".to_owned());
            return;
        };
        // What would be stored, as stored; N of M counts that text, so N < M means cut.
        let stored: Vec<char> = clean_contact_text(&notes, CONTACT_NOTES_MAX, true)
            .chars()
            .map(|c| {
                if c == '\u{2028}' || c == '\u{2029}' {
                    ' '
                } else {
                    c
                }
            })
            .collect();
        let room = MAX_CONTACT_MESSAGE_CHARS as i64
            - lines.len() as i64
            - "\nNotes: ".len() as i64
            - NOTES_REMARK_ROOM as i64;
        let mut shown: Vec<char> = stored.iter().take(NOTES_SHOWN).copied().collect();
        let json_len =
            |chars: &[char]| utf16_len(&Value::String(chars.iter().collect()).to_string()) as i64;
        while !shown.is_empty() && json_len(&shown) > room {
            shown.truncate(shown.len() * 9 / 10);
        }
        let typed = clean_contact_text(&notes, 1_000_000, true).chars().count();
        let mut remarks = Vec::new();
        if shown.len() < stored.len() {
            remarks.push(format!(
                "shown cut at {} of {} characters; the whole text is stored",
                shown.len(),
                stored.len()
            ));
        }
        if typed > stored.len() {
            remarks.push(format!(
                "what was typed is {typed} characters and only the first {} are stored",
                stored.len()
            ));
        }
        let remarks = if remarks.is_empty() {
            String::new()
        } else {
            format!(" ({})", remarks.join("; "))
        };
        lines.add(
            "Notes",
            format!("{}{remarks}", Value::String(shown.into_iter().collect())),
        );
    };
    match &preview {
        None => {
            // Not asked: a yes to something that cannot be shown could never be bound to what is stored.
            refused = Some("what this call would store could not be worked out (the contact store could not be read, or it is locked by another process), so there is nothing to show you and nothing was changed.".to_owned());
            lines.add(
                "Effect",
                "unknown (the contact store could not be read)".to_owned(),
            );
            if let Some(name) = args.get("displayName") {
                lines.add(
                    "Display name given",
                    if name.is_null() {
                        "null (clear it)".to_owned()
                    } else {
                        quoted(Some(name), CONTACT_NAME_MAX)
                    },
                );
            }
            if let Some(aliases) = args.get("aliases").and_then(Value::as_array) {
                lines.add(
                    "Aliases given",
                    if aliases.is_empty() {
                        "[] (clear them)".to_owned()
                    } else {
                        listed(&strings(args.get("aliases")), aliases.len(), 80)
                    },
                );
            }
            if unmerge {
                lines.add("Unmerge", "yes".to_owned());
            }
        }
        Some(preview) if preview.refused.is_some() => {
            let reason = preview.refused.clone().unwrap_or_default();
            lines.add("This call will be refused", quoted_text(&reason, 400));
            refused = Some(reason);
        }
        Some(preview) => {
            let holder = if unmerge {
                preview.after.split_from.as_ref()
            } else {
                preview.after.contact.as_ref()
            };
            let holder_name = holder.and_then(|h| h.name.clone()).unwrap_or_default();
            if let Some(name) = args.get("displayName") {
                let typed = name.as_str().unwrap_or("");
                let shown = if holder_name.is_empty() {
                    "cleared".to_owned()
                } else {
                    stored_name(holder)
                };
                lines.add(
                    "Display name",
                    format!("{shown}{}", if typed == holder_name { "" } else { CHANGED }),
                );
            }
            if let Some(aliases) = args.get("aliases").and_then(Value::as_array) {
                let stored = holder.map(|h| h.aliases.clone()).unwrap_or_default();
                let typed: Vec<String> = aliases.iter().map(|a| value_text(Some(a))).collect();
                let shown = if stored.is_empty() {
                    "cleared".to_owned()
                } else {
                    listed(&stored, MAX_SHOWN_ALIASES, 80)
                };
                lines.add(
                    "Aliases",
                    format!("{shown}{}", if typed == stored { "" } else { CHANGED }),
                );
            }
            // The effect first (it must never be what a length cut takes away), the people it started from last.
            if merge_with.is_some() {
                lines.add(
                    "Primary address after the merge",
                    holder
                        .and_then(|h| h.addresses.first())
                        .map_or_else(|| "none".to_owned(), |a| quoted_text(a, ADDRESS_WIDTH)),
                );
                lines.add("Name after the merge", stored_name(holder));
            }
            if unmerge {
                lines.add("Unmerge", "yes".to_owned());
                let target = preview
                    .target
                    .clone()
                    .unwrap_or_else(|| value_text(args.get("address")));
                lines.add("Split out", quoted_text(&target, ADDRESS_WIDTH));
                lines.add(
                    "Stays behind",
                    person_text(
                        preview.after.split_from.as_ref(),
                        "no one: nothing is left to store for the remaining address",
                        false,
                    ),
                );
            } else {
                lines.add(
                    "After the call",
                    person_text(
                        preview.after.contact.as_ref(),
                        "nothing is stored for this address any more",
                        false,
                    ),
                );
            }
            if let Some(org) = preview
                .dropped_organisation
                .as_deref()
                .filter(|o| !o.is_empty())
            {
                lines.add(
                    "Organisation not kept",
                    format!(
                        "{} (the merged person's; the first person's stays, and set_contact cannot set an organisation)",
                        quoted_text(org, ORG_WIDTH)
                    ),
                );
            }
            // Room for the notes is kept only when the call has notes to show.
            let notes_room = if arg_str(args, "notes").is_some_and(|n| !n.is_empty()) {
                NOTES_SHOWN * 2 + NOTES_REMARK_ROOM
            } else {
                0
            };
            if lines.len() > MAX_CONTACT_MESSAGE_CHARS - notes_room {
                refused = Some("what this call would store is too long to show you in full, so there is nothing safe to ask about and nothing was changed.".to_owned());
            }
            add_notes(lines);
            if merge_with.is_some() {
                lines.add(
                    "Person of address",
                    person_text(preview.before.address.as_ref(), "nothing stored yet", false),
                );
                lines.add(
                    "Person of mergeWith",
                    person_text(
                        preview.before.merge_with.as_ref(),
                        "nothing stored yet",
                        false,
                    ),
                );
            }
        }
    }
    add_notes(lines);
    Ok((bound, refused))
}

/// Whether the client said it can elicit, from its `elicitation` capability (absent: no). An empty capability object
/// means form support (the spec's backwards-compatible default).
pub fn client_can_elicit(elicitation: Option<&Value>) -> bool {
    match elicitation {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Object(capability)) => {
            capability.contains_key("form") || !capability.contains_key("url")
        }
        Some(_) => true,
    }
}

/// The person's answer to an elicitation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElicitAction {
    Accept,
    Decline,
    Cancel,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ElicitError {
    /// The client did not answer in time (RequestTimeout).
    Timeout,
    Failed(String),
}

/// The MCP server's side of elicitation, implemented by the tool layer.
pub trait ElicitingServer: Sync {
    fn can_elicit(&self) -> bool;
    /// Asks the person `message` with an empty form schema.
    fn elicit(
        &self,
        message: &str,
        timeout: Duration,
    ) -> impl Future<Output = Result<ElicitAction, ElicitError>> + Send;
}

/// Called by a handler that acts on stored content with the content's digest as it reads it now. When the person was
/// asked about this call, it must be what they were shown; a call that was not asked about carries nothing and passes.
pub fn assert_approved_content_unchanged(
    binding: Option<&ApprovalBinding>,
    kind: BoundKind,
    current: &str,
    name: &str,
) -> Result<(), ApprovalRefusal> {
    match binding {
        Some(bound) if bound.kind == kind && bound.digest.as_deref() != Some(current) => {
            Err(ApprovalRefusal(format!(
                "Not approved: the {} changed after you were asked (or could not be shown to you), so {name} did not run. Nothing was done. Look at it again and ask the user again.",
                kind.as_str()
            )))
        }
        _ => Ok(()),
    }
}

/// The digest of what the contact store would do, as the person was shown it: `None` when the call was not asked about
/// (nothing to check), `Some(None)` when it could not be shown (the call is then refused). `kind` is Contact for
/// set_contact and Vcard for import_contacts.
pub fn approved_store_digest(
    binding: Option<&ApprovalBinding>,
    kind: BoundKind,
) -> Option<Option<String>> {
    let bound = binding.filter(|bound| bound.kind == kind)?;
    Some(if kind == BoundKind::Contact {
        bound.digest.clone()
    } else {
        bound.store.clone()
    })
}

/// The refusal for a contact call whose store changed after the person was asked.
pub fn stale_contact_refusal(name: &str) -> ApprovalRefusal {
    ApprovalRefusal(format!(
        "Not approved: the contacts changed after you were asked (or what {name} would do could not be shown to you), so {name} did not run. Nothing was done. Look at it again and ask the user again."
    ))
}

/// The hook in front of every tool call. `Off` does nothing at all. In `Elicit` and `Require` the model's own
/// `confirmed` is dropped, and for a call that needs approval the person is asked; their yes sets `confirmed` for the
/// gate behind this one and returns what they were shown. `Elicit` on a client without elicitation changes nothing;
/// `Require` refuses such a call.
pub async fn apply_approval_policy(
    mode: ApprovalMode,
    server: &impl ElicitingServer,
    name: &str,
    args: &mut Args,
    declared: &HashSet<String>,
    lookups: &impl ApprovalLookups,
    timeout_seconds: Option<u32>,
) -> Result<Option<ApprovalBinding>, ApprovalError> {
    if mode == ApprovalMode::Off {
        return Ok(None);
    }
    let capable = server.can_elicit();
    if mode == ApprovalMode::Elicit && !capable {
        return Ok(None);
    }
    args.remove("confirmed");
    if !needs_approval(name, args, declared)? {
        return Ok(None);
    }
    if !capable {
        return Err(ApprovalRefusal(format!(
            "{name} needs the user's approval and PROTONMAIL_APPROVAL=require, but this client does not support MCP elicitation, so the user cannot be asked. Use a client that supports it, or set PROTONMAIL_APPROVAL=elicit (or off) to go back to confirmed: true."
        ))
        .into());
    }
    let seconds = timeout_seconds.unwrap_or(DEFAULT_APPROVAL_TIMEOUT_SECONDS);
    let Question {
        message,
        bound,
        refused,
    } = build_approval(name, args, lookups).await?;
    // A call that would be refused anyway is not put to the person: a yes would change nothing.
    if let Some(refused) = refused {
        return Err(ApprovalRefusal(format!(
            "{name} would be refused, so the user was not asked: {}",
            clean_for_prompt(&refused, 400)
        ))
        .into());
    }
    let answer = server
        .elicit(&message, Duration::from_secs(u64::from(seconds)))
        .await
        .map_err(|error| match error {
            ElicitError::Timeout => ApprovalRefusal(format!(
                "Not approved: the user did not answer within {seconds} s, so {name} was not run."
            )),
            ElicitError::Failed(reason) => ApprovalRefusal(format!(
                "Not approved: the user could not be asked ({}), so {name} was not run.",
                clean_for_prompt(&reason, 200)
            )),
        })?;
    match answer {
        ElicitAction::Accept => {
            args.insert("confirmed".into(), Value::Bool(true));
            Ok(bound)
        }
        ElicitAction::Decline => {
            Err(ApprovalRefusal(format!("Not approved: the user declined {name}.")).into())
        }
        ElicitAction::Cancel => Err(ApprovalRefusal(format!(
            "Not approved: the user dismissed the approval question for {name}."
        ))
        .into()),
    }
}
