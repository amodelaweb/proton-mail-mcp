//! Listing, searching, reading, changing and syncing messages.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use pmb_core::dates::{add_days, is_in_range, local_day, parse_date_range};
use pmb_core::helpers::{
    AttachmentClassInput, DEFAULT_INDEX_BODY_CHARS, ParsedEmailId, classify_attachment,
    create_email_id, dedupe_emails, extract_attachments, is_self_address, is_text_like_mime_type,
    label_matches_folder, matches_local_search_filters, matches_non_ascii_criteria, parse_email_id,
    parse_message_ids, preview_text, redact_inline_data, sort_emails_by_newest,
    split_non_ascii_criteria, strip_html_to_text, summarize_calendar_text, trim_slashes,
};
use pmb_core::logger::logger;
use pmb_core::types::{
    BulkOperationEntry, BulkOperationResult, EmailAddress, EmailAttachmentSummary, EmailDetail,
    EmailSummary, FlagSweep, FolderInfo, GetEmailsInput, HtmlBody, MailboxSyncCheckpoint,
    SearchEmailsInput, SenderDirection, SenderFrequency, SortOrder, SyncStrategy,
};
use serde::Serialize;
use serde_json::{Value, json};

use super::conn::FetchedMessage;
use super::parse::ParsedMail;
use super::pure::*;
use super::{Mailbox, SimpleImapService, clamp, now_iso, now_ms};
use crate::error::{MailError, Result};
use crate::imap_errors::{is_likely_authentication_error, is_likely_connection_error};

pub(crate) const FETCH_SUMMARY: &str =
    "(UID FLAGS ENVELOPE INTERNALDATE RFC822.SIZE BODYSTRUCTURE)";
pub(crate) const FETCH_DETAIL: &str =
    "(UID FLAGS ENVELOPE INTERNALDATE RFC822.SIZE BODYSTRUCTURE BODY.PEEK[])";
const FETCH_INDEX: &str = FETCH_SUMMARY;
// The automated-mail signals and Delivered-To ride along in the same FETCH as the source: no extra round trip.
/// A view's window: the UID and Message-ID (in the envelope) of each message, no body.
const FETCH_VIEW: &str = "(UID FLAGS ENVELOPE)";
const FETCH_INDEX_DETAIL: &str = "(UID FLAGS ENVELOPE INTERNALDATE RFC822.SIZE BODYSTRUCTURE BODY.PEEK[HEADER.FIELDS (List-Unsubscribe List-Id Precedence Auto-Submitted X-Auto-Response-Suppress Delivered-To)] BODY.PEEK[])";
const FETCH_DATES: &str = "(UID INTERNALDATE)";

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EmailPage {
    pub folder: String,
    pub total: u64,
    pub limit: u64,
    pub offset: u64,
    pub emails: Vec<EmailSummary>,
}

/// One message's source for `fetch_sources`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchedSource {
    pub uid: u32,
    pub source: Vec<u8>,
    /// Over `max_bytes`: `source` is the header block only.
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchResult {
    pub folders: Vec<String>,
    pub limit: u64,
    pub total: u64,
    pub total_matched: u64,
    pub has_more: bool,
    pub emails: Vec<EmailSummary>,
    /// The budget ran out before every folder was searched: the result covers the others only.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub incomplete: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub folders_not_searched: Option<u64>,
    /// `folders` is every real folder (no folder, label or role was asked for).
    #[serde(skip)]
    pub all_folders: bool,
}

/// One folder's part of a search.
struct FolderHits {
    emails: Vec<EmailSummary>,
    matched: usize,
    unexamined: bool,
}

/// What every folder of one search shares.
struct SearchPlan<'a> {
    input: &'a SearchEmailsInput,
    imap_input: SearchEmailsInput,
    non_ascii: Option<pmb_core::helpers::NonAsciiCriteria>,
    query: String,
    limit: usize,
    has_local_only_filters: bool,
    include_snippet: bool,
    needs_body: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MarkReadResult {
    pub email_id: String,
    pub folder: String,
    pub uid: u32,
    pub is_read: bool,
    pub not_applied: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StarResult {
    pub email_id: String,
    pub folder: String,
    pub uid: u32,
    pub is_starred: bool,
    pub not_applied: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MoveResult {
    pub email_id: String,
    pub source_email_id: String,
    pub from_folder: String,
    pub target_folder: String,
    pub uid: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_uid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_email_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteEmailResult {
    pub email_id: String,
    pub folder: String,
    pub uid: u32,
    pub deleted: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LabelsResult {
    pub email_id: String,
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub not_found: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed_labels: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FlagsResult {
    pub email_id: String,
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub not_applied: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CountResult {
    pub folder: String,
    pub count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approximate: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FolderStats {
    pub folder: String,
    pub total: u64,
    pub unseen: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uid_next: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uid_validity: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EmptyFolderResult {
    pub folder: String,
    pub deleted: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TopSendersResult {
    pub folder: String,
    pub scanned: u64,
    pub senders: Vec<SenderFrequency>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct TopSendersInput {
    pub folder: Option<String>,
    pub since: Option<String>,
    pub before: Option<String>,
    pub limit: Option<usize>,
    pub scan_limit: Option<usize>,
    pub exclude_self: bool,
}

/// What undo needs of a message before a bulk change: its flags and Message-ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageSnapshot {
    pub flags: Vec<String>,
    pub message_id: Option<String>,
}

/// The input of every bulk operation; each reads the fields it needs.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BulkInput {
    pub email_ids: Option<Vec<String>>,
    /// The raw `match` object, read leniently (`normalize_bulk_match`).
    pub match_: Option<Value>,
    pub folder: Option<String>,
    pub dry_run: bool,
    /// UIDs from one `resolve_uids_for_bulk_op` call, so a preview and the real run act on the same set.
    pub resolved_uids: Option<Vec<u32>>,
    /// The UIDVALIDITY `resolved_uids` were resolved under, re-checked inside the lock of the change.
    pub uid_validity: Option<String>,
    pub target_folder: String,
    pub permanent: bool,
    pub flags_to_add: Vec<String>,
    pub flags_to_remove: Vec<String>,
    pub labels_to_add: Vec<String>,
    pub labels_to_remove: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ThreadInput {
    pub message_id: String,
    pub destination: String,
    pub across_folders: bool,
    pub dry_run: bool,
    pub max_batch_size: Option<usize>,
    pub permanent: bool,
    pub flags_to_add: Vec<String>,
    pub flags_to_remove: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MoveThreadResult {
    pub message_id: String,
    pub destination: String,
    pub moved: u64,
    pub not_moved: u64,
    pub dry_run: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub errors: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteThreadResult {
    pub message_id: String,
    pub deleted: u64,
    pub not_deleted: u64,
    pub dry_run: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub errors: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FlagThreadResult {
    pub message_id: String,
    pub affected: u64,
    pub not_affected: u64,
    pub not_applied: Vec<String>,
    pub dry_run: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub errors: Option<Vec<String>>,
}

/// One folder handed to `SyncEmailsInput::on_folder_collected`.
pub struct FolderBatch {
    pub folder: String,
    pub checkpoint: MailboxSyncCheckpoint,
    pub emails: Vec<EmailSummary>,
}

pub type FolderCallback =
    Box<dyn FnMut(FolderBatch) -> BoxFuture<'static, Result<()>> + Send + Sync>;

#[derive(Default)]
pub struct SyncEmailsInput {
    pub folder: Option<String>,
    pub full: bool,
    pub limit_per_folder: Option<i64>,
    /// Default true.
    pub include_attachment_text: Option<bool>,
    pub checkpoints: Option<HashMap<String, MailboxSyncCheckpoint>>,
    /// Epoch ms after which no further folder is started (a folder in flight always finishes).
    pub deadline_at: Option<i64>,
    /// Called after each folder; the emails then go to it instead of into the result.
    pub on_folder_collected: Option<FolderCallback>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FailedFolder {
    pub folder: String,
    pub error: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CollectResult {
    pub synced_at: String,
    pub full: bool,
    pub folders: Vec<FolderInfo>,
    pub folder_stats: Vec<MailboxSyncCheckpoint>,
    pub emails: Vec<EmailSummary>,
    pub complete: bool,
    pub remaining_folders: Vec<String>,
    pub failed_folders: Vec<FailedFolder>,
    pub skipped_folders: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncResult {
    pub synced_at: String,
    pub full: bool,
    pub folders: Vec<MailboxSyncCheckpoint>,
    pub cached_messages: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SentCopyResult {
    pub found: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uid: Option<u32>,
}

/// A UID set on the wire, consecutive runs as ranges.
/// What a MOVE that timed out turned out to have done to one message.
#[derive(Debug)]
pub(crate) enum TimedOutMove {
    /// Gone from its folder and found in the target by Message-ID.
    Moved { uid: u32, validity: Option<String> },
    /// Still in its folder.
    NotMoved,
    /// Gone from its folder but not found in the target (or it has no Message-ID).
    Unknown,
}

/// A timed-out MOVE the check found not done. Moving again is safe: it names the UID, so a MOVE that still completes
/// later leaves nothing for the second one to move.
fn not_moved_message(timed_out: &str, folder: &str) -> String {
    format!("{timed_out}, and it was not moved: it is still in {folder}. Moving it again is safe.")
}

fn unknown_move_message<T>(timed_out: &str, checked: &Result<T>) -> String {
    let why = match checked {
        Err(error) => format!("checking failed ({})", error.message),
        Ok(_) => "it left the source folder but was not found in the target".to_owned(),
    };
    format!(
        "{timed_out}. The outcome is unknown: the server may have completed the move, and {why}, so check both folders before retrying."
    )
}

pub(crate) fn uid_set(uids: &[u32]) -> String {
    let mut sorted = uids.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let mut parts: Vec<String> = Vec::new();
    let mut i = 0;
    while i < sorted.len() {
        let start = sorted[i];
        let mut end = start;
        while i + 1 < sorted.len() && sorted[i + 1] == end + 1 {
            i += 1;
            end = sorted[i];
        }
        parts.push(if start == end {
            start.to_string()
        } else {
            format!("{start}:{end}")
        });
        i += 1;
    }
    parts.join(",")
}

fn imap_day(day: &str) -> Option<String> {
    let date = chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d").ok()?;
    Some(date.format("%-d-%b-%Y").to_string())
}

fn invalid_date(error: pmb_core::dates::InvalidDateError) -> MailError {
    MailError::invalid_argument(error.to_string())
}

/// The IMAP SEARCH for the server-side criteria of `input` (imapflow's search compiler, ascending keys).
/// No folder, label or mailbox role: the search covers every real folder.
pub fn is_all_folders_search(input: &SearchEmailsInput) -> bool {
    input.folder.as_deref().is_none_or(|f| f.trim().is_empty())
        && input.label.as_deref().is_none_or(str::is_empty)
        && input.mailbox_role.as_deref().is_none_or(str::is_empty)
}

pub(crate) fn build_search_query(input: &SearchEmailsInput) -> Result<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut text = |key: &str, value: &Option<String>| {
        if let Some(value) = value.as_deref().filter(|v| !v.is_empty()) {
            parts.push(format!("{key} {}", search_value(value)));
        }
    };
    text("TEXT", &input.query);
    text("FROM", &input.from);
    text("TO", &input.to);
    text("CC", &input.cc);
    text("BCC", &input.bcc);
    text("SUBJECT", &input.subject);
    if let Some(read) = input.is_read {
        parts.push(if read { "SEEN" } else { "UNSEEN" }.into());
    }
    if let Some(starred) = input.is_starred {
        parts.push(if starred { "FLAGGED" } else { "UNFLAGGED" }.into());
    }
    // SEARCH compares whole days in a zone the server picks: ask a day wider on each side; `search_uids` applies the
    // exact bounds.
    let range = parse_date_range(input.date_from.as_deref(), input.date_to.as_deref())
        .map_err(invalid_date)?;
    let utc = Some(chrono_tz::UTC);
    if let Some(from) = range.from
        && let Some(day) =
            add_days(&local_day(from.timestamp_millis(), utc), -1).and_then(|d| imap_day(&d))
    {
        parts.push(format!("SINCE {day}"));
    }
    if let Some(until) = range.until
        && let Some(day) =
            add_days(&local_day(until.timestamp_millis(), utc), 2).and_then(|d| imap_day(&d))
    {
        parts.push(format!("BEFORE {day}"));
    }
    if let Some(larger) = input.size_larger {
        parts.push(format!("LARGER {larger}"));
    }
    if let Some(smaller) = input.size_smaller {
        parts.push(format!("SMALLER {smaller}"));
    }
    if let Some(list_id) = input.list_id.as_deref().filter(|v| !v.is_empty()) {
        parts.push(header_search("List-ID", list_id));
    }
    if let Some(message_id) = input.message_id.as_deref().filter(|v| !v.is_empty()) {
        parts.push(header_search("Message-ID", message_id));
    }
    if parts.is_empty() {
        parts.push("ALL".into());
    }
    Ok(parts.join(" "))
}

/// imapflow's search compiler: the header name upper-cased, both as `search_value` (`HEADER MESSAGE-ID <a@b>`).
pub(crate) fn header_search(name: &str, value: &str) -> String {
    format!(
        "HEADER {} {}",
        search_value(&name.trim().to_uppercase()),
        search_value(value)
    )
}

/// A search value as imapflow's compiler writes it (imap-compiler.js, ATOM case): bare when every character is an
/// ATOM-CHAR, quoted otherwise.
pub(crate) fn search_value(value: &str) -> String {
    let atom = !value.is_empty()
        && value
            .bytes()
            .all(|b| (0x21..0x7f).contains(&b) && !b"(){%*\"\\]".contains(&b));
    if atom {
        value.to_owned()
    } else {
        super::conn::quote(value)
    }
}

fn iso(date: chrono::DateTime<chrono::FixedOffset>) -> String {
    pmb_core::js::iso_string(date.with_timezone(&chrono::Utc))
}

fn millis(message: &FetchedMessage) -> i64 {
    message.internal_date.map_or(0, |d| d.timestamp_millis())
}

pub(crate) fn to_summary(
    folder: &str,
    message: &FetchedMessage,
    uid_validity: Option<&str>,
) -> EmailSummary {
    let flags = message.flags.clone().unwrap_or_default();
    let attachments = extract_attachments(message.body_structure.as_ref());
    let envelope = message.envelope.clone().unwrap_or_default();
    EmailSummary {
        id: create_email_id(folder, message.uid, uid_validity),
        folder: folder.to_owned(),
        uid: message.uid,
        seq: message.seq,
        message_id: envelope.message_id,
        in_reply_to: envelope.in_reply_to,
        references: Some(Vec::new()),
        thread_id: None,
        subject: envelope
            .subject
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "(no subject)".to_owned()),
        from: envelope.from,
        to: envelope.to,
        cc: envelope.cc,
        bcc: envelope.bcc,
        reply_to: envelope.reply_to,
        // An unparseable Date header is no date, never a failure of the whole listing.
        date: envelope
            .date
            .as_deref()
            .and_then(pmb_core::dates::parse_js_date)
            .map(pmb_core::js::iso_string),
        internal_date: message.internal_date.map(iso),
        is_read: flags.iter().any(|f| f == "\\Seen"),
        is_starred: flags.iter().any(|f| f == "\\Flagged"),
        flags,
        size: message.size.map(u64::from),
        preview: None,
        index_text: None,
        has_attachments: !attachments.is_empty(),
        attachments,
        attachment_text: None,
        labels: Vec::new(),
        is_automated: detect_automated_from_headers(message.headers.as_deref()),
        delivered_to: parse_delivered_to_from_headers(message.headers.as_deref()),
        stored_body: None,
    }
}

/// What the local store keeps of a parsed message (ADR-039).
pub fn stored_body_of(parsed: &ParsedMail) -> pmb_core::types::StoredBody {
    pmb_core::types::StoredBody {
        text: body_text(parsed),
        html: parsed.html.clone(),
        headers: parsed.headers.clone(),
    }
}

pub(crate) fn parse_source(source: &[u8]) -> ParsedMail {
    ParsedMail::parse(source).unwrap_or_default()
}

pub(crate) fn parsed_attachment_id(attachment: &super::ParsedAttachment, index: usize) -> String {
    if !attachment.checksum.is_empty() {
        return attachment.checksum.clone();
    }
    attachment
        .cid
        .clone()
        .filter(|c| !c.is_empty())
        .unwrap_or_else(|| format!("attachment-{}", index + 1))
}

pub(crate) fn map_parsed_attachments(parsed: &ParsedMail) -> Vec<EmailAttachmentSummary> {
    parsed
        .attachments
        .iter()
        .enumerate()
        .map(|(index, attachment)| {
            let class = classify_attachment(&AttachmentClassInput {
                filename: attachment.filename.as_deref(),
                content_type: attachment.content_type.as_deref(),
                disposition: attachment.disposition.as_deref(),
                cid: attachment.cid.as_deref(),
            });
            EmailAttachmentSummary {
                id: Some(parsed_attachment_id(attachment, index)),
                filename: attachment.filename.clone(),
                content_type: attachment.content_type.clone(),
                size: Some(attachment.size),
                disposition: attachment.disposition.clone(),
                part: None,
                cid: attachment.cid.clone(),
                checksum: Some(attachment.checksum.clone()),
                is_inline: Some(attachment.disposition.as_deref() == Some("inline")),
                kind: Some(class.kind),
                is_calendar_invite: Some(class.is_calendar_invite),
                is_signature: Some(class.is_signature),
            }
        })
        .collect()
}

fn latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| char::from(b)).collect()
}

fn extract_attachment_search_text(parsed: &ParsedMail) -> Option<String> {
    let parts: Vec<String> = parsed
        .attachments
        .iter()
        .filter(|a| !a.content.is_empty() && a.content.len() <= MAX_ATTACHMENT_TEXT_BYTES)
        .filter_map(|attachment| {
            let content_type = attachment.content_type.as_deref().map(str::to_lowercase);
            let utf8 = || String::from_utf8_lossy(&attachment.content).into_owned();
            match content_type.as_deref() {
                Some("text/html") => strip_html_to_text(Some(&utf8())),
                Some("text/calendar") => summarize_calendar_text(&utf8()),
                ct if is_text_like_mime_type(ct) => {
                    let mut decoded = utf8();
                    // A wrongly declared charset shows as replacement characters: latin1 keeps any single byte.
                    if decoded.contains('\u{FFFD}') {
                        decoded = latin1(&attachment.content);
                    }
                    preview_text(Some(&decoded), 8_000)
                }
                _ => None,
            }
        })
        .filter(|text| !text.is_empty())
        .collect();
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

fn parsed_addresses(
    value: &Option<super::parse::ParsedAddresses>,
    fallback: &[EmailAddress],
) -> Vec<EmailAddress> {
    value
        .as_ref()
        .map_or_else(|| fallback.to_vec(), |list| list.value.clone())
}

fn body_text(parsed: &ParsedMail) -> Option<String> {
    parsed
        .text
        .as_deref()
        .map(redact_inline_data)
        .filter(|t| !t.is_empty())
}

pub(crate) fn enrich_summary_from_parsed(
    summary: EmailSummary,
    parsed: &ParsedMail,
    include_attachment_text: bool,
) -> EmailSummary {
    let parsed_attachments = map_parsed_attachments(parsed);
    let html_text = strip_html_to_text(parsed.html.as_deref());
    let references = parse_message_ids(&parsed.header_text("references").unwrap_or_default());
    let preview_source = body_text(parsed).or(html_text).or(summary.preview.clone());
    EmailSummary {
        subject: parsed
            .subject
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or(summary.subject.clone()),
        from: parsed_addresses(&parsed.from, &summary.from),
        to: parsed_addresses(&parsed.to, &summary.to),
        cc: parsed_addresses(&parsed.cc, &summary.cc),
        bcc: parsed_addresses(&parsed.bcc, &summary.bcc),
        reply_to: parsed_addresses(&parsed.reply_to, &summary.reply_to),
        preview: preview_text(preview_source.as_deref(), DEFAULT_INDEX_BODY_CHARS),
        references: Some(references),
        has_attachments: summary.has_attachments || !parsed_attachments.is_empty(),
        attachments: if !parsed_attachments.is_empty()
            && parsed_attachments.len() >= summary.attachments.len()
        {
            parsed_attachments
        } else {
            summary.attachments.clone()
        },
        attachment_text: if include_attachment_text {
            extract_attachment_search_text(parsed)
        } else {
            None
        },
        ..summary
    }
}

impl SimpleImapService {
    // ---- searching helpers -----------------------------------------------------------------------------------------

    /// UIDs matching `query`, cut to the exact date range of `input` by each message's own time.
    pub(crate) async fn search_uids(
        &self,
        mailbox: &mut Mailbox<'_>,
        query: &str,
        input: &SearchEmailsInput,
    ) -> Result<Vec<u32>> {
        let uids = mailbox.search(query).await?;
        let range = parse_date_range(input.date_from.as_deref(), input.date_to.as_deref())
            .map_err(invalid_date)?;
        if (range.from.is_none() && range.until.is_none()) || uids.is_empty() {
            return Ok(uids);
        }
        let inside: HashSet<u32> = mailbox
            .fetch(&uid_set(&uids), FETCH_DATES, true)
            .await?
            .into_iter()
            .filter(|m| {
                is_in_range(
                    m.internal_date.map(|d| d.with_timezone(&chrono::Utc)),
                    &range,
                )
            })
            .map(|m| m.uid)
            .collect();
        Ok(uids
            .into_iter()
            .filter(|uid| inside.contains(uid))
            .collect())
    }

    async fn dated(&self, mailbox: &mut Mailbox<'_>, uids: &[u32]) -> Result<Vec<FetchedMessage>> {
        mailbox.fetch(&uid_set(uids), FETCH_INDEX, true).await
    }

    fn enrich_from_source(&self, summary: EmailSummary, message: &FetchedMessage) -> EmailSummary {
        match &message.source {
            Some(source) => enrich_summary_from_parsed(summary, &parse_source(source), false),
            None => summary,
        }
    }

    async fn resolve_selectable_folder_paths(&self, max: usize) -> Result<Vec<String>> {
        Ok(self
            .get_folder_structure()
            .await?
            .into_iter()
            .filter(|entry| {
                !entry.flags.iter().any(|flag| {
                    flag.trim_start_matches('\\')
                        .eq_ignore_ascii_case("noselect")
                })
            })
            .map(|entry| entry.path)
            .take(max)
            .collect())
    }

    /// A comma-separated list of folders, unless the whole string names a real folder ("Client A, Inc."); every
    /// selectable folder when empty.
    /// A folder, a comma-separated list, `*` (every real folder, as a search without folder covers), or every
    /// selectable folder when none is given.
    pub(crate) async fn resolve_folders(&self, folder: Option<&str>) -> Result<Vec<String>> {
        if let Some(input) = folder.map(str::trim).filter(|f| !f.is_empty()) {
            if input == ALL_REAL_FOLDERS {
                return self.real_folders().await;
            }
            if input.contains(',')
                && self
                    .get_folder_structure()
                    .await?
                    .iter()
                    .any(|f| f.path == input)
            {
                return Ok(vec![input.to_owned()]);
            }
            return Ok(input
                .split(',')
                .map(str::trim)
                .filter(|f| !f.is_empty())
                .map(str::to_owned)
                .collect());
        }
        Ok(self
            .get_folder_structure()
            .await?
            .into_iter()
            .filter(|f| !f.flags.iter().any(|flag| flag == "\\Noselect"))
            .map(|f| f.path)
            .collect())
    }

    /// The folders that ARE the requested label; `Some([])` when the server is Bridge (it has Labels/ folders) and
    /// none is; `None` without a label, with an explicit folder, or on a server that may report labels otherwise.
    async fn resolve_label_folders(
        &self,
        input: &SearchEmailsInput,
    ) -> Result<Option<Vec<String>>> {
        let Some(label) = input.label.as_deref().filter(|l| !l.is_empty()) else {
            return Ok(None);
        };
        if input
            .folder
            .as_deref()
            .is_some_and(|f| !f.trim().is_empty())
        {
            return Ok(None);
        }
        let selectable: Vec<FolderInfo> = self
            .get_folder_structure()
            .await?
            .into_iter()
            .filter(|f| !f.flags.iter().any(|flag| flag == "\\Noselect"))
            .collect();
        let matches: Vec<String> = selectable
            .iter()
            .filter(|f| label_matches_folder(&f.path, label))
            .map(|f| f.path.clone())
            .collect();
        if !matches.is_empty() {
            return Ok(Some(matches));
        }
        Ok(selectable
            .iter()
            .any(|f| f.path.starts_with("Labels/"))
            .then(Vec::new))
    }

    /// The folders a search without folder, label or role covers: every real folder (from the cached folder list).
    pub async fn all_folders_search_scope(&self) -> Result<Vec<String>> {
        self.real_folders().await
    }

    /// An explicit folder as given; otherwise every real folder, not the All Mail / Labels / Starred views, unless
    /// the query is about labels or roles.
    async fn resolve_search_folders(&self, input: &SearchEmailsInput) -> Result<Vec<String>> {
        let explicit = input
            .folder
            .as_deref()
            .is_some_and(|f| !f.trim().is_empty());
        if explicit
            || input.label.as_deref().is_some_and(|l| !l.is_empty())
            || input.mailbox_role.as_deref().is_some_and(|r| !r.is_empty())
        {
            return self.resolve_folders(input.folder.as_deref()).await;
        }
        self.real_folders().await
    }

    /// Every real folder: not the All Mail / Labels / Starred views (all of them on a server without real ones).
    async fn real_folders(&self) -> Result<Vec<String>> {
        Ok(real_folder_paths(&self.get_folder_structure().await?))
    }

    pub(crate) async fn resolve_special_folder(
        &self,
        special_use: &str,
        fallbacks: &[&str],
    ) -> Result<String> {
        let folders = self.get_folder_structure().await?;
        if let Some(found) = folders
            .iter()
            .find(|f| f.special_use.as_deref() == Some(special_use))
        {
            return Ok(found.path.clone());
        }
        if let Some(found) = folders
            .iter()
            .find(|f| fallbacks.iter().any(|fb| f.path.eq_ignore_ascii_case(fb)))
        {
            return Ok(found.path.clone());
        }
        Err(MailError::failed(format!(
            "Unable to find target folder for {special_use}"
        )))
    }

    /// Whether `path` is this account's Trash: moving there is trashing, whatever tool does it. `None` when the
    /// folder list could not be read.
    pub async fn is_trash_folder(&self, path: &str) -> Option<bool> {
        let normalize = |v: &str| trim_slashes(v.trim(), true).trim().to_lowercase();
        let wanted = normalize(path);
        if wanted == "trash" || wanted == "inbox.trash" {
            return Some(true);
        }
        self.resolve_special_folder("\\Trash", &["Trash", "INBOX.Trash"])
            .await
            .ok()
            .map(|trash| normalize(&trash) == wanted)
    }

    pub async fn is_archive_folder(&self, path: &str) -> Option<bool> {
        self.is_role_folder(path, "\\Archive", &["archive", "inbox.archive"])
            .await
    }

    /// The folders restore_email may take a message out of under the "restore" permission alone.
    pub async fn is_restore_source_folder(&self, path: &str) -> bool {
        self.is_trash_folder(path).await == Some(true)
            || self.is_archive_folder(path).await == Some(true)
            || self.is_role_folder(path, "\\Junk", &["spam", "junk"]).await == Some(true)
    }

    async fn is_role_folder(&self, path: &str, special_use: &str, names: &[&str]) -> Option<bool> {
        let normalize = |v: &str| trim_slashes(v.trim(), true).trim().to_lowercase();
        let wanted = normalize(path);
        if names.contains(&wanted.as_str()) {
            return Some(true);
        }
        let folders = self.get_folder_structure().await.ok()?;
        Some(
            folders
                .iter()
                .find(|f| f.special_use.as_deref() == Some(special_use))
                .is_some_and(|f| normalize(&f.path) == wanted),
        )
    }

    // ---- listing ---------------------------------------------------------------------------------------------------

    pub async fn get_emails(&self, input: &GetEmailsInput) -> Result<EmailPage> {
        let folder = input
            .folder
            .as_deref()
            .map(str::trim)
            .filter(|f| !f.is_empty())
            .unwrap_or("INBOX")
            .to_owned();
        // offset's max plus the outer page size plus one (hasMore): any in-bounds request is never cut short.
        let limit = clamp(input.limit.map(i64::from), 50, 1, 10_251) as u64;
        let offset = clamp(input.offset.map(i64::from), 0, 0, 10_000) as u64;
        let ascending = input.sort_by_uid == Some(SortOrder::Asc);
        let empty = |total: u64| EmailPage {
            folder: folder.clone(),
            total,
            limit,
            offset,
            emails: Vec::new(),
        };

        let mut mailbox = self.with_mailbox(&folder, true).await?;
        let total = u64::from(mailbox.exists());
        if total == 0 || offset >= total {
            return Ok(empty(total));
        }
        let uid_validity = mailbox.uid_validity();
        let query = if input.include_snippet == Some(true) {
            FETCH_DETAIL
        } else {
            FETCH_SUMMARY
        };
        let messages = if let Some(before) = input.before_uid {
            // Nothing lies below UID 1, and "1:0" would mean "0:1": UID 1 again, forever.
            if before <= 1 {
                return Ok(empty(total));
            }
            let mut uids = mailbox.search(&format!("UID 1:{}", before - 1)).await?;
            if uids.is_empty() || offset >= uids.len() as u64 {
                return Ok(empty(total));
            }
            if !ascending {
                uids.reverse();
            }
            let page: Vec<u32> = uids
                .into_iter()
                .skip(offset as usize)
                .take(limit as usize)
                .collect();
            if page.is_empty() {
                return Ok(empty(total));
            }
            mailbox.fetch(&uid_set(&page), query, true).await?
        } else {
            // The window is anchored at the oldest end for "asc", at the newest for "desc".
            let (start, end) = if ascending {
                let start = offset + 1;
                (start, total.min(start + limit - 1))
            } else {
                let end = total - offset;
                ((end.saturating_sub(limit) + 1).max(1), end)
            };
            mailbox
                .fetch(&format!("{start}:{end}"), query, false)
                .await?
        };
        drop(mailbox);

        let mut emails: Vec<EmailSummary> = messages
            .iter()
            .map(|message| {
                let summary = to_summary(&folder, message, uid_validity.as_deref());
                let enriched = if input.include_snippet == Some(true) {
                    self.enrich_from_source(summary, message)
                } else {
                    summary
                };
                self.cache_message(&enriched);
                enriched
            })
            .collect();
        // Ordered by UID, like the window: dates do not follow UIDs in imported folders.
        emails.sort_by_key(|e| e.uid);
        if !ascending {
            emails.reverse();
        }
        Ok(EmailPage {
            folder,
            total,
            limit,
            offset,
            emails,
        })
    }

    /// The sources of `uids` in `folder` for background enrichment, without marking anything read (BODY.PEEK). A
    /// message over `max_bytes` (its RFC822.SIZE) comes as its header block only, `truncated`. UIDs no longer in the
    /// folder are left out. Three round trips at most, whatever the number of UIDs: sizes, then full sources, then
    /// header blocks.
    pub async fn fetch_sources(
        &self,
        folder: &str,
        uids: &[u32],
        max_bytes: u64,
    ) -> Result<Vec<FetchedSource>> {
        if uids.is_empty() {
            return Ok(Vec::new());
        }
        let set = |uids: &[u32]| {
            uids.iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(",")
        };
        // Background class: on the background connection, never the one reads use, and only while no read runs.
        self.wait_for_reads().await;
        let mut guard = self.background_connection().await?;
        // INFALLIBLE: background_connection connected it.
        let conn = guard.as_mut().expect("connected");
        conn.open_mailbox(folder, true).await?;
        let sizes = conn.fetch(&set(uids), "(UID RFC822.SIZE)", true).await?;
        let (small, large): (Vec<_>, Vec<_>) = sizes
            .iter()
            .partition(|m| u64::from(m.size.unwrap_or(0)) <= max_bytes);
        let small: Vec<u32> = small.iter().map(|m| m.uid).collect();
        let large: Vec<u32> = large.iter().map(|m| m.uid).collect();
        let mut found: HashMap<u32, FetchedSource> = HashMap::new();
        if !small.is_empty() {
            for message in conn.fetch(&set(&small), "(UID BODY.PEEK[])", true).await? {
                if let Some(source) = message.source {
                    found.insert(
                        message.uid,
                        FetchedSource {
                            uid: message.uid,
                            source,
                            truncated: false,
                        },
                    );
                }
            }
        }
        if !large.is_empty() {
            for message in conn
                .fetch(&set(&large), "(UID BODY.PEEK[HEADER])", true)
                .await?
            {
                if let Some(source) = message.headers.or(message.source) {
                    found.insert(
                        message.uid,
                        FetchedSource {
                            uid: message.uid,
                            source,
                            truncated: true,
                        },
                    );
                }
            }
        }
        // In the order asked for.
        Ok(uids.iter().filter_map(|uid| found.remove(uid)).collect())
    }

    /// From the local store when it holds the message (no Bridge round trip, ADR-039), else read from Bridge.
    pub async fn get_email_by_id(&self, email_id: &str) -> Result<EmailDetail> {
        if let Some(detail) = self.stored_detail(email_id) {
            return Ok(detail);
        }
        Ok(self.get_parsed_mail_detail(email_id).await?.0)
    }

    /// The message read to plan a change from its labels (which to add, which a later undo may take off): waits for
    /// label folders up to the reference's `LABEL_RESOLVE_BUDGET_MS`, not a read's short budget.
    pub async fn get_email_for_change(&self, email_id: &str) -> Result<EmailDetail> {
        Ok(self
            .get_mail_detail_within(email_id, LABEL_RESOLVE_BUDGET_MS)
            .await?
            .0)
    }

    pub async fn search_emails(&self, input: &SearchEmailsInput) -> Result<SearchResult> {
        let started = Instant::now();
        let limit = clamp(input.limit.map(i64::from), 50, 1, 250) as usize;
        let label_folders = self.resolve_label_folders(input).await?;
        let all_folders = label_folders.is_none() && is_all_folders_search(input);
        let folders = match &label_folders {
            Some(folders) => folders.clone(),
            None => self.resolve_search_folders(input).await?,
        };
        // Bridge cannot match non-ASCII values: a narrowed ASCII query goes out, the rest is checked here.
        let (imap_input, non_ascii) = split_non_ascii_criteria(input);
        let query = build_search_query(&imap_input)?;
        let has_local_only_filters = non_ascii.is_some()
            || input.has_attachment.is_some()
            || input.thread_id.as_deref().is_some_and(|v| !v.is_empty())
            || (input.label.as_deref().is_some_and(|v| !v.is_empty()) && label_folders.is_none())
            || input
                .attachment_name
                .as_deref()
                .is_some_and(|v| !v.is_empty())
            || input
                .sender_domain
                .as_deref()
                .is_some_and(|v| !v.is_empty())
            || input.mailbox_role.as_deref().is_some_and(|v| !v.is_empty());
        let plan = SearchPlan {
            input,
            needs_body: non_ascii.as_ref().is_some_and(|c| c.query.is_some()),
            imap_input,
            non_ascii,
            query,
            limit,
            has_local_only_filters,
            include_snippet: input.include_snippet == Some(true),
        };

        let hits = if all_folders {
            let budget = self.search_budget.saturating_sub(started.elapsed());
            self.search_folders_within(&folders, &plan, budget).await?
        } else {
            let mut hits = Vec::with_capacity(folders.len());
            for folder in &folders {
                let mut mailbox = self.with_mailbox(folder, true).await?;
                hits.push(self.search_folder(&mut mailbox, folder, &plan).await?);
            }
            hits
        };
        let not_searched = folders.len() - hits.len();

        let mut collected: Vec<EmailSummary> = Vec::new();
        let mut total_matched = 0usize;
        let mut any_unexamined = false;
        for hit in hits {
            total_matched += hit.matched;
            any_unexamined = any_unexamined || hit.unexamined;
            collected.extend(hit.emails);
        }
        let collected_count = collected.len();
        let deduped = dedupe_emails(collected);
        let deduped_count = deduped.len();
        let sorted: Vec<EmailSummary> = sort_emails_by_newest(deduped)
            .into_iter()
            .take(limit)
            .collect();
        // Without local filters the SEARCH count is exact (less the copies dedupe dropped); with them it is
        // pre-filter, so the genuine matches among the examined candidates are reported instead.
        let total_for_response = if has_local_only_filters {
            deduped_count
        } else {
            total_matched.saturating_sub(collected_count - deduped_count)
        };
        let has_more = not_searched > 0
            || if has_local_only_filters {
                any_unexamined || deduped_count > sorted.len()
            } else {
                total_for_response > sorted.len()
            };
        Ok(SearchResult {
            folders,
            limit: limit as u64,
            total: sorted.len() as u64,
            total_matched: total_for_response as u64,
            has_more,
            emails: sorted,
            incomplete: not_searched > 0,
            folders_not_searched: (not_searched > 0).then_some(not_searched as u64),
            all_folders,
        })
    }

    /// Every folder of an all-folders search, INBOX first, on as many read connections as are free (ADR-026); what
    /// `budget` leaves unsearched is left out. The folders' order in the answer does not matter: it is sorted after.
    async fn search_folders_within(
        &self,
        folders: &[String],
        plan: &SearchPlan<'_>,
        budget: Duration,
    ) -> Result<Vec<FolderHits>> {
        let mut order: Vec<&String> = folders.iter().collect();
        order.sort_by_key(|folder| !folder.eq_ignore_ascii_case("INBOX"));
        let next = std::sync::atomic::AtomicUsize::new(0);
        let done = std::sync::Mutex::new(Vec::with_capacity(folders.len()));
        let lane = || async {
            while let Some(folder) =
                order.get(next.fetch_add(1, std::sync::atomic::Ordering::SeqCst))
            {
                let mut mailbox = self.with_read_mailbox(folder).await?;
                let hits = self.search_folder(&mut mailbox, folder, plan).await?;
                drop(mailbox);
                done.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(hits);
            }
            Ok::<_, MailError>(())
        };
        let lanes = (super::labels::LABEL_POOL_SIZE + 1).min(order.len());
        let all = futures::future::try_join_all((0..lanes).map(|_| lane()));
        if let Ok(finished) = tokio::time::timeout(budget, all).await {
            finished?;
        }
        Ok(done
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner))
    }

    /// One folder of a search, on a connection that has it open.
    async fn search_folder(
        &self,
        mailbox: &mut Mailbox<'_>,
        folder: &str,
        plan: &SearchPlan<'_>,
    ) -> Result<FolderHits> {
        let (input, limit) = (plan.input, plan.limit);
        let uids = self
            .search_uids(mailbox, &plan.query, &plan.imap_input)
            .await?;
        let mut hits = FolderHits {
            emails: Vec::new(),
            matched: uids.len(),
            unexamined: false,
        };
        if uids.is_empty() {
            return Ok(hits);
        }
        let fetch_query = if plan.include_snippet || plan.needs_body {
            FETCH_DETAIL
        } else {
            FETCH_SUMMARY
        };
        let uid_validity = mailbox.uid_validity();

        if !plan.has_local_only_filters {
            // Newest by INTERNALDATE: UID order does not track date order after an import.
            let targets = if uids.len() > limit {
                let dated: Vec<(u32, i64)> = self
                    .dated(mailbox, &uids)
                    .await?
                    .iter()
                    .map(|m| (m.uid, millis(m)))
                    .collect();
                pick_newest_uids(&dated, limit)
            } else {
                uids.iter().rev().copied().collect()
            };
            for message in mailbox.fetch(&uid_set(&targets), fetch_query, true).await? {
                let summary = to_summary(folder, &message, uid_validity.as_deref());
                let enriched = if plan.include_snippet {
                    self.enrich_from_source(summary, &message)
                } else {
                    summary
                };
                self.cache_message(&enriched);
                hits.emails.push(enriched);
            }
            return Ok(hits);
        }

        // A local-only filter narrows the final result: walk every candidate newest first in bounded batches and
        // stop once `limit` genuine matches are found, instead of filtering only the newest `limit`.
        let batch_size = limit.max(SEARCH_FILTER_BATCH_SIZE);
        let dated_messages = self.dated(mailbox, &uids).await?;
        let dated: Vec<(u32, i64)> = dated_messages.iter().map(|m| (m.uid, millis(m))).collect();
        // BODYSTRUCTURE already answers hasAttachment: candidates that fail it are never fetched in detail.
        let has_attachment_by_uid: Option<HashMap<u32, bool>> = input.has_attachment.map(|_| {
            dated_messages
                .iter()
                .map(|m| {
                    (
                        m.uid,
                        !extract_attachments(m.body_structure.as_ref()).is_empty(),
                    )
                })
                .collect()
        });
        let mut ordered = pick_newest_uids(&dated, dated.len());
        let mut scan_truncated = false;
        if plan.non_ascii.is_some() && ordered.len() > NON_ASCII_SCAN_CAP {
            ordered.truncate(NON_ASCII_SCAN_CAP);
            scan_truncated = true;
        }
        if let (Some(map), Some(wanted)) = (&has_attachment_by_uid, input.has_attachment) {
            ordered.retain(|uid| map.get(uid) == Some(&wanted));
        }
        let mut more_remain = false;
        let mut offset = 0;
        while offset < ordered.len() {
            let batch = &ordered[offset..(offset + batch_size).min(ordered.len())];
            for message in mailbox.fetch(&uid_set(batch), fetch_query, true).await? {
                let summary = to_summary(folder, &message, uid_validity.as_deref());
                let parsed = if plan.include_snippet || plan.needs_body {
                    message.source.as_deref().map(parse_source)
                } else {
                    None
                };
                let enriched = match (&parsed, plan.include_snippet) {
                    (Some(parsed), true) => enrich_summary_from_parsed(summary, parsed, false),
                    _ => summary,
                };
                self.cache_message(&enriched);
                if matches_local_search_filters(&enriched, input)
                    && plan.non_ascii.as_ref().is_none_or(|criteria| {
                        matches_non_ascii_criteria(
                            &enriched,
                            criteria,
                            parsed.as_ref().and_then(|p| p.text.as_deref()),
                        )
                    })
                {
                    hits.emails.push(enriched);
                }
            }
            if hits.emails.len() >= limit {
                more_remain = offset + batch_size < ordered.len() || scan_truncated;
                break;
            }
            offset += batch_size;
        }
        hits.unexamined = more_remain || scan_truncated;
        Ok(hits)
    }

    pub async fn count_messages(&self, input: &SearchEmailsInput) -> Result<CountResult> {
        // A label that names folders is counted there, as search_emails does.
        let label_folders = self.resolve_label_folders(input).await?;
        let folders = label_folders
            .clone()
            .unwrap_or_else(|| vec![input.folder.clone().unwrap_or_else(|| "INBOX".into())]);
        let mut count = 0u64;
        let mut approximate = false;
        for folder in &folders {
            let (n, approx) = self
                .count_in_folder(folder, input, label_folders.is_some())
                .await?;
            count += n;
            approximate = approximate || approx;
        }
        let folder = match &label_folders {
            Some(list) => {
                let joined = list.join(", ");
                if !joined.is_empty() {
                    joined
                } else {
                    input
                        .folder
                        .clone()
                        .filter(|f| !f.is_empty())
                        .unwrap_or_else(|| "INBOX".into())
                }
            }
            None => folders[0].clone(),
        };
        Ok(CountResult {
            folder,
            count,
            approximate: approximate.then_some(true),
        })
    }

    async fn count_in_folder(
        &self,
        folder: &str,
        input: &SearchEmailsInput,
        label_is_folder: bool,
    ) -> Result<(u64, bool)> {
        let (imap_input, non_ascii) = split_non_ascii_criteria(input);
        let query = build_search_query(&imap_input)?;
        let has_local_only_filters = input.has_attachment.is_some()
            || input.thread_id.as_deref().is_some_and(|v| !v.is_empty())
            || (input.label.as_deref().is_some_and(|v| !v.is_empty()) && !label_is_folder)
            || input
                .attachment_name
                .as_deref()
                .is_some_and(|v| !v.is_empty())
            || input
                .sender_domain
                .as_deref()
                .is_some_and(|v| !v.is_empty())
            || input.mailbox_role.as_deref().is_some_and(|v| !v.is_empty());
        let mut mailbox = self.with_mailbox(folder, true).await?;
        let mut uids = self.search_uids(&mut mailbox, &query, &imap_input).await?;
        if (!has_local_only_filters && non_ascii.is_none()) || uids.is_empty() {
            return Ok((uids.len() as u64, false));
        }
        // Only the newest candidates (by date, as search ranks) are checked, and the count says so.
        let cap = if non_ascii.is_some() {
            NON_ASCII_SCAN_CAP
        } else {
            LOCAL_FILTER_COUNT_SCAN_CAP
        };
        let mut approximate = false;
        if uids.len() > cap {
            let dated: Vec<(u32, i64)> = self
                .dated(&mut mailbox, &uids)
                .await?
                .iter()
                .map(|m| (m.uid, millis(m)))
                .collect();
            uids = pick_newest_uids(&dated, cap);
            approximate = true;
        }
        let needs_body = non_ascii.as_ref().is_some_and(|c| c.query.is_some());
        let fetch_query = if needs_body {
            FETCH_DETAIL
        } else {
            FETCH_SUMMARY
        };
        let uid_validity = mailbox.uid_validity();
        let mut matched = 0u64;
        for batch in uids.chunks(SEARCH_FILTER_BATCH_SIZE) {
            for message in mailbox.fetch(&uid_set(batch), fetch_query, true).await? {
                let summary = to_summary(folder, &message, uid_validity.as_deref());
                let parsed = if needs_body {
                    message.source.as_deref().map(parse_source)
                } else {
                    None
                };
                if matches_local_search_filters(&summary, input)
                    && non_ascii.as_ref().is_none_or(|criteria| {
                        matches_non_ascii_criteria(
                            &summary,
                            criteria,
                            parsed.as_ref().and_then(|p| p.text.as_deref()),
                        )
                    })
                {
                    matched += 1;
                }
            }
        }
        Ok((matched, approximate))
    }

    pub async fn get_folder_stats(&self, folder: Option<&str>) -> Result<FolderStats> {
        let target = folder.unwrap_or("INBOX").to_owned();
        let mailbox = self.with_mailbox(&target, true).await?;
        Self::folder_stats_in(mailbox, target).await
    }

    /// `get_folder_stats` for background work (an index refresh's change probe): on the background connection, after
    /// interactive calls (ADR-029).
    pub async fn get_folder_stats_in_background(&self, folder: &str) -> Result<FolderStats> {
        let mailbox = self.with_background_mailbox(folder).await?;
        Self::folder_stats_in(mailbox, folder.to_owned()).await
    }

    async fn folder_stats_in(mut mailbox: Mailbox<'_>, target: String) -> Result<FolderStats> {
        let exists = mailbox.exists();
        let selected = mailbox.selected.clone().unwrap_or_default();
        let status = mailbox
            .status(&target, "MESSAGES UNSEEN UIDNEXT UIDVALIDITY")
            .await?;
        Ok(FolderStats {
            folder: target,
            total: u64::from(status.messages.unwrap_or(exists)),
            unseen: u64::from(status.unseen.unwrap_or(0)),
            uid_next: status.uid_next.or(selected.uid_next),
            uid_validity: status
                .uid_validity
                .or(selected.uid_validity)
                .map(|v| v.to_string()),
        })
    }

    // ---- reading ---------------------------------------------------------------------------------------------------

    pub(crate) async fn get_parsed_mail_detail(
        &self,
        email_id: &str,
    ) -> Result<(EmailDetail, ParsedMail)> {
        self.get_mail_detail_within(email_id, LABEL_READ_BUDGET_MS)
            .await
    }

    /// The message's FETCH, and the folder's UIDVALIDITY (ADR-030). First on a shared read connection, each step
    /// (getting the connection, logging in, EXAMINE, FETCH) bounded by READ_HANG_MS; a step that hangs, or a connection
    /// lost under it, sends the read once more to a connection of its own, its opening bounded the same way and its
    /// FETCH by the caller's budget. Every shared connection may be taken or wedged; that one is not.
    async fn fetch_for_read(
        &self,
        id: &ParsedEmailId,
    ) -> Result<(Option<FetchedMessage>, Option<String>)> {
        let hang = Duration::from_millis(READ_HANG_MS);
        let open_bound = self.read_open_bound(&id.folder);
        let fetch = |mailbox: &mut Mailbox<'_>| {
            // A stale id would silently read another message that now has this UID.
            mailbox.assert_uid_validity(id.uid_validity.as_deref())?;
            Ok::<_, MailError>(())
        };
        let shared = async {
            let mut mailbox =
                match tokio::time::timeout(open_bound, self.with_read_mailbox(&id.folder)).await {
                    Ok(Ok(mailbox)) => mailbox,
                    Ok(Err(error))
                        if !(error.is_no_connection() || is_likely_connection_error(&error)) =>
                    {
                        return Some(Err(error));
                    }
                    Ok(Err(error)) => {
                        self.note_read_retry(&id.folder, "connection", Some(&error.message));
                        return None;
                    }
                    Err(_) => {
                        self.note_slow_open(&id.folder, open_bound);
                        self.note_read_retry(&id.folder, "connection or EXAMINE", None);
                        return None;
                    }
                };
            if let Err(error) = fetch(&mut mailbox) {
                return Some(Err(error));
            }
            let timer = crate::simple_imap::PhaseTimer::start(|p| &p.fetch_ms);
            let fetched = tokio::time::timeout(hang, mailbox.fetch_one(id.uid, FETCH_DETAIL)).await;
            drop(timer);
            match fetched {
                Ok(Ok(message)) => return Some(Ok((message, mailbox.uid_validity()))),
                Ok(Err(error))
                    if !(error.is_no_connection() || is_likely_connection_error(&error)) =>
                {
                    return Some(Err(error));
                }
                Ok(Err(error)) => self.note_read_retry(&id.folder, "FETCH", Some(&error.message)),
                Err(_) => self.note_read_retry(&id.folder, "FETCH", None),
            }
            mailbox.discard();
            None
        };
        if let Some(outcome) = shared.await {
            return outcome;
        }
        let own = tokio::sync::Mutex::new(None);
        let open_bound = self.read_open_bound(&id.folder);
        let mut mailbox =
            tokio::time::timeout(open_bound, self.with_own_read_mailbox(&own, &id.folder))
                .await
                .unwrap_or_else(|_| {
                    self.note_slow_open(&id.folder, open_bound);
                    // Not a connection failure: Bridge is up and slow to open this folder. Said as such, never as
                    // "could not connect" (ADR-032).
                    Err(MailError::failed(format!(
                        "Bridge took longer than {}s to open {}, on two connections, so the message was not read. \
                         Large views such as All Mail open slowly; try again, or read the message's copy in its own \
                         folder.",
                        open_bound.as_secs(),
                        id.folder
                    )))
                })?;
        fetch(&mut mailbox)?;
        let timer = crate::simple_imap::PhaseTimer::start(|p| &p.fetch_ms);
        let fetched = mailbox.fetch_one(id.uid, FETCH_DETAIL).await;
        drop(timer);
        let validity = mailbox.uid_validity();
        drop(mailbox);
        Ok((fetched?, validity))
    }

    /// A read step taken as hung (or a connection lost under it): logged, counted, and made again on a connection of
    /// its own.
    fn note_read_retry(&self, folder: &str, step: &str, error: Option<&String>) {
        crate::simple_imap::note_retry();
        logger().warn(
            "A message read's step hung or lost its connection; reading again on a connection of its own",
            "IMAPService",
            Some(json!({ "folder": folder, "step": step, "hangMs": READ_HANG_MS, "error": error })),
        );
    }

    /// A message read, waiting for label folders at most `label_budget_ms` from its start.
    async fn get_mail_detail_within(
        &self,
        email_id: &str,
        label_budget_ms: u64,
    ) -> Result<(EmailDetail, ParsedMail)> {
        let asked = parse_email_id(email_id)?;
        // A view id with a known copy in a real folder reads that copy: same message, without opening the view.
        let resolved = self.read_id_for(email_id, &asked.folder);
        let email_id = resolved.as_str();
        let id = parse_email_id(email_id)?;
        // Background work (label warm-up, enrichment) pauses while a read runs.
        let _reading = self.reading();
        let started = Instant::now();
        let mut phases = (Duration::ZERO, Duration::ZERO, 0usize);
        // The label folders' STATUS needs no Message-ID: it runs while the message is fetched.
        let timed_out = format!(
            "Reading email {email_id} took longer than {READ_BUDGET_MS}ms and was given up"
        );
        let fetch = self.with_timeout(
            async {
                let (message, uid_validity) = self.fetch_for_read(&id).await?;
                let message = message.filter(|m| m.source.is_some()).ok_or_else(|| {
                    MailError::failed(format!("Email not found for id {email_id}"))
                })?;
                let summary = to_summary(&id.folder, &message, uid_validity.as_deref());
                phases.0 = started.elapsed();
                phases.2 = message.source.as_ref().map_or(0, Vec::len);
                let parsed = parse_source(message.source.as_deref().unwrap_or_default());
                let enriched = enrich_summary_from_parsed(summary, &parsed, true);
                phases.1 = started.elapsed();
                Ok((enriched, parsed))
            },
            READ_BUDGET_MS,
            &timed_out,
        );
        let labels_deadline = started + Duration::from_millis(label_budget_ms);
        let (fetched, prechecked) = tokio::join!(
            fetch,
            self.precheck_label_folders(&id.folder, labels_deadline)
        );
        let (enriched, parsed) = fetched?;

        // Bridge reports no labels on messages (no X-GM-LABELS): they are found in the Labels/ folders, after the
        // lock above is released. A slow fetch still leaves time to answer from the folders already checked.
        let labels_deadline =
            labels_deadline.max(Instant::now() + Duration::from_millis(LABEL_ANSWER_MIN_MS));
        let timer = crate::simple_imap::PhaseTimer::start(|p| &p.labels_ms);
        let labels = self
            .resolve_message_labels(
                enriched.message_id.as_deref(),
                &id.folder,
                &prechecked,
                labels_deadline,
            )
            .await;
        drop(timer);
        let labels_done = started.elapsed();
        let text = body_text(&parsed)
            .or_else(|| pmb_core::helpers::html_to_markdown(parsed.html.as_deref()));
        let ms = |d: Duration| d.as_millis() as u64;
        // PROTONMAIL_DEBUG: where a single-message read spends its time (get_logs).
        if crate::simple_imap::conn::trace_enabled() {
            logger().debug(
                "Email read timings",
                "IMAPService",
                Some(json!({
                    "emailId": email_id,
                    "sourceBytes": phases.2,
                    "fetchMs": ms(phases.0),
                    "parseMs": ms(phases.1.saturating_sub(phases.0)),
                    "labelsMs": ms(labels_done.saturating_sub(phases.1)),
                    "textMs": ms(started.elapsed().saturating_sub(labels_done)),
                })),
            );
        }
        let detail = EmailDetail {
            summary: EmailSummary {
                labels: if labels.labels.is_empty() {
                    enriched.labels.clone()
                } else {
                    labels.labels
                },
                ..enriched
            },
            labels_complete: (!labels.complete).then_some(false),
            text: self.maybe_shorten_links(text),
            html: Some(match &parsed.html {
                Some(html) => HtmlBody::Html(html.clone()),
                None => HtmlBody::Absent(false),
            }),
            headers: parsed.headers.clone(),
        };
        self.cache_message(&detail.summary);
        Ok((detail, parsed))
    }

    // ---- flags -----------------------------------------------------------------------------------------------------

    /// Re-reads the flags after a STORE: flags the server dropped, and a UID that never existed (STORE succeeds
    /// silently on nothing).
    async fn verify_flags(
        mailbox: &mut Mailbox<'_>,
        uid: u32,
        expected: &[String],
        expect_present: bool,
    ) -> Result<Vec<String>> {
        let Some(message) = mailbox.fetch_one(uid, "(UID FLAGS)").await? else {
            let path = mailbox
                .selected
                .as_ref()
                .map_or("mailbox".to_owned(), |s| s.path.clone());
            return Err(MailError::failed(format!(
                "Email not found for uid {uid} in {path}"
            )));
        };
        let actual: HashSet<String> = message
            .flags
            .unwrap_or_default()
            .iter()
            .map(|f| f.to_lowercase())
            .collect();
        Ok(expected
            .iter()
            .filter(|flag| actual.contains(&flag.to_lowercase()) != expect_present)
            .cloned()
            .collect())
    }

    async fn set_flag(
        &self,
        email_id: &str,
        flag: &str,
        on: bool,
        uid_validity: Option<&str>,
        timeout_message: String,
    ) -> Result<(String, u32, Vec<String>)> {
        let id = parse_email_id(email_id)?;
        // The id's own UIDVALIDITY protects the call; the parameter only tightens it.
        let expected = uid_validity.map(str::to_owned).or(id.uid_validity.clone());
        let flags = vec![flag.to_owned()];
        let not_applied = self
            .with_timeout(
                async {
                    let mut mailbox = self.with_mailbox(&id.folder, false).await?;
                    mailbox.assert_uid_validity(expected.as_deref())?;
                    mailbox
                        .store(&id.uid.to_string(), if on { '+' } else { '-' }, &flags)
                        .await?;
                    Self::verify_flags(&mut mailbox, id.uid, &flags, on).await
                },
                BULK_ITEM_TIMEOUT_MS,
                &timeout_message,
            )
            .await?;
        Ok((id.folder, id.uid, not_applied))
    }

    pub async fn mark_email_read(
        &self,
        email_id: &str,
        is_read: bool,
        uid_validity: Option<&str>,
    ) -> Result<MarkReadResult> {
        let (folder, uid, not_applied) = self
            .set_flag(
                email_id,
                "\\Seen",
                is_read,
                uid_validity,
                format!(
                    "Timed out after {BULK_ITEM_TIMEOUT_MS}ms marking email read for {email_id}"
                ),
            )
            .await?;
        // Only what the server confirmed is cached; \Seen changes the unread count.
        if not_applied.is_empty() {
            self.invalidate_folder_counts();
            self.update_cached_message(email_id, |email| email.is_read = is_read);
        }
        Ok(MarkReadResult {
            email_id: email_id.to_owned(),
            folder,
            uid,
            is_read,
            not_applied,
        })
    }

    pub async fn star_email(
        &self,
        email_id: &str,
        is_starred: bool,
        uid_validity: Option<&str>,
    ) -> Result<StarResult> {
        let (folder, uid, not_applied) = self
            .set_flag(
                email_id,
                "\\Flagged",
                is_starred,
                uid_validity,
                format!("Timed out after {BULK_ITEM_TIMEOUT_MS}ms starring email {email_id}"),
            )
            .await?;
        if not_applied.is_empty() {
            self.update_cached_message(email_id, |email| email.is_starred = is_starred);
        }
        Ok(StarResult {
            email_id: email_id.to_owned(),
            folder,
            uid,
            is_starred,
            not_applied,
        })
    }

    pub async fn update_message_flags(
        &self,
        email_id: &str,
        flags_to_add: &[String],
        flags_to_remove: &[String],
        uid_validity: Option<&str>,
    ) -> Result<FlagsResult> {
        let id = parse_email_id(email_id)?;
        let expected = uid_validity.map(str::to_owned).or(id.uid_validity.clone());
        let not_applied = self
            .with_timeout(
                async {
                    let mut mailbox = self.with_mailbox(&id.folder, false).await?;
                    mailbox.assert_uid_validity(expected.as_deref())?;
                    let uid = id.uid.to_string();
                    mailbox.store(&uid, '+', flags_to_add).await?;
                    mailbox.store(&uid, '-', flags_to_remove).await?;
                    let mut missing = Vec::new();
                    if !flags_to_add.is_empty() {
                        missing.extend(
                            Self::verify_flags(&mut mailbox, id.uid, flags_to_add, true).await?,
                        );
                    }
                    if !flags_to_remove.is_empty() {
                        missing.extend(
                            Self::verify_flags(&mut mailbox, id.uid, flags_to_remove, false)
                                .await?,
                        );
                    }
                    Ok(missing)
                },
                BULK_ITEM_TIMEOUT_MS,
                &format!("Timed out after {BULK_ITEM_TIMEOUT_MS}ms updating flags for {email_id}"),
            )
            .await?;
        if flags_to_add
            .iter()
            .chain(flags_to_remove)
            .any(|f| f.eq_ignore_ascii_case("\\seen"))
        {
            self.invalidate_folder_counts();
        }
        // Arbitrary flags cannot be merged into a cached summary: drop it, so the next read is fresh.
        let applied_something = flags_to_add
            .iter()
            .chain(flags_to_remove)
            .any(|f| !not_applied.contains(f));
        if applied_something {
            self.uncache_message(email_id);
        }
        Ok(FlagsResult {
            email_id: email_id.to_owned(),
            added: flags_to_add.to_vec(),
            removed: flags_to_remove.to_vec(),
            not_applied,
        })
    }

    // ---- moving and deleting ---------------------------------------------------------------------------------------

    pub async fn move_email(
        &self,
        email_id: &str,
        target_folder: &str,
        uid_validity: Option<&str>,
    ) -> Result<MoveResult> {
        let id = parse_email_id(email_id)?;
        let expected = uid_validity.map(str::to_owned).or(id.uid_validity.clone());
        let bound = self.move_bound(BULK_ITEM_TIMEOUT_MS);
        let mut message_ids = HashMap::new();
        let outcome = tokio::time::timeout(Duration::from_millis(bound), async {
            let mut mailbox = self.with_mailbox(&id.folder, false).await?;
            mailbox.assert_uid_validity(expected.as_deref())?;
            let uid = id.uid.to_string();
            message_ids = Self::message_ids(&mut mailbox, &uid).await;
            let moved = mailbox.move_messages(&uid, target_folder).await?;
            let target_uid = moved.get(&id.uid).copied();
            // MOVE of a UID that matches nothing succeeds silently; with UIDPLUS the missing COPYUID entry
            // shows it. Without UIDPLUS there is no such signal.
            if target_uid.is_none() && mailbox.uidplus {
                return Err(MailError::failed(format!(
                    "Email not found for id {email_id}"
                )));
            }
            // The new id carries the target's own UIDVALIDITY; best effort.
            let validity = match target_uid {
                Some(_) => mailbox
                    .status(target_folder, "UIDVALIDITY")
                    .await
                    .ok()
                    .and_then(|s| s.uid_validity)
                    .map(|v| v.to_string()),
                None => None,
            };
            Ok((target_uid, validity))
        })
        .await;
        let (target_uid, target_validity) = match outcome {
            Ok(result) => result?,
            Err(_) => {
                let timed_out =
                    format!("Timed out after {bound}ms moving email {email_id} to {target_folder}");
                let checked = self
                    .check_timed_out_move(&id.folder, &[id.uid], &message_ids, target_folder)
                    .await;
                match checked.as_deref() {
                    Ok([TimedOutMove::Moved { uid, validity }]) => (Some(*uid), validity.clone()),
                    Ok([TimedOutMove::NotMoved]) => {
                        return Err(MailError::failed(not_moved_message(&timed_out, &id.folder)));
                    }
                    _ => {
                        return Err(MailError::failed(unknown_move_message(
                            &timed_out, &checked,
                        )));
                    }
                }
            }
        };
        let cached = self.uncache_message(email_id);
        let target_email_id = target_uid
            .filter(|uid| *uid != 0)
            .map(|uid| create_email_id(target_folder, uid, target_validity.as_deref()));
        if let (Some(cached), Some(uid), Some(new_id)) = (cached, target_uid, &target_email_id) {
            self.cache_message(&EmailSummary {
                id: new_id.clone(),
                folder: target_folder.to_owned(),
                uid,
                ..cached
            });
        }
        self.invalidate_folder_counts();
        self.touch_sync();
        Ok(MoveResult {
            email_id: email_id.to_owned(),
            source_email_id: email_id.to_owned(),
            from_folder: id.folder,
            target_folder: target_folder.to_owned(),
            uid: id.uid,
            target_uid,
            target_email_id,
        })
    }

    /// The Message-IDs of `set` in the open folder, read before a MOVE so a timed-out one can be found in its target.
    /// Best effort: a message without one is only checked in its source.
    async fn message_ids(mailbox: &mut Mailbox<'_>, set: &str) -> HashMap<u32, String> {
        mailbox
            .fetch(set, "(UID ENVELOPE)", true)
            .await
            .unwrap_or_default()
            .into_iter()
            .filter_map(|m| Some((m.uid, m.envelope?.message_id?)))
            .collect()
    }

    /// What a MOVE of `uids` from `folder` to `target` that timed out did to each, in order. Read on a read
    /// connection, which never waits behind the abandoned MOVE past READ_SETTLE_MS (ADR-025, ADR-027), within
    /// MOVE_CHECK_MS. It never sends the MOVE again: a second one could move twice.
    pub(crate) async fn check_timed_out_move(
        &self,
        folder: &str,
        uids: &[u32],
        message_ids: &HashMap<u32, String>,
        target: &str,
    ) -> Result<Vec<TimedOutMove>> {
        let check = async {
            let still = {
                let mut mailbox = self.with_read_mailbox(folder).await?;
                mailbox.search(&format!("UID {}", uid_set(uids))).await?
            };
            let mut found = HashMap::new();
            let gone: Vec<(u32, &String)> = uids
                .iter()
                .filter(|uid| !still.contains(uid))
                .filter_map(|uid| message_ids.get(uid).map(|m| (*uid, m)))
                .collect();
            let mut validity = None;
            if !gone.is_empty() {
                let mut mailbox = self.with_read_mailbox(target).await?;
                validity = mailbox.uid_validity();
                for (uid, message_id) in gone {
                    // A copy already in the target has a lower UID: the moved one is the newest.
                    let hits = mailbox
                        .search(&header_search("Message-ID", message_id))
                        .await?;
                    if let Some(&target_uid) = hits.last() {
                        found.insert(uid, target_uid);
                    }
                }
            }
            Ok(uids
                .iter()
                .map(|uid| match found.get(uid) {
                    _ if still.contains(uid) => TimedOutMove::NotMoved,
                    Some(&target_uid) => TimedOutMove::Moved {
                        uid: target_uid,
                        validity: validity.clone(),
                    },
                    None => TimedOutMove::Unknown,
                })
                .collect())
        };
        tokio::time::timeout(Duration::from_millis(MOVE_CHECK_MS), check)
            .await
            .unwrap_or_else(|_| {
                Err(MailError::failed(format!(
                    "the check took over {MOVE_CHECK_MS}ms"
                )))
            })
    }

    pub async fn archive_email(
        &self,
        email_id: &str,
        uid_validity: Option<&str>,
    ) -> Result<MoveResult> {
        let target = self
            .resolve_special_folder("\\Archive", &["Archive", "All Mail"])
            .await?;
        self.move_email(email_id, &target, uid_validity).await
    }

    pub async fn trash_email(
        &self,
        email_id: &str,
        uid_validity: Option<&str>,
    ) -> Result<MoveResult> {
        let target = self.resolve_special_folder("\\Trash", &["Trash"]).await?;
        self.move_email(email_id, &target, uid_validity).await
    }

    pub async fn restore_email(
        &self,
        email_id: &str,
        target_folder: Option<&str>,
        uid_validity: Option<&str>,
    ) -> Result<MoveResult> {
        let destination = match target_folder.map(str::trim).filter(|t| !t.is_empty()) {
            Some(target) => target.to_owned(),
            None => self.resolve_special_folder("\\Inbox", &["INBOX"]).await?,
        };
        self.move_email(email_id, &destination, uid_validity).await
    }

    pub async fn delete_email(
        &self,
        email_id: &str,
        uid_validity: Option<&str>,
    ) -> Result<DeleteEmailResult> {
        let id = parse_email_id(email_id)?;
        let expected = uid_validity.map(str::to_owned).or(id.uid_validity.clone());
        self.with_timeout(
            async {
                let mut mailbox = self.with_mailbox(&id.folder, false).await?;
                mailbox.assert_uid_validity(expected.as_deref())?;
                // EXPUNGE "succeeds" on a UID that matches nothing; deletion is irreversible, so check first.
                if mailbox.fetch_one(id.uid, "(UID)").await?.is_none() {
                    return Err(MailError::failed(format!(
                        "Email not found for id {email_id}"
                    )));
                }
                mailbox.delete_messages(&id.uid.to_string()).await
            },
            BULK_ITEM_TIMEOUT_MS,
            &format!("Timed out after {BULK_ITEM_TIMEOUT_MS}ms deleting email {email_id}"),
        )
        .await?;
        self.uncache_message(email_id);
        self.invalidate_folder_counts();
        self.touch_sync();
        Ok(DeleteEmailResult {
            email_id: email_id.to_owned(),
            folder: id.folder,
            uid: id.uid,
            deleted: true,
        })
    }

    pub async fn update_message_labels(
        &self,
        email_id: &str,
        labels_to_add: &[String],
        labels_to_remove: &[String],
        uid_validity: Option<&str>,
    ) -> Result<LabelsResult> {
        let id = parse_email_id(email_id)?;
        let expected = uid_validity.map(str::to_owned).or(id.uid_validity.clone());
        let uid = id.uid.to_string();
        // The Message-ID finds the copy in a label folder; reading it is also the existence check (COPY of a UID that
        // matches nothing succeeds silently).
        let found = self
            .with_timeout(
                async {
                    let mut mailbox = self.with_mailbox(&id.folder, true).await?;
                    mailbox.assert_uid_validity(expected.as_deref())?;
                    Ok(mailbox
                        .fetch_one(id.uid, "(UID ENVELOPE)")
                        .await?
                        .map(|m| m.envelope.and_then(|e| e.message_id)))
                },
                BULK_ITEM_TIMEOUT_MS,
                &format!(
                    "Timed out after {BULK_ITEM_TIMEOUT_MS}ms checking existence of {email_id}"
                ),
            )
            .await?;
        let Some(message_id) = found else {
            return Err(MailError::failed(format!(
                "Email not found for id {email_id}"
            )));
        };
        let label_folder = |label: &str| {
            if label.starts_with("Labels/") {
                label.to_owned()
            } else {
                format!("Labels/{label}")
            }
        };
        let (mut added, mut removed, mut not_found, mut failed) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for label in labels_to_add {
            let target = label_folder(label);
            let copied = self
                .with_timeout(
                    async {
                        let mut mailbox = self.with_mailbox(&id.folder, false).await?;
                        mailbox.copy_messages(&uid, &target).await.map(drop)
                    },
                    BULK_ITEM_TIMEOUT_MS,
                    &format!(
                        "Timed out after {BULK_ITEM_TIMEOUT_MS}ms copying {email_id} to {target}"
                    ),
                )
                .await;
            match copied {
                Ok(()) => added.push(target),
                Err(_) => {
                    not_found.push(target.clone());
                    failed.push(target);
                }
            }
        }
        for label in labels_to_remove {
            let target = label_folder(label);
            let Some(message_id) = message_id.as_deref() else {
                not_found.push(target);
                continue;
            };
            let deleted = self
                .with_timeout(
                    async {
                        let mut mailbox = self.with_mailbox(&target, false).await?;
                        let uids = mailbox
                            .search(&header_search("Message-ID", message_id))
                            .await?;
                        let Some(label_uid) = uids.first() else {
                            return Ok(false);
                        };
                        mailbox.delete_messages(&label_uid.to_string()).await?;
                        Ok(true)
                    },
                    BULK_ITEM_TIMEOUT_MS,
                    &format!(
                        "Timed out after {BULK_ITEM_TIMEOUT_MS}ms removing {email_id} from {target}"
                    ),
                )
                .await;
            match deleted {
                Ok(true) => removed.push(target),
                _ => not_found.push(target),
            }
        }
        if !added.is_empty() || !removed.is_empty() {
            self.invalidate_folder_counts();
        }
        Ok(LabelsResult {
            email_id: email_id.to_owned(),
            added,
            removed,
            not_found,
            failed_labels: (!failed.is_empty()).then_some(failed),
        })
    }

    pub async fn empty_folder(&self, folder: &str) -> Result<EmptyFolderResult> {
        if trim_slashes(folder, true).trim().to_uppercase() == "INBOX" {
            return Err(MailError::failed(
                "emptyFolder cannot be used on INBOX. Move messages to Trash first.",
            ));
        }
        let (uids, validity) = self
            .with_timeout(
                async {
                    let mut mailbox = self.with_mailbox(folder, true).await?;
                    let validity = mailbox.uid_validity();
                    Ok((mailbox.search("ALL").await?, validity))
                },
                BULK_ITEM_TIMEOUT_MS,
                &format!(
                    "Timed out after {BULK_ITEM_TIMEOUT_MS}ms listing messages to empty in {folder}"
                ),
            )
            .await?;
        if uids.is_empty() {
            return Ok(EmptyFolderResult {
                folder: folder.to_owned(),
                deleted: 0,
            });
        }
        self.with_timeout(
            async {
                let mut mailbox = self.with_mailbox(folder, false).await?;
                // Listed under one lock, deleted under another: a folder recreated in between has other messages.
                mailbox.assert_uid_validity(validity.as_deref())?;
                mailbox.delete_messages(&uid_set(&uids)).await
            },
            BULK_ITEM_TIMEOUT_MS,
            &format!("Timed out after {BULK_ITEM_TIMEOUT_MS}ms emptying folder {folder}"),
        )
        .await?;
        for uid in &uids {
            self.uncache_message(&create_email_id(folder, *uid, validity.as_deref()));
        }
        self.invalidate_folder_counts();
        Ok(EmptyFolderResult {
            folder: folder.to_owned(),
            deleted: uids.len() as u64,
        })
    }

    // ---- bulk ------------------------------------------------------------------------------------------------------

    /// The UIDs a bulk operation acts on, resolved once so its preview and its real run act on the same set. Bad,
    /// wrong-folder and stale ids are left out (reported separately by the caller), never fail the batch.
    pub async fn resolve_uids_for_bulk_op(
        &self,
        folder: &str,
        email_ids: Option<&[String]>,
        match_: Option<&Value>,
        current_uid_validity: Option<&str>,
    ) -> Result<Vec<u32>> {
        match (email_ids, match_) {
            (Some(_), Some(_)) => {
                return Err(MailError::failed(
                    "Provide either emailIds or match, not both",
                ));
            }
            (None, None) => return Err(MailError::failed("Provide either emailIds or match")),
            (Some(ids), None) => {
                let validity = match current_uid_validity {
                    Some(v) => Some(v.to_owned()),
                    None => self.get_mailbox_uid_validity(folder).await?,
                };
                return Ok(ids
                    .iter()
                    .filter_map(|id| parse_email_id(id).ok())
                    .filter(|p| {
                        p.folder == folder
                            && p.uid_validity
                                .as_deref()
                                .is_none_or(|v| Some(v) == validity.as_deref())
                    })
                    .map(|p| p.uid)
                    .collect());
            }
            (None, Some(_)) => {}
        }
        let search_input = normalize_bulk_match(match_.unwrap_or(&Value::Null), folder)?;
        let query = build_search_query(&search_input)?;
        match self
            .search_for_bulk(folder, &query, &search_input, current_uid_validity)
            .await
        {
            Err(error) if error.is_no_connection() => {
                self.drop_connection().await;
                self.search_for_bulk(folder, &query, &search_input, current_uid_validity)
                    .await
            }
            other => other,
        }
    }

    async fn search_for_bulk(
        &self,
        folder: &str,
        query: &str,
        input: &SearchEmailsInput,
        current_uid_validity: Option<&str>,
    ) -> Result<Vec<u32>> {
        let mut mailbox = self.with_mailbox(folder, true).await?;
        // The folder may have been recreated since the caller read its UIDVALIDITY.
        mailbox.assert_uid_validity(current_uid_validity)?;
        self.search_uids(&mut mailbox, query, input).await
    }

    fn dry_run(total: usize) -> BulkOperationResult {
        BulkOperationResult {
            dry_run: true,
            total: total as u64,
            succeeded: 0,
            failed: 0,
            not_found: 0,
            results: Vec::new(),
            undo: None,
        }
    }

    fn entry(uid: u32, email_id: String, error: Option<String>) -> BulkOperationEntry {
        BulkOperationEntry {
            uid,
            email_id,
            ok: error.is_none(),
            error,
            not_applied: None,
            target_email_id: None,
        }
    }

    async fn bulk_uids(&self, folder: &str, input: &BulkInput) -> Result<Vec<u32>> {
        match &input.resolved_uids {
            Some(uids) => Ok(uids.clone()),
            None => {
                self.with_timeout(
                    self.resolve_uids_for_bulk_op(
                        folder,
                        input.email_ids.as_deref(),
                        input.match_.as_ref(),
                        None,
                    ),
                    BULK_BATCH_TIMEOUT_MS,
                    &format!(
                        "Timed out after {BULK_BATCH_TIMEOUT_MS}ms finding the messages in {folder}; nothing was changed."
                    ),
                )
                .await
            }
        }
    }

    fn bulk_folder(input: &BulkInput) -> String {
        input
            .folder
            .as_deref()
            .map(str::trim)
            .filter(|f| !f.is_empty())
            .unwrap_or("INBOX")
            .to_owned()
    }

    pub async fn bulk_move(&self, input: &BulkInput) -> Result<BulkOperationResult> {
        let folder = Self::bulk_folder(input);
        let uids = self.bulk_uids(&folder, input).await?;
        if input.dry_run {
            return Ok(Self::dry_run(uids.len()));
        }
        let mut results = Vec::new();
        let (mut succeeded, mut failed) = (0u64, 0u64);
        if !uids.is_empty() {
            let set = uid_set(&uids);
            let mut source_validity: Option<String> = None;
            let mut message_ids = HashMap::new();
            let bound = self.move_bound(BULK_BATCH_TIMEOUT_MS);
            let outcome = tokio::time::timeout(Duration::from_millis(bound), async {
                let mut mailbox = self.with_mailbox(&folder, false).await?;
                source_validity = mailbox.uid_validity();
                mailbox.assert_uid_validity(input.uid_validity.as_deref())?;
                message_ids = Self::message_ids(&mut mailbox, &set).await;
                let map = mailbox.move_messages(&set, &input.target_folder).await?;
                let uidplus = mailbox.uidplus;
                let target_validity = if map.is_empty() {
                    None
                } else {
                    mailbox
                        .status(&input.target_folder, "UIDVALIDITY")
                        .await
                        .ok()
                        .and_then(|s| s.uid_validity)
                        .map(|v| v.to_string())
                };
                Ok((map, uidplus, target_validity))
            })
            .await;
            let outcome = match outcome {
                Ok(result) => result,
                Err(_) => {
                    let timed_out = format!(
                        "Timed out after {bound}ms moving uid set {set} to {}",
                        input.target_folder
                    );
                    let checked = self
                        .check_timed_out_move(&folder, &uids, &message_ids, &input.target_folder)
                        .await;
                    for (uid, outcome) in uids.iter().zip(checked.as_deref().unwrap_or_default()) {
                        let email_id = create_email_id(&folder, *uid, source_validity.as_deref());
                        let mut entry = Self::entry(*uid, email_id.clone(), None);
                        match outcome {
                            TimedOutMove::Moved {
                                uid: target,
                                validity,
                            } => {
                                self.uncache_message(&email_id);
                                entry.target_email_id = Some(create_email_id(
                                    &input.target_folder,
                                    *target,
                                    validity.as_deref(),
                                ));
                                succeeded += 1;
                            }
                            TimedOutMove::NotMoved => {
                                entry = Self::entry(
                                    *uid,
                                    email_id,
                                    Some(not_moved_message(
                                        &format!("{timed_out} (uid {uid})"),
                                        &folder,
                                    )),
                                );
                                failed += 1;
                            }
                            TimedOutMove::Unknown => {
                                entry = Self::entry(
                                    *uid,
                                    email_id,
                                    Some(unknown_move_message(&timed_out, &checked)),
                                );
                                failed += 1;
                            }
                        }
                        results.push(entry);
                    }
                    Err(MailError::failed(unknown_move_message(
                        &timed_out, &checked,
                    )))
                }
            };
            match outcome {
                Ok((map, uidplus, target_validity)) => {
                    for uid in &uids {
                        let email_id = create_email_id(&folder, *uid, source_validity.as_deref());
                        // With UIDPLUS a UID missing from COPYUID was not moved (MOVE succeeds silently on nothing).
                        if uidplus && !map.contains_key(uid) {
                            results.push(Self::entry(
                                *uid,
                                email_id,
                                Some(format!("Email not found for uid {uid}")),
                            ));
                            failed += 1;
                            continue;
                        }
                        self.uncache_message(&email_id);
                        let mut entry = Self::entry(*uid, email_id, None);
                        entry.target_email_id = map.get(uid).map(|t| {
                            create_email_id(&input.target_folder, *t, target_validity.as_deref())
                        });
                        results.push(entry);
                        succeeded += 1;
                    }
                }
                // A timed-out MOVE's check already gave each its entry.
                Err(_) if !results.is_empty() => {}
                Err(error) => {
                    let message = bulk_execution_error_message(&error);
                    for uid in &uids {
                        let email_id = create_email_id(&folder, *uid, source_validity.as_deref());
                        results.push(Self::entry(*uid, email_id, Some(message.clone())));
                        failed += 1;
                    }
                }
            }
        }
        if succeeded > 0 {
            self.invalidate_folder_counts();
        }
        self.touch_sync();
        Ok(BulkOperationResult {
            dry_run: false,
            total: uids.len() as u64,
            succeeded,
            failed,
            not_found: 0,
            results,
            undo: None,
        })
    }

    pub async fn bulk_delete(&self, input: &BulkInput) -> Result<BulkOperationResult> {
        let folder = Self::bulk_folder(input);
        let uids = self.bulk_uids(&folder, input).await?;
        if input.dry_run {
            return Ok(Self::dry_run(uids.len()));
        }
        // A Trash that cannot be found is an error, never a silent permanent delete.
        let trash = if input.permanent {
            None
        } else {
            Some(
                self.resolve_special_folder("\\Trash", &["Trash", "INBOX.Trash"])
                    .await?,
            )
        };
        let mut results = Vec::new();
        let (mut succeeded, mut failed) = (0u64, 0u64);
        if !uids.is_empty() {
            let set = uid_set(&uids);
            let mut validity: Option<String> = None;
            let delete = async {
                match &trash {
                    None => {
                        // Permanent: EXPUNGE says nothing per UID, so which exist is checked before.
                        let existing: HashSet<u32> = {
                            let mut mailbox = self.with_mailbox(&folder, true).await?;
                            validity = mailbox.uid_validity();
                            mailbox
                                .search(&format!("UID {set}"))
                                .await?
                                .into_iter()
                                .collect()
                        };
                        let mut mailbox = self.with_mailbox(&folder, false).await?;
                        mailbox.assert_uid_validity(input.uid_validity.as_deref())?;
                        mailbox.delete_messages(&set).await?;
                        Ok(existing)
                    }
                    Some(trash) => {
                        let mut mailbox = self.with_mailbox(&folder, false).await?;
                        validity = mailbox.uid_validity();
                        mailbox.assert_uid_validity(input.uid_validity.as_deref())?;
                        let map = mailbox.move_messages(&set, trash).await?;
                        Ok(if mailbox.uidplus {
                            map.keys().copied().collect()
                        } else {
                            uids.iter().copied().collect()
                        })
                    }
                }
            };
            let outcome: Result<HashSet<u32>> = self
                .with_timeout(
                    delete,
                    BULK_BATCH_TIMEOUT_MS,
                    &format!(
                        "Timed out after {BULK_BATCH_TIMEOUT_MS}ms deleting uid set {set} in {folder}. The outcome is unknown: the server may have completed the delete, so check the folder before retrying."
                    ),
                )
                .await;
            match outcome {
                Ok(existing) => {
                    for uid in &uids {
                        let email_id = create_email_id(&folder, *uid, validity.as_deref());
                        if !existing.contains(uid) {
                            results.push(Self::entry(
                                *uid,
                                email_id,
                                Some(format!("Email not found for uid {uid}")),
                            ));
                            failed += 1;
                            continue;
                        }
                        self.uncache_message(&email_id);
                        results.push(Self::entry(*uid, email_id, None));
                        succeeded += 1;
                    }
                }
                Err(error) => {
                    let message = bulk_execution_error_message(&error);
                    for uid in &uids {
                        let email_id = create_email_id(&folder, *uid, validity.as_deref());
                        results.push(Self::entry(*uid, email_id, Some(message.clone())));
                        failed += 1;
                    }
                }
            }
        }
        if succeeded > 0 {
            self.invalidate_folder_counts();
        }
        self.touch_sync();
        Ok(BulkOperationResult {
            dry_run: false,
            total: uids.len() as u64,
            succeeded,
            failed,
            not_found: 0,
            results,
            undo: None,
        })
    }

    pub async fn bulk_update_flags(&self, input: &BulkInput) -> Result<BulkOperationResult> {
        let folder = Self::bulk_folder(input);
        let uids = self.bulk_uids(&folder, input).await?;
        if input.dry_run {
            return Ok(Self::dry_run(uids.len()));
        }
        let (add, remove) = (&input.flags_to_add, &input.flags_to_remove);
        let mut results = Vec::new();
        let (mut succeeded, mut failed) = (0u64, 0u64);
        if !uids.is_empty() {
            let set = uid_set(&uids);
            let mut validity: Option<String> = None;
            let update = async {
                let mut mailbox = self.with_mailbox(&folder, false).await?;
                validity = mailbox.uid_validity();
                mailbox.assert_uid_validity(input.uid_validity.as_deref())?;
                mailbox.store(&set, '+', add).await?;
                mailbox.store(&set, '-', remove).await?;
                Ok(mailbox
                    .fetch(&set, "(UID FLAGS)", true)
                    .await?
                    .into_iter()
                    .map(|message| {
                        let actual: HashSet<String> = message
                            .flags
                            .unwrap_or_default()
                            .iter()
                            .map(|f| f.to_lowercase())
                            .collect();
                        let not_applied: Vec<String> = add
                            .iter()
                            .filter(|f| !actual.contains(&f.to_lowercase()))
                            .chain(remove.iter().filter(|f| actual.contains(&f.to_lowercase())))
                            .cloned()
                            .collect();
                        (message.uid, not_applied)
                    })
                    .collect())
            };
            // Setting a flag twice is harmless: a timeout here can simply be retried.
            let outcome: Result<HashMap<u32, Vec<String>>> = self
                .with_timeout(
                    update,
                    BULK_BATCH_TIMEOUT_MS,
                    &format!(
                        "Timed out after {BULK_BATCH_TIMEOUT_MS}ms updating flags of uid set {set} in {folder}; the flags may be partly set, and repeating the call is safe."
                    ),
                )
                .await;
            match outcome {
                Ok(not_applied_by_uid) => {
                    for uid in &uids {
                        let email_id = create_email_id(&folder, *uid, validity.as_deref());
                        // Absent from the FETCH: STORE silently did nothing to a UID that does not exist.
                        let Some(not_applied) = not_applied_by_uid.get(uid) else {
                            results.push(Self::entry(
                                *uid,
                                email_id,
                                Some(format!("Email not found for uid {uid}")),
                            ));
                            failed += 1;
                            continue;
                        };
                        let mut entry = Self::entry(*uid, email_id, None);
                        entry.not_applied = Some(not_applied.clone());
                        results.push(entry);
                        succeeded += 1;
                    }
                }
                Err(error) => {
                    let message = bulk_execution_error_message(&error);
                    for uid in &uids {
                        let email_id = create_email_id(&folder, *uid, validity.as_deref());
                        results.push(Self::entry(*uid, email_id, Some(message.clone())));
                        failed += 1;
                    }
                }
            }
        }
        if succeeded > 0
            && add
                .iter()
                .chain(remove)
                .any(|f| f.eq_ignore_ascii_case("\\seen"))
        {
            self.invalidate_folder_counts();
        }
        Ok(BulkOperationResult {
            dry_run: false,
            total: uids.len() as u64,
            succeeded,
            failed,
            not_found: 0,
            results,
            undo: None,
        })
    }

    pub async fn bulk_update_labels(&self, input: &BulkInput) -> Result<BulkOperationResult> {
        let folder = Self::bulk_folder(input);
        let uids = self.bulk_uids(&folder, input).await?;
        if input.dry_run {
            return Ok(Self::dry_run(uids.len()));
        }
        // Labels go per message, each under its own lock: a generation change caught on one aborts the rest.
        let validity = match &input.uid_validity {
            Some(v) => Some(v.clone()),
            None => self.get_mailbox_uid_validity(&folder).await.ok().flatten(),
        };
        let mut results = Vec::new();
        let (mut succeeded, mut failed) = (0u64, 0u64);
        let mut aborted = false;
        let steps = 2 + input.labels_to_add.len() + input.labels_to_remove.len();
        let label_item_budget_ms = BULK_ITEM_TIMEOUT_MS * steps as u64;
        for uid in &uids {
            let email_id = create_email_id(&folder, *uid, validity.as_deref());
            if aborted {
                results.push(Self::entry(
                    *uid,
                    email_id,
                    Some(bulk_execution_error_message(&MailError::failed(
                        UID_VALIDITY_MISMATCH_ERROR,
                    ))),
                ));
                failed += 1;
                continue;
            }
            let outcome = self
                .with_timeout(
                    self.update_message_labels(
                        &email_id,
                        &input.labels_to_add,
                        &input.labels_to_remove,
                        validity.as_deref(),
                    ),
                    // Each step inside (the existence check, each label's copy or removal) has its own bound and
                    // message; this one only catches what none of them covers, so it never fires first.
                    label_item_budget_ms,
                    &format!(
                        "Timed out after {label_item_budget_ms}ms updating labels for {email_id}"
                    ),
                )
                .await;
            match outcome {
                // A label that did not apply is a failure of the item, not a success.
                Ok(result) if result.failed_labels.as_ref().is_some_and(|f| !f.is_empty()) => {
                    let labels = result.failed_labels.unwrap_or_default().join(", ");
                    results.push(Self::entry(
                        *uid,
                        email_id,
                        Some(format!("Failed to apply: {labels}")),
                    ));
                    failed += 1;
                }
                Ok(_) => {
                    results.push(Self::entry(*uid, email_id, None));
                    succeeded += 1;
                }
                Err(error) => {
                    if error.message == UID_VALIDITY_MISMATCH_ERROR {
                        aborted = true;
                    }
                    results.push(Self::entry(
                        *uid,
                        email_id,
                        Some(bulk_execution_error_message(&error)),
                    ));
                    failed += 1;
                }
            }
        }
        Ok(BulkOperationResult {
            dry_run: false,
            total: uids.len() as u64,
            succeeded,
            failed,
            not_found: 0,
            results,
            undo: None,
        })
    }

    /// Each message's flags and Message-ID before a bulk change; a UID missing from the answer was not found.
    pub async fn snapshot_messages(
        &self,
        folder: &str,
        uids: &[u32],
        uid_validity: Option<&str>,
    ) -> Result<HashMap<u32, MessageSnapshot>> {
        if uids.is_empty() {
            return Ok(HashMap::new());
        }
        self.with_timeout(
            async {
                let mut mailbox = self.with_mailbox(folder, true).await?;
                mailbox.assert_uid_validity(uid_validity)?;
                Ok(mailbox
                    .fetch(&uid_set(uids), "(UID FLAGS ENVELOPE)", true)
                    .await?
                    .into_iter()
                    .map(|m| {
                        (
                            m.uid,
                            MessageSnapshot {
                                flags: m.flags.unwrap_or_default(),
                                message_id: m.envelope.and_then(|e| e.message_id),
                            },
                        )
                    })
                    .collect())
            },
            BULK_BATCH_TIMEOUT_MS,
            &format!(
                "Timed out after {BULK_BATCH_TIMEOUT_MS}ms reading the messages in {folder} before changing them. Nothing was changed."
            ),
        )
        .await
    }

    /// UIDs in `folder` whose Message-ID is `message_id`: how undo finds a moved message again.
    pub async fn find_uids_by_message_id(
        &self,
        folder: &str,
        message_id: &str,
    ) -> Result<Vec<u32>> {
        self.with_timeout(
            async {
                let mut mailbox = self.with_mailbox(folder, true).await?;
                mailbox
                    .search(&header_search("Message-ID", message_id))
                    .await
            },
            BULK_ITEM_TIMEOUT_MS,
            &format!("Timed out after {BULK_ITEM_TIMEOUT_MS}ms looking for a message in {folder}"),
        )
        .await
    }

    pub async fn top_senders(&self, input: &TopSendersInput) -> Result<TopSendersResult> {
        let folder = input
            .folder
            .as_deref()
            .map(str::trim)
            .filter(|f| !f.is_empty())
            .unwrap_or("INBOX")
            .to_owned();
        let scan_limit = input.scan_limit.unwrap_or(5000);
        let top = input.limit.unwrap_or(20);
        let self_address = self.config.smtp.username.to_lowercase();
        let search_input = SearchEmailsInput {
            folder: Some(folder.clone()),
            date_from: input.since.clone(),
            date_to: input.before.clone(),
            ..SearchEmailsInput::default()
        };
        let query = build_search_query(&search_input)?;
        let uids = {
            let mut mailbox = self.with_mailbox(&folder, true).await?;
            self.search_uids(&mut mailbox, &query, &search_input)
                .await?
        };
        let page: Vec<u32> = uids[uids.len().saturating_sub(scan_limit)..].to_vec();
        if page.is_empty() {
            return Ok(TopSendersResult {
                folder,
                scanned: 0,
                senders: Vec::new(),
            });
        }
        let messages = self
            .with_mailbox(&folder, true)
            .await?
            .fetch(&uid_set(&page), FETCH_SUMMARY, true)
            .await?;
        let mut frequency: indexmap::IndexMap<String, SenderFrequency> = indexmap::IndexMap::new();
        for message in messages {
            let Some(first) = message.envelope.as_ref().and_then(|e| e.from.first()) else {
                continue;
            };
            let address = first.address.clone().unwrap_or_default().to_lowercase();
            if address.is_empty() {
                continue;
            }
            // Plus-addressed self mail counts as self too.
            let is_self = is_self_address(Some(&address), Some(&self_address));
            if input.exclude_self && is_self {
                continue;
            }
            frequency
                .entry(address.clone())
                .and_modify(|entry| entry.count += 1)
                .or_insert(SenderFrequency {
                    address,
                    name: first.name.clone(),
                    count: 1,
                    direction: if is_self {
                        SenderDirection::SelfSent
                    } else {
                        SenderDirection::Received
                    },
                });
        }
        let mut senders: Vec<SenderFrequency> = frequency.into_values().collect();
        senders.sort_by_key(|sender| std::cmp::Reverse(sender.count));
        senders.truncate(top);
        Ok(TopSendersResult {
            folder,
            scanned: page.len() as u64,
            senders,
        })
    }

    // ---- threads ---------------------------------------------------------------------------------------------------

    async fn resolve_thread_uids(
        &self,
        message_id: &str,
        across_folders: bool,
    ) -> Result<Vec<(String, u32, String, Option<String>)>> {
        let message_id = validate_thread_message_id(message_id)?;
        // The narrow default is INBOX and Sent, where a thread's own messages live; every folder only on request
        // (a search per folder each for Message-ID and References).
        let folders = if across_folders {
            self.resolve_selectable_folder_paths(20).await?
        } else {
            self.get_folders(false)
                .await?
                .into_iter()
                .filter(|f| f.special_use.as_deref() == Some("\\Sent") || f.path == "INBOX")
                .map(|f| f.path)
                .collect()
        };
        let mut results = Vec::new();
        for folder in folders {
            let found = async {
                let mut mailbox = self.with_mailbox(&folder, true).await?;
                let validity = mailbox.uid_validity();
                let by_id = mailbox
                    .search(&header_search("Message-ID", &message_id))
                    .await
                    .unwrap_or_default();
                let by_refs = mailbox
                    .search(&header_search("References", &message_id))
                    .await
                    .unwrap_or_default();
                Ok::<_, MailError>((validity, by_id, by_refs))
            }
            .await;
            // Inaccessible folders are skipped.
            let Ok((validity, by_id, by_refs)) = found else {
                continue;
            };
            let mut seen = HashSet::new();
            for uid in by_id.into_iter().chain(by_refs) {
                if seen.insert(uid) {
                    // Each match keeps the generation it was found under; its change re-checks exactly that.
                    results.push((
                        folder.clone(),
                        uid,
                        create_email_id(&folder, uid, validity.as_deref()),
                        validity.clone(),
                    ));
                }
            }
        }
        Ok(results)
    }

    pub async fn move_thread(&self, input: &ThreadInput) -> Result<MoveThreadResult> {
        let matches = self
            .resolve_thread_uids(&input.message_id, input.across_folders)
            .await?;
        if input.dry_run {
            return Ok(MoveThreadResult {
                message_id: input.message_id.clone(),
                destination: input.destination.clone(),
                moved: matches.len() as u64,
                not_moved: 0,
                dry_run: true,
                errors: None,
            });
        }
        assert_thread_batch_size(matches.len(), input.max_batch_size)?;
        let (mut moved, mut not_moved, mut errors) = (0u64, 0u64, Vec::new());
        let bound = self.move_bound(BULK_ITEM_TIMEOUT_MS);
        for (folder, uid, email_id, validity) in &matches {
            let mut message_ids = HashMap::new();
            let outcome = tokio::time::timeout(Duration::from_millis(bound), async {
                let mut mailbox = self.with_mailbox(folder, false).await?;
                mailbox.assert_uid_validity(validity.as_deref())?;
                message_ids = Self::message_ids(&mut mailbox, &uid.to_string()).await;
                mailbox
                    .move_messages(&uid.to_string(), &input.destination)
                    .await
                    .map(drop)
            })
            .await;
            let outcome = match outcome {
                Ok(result) => result,
                Err(_) => {
                    let timed_out = format!(
                        "Timed out after {bound}ms moving uid {uid} for thread {} to {}",
                        input.message_id, input.destination
                    );
                    let checked = self
                        .check_timed_out_move(folder, &[*uid], &message_ids, &input.destination)
                        .await;
                    match checked.as_deref() {
                        Ok([TimedOutMove::Moved { .. }]) => Ok(()),
                        Ok([TimedOutMove::NotMoved]) => {
                            Err(MailError::failed(not_moved_message(&timed_out, folder)))
                        }
                        _ => Err(MailError::failed(unknown_move_message(
                            &timed_out, &checked,
                        ))),
                    }
                }
            };
            match outcome {
                Ok(()) => {
                    self.uncache_message(email_id);
                    moved += 1;
                }
                Err(error) => {
                    not_moved += 1;
                    errors.push(describe_thread_failure(folder, *uid, &error));
                }
            }
        }
        if moved > 0 {
            self.invalidate_folder_counts();
        }
        self.touch_sync();
        errors.truncate(10);
        Ok(MoveThreadResult {
            message_id: input.message_id.clone(),
            destination: input.destination.clone(),
            moved,
            not_moved,
            dry_run: false,
            errors: (!errors.is_empty()).then_some(errors),
        })
    }

    pub async fn delete_thread(&self, input: &ThreadInput) -> Result<DeleteThreadResult> {
        let matches = self
            .resolve_thread_uids(&input.message_id, input.across_folders)
            .await?;
        if input.dry_run {
            return Ok(DeleteThreadResult {
                message_id: input.message_id.clone(),
                deleted: matches.len() as u64,
                not_deleted: 0,
                dry_run: true,
                errors: None,
            });
        }
        assert_thread_batch_size(matches.len(), input.max_batch_size)?;
        // A Trash that cannot be found is an error, never a silent permanent delete.
        let trash = if input.permanent {
            None
        } else {
            Some(
                self.resolve_special_folder("\\Trash", &["Trash", "INBOX.Trash"])
                    .await?,
            )
        };
        let (mut deleted, mut errors) = (0u64, Vec::new());
        for (folder, uid, email_id, validity) in &matches {
            let outcome = self
                .with_timeout(
                    async {
                        let mut mailbox = self.with_mailbox(folder, false).await?;
                        mailbox.assert_uid_validity(validity.as_deref())?;
                        match &trash {
                            None => mailbox.delete_messages(&uid.to_string()).await,
                            Some(trash) => mailbox
                                .move_messages(&uid.to_string(), trash)
                                .await
                                .map(drop),
                        }
                    },
                    BULK_ITEM_TIMEOUT_MS,
                    &format!(
                        "Timed out after {BULK_ITEM_TIMEOUT_MS}ms deleting uid {uid} for thread {}",
                        input.message_id
                    ),
                )
                .await;
            match outcome {
                Ok(()) => {
                    self.uncache_message(email_id);
                    deleted += 1;
                }
                Err(error) => errors.push(describe_thread_failure(folder, *uid, &error)),
            }
        }
        if deleted > 0 {
            self.invalidate_folder_counts();
        }
        self.touch_sync();
        let not_deleted = errors.len() as u64;
        errors.truncate(10);
        Ok(DeleteThreadResult {
            message_id: input.message_id.clone(),
            deleted,
            not_deleted,
            dry_run: false,
            errors: (!errors.is_empty()).then_some(errors),
        })
    }

    pub async fn flag_thread(&self, input: &ThreadInput) -> Result<FlagThreadResult> {
        let matches = self
            .resolve_thread_uids(&input.message_id, input.across_folders)
            .await?;
        if input.dry_run {
            return Ok(FlagThreadResult {
                message_id: input.message_id.clone(),
                affected: matches.len() as u64,
                not_affected: 0,
                not_applied: Vec::new(),
                dry_run: true,
                errors: None,
            });
        }
        assert_thread_batch_size(matches.len(), input.max_batch_size)?;
        let (add, remove) = (&input.flags_to_add, &input.flags_to_remove);
        let (mut affected, mut errors, mut all_not_applied) =
            (0u64, Vec::new(), Vec::<String>::new());
        for (folder, uid, _, validity) in &matches {
            let outcome = self
                .with_timeout(
                    async {
                        let mut mailbox = self.with_mailbox(folder, false).await?;
                        mailbox.assert_uid_validity(validity.as_deref())?;
                        mailbox.store(&uid.to_string(), '+', add).await?;
                        mailbox.store(&uid.to_string(), '-', remove).await?;
                        let mut missing = Vec::new();
                        if !add.is_empty() {
                            missing
                                .extend(Self::verify_flags(&mut mailbox, *uid, add, true).await?);
                        }
                        if !remove.is_empty() {
                            missing.extend(
                                Self::verify_flags(&mut mailbox, *uid, remove, false).await?,
                            );
                        }
                        Ok(missing)
                    },
                    BULK_ITEM_TIMEOUT_MS,
                    &format!(
                        "Timed out after {BULK_ITEM_TIMEOUT_MS}ms flagging uid {uid} for thread {}",
                        input.message_id
                    ),
                )
                .await;
            match outcome {
                Ok(missing) => {
                    all_not_applied.extend(missing);
                    affected += 1;
                }
                Err(error) => errors.push(describe_thread_failure(folder, *uid, &error)),
            }
        }
        if affected > 0
            && add
                .iter()
                .chain(remove)
                .any(|f| f.eq_ignore_ascii_case("\\seen"))
        {
            self.invalidate_folder_counts();
        }
        let mut unique = Vec::new();
        for flag in all_not_applied {
            if !unique.contains(&flag) {
                unique.push(flag);
            }
        }
        let not_affected = errors.len() as u64;
        errors.truncate(10);
        Ok(FlagThreadResult {
            message_id: input.message_id.clone(),
            affected,
            not_affected,
            not_applied: unique,
            dry_run: false,
            errors: (!errors.is_empty()).then_some(errors),
        })
    }

    // ---- sync ------------------------------------------------------------------------------------------------------

    pub async fn sync_emails(&self, input: SyncEmailsInput) -> Result<SyncResult> {
        let snapshot = self.collect_emails_for_index(input).await?;
        Ok(SyncResult {
            synced_at: snapshot.synced_at,
            full: snapshot.full,
            folders: snapshot.folder_stats,
            cached_messages: self.cached_message_count(),
        })
    }

    pub async fn collect_emails_for_index(
        &self,
        mut input: SyncEmailsInput,
    ) -> Result<CollectResult> {
        // The folder list on the background connection: resolving the folders below then needs no interactive one.
        self.background_folder_structure().await?;
        let named = input
            .folder
            .as_deref()
            .is_some_and(|f| !f.trim().is_empty());
        let mut folders = self.resolve_folders(input.folder.as_deref()).await?;
        // A list such as "INBOX,Sent" is shared by every account: a folder this account lacks is skipped (and
        // reported). A single named folder that is missing is still an error.
        let mut skipped_folders = Vec::new();
        if named && folders.len() > 1 {
            let existing: HashSet<String> = self
                .get_folder_structure()
                .await?
                .into_iter()
                .map(|f| f.path)
                .collect();
            skipped_folders = folders
                .iter()
                .filter(|f| !existing.contains(*f))
                .cloned()
                .collect();
            folders.retain(|f| existing.contains(f));
            if folders.is_empty() {
                return Err(MailError::failed(format!(
                    "None of the folders exist: {}",
                    skipped_folders.join(", ")
                )));
            }
        }
        if !named && let Some(checkpoints) = &input.checkpoints {
            // Under a time budget, least recently synced first, so a follow-up call continues where this one stopped.
            let last = |folder: &String| {
                checkpoints
                    .get(folder)
                    .and_then(|c| c.last_sync_at.as_deref())
                    .and_then(pmb_core::dates::parse_js_date)
                    .map_or(0, |d| d.timestamp_millis())
            };
            folders.sort_by_key(last);
        }
        let full = input.full;
        let limit = clamp(input.limit_per_folder, if full { 250 } else { 50 }, 1, 500) as u32;
        let include_attachment_text = input.include_attachment_text != Some(false);
        let synced_at = now_iso();
        let (mut folder_stats, mut emails, mut remaining, mut failed_folders) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());

        for folder in &folders {
            // At least one folder always runs, so a call always makes progress.
            if let Some(deadline) = input.deadline_at
                && !folder_stats.is_empty()
                && now_ms() >= deadline
            {
                remaining.push(folder.clone());
                continue;
            }
            let checkpoint = input
                .checkpoints
                .as_ref()
                .and_then(|c| c.get(folder))
                .cloned();
            let batch = self
                .collect_folder_for_index(
                    folder,
                    full,
                    limit,
                    include_attachment_text,
                    checkpoint.as_ref(),
                    &synced_at,
                )
                .await;
            let (checkpoint, batch_emails) = match batch {
                Ok(batch) => batch,
                // One unreadable folder must not block the rest; a dead connection or bad credentials fail them all,
                // and a named folder is the caller's to hear about.
                Err(error) => {
                    if named
                        || is_likely_authentication_error(&error)
                        || is_likely_connection_error(&error)
                    {
                        return Err(error);
                    }
                    failed_folders.push(FailedFolder {
                        folder: folder.clone(),
                        error: error.message,
                    });
                    continue;
                }
            };
            folder_stats.push(checkpoint.clone());
            match &mut input.on_folder_collected {
                Some(callback) => {
                    callback(FolderBatch {
                        folder: folder.clone(),
                        checkpoint,
                        emails: batch_emails,
                    })
                    .await?
                }
                None => emails.extend(batch_emails),
            }
        }
        self.state().last_sync_at = Some(synced_at.clone());
        // The folder list from LIST (cached, or on the background connection), with this pass's own counts for the
        // folders it opened: no STATUS sweep of every folder after each pass (ADR-029). The index keeps the last
        // counts it had for the others.
        let mut folders = self.background_folder_structure().await?;
        let fresh = |folder: &mut FolderInfo| {
            if let Some(stat) = folder_stats.iter().find(|s| s.folder == folder.path) {
                folder.messages = stat.total;
                folder.uid_next = stat.uid_next;
            }
        };
        folders.iter_mut().for_each(fresh);
        // The cached counts too: the first index reads them to see mail that arrived after its walk.
        if let Some((cached, _)) = &mut self.state().folder_cache {
            cached.iter_mut().for_each(fresh);
        }
        Ok(CollectResult {
            synced_at,
            full,
            folders,
            folder_stats,
            emails,
            complete: remaining.is_empty() && failed_folders.is_empty(),
            remaining_folders: remaining,
            failed_folders,
            skipped_folders,
        })
    }

    async fn collect_folder_for_index(
        &self,
        folder: &str,
        full: bool,
        limit: u32,
        include_attachment_text: bool,
        checkpoint: Option<&MailboxSyncCheckpoint>,
        synced_at: &str,
    ) -> Result<(MailboxSyncCheckpoint, Vec<EmailSummary>)> {
        let mut mailbox = self.with_background_mailbox(folder).await?;
        // Left open since an earlier call: new mail or expunges since then must reach the plan.
        if mailbox.selected.as_ref().is_some_and(|s| s.reused) {
            mailbox.refresh_selected().await?;
        }
        let selected = mailbox.selected.clone().unwrap_or_default();
        let uid_validity = selected.uid_validity.map(|v| v.to_string());
        let exists = selected.exists;
        let mut flag_sweep = self.maybe_sweep_flags(&mut mailbox, folder, exists).await;
        let plan = plan_folder_sync(&PlanInput {
            folder,
            exists,
            uid_next: selected.uid_next,
            uid_validity: uid_validity.as_deref(),
            full,
            limit,
            checkpoint,
            now: None,
        });
        // A reconcile window: the flags of its UIDs only, unless the whole folder was just swept (ADR-031).
        if let (Some(range), None) = (plan.reconcile, &flag_sweep) {
            flag_sweep = self.sweep_flags_in(&mut mailbox, folder, range).await;
        }
        let base = MailboxSyncCheckpoint {
            folder: folder.to_owned(),
            uid_validity: uid_validity.clone(),
            uid_next: selected.uid_next,
            last_sync_at: Some(synced_at.to_owned()),
            last_full_sync_at: next_last_full_sync_at(
                &plan,
                checkpoint.and_then(|c| c.last_full_sync_at.as_deref()),
                synced_at,
            ),
            strategy: Some(plan.strategy),
            changed: Some(plan.changed),
            total: Some(u64::from(exists)),
            backfilled_to_uid: plan.backfilled_to_uid,
            incremental_resume_uid: plan.incremental_resume_uid,
            reconcile_resume_uid: plan.reconcile_resume_uid,
            flag_sweep,
            ..MailboxSyncCheckpoint::default()
        };
        let (Some(start), Some(end)) = (plan.start_uid, plan.end_uid) else {
            return Ok((
                MailboxSyncCheckpoint {
                    highest_uid: Some(plan.highest_known_uid),
                    fetched: Some(0),
                    folder_observed_empty: plan.folder_observed_empty,
                    ..base
                },
                Vec::new(),
            ));
        };
        if end < start {
            return Ok((
                MailboxSyncCheckpoint {
                    highest_uid: Some(plan.highest_known_uid),
                    fetched: Some(0),
                    folder_observed_empty: plan.folder_observed_empty,
                    ..base
                },
                Vec::new(),
            ));
        }
        // An unchanged window only needs fresh flags: a UID's content never changes. A view (All Mail, Starred,
        // Labels/*) holds messages a real folder indexes: which message each UID is is all the index keeps of it
        // (ADR-038), so its bodies are never fetched.
        let special_use = self
            .state()
            .folder_structure
            .as_ref()
            .and_then(|(folders, _)| folders.iter().find(|f| f.path == folder))
            .and_then(|f| f.special_use.clone());
        let query = if is_virtual_mail_view(folder, special_use.as_deref()) {
            FETCH_VIEW
        } else if plan.strategy == SyncStrategy::IncrementalWindow {
            FETCH_INDEX
        } else {
            FETCH_INDEX_DETAIL
        };
        // In chunks, pausing between them while a read runs: interactive calls go first on Bridge as well.
        let mut messages = Vec::new();
        let mut from = start;
        loop {
            let to = end.min(from.saturating_add(SYNC_FETCH_CHUNK - 1));
            self.wait_for_reads().await;
            messages.extend(mailbox.fetch(&format!("{from}:{to}"), query, true).await?);
            if to == end {
                break;
            }
            from = to + 1;
        }
        drop(mailbox);

        let index_documents =
            include_attachment_text && self.config.runtime.index_attachments == Some(true);
        let mut emails = Vec::new();
        for message in &messages {
            let summary = to_summary(folder, message, uid_validity.as_deref());
            let mut enriched = summary;
            let (mut index_text, mut stored_body) = (None, None);
            if let Some(source) = &message.source {
                let parsed = parse_source(source);
                enriched = enrich_summary_from_parsed(enriched, &parsed, include_attachment_text);
                index_text = self.index_body_text(&parsed);
                stored_body = Some(Box::new(stored_body_of(&parsed)));
                if index_documents
                    && let Some(document) = self.extract_document_search_text(&parsed).await
                {
                    enriched.attachment_text = Some(match enriched.attachment_text.take() {
                        Some(text) => format!("{text}\n\n{document}"),
                        None => document,
                    });
                }
            }
            self.cache_message(&enriched);
            // The longer text and the content go to the index only.
            emails.push(EmailSummary {
                index_text,
                stored_body,
                ..enriched
            });
        }
        // Only a window that reaches the top may move the high-water mark: a backfill or bounded catch-up window
        // would roll it back and make every later sync see "new" mail again. One that does covers every UID up to the
        // top, whichever of them still exist.
        let highest_uid = if end == plan.highest_known_uid {
            Some(plan.highest_known_uid)
        } else {
            Some(
                checkpoint
                    .and_then(|c| c.highest_uid)
                    .unwrap_or(plan.highest_known_uid),
            )
        };
        Ok((
            MailboxSyncCheckpoint {
                highest_uid,
                fetched: Some(emails.len() as u64),
                range_start_uid: Some(start),
                range_end_uid: Some(end),
                ..base
            },
            emails,
        ))
    }

    /// A flags-only FETCH of `range`, a reconcile window: what is gone, read or starred there. `None` when it failed
    /// (a partial answer would look like deletions).
    async fn sweep_flags_in(
        &self,
        mailbox: &mut Mailbox<'_>,
        folder: &str,
        (start, end): (u32, u32),
    ) -> Option<FlagSweep> {
        self.wait_for_reads().await;
        let messages = match mailbox
            .fetch(&format!("{start}:{end}"), "(UID FLAGS)", true)
            .await
        {
            Ok(messages) => messages,
            Err(error) => {
                logger().warn(
                    "Reconcile window failed",
                    "SimpleIMAPService",
                    Some(json!({ "folder": folder, "error": error.message })),
                );
                return None;
            }
        };
        let mut sweep = FlagSweep {
            range: Some((start, end)),
            ..FlagSweep::default()
        };
        for message in messages
            .into_iter()
            .filter(|m| (start..=end).contains(&m.uid))
        {
            let flags = message.flags.unwrap_or_default();
            sweep.present.push(message.uid);
            if !flags.iter().any(|f| f == "\\Seen") {
                sweep.unseen.push(message.uid);
            }
            if flags.iter().any(|f| f == "\\Flagged") {
                sweep.flagged.push(message.uid);
            }
        }
        Some(sweep)
    }

    /// A flags-only FETCH of the whole folder every few minutes, so mail read or deleted elsewhere long ago reaches
    /// the index. Very large folders are left to full syncs.
    async fn maybe_sweep_flags(
        &self,
        mailbox: &mut Mailbox<'_>,
        folder: &str,
        exists: u32,
    ) -> Option<FlagSweep> {
        if exists == 0 || exists > FLAG_SWEEP_MAX_MESSAGES {
            return None;
        }
        let now = now_ms();
        let last = self
            .state()
            .last_flag_sweep_at
            .get(folder)
            .copied()
            .unwrap_or(0);
        if now - last < FLAG_SWEEP_INTERVAL_MS {
            return None;
        }
        self.wait_for_reads().await;
        let messages = match mailbox.fetch("1:*", "(UID FLAGS)", true).await {
            Ok(messages) => messages,
            Err(error) => {
                // A partial sweep would look like mass deletion: dropped.
                logger().warn(
                    "Flag sweep failed",
                    "SimpleIMAPService",
                    Some(json!({ "folder": folder, "error": error.message })),
                );
                return None;
            }
        };
        self.state()
            .last_flag_sweep_at
            .insert(folder.to_owned(), now);
        let mut sweep = FlagSweep::default();
        for message in messages {
            let flags = message.flags.unwrap_or_default();
            sweep.present.push(message.uid);
            if !flags.iter().any(|f| f == "\\Seen") {
                sweep.unseen.push(message.uid);
            }
            if flags.iter().any(|f| f == "\\Flagged") {
                sweep.flagged.push(message.uid);
            }
        }
        (!sweep.present.is_empty()).then_some(sweep)
    }

    /// The text the full-text index keeps beyond the preview (PROTONMAIL_INDEX_BODY_CHARS); nothing at the default.
    fn index_body_text(&self, parsed: &ParsedMail) -> Option<String> {
        let chars = self
            .config
            .runtime
            .index_body_chars
            .map_or(DEFAULT_INDEX_BODY_CHARS, |c| c as usize);
        if chars <= DEFAULT_INDEX_BODY_CHARS {
            return None;
        }
        let html_text = strip_html_to_text(parsed.html.as_deref());
        preview_text(body_text(parsed).or(html_text).as_deref(), chars)
    }

    pub async fn get_analytics_sample(
        &self,
        days: i64,
        limit_per_folder: u32,
    ) -> Result<Vec<EmailSummary>> {
        let date_from = pmb_core::js::iso_from_millis(now_ms() - days * 24 * 60 * 60 * 1000);
        let mut emails = Vec::new();
        for folder in self.resolve_folders(None).await? {
            let result = self
                .search_emails(&SearchEmailsInput {
                    folder: Some(folder),
                    date_from: date_from.clone(),
                    limit: Some(limit_per_folder),
                    ..SearchEmailsInput::default()
                })
                .await?;
            emails.extend(result.emails);
        }
        Ok(sort_emails_by_newest(dedupe_emails(emails)))
    }

    /// Polls Sent for the copy of a sent message, up to `max_wait_ms`. Never fails.
    pub async fn sent_copy_verify(
        &self,
        message_id: &str,
        sent_folder: &str,
        max_wait_ms: u64,
    ) -> SentCopyResult {
        let deadline = Instant::now() + Duration::from_millis(max_wait_ms);
        let Ok(folders) = self.get_folders(false).await else {
            return SentCopyResult {
                found: false,
                uid: None,
            };
        };
        let by_special = folders
            .iter()
            .find(|f| f.special_use.as_deref() == Some("\\Sent"));
        let by_name = ["Sent", "Sent Mail", "Sent Messages", "INBOX.Sent"]
            .iter()
            .find_map(|name| folders.iter().find(|f| f.name == *name || f.path == *name));
        let folder = by_special
            .or(by_name)
            .map_or_else(|| sent_folder.to_owned(), |f| f.path.clone());
        while Instant::now() < deadline {
            let found = async {
                let mut mailbox = self.with_mailbox(&folder, true).await?;
                mailbox
                    .search(&header_search("Message-ID", message_id))
                    .await
            }
            .await
            .ok()
            .and_then(|uids| uids.first().copied());
            if let Some(uid) = found {
                return SentCopyResult {
                    found: true,
                    uid: Some(uid),
                };
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            tokio::time::sleep(remaining.min(Duration::from_millis(3_000))).await;
        }
        SentCopyResult {
            found: false,
            uid: None,
        }
    }

    pub(crate) async fn find_uid_by_header(
        &self,
        folder: &str,
        header: &str,
        value: &str,
    ) -> Result<Option<u32>> {
        let mut mailbox = self.with_mailbox(folder, true).await?;
        Ok(mailbox
            .search(&header_search(header, value))
            .await?
            .into_iter()
            .max())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uid_sets_pack_runs() {
        assert_eq!(uid_set(&[5, 1, 2, 3, 9, 10, 12]), "1:3,5,9:10,12");
        assert_eq!(uid_set(&[]), "");
    }

    #[test]
    fn search_queries_widen_dates_and_quote_values() {
        let query = build_search_query(&SearchEmailsInput {
            from: Some("a\"b".into()),
            is_read: Some(false),
            date_from: Some("2026-03-10T12:00:00Z".into()),
            date_to: Some("2026-03-12T12:00:00Z".into()),
            size_smaller: Some(0),
            message_id: Some("<x@y>".into()),
            ..SearchEmailsInput::default()
        })
        .unwrap();
        assert_eq!(
            query,
            "FROM \"a\\\"b\" UNSEEN SINCE 9-Mar-2026 BEFORE 14-Mar-2026 SMALLER 0 HEADER MESSAGE-ID <x@y>"
        );
        assert_eq!(
            build_search_query(&SearchEmailsInput::default()).unwrap(),
            "ALL"
        );
    }
}
