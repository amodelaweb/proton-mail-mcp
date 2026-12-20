//! `LocalIndexService`: the SQLite mailbox index (`mail-index.sqlite` in the data directory).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use indexmap::{IndexMap, IndexSet};
use pmb_core::account_identity::{AccountIdentityError, ensure_account_identity_matches};
use pmb_core::dates::{
    InvalidDateError, add_days, local_day, parse_date_range, parse_js_date, start_of_day,
};
use pmb_core::helpers::{
    DEFAULT_INDEX_BODY_CHARS, create_email_id, dedupe_emails, extract_domain, fold_search_text,
    is_outgoing_message, is_self_address, is_virtual_mail_view, lower_case_address,
    normalize_mailbox_label, normalize_message_id, search_equals, search_includes, search_key,
    search_needles, sort_emails_by_newest,
};
use pmb_core::js::{encode_uri_component, iso_string, now_iso, now_millis};
use pmb_core::logger::{Logger, logger};
use pmb_core::regular_file::read_regular_file;
use pmb_core::types::{
    ActionableThreadSummary, EmailAddress, EmailSummary, FolderInfo, IndexFolderStatus,
    IndexHistoryEntry, LocalIndexStatus, MailboxLabel, MailboxLabelType, MailboxMessage,
    MailboxSyncCheckpoint, PendingOn, ProtonMailConfig, SearchEmailsInput, StoredBody,
    SyncStrategy, ThreadDetail, VolumeTrendPoint,
};
use rusqlite::functions::FunctionFlags;
use rusqlite::types::{Value as SqlValue, ValueRef};
use rusqlite::{Connection, OpenFlags, OptionalExtension, named_params, params, params_from_iter};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::graph::{
    GRAPH_VERSION, TOUCH_SQL, ThreadGraph, canonical_of_email, graph_needs_rebuild, keys_of,
    rebuild_graph, thread_email_ids, thread_key_of, update_graph,
};
use crate::metadata::{
    EmailContent, MessageMetadata, MetadataFilters, PendingMetadata, SqlFilter, metadata_coverage,
    metadata_sql, metadata_version, pending_metadata, read_content, read_metadata,
    rebuild_content_fts, write_metadata, write_metadata_version,
};
use crate::query::{
    js_round, js_time, locale_compare, matches_indexed_search, non_empty, normalize_filters,
    parse_search_query, search_relevance_score, shape_thread_for_list, sort_time,
};
use crate::schema::{
    DB_SCHEMA_VERSION, FTS_KEY_VERSION, GRAPH_SQL, MESSAGE_KEY_VERSION, METADATA_SQL, SCHEMA_SQL,
    SIDE_TABLES_SQL, ensure_messages_columns, json_array, merged_labels, row_to_checkpoint,
    row_to_email_summary, row_to_folder_info, row_to_indexed_folder, strategy_name,
};
use crate::threads::{
    ThreadStat, actionable_score, build_mailbox_messages, build_threads, canonical_message_key,
    friendly_special_use, to_actionable_summary,
};

const CONTEXT: &str = "LocalIndexService";
const STALE_THRESHOLD_MINUTES: i64 = 60;
const DEFAULT_SNAPSHOT_LIMIT: usize = 5000;
// Results older than this carry `stale: true`. Far below STALE_THRESHOLD_MINUTES (which gates a full refresh): the
// background sync runs every few minutes, so 15 minutes without one means sync is failing or off.
const STALE_WARNING_MINUTES: i64 = 15;

#[derive(Debug, thiserror::Error)]
pub enum IndexError {
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    #[error(transparent)]
    AccountIdentity(#[from] AccountIdentityError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    InvalidDate(#[from] InvalidDateError),
    #[error("Thread not found for id {0}")]
    ThreadNotFound(String),
    #[error("{0}")]
    InvalidFilter(String),
}

type Result<T> = std::result::Result<T, IndexError>;

/// One sync's worth of index data.
#[derive(Debug, Clone, Default)]
pub struct SnapshotInput {
    pub folders: Vec<FolderInfo>,
    /// True only when `folders` is the complete, unfiltered folder list; only then are missing folders pruned.
    pub folder_list_complete: bool,
    pub emails: Vec<EmailSummary>,
    pub synced_at: String,
    pub folder_stats: Vec<MailboxSyncCheckpoint>,
}

/// `lastSyncAt`, `indexFreshnessMinutes` and `stale` of index-backed answers.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexFreshness {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_sync_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index_freshness_minutes: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stale: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchResult {
    pub total: usize,
    pub has_more: bool,
    pub emails: Vec<EmailSummary>,
    #[serde(flatten)]
    pub freshness: IndexFreshness,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stale_warning: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warnings: Option<Vec<String>>,
}

/// A page of threads, each shaped by `shape_thread_for_list`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadPage {
    pub total: usize,
    pub has_more: bool,
    pub offset: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
    pub threads: Vec<Value>,
    #[serde(flatten)]
    pub freshness: IndexFreshness,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub messages_capped: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PendingFilter {
    You,
    Them,
    #[default]
    Any,
}

impl PendingFilter {
    fn admits(self, pending: PendingOn) -> bool {
        match self {
            Self::Any => true,
            Self::You => pending == PendingOn::You,
            Self::Them => pending == PendingOn::Them,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::You => "you",
            Self::Them => "them",
            Self::Any => "any",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ThreadsQuery {
    pub query: Option<String>,
    pub folder: Option<String>,
    pub label: Option<String>,
    pub limit: Option<usize>,
    pub offset: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ActionableQuery {
    pub query: Option<String>,
    pub label: Option<String>,
    pub limit: Option<usize>,
    /// Defaults to true.
    pub unread_only: Option<bool>,
    pub pending_on: Option<PendingFilter>,
    pub offset: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct DigestQuery {
    pub limit: Option<usize>,
    pub min_age_hours: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct FollowUpQuery {
    pub limit: Option<usize>,
    pub min_age_hours: Option<f64>,
    /// Defaults to `you`.
    pub pending_on: Option<PendingFilter>,
    pub offset: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DocumentCategory {
    #[default]
    Document,
    Invoice,
    Contract,
    Travel,
    Calendar,
}

impl DocumentCategory {
    fn keywords(self) -> &'static [&'static str] {
        match self {
            Self::Document => &[
                "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "contract", "invoice",
                "receipt", "ticket",
            ],
            Self::Invoice => &["invoice", "receipt", "bill", "payment"],
            Self::Contract => &["contract", "agreement", "msa", "dpa", "proposal"],
            Self::Travel => &[
                "itinerary",
                "ticket",
                "booking",
                "reservation",
                "boarding",
                "hotel",
                "flight",
            ],
            Self::Calendar => &["calendar", "invite", "meeting", "ics"],
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Document => "document",
            Self::Invoice => "invoice",
            Self::Contract => "contract",
            Self::Travel => "travel",
            Self::Calendar => "calendar",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct DocumentQuery {
    pub category: Option<DocumentCategory>,
    pub query: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct MeetingPrepQuery {
    pub person: Option<String>,
    pub domain: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexFreshnessCheck {
    pub stored_message_count: u64,
    pub is_stale: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IntegrityReport {
    pub ok: bool,
    pub integrity: String,
    pub stored_message_count: u64,
    pub fts_row_count: u64,
    pub sync_checkpoint_count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ClearResult {
    pub path: String,
    pub removed: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EmbeddingSource {
    pub key: String,
    pub subject: String,
    pub from: Vec<EmailAddress>,
    pub preview: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyIndexedFolder {
    path: String,
    #[serde(default)]
    messages: Option<u64>,
    #[serde(default)]
    last_indexed_count: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyLocalIndexFile {
    #[serde(default)]
    updated_at: Option<String>,
    #[serde(default)]
    folders: Option<Vec<FolderInfo>>,
    #[serde(default)]
    indexed_folders: Option<IndexMap<String, LegacyIndexedFolder>>,
    #[serde(default)]
    messages: Option<IndexMap<String, EmailSummary>>,
}

fn index_age_minutes(updated_at: Option<&str>) -> Option<i64> {
    let at = parse_js_date(non_empty(updated_at)?)?;
    Some((js_round((now_millis() - at.timestamp_millis()) as f64 / 60_000.0) as i64).max(0))
}

fn is_index_stale(age_minutes: Option<i64>) -> bool {
    age_minutes.is_none_or(|age| age > STALE_THRESHOLD_MINUTES)
}

fn index_freshness_fields(last_sync_at: Option<&str>) -> IndexFreshness {
    let Some(last) = non_empty(last_sync_at) else {
        return IndexFreshness::default();
    };
    let minutes = parse_js_date(last).map(|at| {
        (js_round((now_millis() - at.timestamp_millis()) as f64 / 60_000.0) as i64).max(0)
    });
    IndexFreshness {
        last_sync_at: Some(last.to_owned()),
        index_freshness_minutes: minutes,
        stale: minutes
            .is_some_and(|m| m > STALE_WARNING_MINUTES)
            .then_some(true),
    }
}

fn escape_like(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

// WHERE fragment: any of the message_keys `key_columns` contains `needle`, ignoring case, accents and spelling
// variants. The keys are a small table of searchKey twins, so the filter never reads the wide messages rows.
fn folded_like(key_columns: &[&str], needle: &str) -> (String, Vec<SqlValue>) {
    let forms = search_needles(needle);
    if forms.is_empty() {
        return ("(0)".into(), Vec::new()); // nothing searchable in the term: matches nothing
    }
    let mut parts = Vec::new();
    let mut params = Vec::new();
    for form in &forms {
        for column in key_columns {
            parts.push(format!("{column} LIKE ? ESCAPE '\\'"));
            params.push(SqlValue::Text(format!("%{}%", escape_like(form))));
        }
    }
    (
        format!(
            "email_id IN (SELECT email_id FROM message_keys WHERE {})",
            parts.join(" OR ")
        ),
        params,
    )
}

fn add_like(
    conditions: &mut Vec<String>,
    params: &mut Vec<SqlValue>,
    columns: &[&str],
    needle: Option<&str>,
) {
    if let Some(needle) = non_empty(needle) {
        let (sql, values) = folded_like(columns, needle);
        conditions.push(sql);
        params.extend(values);
    }
}

fn placeholders(count: usize) -> String {
    vec!["?"; count].join(", ")
}

fn json_text<T: Serialize + ?Sized>(value: &T) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "[]".into())
}

fn emails_query(db: &Connection, sql: &str, params: &[SqlValue]) -> Result<Vec<EmailSummary>> {
    let mut stmt = db.prepare(sql)?;
    let rows = stmt
        .query_map(params_from_iter(params.iter()), row_to_email_summary)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn count(db: &Connection, sql: &str) -> Result<u64> {
    let value: i64 = db.query_row(sql, [], |row| row.get(0))?;
    Ok(u64::try_from(value).unwrap_or(0))
}

fn set_metadata(db: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    db.prepare_cached(
        "INSERT INTO metadata (key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )?
    .execute(params![key, value])?;
    Ok(())
}

fn get_metadata(db: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    db.prepare_cached("SELECT value FROM metadata WHERE key = ?")?
        .query_row([key], |row| row.get(0))
        .optional()
}

/// Steps a statement to the end (a pragma such as incremental_vacuum does its work over several steps).
fn run_to_end(db: &Connection, sql: &str) -> rusqlite::Result<()> {
    let mut stmt = db.prepare(sql)?;
    let mut rows = stmt.query([])?;
    while rows.next()?.is_some() {}
    Ok(())
}

fn attachment_kind_name(kind: Option<pmb_core::types::AttachmentKind>) -> String {
    kind.and_then(|k| serde_json::to_value(k).ok())
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

// The six searchable columns of messages_fts, in table order after email_id, as their searchKey.
fn fts_columns(email: &EmailSummary, preview: &str, attachment_text: Option<&str>) -> [String; 6] {
    let labels = std::iter::once(
        normalize_mailbox_label(Some(&email.folder))
            .filter(|l| !l.is_empty())
            .unwrap_or_else(|| email.folder.clone()),
    )
    .chain(email.labels.iter().map(|label| {
        normalize_mailbox_label(Some(label))
            .filter(|l| !l.is_empty())
            .unwrap_or_else(|| label.clone())
    }))
    .collect::<Vec<_>>()
    .join(" ");
    let participants = email
        .from
        .iter()
        .chain(&email.to)
        .chain(&email.cc)
        .chain(&email.bcc)
        .map(|v| {
            let address = v.address.as_deref().unwrap_or("");
            format!(
                "{} {} {}",
                v.name.as_deref().unwrap_or(""),
                address,
                extract_domain(address).unwrap_or_default()
            )
            .trim()
            .to_owned()
        })
        .collect::<Vec<_>>()
        .join(" ");
    let attachment_names = email
        .attachments
        .iter()
        .map(|a| a.filename.clone().unwrap_or_default())
        .chain(
            email
                .attachments
                .iter()
                .map(|a| attachment_kind_name(a.kind)),
        )
        .chain(std::iter::once(attachment_text.unwrap_or("").to_owned()))
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_owned();
    [
        search_key(&email.subject),
        search_key(preview),
        search_key(&email.folder),
        search_key(&labels),
        search_key(&participants),
        search_key(&attachment_names),
    ]
}

/// The folders among the stored list and `extra` that are views (All Mail, Starred, Labels/*, by name or special use).
fn view_folders<'a>(
    db: &Connection,
    extra: impl Iterator<Item = &'a str>,
) -> rusqlite::Result<HashSet<String>> {
    let mut views: HashSet<String> = db
        .prepare_cached("SELECT path, special_use FROM folders")?
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .filter(|(path, special_use)| is_virtual_mail_view(path, special_use.as_deref()))
        .map(|(path, _)| path)
        .collect();
    views.extend(
        extra
            .filter(|folder| is_virtual_mail_view(folder, None))
            .map(str::to_owned),
    );
    Ok(views)
}

/// Sets each message's view labels (the Labels/ views that hold it, by Message-ID) on its real rows, with their key
/// and full-text row: a label query reads the message's own row (ADR-038).
fn refresh_labels(db: &Connection, message_ids: &[String]) -> rusqlite::Result<()> {
    for message_id in message_ids {
        let labels: Vec<String> = db
            .prepare_cached(
                "SELECT DISTINCT folder FROM view_rows WHERE message_id = ? AND folder LIKE 'Labels/%' ORDER BY folder",
            )?
            .query_map([message_id], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let view_labels_json = json_text(&labels);
        let rows: Vec<(i64, EmailSummary)> = {
            let mut stmt = db.prepare_cached(
                "SELECT rowid AS _rowid, * FROM messages WHERE message_id = ? AND view_labels_json IS NOT ?",
            )?;
            let rows = stmt.query_map(params![message_id, view_labels_json], |row| {
                let own = json_array(row.get::<_, Option<String>>("labels_json")?.as_deref());
                Ok((row.get::<_, i64>("_rowid")?, own, row_to_email_summary(row)))
            })?;
            let mut out = Vec::new();
            for row in rows {
                let (rowid, own, email) = row?;
                if let Ok(email) = email {
                    out.push((
                        rowid,
                        EmailSummary {
                            labels: merged_labels(own, labels.clone()),
                            ..email
                        },
                    ));
                }
            }
            out
        };
        for (rowid, email) in rows {
            db.prepare_cached("UPDATE messages SET view_labels_json = ? WHERE email_id = ?")?
                .execute(params![view_labels_json, email.id])?;
            db.prepare_cached("UPDATE message_keys SET labels_key = FOLD(?) WHERE email_id = ?")?
                .execute(params![json_text(&email.labels), email.id])?;
            let preview = read_body(db, &email.id)?
                .or_else(|| email.preview.clone())
                .unwrap_or_default();
            insert_fts(
                db,
                rowid,
                &email.id,
                &fts_columns(&email, &preview, email.attachment_text.as_deref()),
            )?;
        }
    }
    Ok(())
}

/// The most content (text, HTML and headers, as JSON before compression) the local store keeps of one message: a
/// larger one is read from Bridge (ADR-039).
pub const MAX_STORED_CONTENT_BYTES: usize = 2 << 20;

fn write_content(db: &Connection, email_id: &str, stored: &StoredBody) -> rusqlite::Result<()> {
    let json = serde_json::to_vec(&json!({
        "text": stored.text, "html": stored.html, "headers": stored.headers,
    }))
    .unwrap_or_default();
    let mut compressed = Vec::new();
    // Too large: an empty row says so, and the backfill does not try it again; a read goes to Bridge.
    if !json.is_empty() && json.len() <= MAX_STORED_CONTENT_BYTES {
        // Quality 5: a tenth of the time of the densest setting for most of its size (ADR-039).
        let mut writer = brotli::CompressorWriter::new(&mut compressed, 4096, 5, 22);
        let _ = std::io::Write::write_all(&mut writer, &json);
    }
    db.prepare_cached(
        "INSERT INTO message_store (email_id, content) VALUES (?, ?)
         ON CONFLICT(email_id) DO UPDATE SET content = excluded.content",
    )?
    .execute(params![email_id, compressed])?;
    Ok(())
}

fn read_stored_body(db: &Connection, email_id: &str) -> rusqlite::Result<Option<StoredBody>> {
    let Some(compressed): Option<Vec<u8>> = db
        .prepare_cached("SELECT content FROM message_store WHERE email_id = ?")?
        .query_row([email_id], |row| row.get(0))
        .optional()?
        .filter(|content: &Vec<u8>| !content.is_empty())
    else {
        return Ok(None);
    };
    let mut json = Vec::new();
    if std::io::Read::read_to_end(
        &mut brotli::Decompressor::new(&compressed[..], 4096),
        &mut json,
    )
    .is_err()
    {
        return Ok(None);
    }
    let Ok(Value::Object(mut value)) = serde_json::from_slice::<Value>(&json) else {
        return Ok(None);
    };
    let text = |v: Option<Value>| v.and_then(|v| v.as_str().map(str::to_owned));
    Ok(Some(StoredBody {
        text: text(value.remove("text")),
        html: text(value.remove("html")),
        headers: match value.remove("headers") {
            Some(Value::Object(headers)) => headers,
            _ => Map::new(),
        },
    }))
}

// The row's rowid is the message's rowid in `messages`, so replacing or deleting it is a key lookup (the delete
// trigger on messages removes it with the message).
fn insert_fts(
    db: &Connection,
    rowid: i64,
    email_id: &str,
    columns: &[String; 6],
) -> rusqlite::Result<()> {
    db.prepare_cached("DELETE FROM messages_fts WHERE rowid = ?")?
        .execute([rowid])?;
    db.prepare_cached(
        "
      INSERT INTO messages_fts (
        rowid, email_id, subject, preview, folder, labels, participants, attachment_names
      ) VALUES (?, ?, ?, ?, ?, ?, ?, ?)
    ",
    )?
    .execute(params![
        rowid, email_id, columns[0], columns[1], columns[2], columns[3], columns[4], columns[5]
    ])?;
    Ok(())
}

/// The words of `query` as an FTS5 MATCH expression over searchKey text: every term a quoted string (so AND/OR/NOT/
/// NEAR and a leading hyphen are literal words), each looked for in its folded form(s). None when nothing is left.
fn fts_match_expr(query: &str) -> Option<String> {
    let parsed = parse_search_query(Some(query));
    let quote = |form: &str| format!("\"{}\"", form.replace('"', "\"\""));
    let match_expr = parsed
        .residual_terms
        .iter()
        .map(|token| {
            search_needles(token)
                .iter()
                .filter(|f| !f.is_empty())
                .map(|f| quote(f))
                .collect::<Vec<_>>()
        })
        .filter(|forms| !forms.is_empty())
        .map(|forms| {
            if forms.len() > 1 {
                format!("({})", forms.join(" OR "))
            } else {
                forms[0].clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" AND ");
    (!match_expr.is_empty()).then_some(match_expr)
}

/// What the thread graph is built with: the folders (their special use picks a message's primary copy) and the owner.
fn graph_inputs(db: &Connection) -> rusqlite::Result<(Vec<FolderInfo>, Option<String>)> {
    let folders = db
        .prepare_cached("SELECT * FROM folders ORDER BY path ASC")?
        .query_map([], row_to_folder_info)?
        .collect::<rusqlite::Result<_>>()?;
    let owner = get_metadata(db, "ownerEmail")?.filter(|v| !v.is_empty());
    Ok((folders, owner))
}

fn special_uses(db: &Connection) -> rusqlite::Result<Vec<(String, Option<String>)>> {
    db.prepare_cached("SELECT path, special_use FROM folders ORDER BY path")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect()
}

fn read_body(db: &Connection, email_id: &str) -> rusqlite::Result<Option<String>> {
    db.prepare_cached("SELECT body FROM message_bodies WHERE email_id = ?")?
        .query_row([email_id], |row| row.get(0))
        .optional()
}

fn opt_i64<T: TryInto<i64>>(value: Option<T>) -> Option<i64> {
    value.and_then(|v| v.try_into().ok())
}

#[derive(Debug, Clone, Default)]
struct Snapshot {
    owner_email: Option<String>,
    updated_at: Option<String>,
    folders: Vec<FolderInfo>,
    indexed_folders: Vec<IndexFolderStatus>,
    messages: Vec<EmailSummary>,
}

/// The stored thread key of every message of a set (from the thread graph), which build_threads must use: on a
/// partial set of messages its own resolution could land on another key.
#[derive(Debug, Default)]
struct ThreadMap {
    key_by_message: HashMap<String, String>,
}

struct ThreadIndexCache {
    version: String,
    stats: Arc<Vec<ThreadStat>>,
}

#[derive(Default)]
struct Inner {
    db: Option<Connection>,
    initialized: bool,
    // Which thread every message belongs to is kept until the index changes: by this process (write_version) or by
    // another one sharing the file (SQLite's data_version).
    write_version: u64,
    cache: Option<ThreadIndexCache>,
}

#[derive(Default)]
struct SnapshotLoadOptions {
    limit: Option<usize>,
    folder: Option<String>,
    is_read: Option<bool>,
    since: Option<String>,
}

/// The index connection's page cache ceiling, in KiB: a 20k-message index outgrows 16 MB (better-sqlite3's size, which
/// the TypeScript app used), and a sync then spills to the WAL mid-write and rereads pages, ~4x slower
/// (tests/index_scale.rs). With no memory map, it is all the memory the index holds whatever its size (ADR-034).
pub const PAGE_CACHE_KIB: i64 = 64_000;

thread_local! {
    static LOCK_WAIT: std::cell::Cell<std::time::Duration> = const { std::cell::Cell::new(std::time::Duration::ZERO) };
}

/// How long this thread waited for an index connection since the last call, and resets it: a caller times its index
/// work and reports the wait apart (CallPhases' indexWaitMs).
pub fn take_lock_wait() -> std::time::Duration {
    LOCK_WAIT.with(|wait| wait.replace(std::time::Duration::ZERO))
}

/// The local SQLite index of one account. Every method takes the one connection's lock, so snapshot writes are
/// serialized: the last to commit is the last to have started its write.
pub struct LocalIndexService {
    config: ProtonMailConfig,
    db_path: PathBuf,
    legacy_index_path: PathBuf,
    log: &'static Logger,
    inner: Mutex<Inner>,
    /// Read-only connections for queries (ADR-036): in WAL mode they read the last committed state while the writer
    /// above holds `inner` for a sync's write, so a search never waits for one.
    readers: Vec<Mutex<Reader>>,
    /// The writer has opened and migrated the file (readers open only after that).
    ready: AtomicBool,
    /// Bumped whenever the writer closes the file (close, clear): readers reopen on their next use.
    generation: AtomicU64,
}

/// How many queries run at once beside a write.
const READERS: usize = 2;
/// Each reader's page cache, in KiB: the writer keeps the larger one a sync needs.
const READER_PAGE_CACHE_KIB: i64 = 32_000;
/// How long a connection waits on a lock SQLite holds (a checkpoint, a recovery) before failing.
const BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

#[derive(Default)]
struct Reader {
    db: Option<Connection>,
    generation: u64,
    // Never moves: this connection does not write, so its thread cache is keyed by data_version alone.
    write_version: u64,
    cache: Option<ThreadIndexCache>,
}

struct Session<'a> {
    svc: &'a LocalIndexService,
    db: &'a Connection,
    write_version: &'a mut u64,
    cache: &'a mut Option<ThreadIndexCache>,
}

impl LocalIndexService {
    pub fn new(config: ProtonMailConfig) -> Self {
        Self::with_logger(config, logger())
    }

    pub fn with_logger(config: ProtonMailConfig, log: &'static Logger) -> Self {
        let data_dir = PathBuf::from(&config.data_dir);
        Self {
            db_path: data_dir.join("mail-index.sqlite"),
            legacy_index_path: data_dir.join("mail-index.json"),
            config,
            log,
            inner: Mutex::new(Inner::default()),
            readers: (0..READERS)
                .map(|_| Mutex::new(Reader::default()))
                .collect(),
            ready: AtomicBool::new(false),
            generation: AtomicU64::new(0),
        }
    }

    /// Where the index lives.
    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        let started = std::time::Instant::now();
        let guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        LOCK_WAIT.with(|wait| wait.set(wait.get() + started.elapsed()));
        guard
    }

    /// A query on a reader connection: never behind a write.
    fn with_read_session<T>(&self, f: impl FnOnce(&mut Session<'_>) -> Result<T>) -> Result<T> {
        if !self.ready.load(AtomicOrdering::SeqCst) {
            // The writer opens the file first: identity check, migrations, graph and full-text rebuilds.
            self.with_session(|_| Ok(()))?;
        }
        let started = std::time::Instant::now();
        let mut reader = self
            .readers
            .iter()
            .find_map(|reader| reader.try_lock().ok())
            .unwrap_or_else(|| {
                self.readers[0]
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
            });
        LOCK_WAIT.with(|wait| wait.set(wait.get() + started.elapsed()));
        self.refresh_reader(&mut reader)?;
        let Reader {
            db,
            write_version,
            cache,
            ..
        } = &mut *reader;
        let Some(db) = db.as_ref() else {
            // INFALLIBLE: opened just above when missing.
            unreachable!("a reader connection is open here");
        };
        f(&mut Session {
            svc: self,
            db,
            write_version,
            cache,
        })
    }

    /// Opens the file and every reader ahead of the first call, so no call pays for it (run off the request path).
    pub fn warm(&self) -> Result<()> {
        self.with_session(|_| Ok(()))?;
        for reader in &self.readers {
            self.refresh_reader(&mut reader.lock().unwrap_or_else(PoisonError::into_inner))?;
        }
        Ok(())
    }

    /// (Re)opens a reader that has no connection, or one from before the writer last let the file go.
    fn refresh_reader(&self, reader: &mut Reader) -> Result<()> {
        let generation = self.generation.load(AtomicOrdering::SeqCst);
        if reader.db.is_none() || reader.generation != generation {
            *reader = Reader {
                db: Some(self.open_reader()?),
                generation,
                ..Reader::default()
            };
        }
        Ok(())
    }

    fn open_reader(&self) -> Result<Connection> {
        let db = Connection::open_with_flags(
            &self.db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        register_fold(&db)?;
        db.busy_timeout(BUSY_TIMEOUT)?;
        db.pragma_update(None, "cache_size", -READER_PAGE_CACHE_KIB)?;
        Ok(db)
    }

    fn with_session<T>(&self, f: impl FnOnce(&mut Session<'_>) -> Result<T>) -> Result<T> {
        let mut guard = self.lock();
        self.ensure_db(&mut guard)?;
        let Inner {
            db,
            write_version,
            cache,
            ..
        } = &mut *guard;
        let Some(db) = db.as_ref() else {
            // INFALLIBLE: ensure_db returned Ok, which always leaves a connection in place.
            unreachable!("ensure_db leaves an open connection");
        };
        f(&mut Session {
            svc: self,
            db,
            write_version,
            cache,
        })
    }

    fn owner_email(&self) -> Option<String> {
        lower_case_address(Some(&self.config.smtp.username))
    }

    fn ensure_db(&self, inner: &mut Inner) -> Result<()> {
        if inner.db.is_some() && inner.initialized {
            return Ok(());
        }
        // Refuse to open an index that belongs to another account, before the file is touched.
        ensure_account_identity_matches(
            Path::new(&self.config.data_dir),
            &self.config.smtp.username,
        )?;
        if let Some(parent) = self.db_path.parent() {
            create_private_dir(parent)?;
        }
        let db = match inner.db.take() {
            Some(db) => db,
            None => {
                let db = Connection::open(&self.db_path)?;
                self.chmod_db_files();
                register_fold(&db)?;
                db
            }
        };
        // auto_vacuum only takes effect on an empty database; an existing one needs a VACUUM to switch, done once.
        db.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
        db.pragma_update_and_check(None, "journal_mode", "WAL", |_| Ok(()))?;
        db.pragma_update(None, "foreign_keys", "ON")?;
        db.pragma_update(None, "synchronous", "NORMAL")?;
        db.busy_timeout(BUSY_TIMEOUT)?;
        db.pragma_update(None, "cache_size", -PAGE_CACHE_KIB)?;
        // Memory is bounded by the page cache alone (ADR-034): no memory-mapped file, and sorts or temporary
        // B-trees too large for the cache spill to disk.
        db.pragma_update(None, "mmap_size", 0)?;
        db.pragma_update(None, "temp_store", "FILE")?;
        let auto_vacuum: i64 = db.pragma_query_value(None, "auto_vacuum", |row| row.get(0))?;
        let vacuumed = auto_vacuum != 2;
        if vacuumed {
            self.log.warn(
                "Converting existing index database to incremental auto_vacuum (one-time)",
                CONTEXT,
                None,
            );
            db.execute_batch("VACUUM")?;
        }
        self.run_migrations(&db)?;
        if vacuumed {
            // VACUUM may renumber the rowids of messages, which key the full-text rows.
            db.execute_batch("DELETE FROM metadata WHERE key = 'ftsKeyVersion'")?;
            rebuild_content_fts(&db)?;
        }
        self.rebuild_fts_if_needed(&db)?;
        // The content rows carry attachment text since ADR-039: rebuilt once.
        if get_metadata(&db, "contentFtsVersion")?.as_deref() != Some("2") {
            rebuild_content_fts(&db)?;
            set_metadata(&db, "contentFtsVersion", "2")?;
        }
        self.reset_index_if_body_chars_changed(&db)?;
        self.move_view_rows(&db)?;
        db.execute_batch(TOUCH_SQL)?;
        self.rebuild_graph_if_needed(&db)?;
        inner.db = Some(db);
        if let Some(db) = inner.db.as_ref() {
            let mut session = Session {
                svc: self,
                db,
                write_version: &mut inner.write_version,
                cache: &mut inner.cache,
            };
            session.maybe_import_legacy_index()?;
        }
        inner.initialized = true;
        self.ready.store(true, AtomicOrdering::SeqCst);
        Ok(())
    }

    // The index holds mail content: owner-only access for it and its WAL/SHM sidecars. Best-effort.
    fn chmod_db_files(&self) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let base = self.db_path.to_string_lossy().into_owned();
            for path in [base.clone(), format!("{base}-wal"), format!("{base}-shm")] {
                if let Err(error) =
                    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                {
                    if error.kind() == std::io::ErrorKind::NotFound {
                        continue;
                    }
                    self.log.warn(
                        "Failed to set restrictive permissions on database file",
                        CONTEXT,
                        Some(json!({ "path": path, "error": error.to_string() })),
                    );
                }
            }
        }
    }

    fn run_migrations(&self, db: &Connection) -> Result<()> {
        db.execute_batch(SCHEMA_SQL)?;
        db.execute_batch(SIDE_TABLES_SQL)?;
        db.execute_batch(GRAPH_SQL)?;
        db.execute_batch(METADATA_SQL)?;
        ensure_messages_columns(db)?;
        self.migrate_schema_version(db)?;
        self.backfill_message_keys(db)
    }

    // An index of an older version (the TypeScript app's is 3): its full-text rows are not keyed by the messages
    // rowid, so they are rebuilt (rebuild_fts_if_needed), and the thread graph is built. Nothing else changes shape.
    fn migrate_schema_version(&self, db: &Connection) -> Result<()> {
        let Some(stored) = get_metadata(db, "schemaVersion")? else {
            return Ok(());
        };
        if stored == DB_SCHEMA_VERSION.to_string() {
            return Ok(());
        }
        self.log.info(
            &format!("Migrating the index from schema {stored} to {DB_SCHEMA_VERSION} (one-time)"),
            CONTEXT,
            None,
        );
        let tx = db.unchecked_transaction()?;
        tx.execute_batch(
            "DELETE FROM metadata WHERE key IN ('ftsKeyVersion', 'threadGraphVersion')",
        )?;
        set_metadata(&tx, "schemaVersion", &DB_SCHEMA_VERSION.to_string())?;
        tx.commit()?;
        Ok(())
    }

    // An index from before ADR-038 holds the views' messages as rows of their own (in production 840k of 1.04M rows,
    // every message once per view): their UIDs move to view_rows, their labels onto the real rows, and the rows go.
    // Once; the graph is rebuilt after, as its count no longer matches.
    fn move_view_rows(&self, db: &Connection) -> Result<()> {
        let stored: Vec<String> = db
            .prepare("SELECT DISTINCT folder FROM messages")?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let views = view_folders(db, stored.iter().map(String::as_str))?;
        let present: Vec<&String> = stored.iter().filter(|f| views.contains(*f)).collect();
        if present.is_empty() {
            return Ok(());
        }
        let started = std::time::Instant::now();
        let tx = db.unchecked_transaction()?;
        let mut moved = 0;
        for folder in &present {
            moved += tx
                .prepare_cached(
                    "INSERT OR IGNORE INTO view_rows (folder, uid, message_id)
                     SELECT folder, uid, NULLIF(message_id, '') FROM messages WHERE folder = ?",
                )?
                .execute([folder])?;
        }
        let labelled: Vec<String> = tx
            .prepare(
                "SELECT DISTINCT message_id FROM view_rows WHERE folder LIKE 'Labels/%' AND message_id IS NOT NULL",
            )?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for folder in &present {
            tx.prepare_cached("DELETE FROM messages WHERE folder = ?")?
                .execute([folder])?;
        }
        refresh_labels(&tx, &labelled)?;
        tx.commit()?;
        run_to_end(db, "PRAGMA incremental_vacuum")?;
        self.log.info(
            "Moved the views' messages out of the index (one-time)",
            CONTEXT,
            Some(json!({ "rows": moved, "folders": present.len(), "ms": started.elapsed().as_millis() as u64 })),
        );
        Ok(())
    }

    fn rebuild_graph_if_needed(&self, db: &Connection) -> Result<()> {
        let version = get_metadata(db, "threadGraphVersion")?;
        if !graph_needs_rebuild(db, version.as_deref())? {
            return Ok(());
        }
        let tx = db.unchecked_transaction()?;
        let (folders, owner) = graph_inputs(&tx)?;
        rebuild_graph(&tx, &folders, owner.as_deref())?;
        set_metadata(&tx, "threadGraphVersion", GRAPH_VERSION)?;
        tx.commit()?;
        Ok(())
    }

    // Fills message_keys for rows written before it existed (or by an older searchKey), once.
    fn backfill_message_keys(&self, db: &Connection) -> Result<()> {
        if get_metadata(db, "messageKeyVersion")?.as_deref() == Some(MESSAGE_KEY_VERSION) {
            return Ok(());
        }
        let tx = db.unchecked_transaction()?;
        tx.execute_batch(
            "
        INSERT OR REPLACE INTO message_keys (email_id, subject_key, preview_key, from_key, to_key, cc_key, bcc_key, labels_key, folder_key)
        SELECT email_id, FOLD(subject), FOLD(preview), FOLD(from_json), FOLD(to_json), FOLD(cc_json), FOLD(bcc_json), FOLD(labels_json), FOLD(folder)
        FROM messages
      ",
        )?;
        set_metadata(&tx, "messageKeyVersion", MESSAGE_KEY_VERSION)?;
        tx.commit()?;
        Ok(())
    }

    // Rebuilds messages_fts from the messages table when an older version wrote it. One transaction: every row is
    // converted or none; a row that cannot be read is skipped, or the rebuild would fail again on every start.
    fn rebuild_fts_if_needed(&self, db: &Connection) -> Result<()> {
        if get_metadata(db, "ftsKeyVersion")?.as_deref() == Some(FTS_KEY_VERSION) {
            return Ok(());
        }
        let total = count(db, "SELECT COUNT(*) AS count FROM messages")?;
        if total > 0 {
            self.log.info(
                &format!("Rebuilding the full-text index for {total} messages (one-time)"),
                CONTEXT,
                None,
            );
        }
        let tx = db.unchecked_transaction()?;
        tx.execute_batch("DELETE FROM messages_fts")?;
        let mut after: i64 = 0;
        let mut skipped = 0u64;
        loop {
            let mut stmt = tx.prepare_cached(
                "SELECT rowid AS _rowid, * FROM messages WHERE rowid > ? ORDER BY rowid LIMIT 500",
            )?;
            let rows: Vec<(i64, String, rusqlite::Result<EmailSummary>)> = stmt
                .query_map([after], |row| {
                    Ok((
                        row.get::<_, i64>("_rowid")?,
                        row.get::<_, Option<String>>("email_id")
                            .ok()
                            .flatten()
                            .unwrap_or_default(),
                        row_to_email_summary(row),
                    ))
                })?
                .collect::<rusqlite::Result<_>>()?;
            drop(stmt);
            let Some(last) = rows.last().map(|r| r.0) else {
                break;
            };
            for (rowid, email_id, email) in rows {
                let outcome = email.and_then(|email| {
                    let body = read_body(&tx, &email_id)?;
                    let preview = body.or_else(|| email.preview.clone()).unwrap_or_default();
                    insert_fts(
                        &tx,
                        rowid,
                        &email.id,
                        &fts_columns(&email, &preview, email.attachment_text.as_deref()),
                    )
                });
                if let Err(error) = outcome {
                    skipped += 1;
                    self.log.warn(
                        "Skipped a message while rebuilding the full-text index",
                        CONTEXT,
                        Some(json!({ "emailId": email_id, "error": error.to_string() })),
                    );
                }
            }
            after = last;
        }
        set_metadata(&tx, "ftsKeyVersion", FTS_KEY_VERSION)?;
        if skipped > 0 {
            self.log.warn(
                &format!("{skipped} message(s) were left out of the full-text index"),
                CONTEXT,
                None,
            );
        }
        tx.commit()?;
        Ok(())
    }

    // PROTONMAIL_INDEX_BODY_CHARS differs from the value the index was built with: rows hold text of the old length,
    // and a flags-only sync never reads a body again. The index is only a copy of the mailbox, so start over.
    fn reset_index_if_body_chars_changed(&self, db: &Connection) -> Result<()> {
        let configured = self
            .config
            .runtime
            .index_body_chars
            .map_or(DEFAULT_INDEX_BODY_CHARS as f64, f64::from);
        // No value: built before the setting existed, so from the preview alone.
        let stored = get_metadata(db, "indexBodyChars")?
            .map_or(DEFAULT_INDEX_BODY_CHARS as f64, |v| {
                pmb_core::js::js_number(&v)
            });
        if stored == configured {
            return Ok(());
        }
        let total = count(db, "SELECT COUNT(*) AS count FROM messages")?;
        if total > 0 {
            self.log.warn(
                &format!(
                    "PROTONMAIL_INDEX_BODY_CHARS changed to {configured}; clearing {total} indexed messages so they are indexed again with it (the next sync refills the index)"
                ),
                CONTEXT,
                None,
            );
        }
        let tx = db.unchecked_transaction()?;
        tx.execute_batch(
            "
        DELETE FROM messages_fts;
        DELETE FROM messages;
        DELETE FROM sync_state;
        DELETE FROM thread_nodes;
        DELETE FROM thread_members;
        DELETE FROM thread_refs;
        DELETE FROM thread_stats;
        UPDATE folders SET last_indexed_at = NULL, last_indexed_count = NULL;
      ",
        )?;
        set_metadata(&tx, "updatedAt", "")?;
        set_metadata(&tx, "indexBodyChars", &configured.to_string())?;
        tx.commit()?;
        Ok(())
    }

    /// Applies one sync's folders, checkpoints and messages, then returns the index status.
    pub fn record_snapshot(&self, input: &SnapshotInput) -> Result<LocalIndexStatus> {
        self.with_session(|s| {
            let owner = s.svc.owner_email();
            let full = input
                .folder_stats
                .iter()
                .any(|entry| entry.strategy == Some(SyncStrategy::Full));
            s.apply_snapshot(input, owner.as_deref(), full)?;
            s.get_status()
        })
    }

    /// Messages per day for the last `days` days over the whole index: zero-filled, oldest first, a message in
    /// several folders counted once.
    pub fn get_daily_volume(&self, days: u32) -> Result<Vec<VolumeTrendPoint>> {
        self.with_read_session(|s| {
            let today = local_day(now_millis(), None);
            let mut points: IndexMap<String, VolumeTrendPoint> = IndexMap::new();
            for index in (0..i64::from(days)).rev() {
                if let Some(key) = add_days(&today, -index) {
                    points.insert(
                        key.clone(),
                        VolumeTrendPoint {
                            date: key,
                            count: 0,
                            unread_count: 0,
                            starred_count: 0,
                            attachment_count: 0,
                        },
                    );
                }
            }
            let Some(earliest) = points.keys().next().and_then(|d| start_of_day(d, None)) else {
                return Ok(Vec::new());
            };
            // Bucketed here, not by SQL's date(): the local day must be the one the rest of the program computes.
            let mut stmt = s.db.prepare(
                "SELECT COALESCE(internal_date, date) AS at, is_read, is_starred, has_attachments
           FROM messages
          WHERE rowid IN (
                  SELECT MIN(rowid) FROM messages
                   WHERE COALESCE(internal_date, date) >= ?
                   GROUP BY COALESCE(message_id, email_id))",
            )?;
            let mut rows = stmt.query([iso_string(earliest)])?;
            while let Some(row) = rows.next()? {
                let at: Option<String> = row.get(0)?;
                let Some(point) = at
                    .as_deref()
                    .and_then(parse_js_date)
                    .and_then(|at| points.get_mut(&local_day(at.timestamp_millis(), None)))
                else {
                    continue;
                };
                point.count += 1;
                point.unread_count += u64::from(row.get::<_, i64>(1)? == 0);
                point.starred_count += u64::from(row.get::<_, i64>(2)? == 1);
                point.attachment_count += u64::from(row.get::<_, i64>(3)? == 1);
            }
            Ok(points.into_values().collect())
        })
    }

    /// What the refresh-before-search check needs, without building threads.
    pub fn get_freshness(&self) -> Result<IndexFreshnessCheck> {
        self.with_read_session(|s| {
            let snapshot = s.load_folders_and_metadata()?;
            Ok(IndexFreshnessCheck {
                stored_message_count: count(s.db, "SELECT COUNT(*) AS count FROM messages")?,
                is_stale: is_index_stale(index_age_minutes(snapshot.updated_at.as_deref())),
            })
        })
    }

    /// The folder list the last sync stored (paths, flags, special uses, counts).
    pub fn get_folders(&self) -> Result<Vec<FolderInfo>> {
        self.with_read_session(|s| Ok(s.load_folders_and_metadata()?.folders))
    }

    pub fn get_status(&self) -> Result<LocalIndexStatus> {
        self.with_read_session(|s| s.get_status())
    }

    pub fn search(&self, filters: &SearchEmailsInput) -> Result<SearchResult> {
        self.with_read_session(|s| s.search(filters, None))
    }

    /// `search` narrowed by the stored metadata (headers, entities, links, clean body, attachment details).
    pub fn search_mail(
        &self,
        filters: &SearchEmailsInput,
        metadata: &MetadataFilters,
    ) -> Result<SearchResult> {
        let extra = metadata_sql(metadata, fts_match_expr).map_err(IndexError::InvalidFilter)?;
        self.with_read_session(|s| s.search(filters, Some(&extra)))
    }

    /// Stores what was extracted from one message, replacing what was there. False when the message is not indexed.
    pub fn record_metadata(&self, email_id: &str, metadata: &MessageMetadata) -> Result<bool> {
        self.with_session(|s| {
            let tx = s.db.unchecked_transaction()?;
            let stored = write_metadata(&tx, email_id, metadata)?;
            tx.commit()?;
            Ok(stored)
        })
    }

    /// `record_metadata`, and marks the message as analyzed by `version` in the same transaction. False when the
    /// message is not indexed (nothing is stored).
    pub fn record_metadata_version(
        &self,
        email_id: &str,
        metadata: &MessageMetadata,
        version: u32,
    ) -> Result<bool> {
        self.with_session(|s| {
            let tx = s.db.unchecked_transaction()?;
            let stored = write_metadata(&tx, email_id, metadata)?;
            if stored {
                write_metadata_version(&tx, email_id, version)?;
            }
            tx.commit()?;
            Ok(stored)
        })
    }

    /// Up to `limit` messages, newest first, whose metadata was never recorded with a version or was recorded by a
    /// version below `version`.
    /// Up to `limit` messages, newest first, whose content the local store has no row for (indexed before ADR-039):
    /// what the background backfill reads from Bridge.
    pub fn list_store_pending(&self, limit: usize) -> Result<Vec<PendingMetadata>> {
        self.with_read_session(|s| {
            Ok(s.db
                .prepare_cached(
                    "SELECT m.email_id, m.folder, m.uid FROM messages m
                     WHERE NOT EXISTS (SELECT 1 FROM message_store s WHERE s.email_id = m.email_id)
                     ORDER BY COALESCE(m.internal_date, m.date) DESC, m.uid DESC LIMIT ?",
                )?
                .query_map([i64::try_from(limit).unwrap_or(i64::MAX)], |row| {
                    Ok(PendingMetadata {
                        email_id: row.get(0)?,
                        folder: row.get(1)?,
                        uid: u32::try_from(row.get::<_, i64>(2)?).unwrap_or(0),
                    })
                })?
                .collect::<rusqlite::Result<_>>()?)
        })
    }

    /// Stores a message's content (`None`: it cannot be, and is not tried again). False when it is not indexed.
    pub fn record_stored_body(&self, email_id: &str, stored: Option<&StoredBody>) -> Result<bool> {
        self.with_session(|s| {
            if !s.is_indexed(email_id)? {
                return Ok(false);
            }
            match stored {
                Some(stored) => write_content(s.db, email_id, stored)?,
                None => {
                    s.db.prepare_cached(
                        "INSERT INTO message_store (email_id, content) VALUES (?, x'')
                         ON CONFLICT(email_id) DO NOTHING",
                    )?
                    .execute([email_id])?;
                }
            }
            Ok(true)
        })
    }

    pub fn list_metadata_pending(
        &self,
        version: u32,
        limit: usize,
    ) -> Result<Vec<PendingMetadata>> {
        self.with_read_session(|s| Ok(pending_metadata(s.db, version, limit)?))
    }

    /// The analyzer version that last recorded this message's metadata; None when none did (or it is not indexed).
    pub fn metadata_version(&self, email_id: &str) -> Result<Option<u32>> {
        self.with_read_session(|s| Ok(metadata_version(s.db, email_id)?))
    }

    /// (messages whose metadata is from `version` or newer, all indexed messages), for status.
    pub fn metadata_coverage(&self, version: u32) -> Result<(u64, u64)> {
        self.with_read_session(|s| Ok(metadata_coverage(s.db, version)?))
    }

    /// Everything stored about one message beyond its summary; None when the message is not indexed.
    /// The id of the copy of a message in a real folder (not All Mail, Starred or Labels/*): by its Message-ID, or by
    /// the Message-ID the index holds for `view_email_id`. INBOX first. `None` when the index knows no such copy.
    pub fn real_copy_of(
        &self,
        view_email_id: &str,
        message_id: Option<&str>,
    ) -> Result<Option<String>> {
        self.with_read_session(|s| {
            let message_id = match message_id.filter(|m| !m.is_empty()) {
                Some(found) => Some(found.to_owned()),
                // By folder and UID: an id written in another form (no UIDVALIDITY or checksum) is the same message.
                None => match pmb_core::helpers::parse_email_id(view_email_id) {
                    Ok(id) => {
                        s.db.prepare_cached(
                            "SELECT message_id FROM view_rows WHERE folder = ? AND uid = ?
                             UNION ALL SELECT message_id FROM messages WHERE folder = ? AND uid = ?",
                        )?
                        .query_row(params![id.folder, id.uid, id.folder, id.uid], |row| {
                            row.get::<_, Option<String>>(0)
                        })
                        .optional()?
                        .flatten()
                    }
                    Err(_) => None,
                },
            };
            let Some(message_id) = message_id.filter(|m| !m.is_empty()) else {
                return Ok(None);
            };
            Ok(s.db
                .prepare_cached(
                    "SELECT m.email_id FROM messages m LEFT JOIN folders f ON f.path = m.folder
                     WHERE m.message_id = ?
                       AND m.folder NOT LIKE 'Labels/%' AND m.folder NOT IN ('All Mail', 'Starred')
                       AND COALESCE(f.special_use, '') NOT IN ('\\All', '\\Flagged')
                     ORDER BY m.folder = 'INBOX' DESC, m.folder
                     LIMIT 1",
                )?
                .query_row([message_id], |row| row.get::<_, String>(0))
                .optional()?)
        })
    }

    pub fn get_message_metadata(&self, email_id: &str) -> Result<Option<MessageMetadata>> {
        self.with_read_session(|s| {
            if !s.is_indexed(email_id)? {
                return Ok(None);
            }
            Ok(Some(read_metadata(s.db, email_id)?))
        })
    }

    /// One indexed message by its id.
    /// A message as the local store holds it: its summary as of its folder's last sync, its stored content, and when
    /// that sync ran (epoch ms). `None` when it is not indexed or its content is not stored (synced before ADR-039, or
    /// too large).
    pub fn get_stored_email(
        &self,
        email_id: &str,
    ) -> Result<Option<(EmailSummary, StoredBody, Option<i64>)>> {
        self.with_read_session(|s| {
            let Some(content) = read_stored_body(s.db, email_id)? else {
                return Ok(None);
            };
            let Some(summary) = emails_query(
                s.db,
                "SELECT * FROM messages WHERE email_id = ?",
                &[SqlValue::Text(email_id.to_owned())],
            )?
            .into_iter()
            .next() else {
                return Ok(None);
            };
            let synced_at: Option<String> =
                s.db.prepare_cached("SELECT last_sync_at FROM sync_state WHERE folder = ?")?
                    .query_row([&summary.folder], |row| row.get(0))
                    .optional()?
                    .flatten();
            let synced_at = synced_at
                .as_deref()
                .and_then(parse_js_date)
                .map(|at| at.timestamp_millis());
            Ok(Some((summary, content, synced_at)))
        })
    }

    pub fn get_indexed_email(&self, email_id: &str) -> Result<Option<EmailSummary>> {
        self.with_read_session(|s| {
            Ok(emails_query(
                s.db,
                "SELECT * FROM messages WHERE email_id = ?",
                &[SqlValue::Text(email_id.to_owned())],
            )?
            .into_iter()
            .next())
        })
    }

    /// The clean body and its links; None when the message is not indexed.
    pub fn get_message_content(&self, email_id: &str) -> Result<Option<EmailContent>> {
        self.with_read_session(|s| {
            if !s.is_indexed(email_id)? {
                return Ok(None);
            }
            Ok(Some(read_content(s.db, email_id)?))
        })
    }

    /// The reply graph of the thread holding a message, found by its Message-ID, or by its id.
    pub fn get_thread_graph(
        &self,
        email_id: Option<&str>,
        message_id: Option<&str>,
    ) -> Result<Option<ThreadGraph>> {
        self.with_read_session(|s| Ok(crate::graph::thread_graph(s.db, email_id, message_id)?))
    }

    /// What the semantic index embeds, newest first, one entry per message (keyed on Message-ID, else email id).
    pub fn list_embedding_sources(&self, limit: usize) -> Result<Vec<EmbeddingSource>> {
        self.with_read_session(|s| {
            let mut sources: IndexMap<String, EmbeddingSource> = IndexMap::new();
            let mut stmt = s.db.prepare(
                "SELECT email_id, message_id, subject, from_json, preview FROM messages ORDER BY COALESCE(internal_date, date) DESC, uid DESC",
            )?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let email_id: String = row.get(0)?;
                let key = non_empty(row.get::<_, Option<String>>(1)?.as_deref())
                    .map_or(email_id, str::to_owned);
                if !sources.contains_key(&key) {
                    sources.insert(
                        key.clone(),
                        EmbeddingSource {
                            key,
                            subject: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                            from: crate::schema::json_array(
                                row.get::<_, Option<String>>(3)?.as_deref(),
                            ),
                            preview: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
                        },
                    );
                }
                if sources.len() >= limit {
                    break;
                }
            }
            Ok(sources.into_values().collect())
        })
    }

    /// The messages behind semantic-index keys, in the order given, keeping those the filters allow. Field shortcuts
    /// in `filters.query` count as filters; its other words do not.
    pub fn get_emails_by_keys(
        &self,
        keys: &[String],
        filters: &SearchEmailsInput,
    ) -> Result<Vec<EmailSummary>> {
        self.with_read_session(|s| {
            let structural = normalize_filters(filters, false);
            let wanted: HashSet<&String> = keys.iter().collect();
            let mut chosen: HashMap<String, EmailSummary> = HashMap::new();
            let no_bodies = HashMap::new();
            for chunk in keys.chunks(400) {
                let marks = placeholders(chunk.len());
                let params: Vec<SqlValue> = chunk
                    .iter()
                    .chain(chunk)
                    .map(|k| SqlValue::Text(k.clone()))
                    .collect();
                let rows = emails_query(
                    s.db,
                    &format!(
                        "SELECT * FROM messages WHERE message_id IN ({marks}) OR email_id IN ({marks}) ORDER BY COALESCE(internal_date, date) DESC, uid DESC"
                    ),
                    &params,
                )?;
                for email in rows {
                    let key = non_empty(email.message_id.as_deref())
                        .unwrap_or(&email.id)
                        .to_owned();
                    if wanted.contains(&key)
                        && !chosen.contains_key(&key)
                        && matches_indexed_search(&email, &structural, &no_bodies)?
                    {
                        chosen.insert(key, email);
                    }
                }
            }
            Ok(keys.iter().filter_map(|k| chosen.get(k).cloned()).collect())
        })
    }

    /// Deletes the index, the legacy JSON index and the semantic sidecar (derived from mail, so it must not outlive
    /// the index). Refuses another account's data directory first.
    pub fn clear(&self) -> Result<ClearResult> {
        ensure_account_identity_matches(
            Path::new(&self.config.data_dir),
            &self.config.smtp.username,
        )?;
        let mut guard = self.lock();
        close_inner(&mut guard);
        self.closed();
        let mut removed = false;
        let sidecar = Path::new(&self.config.data_dir).join("mail-embeddings.bin");
        for path in [&self.db_path, &self.legacy_index_path, &sidecar] {
            match std::fs::remove_file(path) {
                Ok(()) => removed = true,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(ClearResult {
            path: self.db_path.to_string_lossy().into_owned(),
            removed,
        })
    }

    pub fn list_recent_messages(&self, limit: usize) -> Result<Vec<MailboxMessage>> {
        self.with_read_session(|s| {
            let snapshot = s.load_snapshot(&SnapshotLoadOptions::default())?;
            let mut messages = build_mailbox_messages(&snapshot.messages, &snapshot.folders);
            messages.truncate(limit);
            Ok(messages)
        })
    }

    pub fn get_labels(&self, limit: usize) -> Result<Vec<MailboxLabel>> {
        self.with_read_session(|s| s.get_labels(limit))
    }

    pub fn get_threads(&self, input: &ThreadsQuery) -> Result<ThreadPage> {
        self.with_read_session(|s| s.get_threads(input))
    }

    /// The answers a reply reminder waits for: messages in the same thread as `message_id`, newer than `since_iso`,
    /// that none of `own_addresses` wrote (and, when `only_from` is given, that one of those wrote).
    pub fn get_replies_since(
        &self,
        message_id: &str,
        since_iso: &str,
        own_addresses: &[String],
        only_from: Option<&[String]>,
    ) -> Result<Vec<EmailSummary>> {
        self.with_read_session(|s| {
            let Some(key) = normalize_message_id(Some(message_id)) else {
                return Ok(Vec::new());
            };
            let Some(thread_key) = thread_key_of(s.db, &key)? else {
                return Ok(Vec::new());
            };
            let email_ids = thread_email_ids(s.db, &thread_key)?;
            let since = js_time(Some(since_iso), None);
            let from_any = |email: &EmailSummary, list: &[String]| {
                email.from.iter().any(|sender| {
                    list.iter()
                        .any(|own| is_self_address(sender.address.as_deref(), Some(own)))
                })
            };
            Ok(s.load_messages_by_email_ids(&email_ids)?
                .into_iter()
                .filter(|e| js_time(e.internal_date.as_deref(), e.date.as_deref()) > since)
                .filter(|e| !from_any(e, own_addresses))
                // A forged In-Reply-To can put any message into a thread: when the expected repliers are named, only
                // they count.
                .filter(|e| only_from.is_none_or(|list| list.is_empty() || from_any(e, list)))
                .collect())
        })
    }

    /// The conversation a message belongs to, found by its Message-ID, or by its id when it has none.
    pub fn get_thread_for_email(
        &self,
        email_id: &str,
        message_id: Option<&str>,
    ) -> Result<Option<ThreadDetail>> {
        self.with_read_session(|s| {
            let key = match normalize_message_id(message_id) {
                Some(known) => thread_key_of(s.db, &known)?,
                None => None,
            };
            let key = match key {
                Some(key) => Some(key),
                None => match canonical_of_email(s.db, email_id)? {
                    Some(canonical) => thread_key_of(s.db, &canonical)?,
                    None => None,
                },
            };
            let Some(key) = key else {
                return Ok(None);
            };
            s.load_thread_by_key(&key)
        })
    }

    pub fn get_thread_by_id(&self, thread_id: &str) -> Result<ThreadDetail> {
        self.with_read_session(|s| {
            if let Some(raw) = thread_id.strip_prefix("imap:") {
                // An "imap:<id>" thread is grouped off messages.thread_id, so its whole membership is one query.
                let messages = emails_query(
                    s.db,
                    "SELECT * FROM messages WHERE thread_id = ?",
                    &[SqlValue::Text(raw.to_owned())],
                )?;
                if !messages.is_empty() {
                    let snapshot = s.load_folders_and_metadata()?;
                    if let Some(thread) = build_threads(
                        &messages,
                        &snapshot.folders,
                        snapshot.owner_email.as_deref(),
                        None,
                    )
                    .into_iter()
                    .find(|t| t.summary.id == thread_id)
                    {
                        return Ok(thread);
                    }
                }
            }
            // Reference-chain and fallback threads need the whole index's reference graph.
            s.load_thread_by_key(thread_id)?
                .ok_or_else(|| IndexError::ThreadNotFound(thread_id.to_owned()))
        })
    }

    pub fn get_actionable_threads(&self, input: &ActionableQuery) -> Result<ThreadPage> {
        self.with_read_session(|s| s.get_actionable_threads(input))
    }

    pub fn get_sync_checkpoint_map(&self) -> Result<IndexMap<String, MailboxSyncCheckpoint>> {
        self.with_read_session(|s| {
            Ok(s.load_checkpoints()?
                .into_iter()
                .map(|c| (c.folder.clone(), c))
                .collect())
        })
    }

    pub fn get_inbox_digest(&self, input: &DigestQuery) -> Result<Value> {
        self.with_read_session(|s| s.get_inbox_digest(input))
    }

    pub fn get_follow_up_candidates(&self, input: &FollowUpQuery) -> Result<Value> {
        self.with_read_session(|s| s.get_follow_up_candidates(input))
    }

    pub fn find_document_threads(&self, input: &DocumentQuery) -> Result<Value> {
        self.with_read_session(|s| s.find_document_threads(input))
    }

    pub fn get_meeting_prep(&self, input: &MeetingPrepQuery) -> Result<Value> {
        self.with_read_session(|s| s.get_meeting_prep(input))
    }

    pub fn run_integrity_check(&self) -> Result<IntegrityReport> {
        self.with_session(|s| {
            let integrity: String =
                s.db.query_row("PRAGMA integrity_check", [], |row| {
                    row.get::<_, Option<String>>(0)
                })
                .optional()?
                .flatten()
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| "unknown".into());
            Ok(IntegrityReport {
                ok: integrity.to_lowercase() == "ok",
                integrity,
                stored_message_count: count(s.db, "SELECT COUNT(*) AS count FROM messages")?,
                fts_row_count: count(s.db, "SELECT COUNT(*) AS count FROM messages_fts")?,
                sync_checkpoint_count: count(s.db, "SELECT COUNT(*) AS count FROM sync_state")?,
            })
        })
    }

    /// Releases the SQLite handle (checkpointing the WAL) after any write in progress. Safe to call twice; the next
    /// call reopens it.
    pub fn close(&self) {
        close_inner(&mut self.lock());
        self.closed();
    }

    /// The writer let the file go: readers reopen it (or the file a clear left) on their next use.
    fn closed(&self) {
        self.ready.store(false, AtomicOrdering::SeqCst);
        self.generation.fetch_add(1, AtomicOrdering::SeqCst);
    }
}

/// SQLite's LOWER() only folds ASCII and LIKE does not ignore accents: queries compare folded text instead.
fn register_fold(db: &Connection) -> rusqlite::Result<()> {
    db.create_scalar_function(
        "FOLD",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            Ok(match ctx.get_raw(0) {
                ValueRef::Null => None,
                ValueRef::Text(text) => Some(search_key(&String::from_utf8_lossy(text))),
                ValueRef::Integer(n) => Some(search_key(&n.to_string())),
                ValueRef::Real(n) => Some(search_key(&n.to_string())),
                ValueRef::Blob(bytes) => Some(search_key(&String::from_utf8_lossy(bytes))),
            })
        },
    )?;
    Ok(())
}

fn close_inner(inner: &mut Inner) {
    if let Some(db) = inner.db.take() {
        drop(db.close());
    }
    inner.initialized = false;
    inner.cache = None;
}

fn create_private_dir(path: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

fn page_bounds(total: usize, offset: Option<i64>, limit: usize) -> (usize, usize, bool) {
    let offset = usize::try_from(offset.unwrap_or(0).max(0)).unwrap_or(0);
    let end = offset.saturating_add(limit);
    (offset, end, total > end)
}

fn slice_page<T: Clone>(items: &[T], offset: usize, end: usize) -> &[T] {
    let start = offset.min(items.len());
    &items[start..end.min(items.len())]
}

fn to_value<T: Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

fn insert_opt<T: Serialize>(map: &mut Map<String, Value>, key: &str, value: Option<T>) {
    if let Some(value) = value {
        map.insert(key.to_owned(), to_value(&value));
    }
}

fn merge(map: &mut Map<String, Value>, extra: &impl Serialize) {
    if let Value::Object(extra) = to_value(extra) {
        map.extend(extra);
    }
}

fn shaped_actionable(summary: &ActionableThreadSummary) -> Value {
    shape_thread_for_list(to_value(summary))
}

fn compare_scored(left: (f64, f64), right: (f64, f64)) -> std::cmp::Ordering {
    right
        .0
        .total_cmp(&left.0)
        .then_with(|| sort_time(right.1).total_cmp(&sort_time(left.1)))
}

impl Session<'_> {
    fn apply_snapshot(
        &mut self,
        input: &SnapshotInput,
        owner_email: Option<&str>,
        cleanup_expunged: bool,
    ) -> Result<()> {
        *self.write_version += 1;
        *self.cache = None;
        let db = self.db;
        let log = self.svc.log;
        let tx = db.unchecked_transaction()?;
        // Only this write's changes feed the thread graph update below.
        tx.execute_batch("DELETE FROM temp.touched_messages; DELETE FROM temp.label_refresh;")?;
        let special_uses_before = special_uses(&tx)?;

        set_metadata(&tx, "schemaVersion", &DB_SCHEMA_VERSION.to_string())?;
        set_metadata(&tx, "ownerEmail", owner_email.unwrap_or(""))?;
        set_metadata(&tx, "updatedAt", &input.synced_at)?;

        // The delete trigger takes each message's full-text rows with it.
        let delete_folder_messages = |folder: &str| -> rusqlite::Result<()> {
            tx.prepare_cached("DELETE FROM messages WHERE folder = ?")?
                .execute([folder])?;
            tx.prepare_cached("DELETE FROM view_rows WHERE folder = ?")?
                .execute([folder])?;
            Ok(())
        };

        let mut reset_folders: HashSet<&str> = HashSet::new();
        for stat in &input.folder_stats {
            let stored: Option<String> = tx
                .prepare_cached("SELECT uid_validity FROM sync_state WHERE folder = ?")?
                .query_row([&stat.folder], |row| row.get(0))
                .optional()?
                .flatten();
            let server = stat.uid_validity.as_deref();
            if let (Some(stored), Some(server)) = (non_empty(stored.as_deref()), non_empty(server))
                && stored != server
            {
                log.warn(
                    &format!(
                        "UIDVALIDITY changed for folder {}, clearing local index.",
                        stat.folder
                    ),
                    CONTEXT,
                    Some(json!({
                        "folder": stat.folder,
                        "storedUidValidity": stored,
                        "serverUidValidity": server,
                    })),
                );
                delete_folder_messages(&stat.folder)?;
                reset_folders.insert(&stat.folder);
            }
        }

        // "empty" carries no UID range, so the expunge cleanup below never runs for it. folderObservedEmpty is set only
        // when the server reported exists === 0 on a successful SELECT, so this purge follows a real observation.
        for stat in &input.folder_stats {
            if stat.folder_observed_empty == Some(true) {
                delete_folder_messages(&stat.folder)?;
            }
        }

        // Prune folders gone from the server only when the caller asserts the list is complete, and never on an
        // empty list (a degraded LIST response must not wipe the index). A rename looks like delete + create.
        if input.folder_list_complete && !input.folders.is_empty() {
            let current: HashSet<&str> = input.folders.iter().map(|f| f.path.as_str()).collect();
            let stored: Vec<String> = tx
                .prepare_cached("SELECT path FROM folders")?
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            for path in stored {
                if current.contains(path.as_str()) {
                    continue;
                }
                delete_folder_messages(&path)?;
                tx.prepare_cached("DELETE FROM sync_state WHERE folder = ?")?
                    .execute([&path])?;
                tx.prepare_cached("DELETE FROM folders WHERE path = ?")?
                    .execute([&path])?;
            }
        }

        for folder in &input.folders {
            let stat = input.folder_stats.iter().find(|e| e.folder == folder.path);
            tx.prepare_cached(
                "
      INSERT INTO folders (
        path, name, delimiter, special_use, listed, subscribed, flags_json,
        messages, unseen, uid_next, last_indexed_at, last_indexed_count
      ) VALUES (
        @path, @name, @delimiter, @special_use, @listed, @subscribed, @flags_json,
        @messages, @unseen, @uid_next, @last_indexed_at, @last_indexed_count
      )
      ON CONFLICT(path) DO UPDATE SET
        name = excluded.name,
        delimiter = excluded.delimiter,
        special_use = excluded.special_use,
        listed = excluded.listed,
        subscribed = excluded.subscribed,
        flags_json = excluded.flags_json,
        -- A sync's folder list carries counts only for the folders it opened (ADR-029): the others keep theirs.
        messages = COALESCE(excluded.messages, folders.messages),
        unseen = COALESCE(excluded.unseen, folders.unseen),
        uid_next = COALESCE(excluded.uid_next, folders.uid_next),
        -- A snapshot with no stat for this folder (e.g. the folder-list-only commit of a partial
        -- sync) must not claim the folder was just indexed, or erase its last count.
        last_indexed_at = COALESCE(excluded.last_indexed_at, folders.last_indexed_at),
        last_indexed_count = COALESCE(excluded.last_indexed_count, folders.last_indexed_count)
    ",
            )?
            .execute(named_params! {
                "@path": folder.path,
                "@name": folder.name,
                "@delimiter": folder.delimiter,
                "@special_use": folder.special_use,
                "@listed": i64::from(folder.listed),
                "@subscribed": i64::from(folder.subscribed),
                "@flags_json": json_text(&folder.flags),
                "@messages": opt_i64(folder.messages),
                "@unseen": opt_i64(folder.unseen),
                "@uid_next": folder.uid_next,
                "@last_indexed_at": stat.map(|_| input.synced_at.as_str()),
                "@last_indexed_count": stat.and_then(|s| opt_i64(s.fetched)),
            })?;
        }

        for stat in &input.folder_stats {
            let reset = reset_folders.contains(stat.folder.as_str());
            let last_full_sync_at = if !reset && stat.strategy == Some(SyncStrategy::Full) {
                Some(
                    stat.last_full_sync_at
                        .clone()
                        .or_else(|| stat.last_sync_at.clone())
                        .unwrap_or_else(|| input.synced_at.clone()),
                )
            } else {
                stat.last_full_sync_at.clone()
            };
            tx.prepare_cached(
                "
      INSERT INTO sync_state (
        folder, uid_validity, uid_next, highest_uid, last_sync_at, last_full_sync_at, strategy, changed, fetched, total, backfilled_to_uid, incremental_resume_uid, reconcile_resume_uid
      ) VALUES (
        @folder, @uid_validity, @uid_next, @highest_uid, @last_sync_at, @last_full_sync_at, @strategy, @changed, @fetched, @total, @backfilled_to_uid, @incremental_resume_uid, @reconcile_resume_uid
      )
      ON CONFLICT(folder) DO UPDATE SET
        uid_validity = excluded.uid_validity,
        uid_next = excluded.uid_next,
        highest_uid = excluded.highest_uid,
        last_sync_at = excluded.last_sync_at,
        last_full_sync_at = COALESCE(excluded.last_full_sync_at, sync_state.last_full_sync_at),
        strategy = excluded.strategy,
        changed = excluded.changed,
        fetched = excluded.fetched,
        total = excluded.total,
        backfilled_to_uid = excluded.backfilled_to_uid,
        incremental_resume_uid = excluded.incremental_resume_uid,
        reconcile_resume_uid = excluded.reconcile_resume_uid
    ",
            )?
            .execute(named_params! {
                "@folder": stat.folder,
                "@uid_validity": if reset { None } else { stat.uid_validity.clone() },
                "@uid_next": stat.uid_next,
                "@highest_uid": if reset { None } else { stat.highest_uid },
                "@last_sync_at": stat.last_sync_at.clone().unwrap_or_else(|| input.synced_at.clone()),
                "@last_full_sync_at": last_full_sync_at,
                "@strategy": stat.strategy.map(strategy_name),
                "@changed": i64::from(stat.changed == Some(true)),
                "@fetched": opt_i64(stat.fetched),
                "@total": opt_i64(stat.total),
                "@backfilled_to_uid": if reset { None } else { stat.backfilled_to_uid },
                "@incremental_resume_uid": if reset { None } else { stat.incremental_resume_uid },
                "@reconcile_resume_uid": if reset { None } else { stat.reconcile_resume_uid },
            })?;
        }

        // A view's messages are kept as which message each UID is (view_rows), never as rows of their own (ADR-038).
        let views = view_folders(&tx, input.emails.iter().map(|e| e.folder.as_str()))?;
        for email in &input.emails {
            if views.contains(&email.folder) {
                tx.prepare_cached(
                    "INSERT INTO view_rows (folder, uid, message_id) VALUES (?, ?, ?)
                     ON CONFLICT(folder, uid) DO UPDATE SET message_id = excluded.message_id",
                )?
                .execute(params![
                    email.folder,
                    email.uid,
                    non_empty(email.message_id.as_deref())
                ])?;
                continue;
            }
            if let Some(message_id) = non_empty(email.message_id.as_deref()) {
                // Its labels come from the label views: written again below.
                tx.prepare_cached(
                    "INSERT OR IGNORE INTO temp.label_refresh (message_id) VALUES (?)",
                )?
                .execute([message_id])?;
            }
            // Rows indexed before the UIDVALIDITY-embedding id (`folder::uid::checksum`) or before the checksum
            // (`folder::uid`) are the same physical message: carry their content over and delete them, newest shape
            // first, so exactly one row survives. A real UIDVALIDITY change already wiped the folder above.
            let mut legacy_preview: Option<String> = None;
            let mut legacy_attachment_text: Option<String> = None;
            let legacy_3 = create_email_id(&email.folder, email.uid, None);
            let legacy_2 = format!("{}::{}", encode_uri_component(&email.folder), email.uid);
            for (index, legacy_id) in [legacy_3, legacy_2].iter().enumerate() {
                if *legacy_id == email.id {
                    continue;
                }
                let found: Option<(Option<String>, Option<String>)> = tx
                    .prepare_cached(
                        "SELECT preview, attachment_text FROM messages WHERE email_id = ?",
                    )?
                    .query_row([legacy_id], |row| Ok((row.get(0)?, row.get(1)?)))
                    .optional()?;
                if let Some((preview, attachment_text)) = found {
                    if index == 0 {
                        legacy_preview = preview;
                        legacy_attachment_text = attachment_text;
                    } else {
                        legacy_preview = legacy_preview.or(preview);
                        legacy_attachment_text = legacy_attachment_text.or(attachment_text);
                    }
                    tx.prepare_cached("DELETE FROM messages WHERE email_id = ?")?
                        .execute([legacy_id])?;
                }
            }

            let from_json = json_text(&email.from);
            let to_json = json_text(&email.to);
            let cc_json = json_text(&email.cc);
            let bcc_json = json_text(&email.bcc);
            let labels_json = json_text(&email.labels);
            // RETURNING gives the stored values after COALESCE: a flags-only sync brings no preview, and the FTS row
            // must be rebuilt from what is kept (content of a fixed UID never changes, only its flags).
            let (rowid, persisted_preview, persisted_attachment_text, view_labels): (
                i64,
                Option<String>,
                Option<String>,
                Option<String>,
            ) = tx
                .prepare_cached(
                    "
      INSERT INTO messages (
        email_id, folder, uid, seq, message_id, in_reply_to, references_json, thread_id, subject,
        from_json, to_json, cc_json, bcc_json, reply_to_json, date, internal_date,
        is_read, is_starred, flags_json, size, preview, has_attachments, attachments_json, attachment_text, labels_json,
        is_automated, delivered_to
      ) VALUES (
        @email_id, @folder, @uid, @seq, @message_id, @in_reply_to, @references_json, @thread_id, @subject,
        @from_json, @to_json, @cc_json, @bcc_json, @reply_to_json, @date, @internal_date,
        @is_read, @is_starred, @flags_json, @size, @preview, @has_attachments, @attachments_json, @attachment_text, @labels_json,
        @is_automated, @delivered_to
      )
      ON CONFLICT(email_id) DO UPDATE SET
        folder = excluded.folder,
        uid = excluded.uid,
        seq = excluded.seq,
        message_id = excluded.message_id,
        in_reply_to = excluded.in_reply_to,
        references_json = excluded.references_json,
        thread_id = excluded.thread_id,
        subject = excluded.subject,
        from_json = excluded.from_json,
        to_json = excluded.to_json,
        cc_json = excluded.cc_json,
        bcc_json = excluded.bcc_json,
        reply_to_json = excluded.reply_to_json,
        date = excluded.date,
        internal_date = excluded.internal_date,
        is_read = excluded.is_read,
        is_starred = excluded.is_starred,
        flags_json = excluded.flags_json,
        size = excluded.size,
        -- A cheap flags-only sync (no message source fetched) leaves preview/
        -- attachment_text unset on the incoming row. IMAP content for a fixed
        -- UID is immutable — only flags change — so preserving the existing
        -- indexed value here is always correct, never stale.
        preview = COALESCE(excluded.preview, messages.preview),
        -- Same reasoning: a refresh that read only the structure can find fewer parts than the full message did,
        -- and a fixed UID never loses an attachment.
        has_attachments = MAX(excluded.has_attachments, messages.has_attachments),
        attachments_json = CASE WHEN excluded.attachments_json = '[]' THEN messages.attachments_json
          ELSE excluded.attachments_json END,
        attachment_text = COALESCE(excluded.attachment_text, messages.attachment_text),
        labels_json = excluded.labels_json,
        -- Same reasoning: a flags-only refresh fetches no headers, so is_automated arrives
        -- NULL; the headers of a fixed UID never change, so keeping the stored verdict is safe.
        is_automated = COALESCE(excluded.is_automated, messages.is_automated),
        delivered_to = COALESCE(excluded.delivered_to, messages.delivered_to)
      RETURNING rowid, preview, attachment_text, view_labels_json
    ",
                )?
                .query_row(
                    named_params! {
                        "@email_id": email.id,
                        "@folder": email.folder,
                        "@uid": email.uid,
                        "@seq": email.seq,
                        "@message_id": email.message_id,
                        "@in_reply_to": email.in_reply_to,
                        "@references_json": json_text(email.references.as_deref().unwrap_or_default()),
                        "@thread_id": email.thread_id,
                        "@subject": email.subject,
                        "@from_json": from_json,
                        "@to_json": to_json,
                        "@cc_json": cc_json,
                        "@bcc_json": bcc_json,
                        "@reply_to_json": json_text(&email.reply_to),
                        "@date": email.date,
                        "@internal_date": email.internal_date,
                        "@is_read": i64::from(email.is_read),
                        "@is_starred": i64::from(email.is_starred),
                        "@flags_json": json_text(&email.flags),
                        "@size": opt_i64(email.size),
                        "@preview": email.preview.clone().or(legacy_preview),
                        "@has_attachments": i64::from(email.has_attachments),
                        "@attachments_json": json_text(&email.attachments),
                        "@attachment_text": email.attachment_text.clone().or(legacy_attachment_text),
                        "@labels_json": labels_json,
                        "@is_automated": email.is_automated.map(i64::from),
                        "@delivered_to": email.delivered_to,
                    },
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )?;

            // Like the longer text, the content is kept when a flags-only sync brings none.
            if let Some(stored) = email.stored_body.as_deref() {
                write_content(&tx, &email.id, stored)?;
            }
            // The key and full-text row carry the labels the views give it as well (ADR-038).
            let email = &EmailSummary {
                labels: merged_labels(email.labels.clone(), json_array(view_labels.as_deref())),
                ..email.clone()
            };
            let labels_json = json_text(&email.labels);
            tx.prepare_cached(
                "
      INSERT INTO message_keys (email_id, subject_key, preview_key, from_key, to_key, cc_key, bcc_key, labels_key, folder_key)
      VALUES (@email_id, FOLD(@subject), FOLD(@preview), FOLD(@from_json), FOLD(@to_json), FOLD(@cc_json), FOLD(@bcc_json), FOLD(@labels_json), FOLD(@folder))
      ON CONFLICT(email_id) DO UPDATE SET
        subject_key = excluded.subject_key, preview_key = excluded.preview_key, from_key = excluded.from_key,
        to_key = excluded.to_key, cc_key = excluded.cc_key, bcc_key = excluded.bcc_key,
        labels_key = excluded.labels_key, folder_key = excluded.folder_key
    ",
            )?
            .execute(named_params! {
                "@email_id": email.id,
                "@folder": email.folder,
                "@subject": email.subject,
                "@preview": persisted_preview,
                "@from_json": from_json,
                "@to_json": to_json,
                "@cc_json": cc_json,
                "@bcc_json": bcc_json,
                "@labels_json": labels_json,
            })?;
            // Like preview, the longer text is kept when a flags-only sync brings none.
            if let Some(text) = non_empty(email.index_text.as_deref()) {
                tx.prepare_cached(
                    "
      INSERT INTO message_bodies (email_id, body) VALUES (?, ?)
      ON CONFLICT(email_id) DO UPDATE SET body = excluded.body
    ",
                )?
                .execute(params![email.id, text])?;
            }
            let body = read_body(&tx, &email.id)?;
            let preview = body.or(persisted_preview).unwrap_or_default();
            insert_fts(
                &tx,
                rowid,
                &email.id,
                &fts_columns(email, &preview, persisted_attachment_text.as_deref()),
            )?;
        }

        // Flags-only sweeps: bring read/starred state in line with the server and drop rows it no longer has.
        // Applied after this snapshot's own upserts, which were fetched first.
        for stat in &input.folder_stats {
            let Some(sweep) = &stat.flag_sweep else {
                continue;
            };
            if reset_folders.contains(stat.folder.as_str()) {
                continue;
            }
            if views.contains(&stat.folder) {
                // A view keeps no flags: only what is gone from it.
                let (low, high) = sweep.range.unwrap_or((0, u32::MAX));
                let present: HashSet<u32> = sweep.present.iter().copied().collect();
                let gone: Vec<u32> = tx
                    .prepare_cached(
                        "SELECT uid FROM view_rows WHERE folder = ? AND uid BETWEEN ? AND ?",
                    )?
                    .query_map(params![&stat.folder, low, high], |row| row.get(0))?
                    .collect::<rusqlite::Result<Vec<u32>>>()?
                    .into_iter()
                    .filter(|uid| !present.contains(uid))
                    .collect();
                for uid in gone {
                    tx.prepare_cached("DELETE FROM view_rows WHERE folder = ? AND uid = ?")?
                        .execute(params![&stat.folder, uid])?;
                }
                continue;
            }
            let present: HashSet<u32> = sweep.present.iter().copied().collect();
            let unseen: HashSet<u32> = sweep.unseen.iter().copied().collect();
            let flagged: HashSet<u32> = sweep.flagged.iter().copied().collect();
            type SweepRow = (String, i64, i64, i64, Option<String>);
            // A reconcile window sweeps its UID range only: rows outside it are not judged.
            let (low, high) = sweep.range.unwrap_or((0, u32::MAX));
            let rows: Vec<SweepRow> = tx
                .prepare_cached(
                    "SELECT email_id, uid, is_read, is_starred, flags_json FROM messages
                     WHERE folder = ? AND uid BETWEEN ? AND ?",
                )?
                .query_map(params![&stat.folder, low, high], |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                })?
                .collect::<rusqlite::Result<_>>()?;
            for (email_id, uid, is_read_now, is_starred_now, flags_json) in rows {
                let uid = u32::try_from(uid).unwrap_or(0);
                if !present.contains(&uid) {
                    tx.prepare_cached("DELETE FROM messages WHERE email_id = ?")?
                        .execute([&email_id])?;
                    continue;
                }
                let is_read = i64::from(!unseen.contains(&uid));
                let is_starred = i64::from(flagged.contains(&uid));
                if is_read == is_read_now && is_starred == is_starred_now {
                    continue;
                }
                let mut flags: Vec<String> =
                    serde_json::from_str::<Value>(flags_json.as_deref().unwrap_or("[]"))
                        .ok()
                        .and_then(|v| match v {
                            Value::Array(items) => Some(
                                items
                                    .into_iter()
                                    .filter_map(|f| f.as_str().map(str::to_owned))
                                    .collect(),
                            ),
                            _ => None,
                        })
                        .unwrap_or_default();
                flags.retain(|f| f != "\\Seen" && f != "\\Flagged");
                if is_read == 1 {
                    flags.push("\\Seen".into());
                }
                if is_starred == 1 {
                    flags.push("\\Flagged".into());
                }
                tx.prepare_cached(
                    "UPDATE messages SET is_read = ?, is_starred = ?, flags_json = ? WHERE email_id = ?",
                )?
                .execute(params![is_read, is_starred, json_text(&flags), email_id])?;
            }
        }

        if cleanup_expunged {
            tx.execute_batch(
                "
      CREATE TEMP TABLE IF NOT EXISTS temp_snapshot_uids (
        uid INTEGER PRIMARY KEY
      )
    ",
            )?;
            // Scoped to the UID range this call re-scanned, not the whole folder: a full sync fetches one window, and
            // treating everything outside it as expunged would make backfill delete what the last window added.
            let mut ranges: IndexMap<&str, (IndexSet<u32>, u32, u32)> = IndexMap::new();
            for stat in &input.folder_stats {
                if let (Some(SyncStrategy::Full), Some(start), Some(end)) =
                    (stat.strategy, stat.range_start_uid, stat.range_end_uid)
                {
                    ranges.insert(&stat.folder, (IndexSet::new(), start, end));
                }
            }
            for email in &input.emails {
                if let Some(range) = ranges.get_mut(email.folder.as_str()) {
                    range.0.insert(email.uid);
                }
            }
            for (folder, (uids, start, end)) in &ranges {
                tx.execute_batch("DELETE FROM temp_snapshot_uids")?;
                for uid in uids {
                    tx.prepare_cached("INSERT OR IGNORE INTO temp_snapshot_uids(uid) VALUES (?)")?
                        .execute([uid])?;
                }
                tx.prepare_cached(
                    "
          DELETE FROM messages
          WHERE folder = ?
            AND uid BETWEEN ? AND ?
            AND uid NOT IN (SELECT uid FROM temp_snapshot_uids)
        ",
                )?
                .execute(params![folder, start, end])?;
                tx.prepare_cached(
                    "DELETE FROM view_rows WHERE folder = ? AND uid BETWEEN ? AND ?
                       AND uid NOT IN (SELECT uid FROM temp_snapshot_uids)",
                )?
                .execute(params![folder, start, end])?;
            }
            tx.execute_batch("DELETE FROM temp_snapshot_uids")?;
        }

        let refresh: Vec<String> = tx
            .prepare("SELECT message_id FROM temp.label_refresh")?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        tx.execute_batch("DELETE FROM temp.label_refresh")?;
        refresh_labels(&tx, &refresh)?;

        let (folders, owner) = graph_inputs(&tx)?;
        if special_uses(&tx)? == special_uses_before {
            update_graph(&tx, &folders, owner.as_deref())?;
        } else {
            // A folder's special use decides which copy of a message is its primary one, for every message.
            rebuild_graph(&tx, &folders, owner.as_deref())?;
        }
        tx.commit()?;

        if cleanup_expunged {
            // auto_vacuum = INCREMENTAL only marks freed pages; this returns them. Done on the rare full-sync path.
            run_to_end(db, "PRAGMA incremental_vacuum")?;
        }
        Ok(())
    }

    fn maybe_import_legacy_index(&mut self) -> Result<()> {
        if get_metadata(self.db, "schemaVersion")?.is_some() {
            return Ok(());
        }
        let svc = self.svc;
        let owner = svc.owner_email();
        let imported = match read_regular_file(&svc.legacy_index_path, None) {
            Err(error) => {
                if !error.is_not_found() {
                    svc.log.warn(
                        "Failed to import legacy JSON mailbox index",
                        CONTEXT,
                        Some(json!({ "error": error.to_string() })),
                    );
                }
                false
            }
            Ok(raw) => match serde_json::from_str::<LegacyLocalIndexFile>(&raw) {
                Err(error) => {
                    svc.log.warn(
                        "Failed to import legacy JSON mailbox index",
                        CONTEXT,
                        Some(json!({ "error": error.to_string() })),
                    );
                    false
                }
                Ok(legacy) => {
                    svc.log.info(
                        "Importing legacy JSON mailbox index into SQLite",
                        CONTEXT,
                        Some(json!({ "legacyPath": svc.legacy_index_path.to_string_lossy() })),
                    );
                    let input = SnapshotInput {
                        folders: legacy.folders.unwrap_or_default(),
                        folder_list_complete: false,
                        emails: legacy.messages.unwrap_or_default().into_values().collect(),
                        synced_at: non_empty(legacy.updated_at.as_deref())
                            .map_or_else(now_iso, str::to_owned),
                        folder_stats: legacy
                            .indexed_folders
                            .unwrap_or_default()
                            .into_values()
                            .map(|entry| MailboxSyncCheckpoint {
                                folder: entry.path,
                                fetched: Some(entry.last_indexed_count.unwrap_or(0)),
                                total: Some(entry.messages.unwrap_or(0)),
                                ..MailboxSyncCheckpoint::default()
                            })
                            .collect(),
                    };
                    match self.apply_snapshot(&input, owner.as_deref(), false) {
                        Ok(()) => true,
                        Err(error) => {
                            svc.log.warn(
                                "Failed to import legacy JSON mailbox index",
                                CONTEXT,
                                Some(json!({ "error": error.to_string() })),
                            );
                            false
                        }
                    }
                }
            },
        };
        if !imported {
            set_metadata(self.db, "schemaVersion", &DB_SCHEMA_VERSION.to_string())?;
            set_metadata(self.db, "ownerEmail", owner.as_deref().unwrap_or(""))?;
            set_metadata(self.db, "updatedAt", "")?;
        }
        Ok(())
    }

    // Metadata and folders only, no message rows.
    fn load_folders_and_metadata(&self) -> Result<Snapshot> {
        let metadata: HashMap<String, String> = self
            .db
            .prepare_cached("SELECT key, value FROM metadata")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let folders = self
            .db
            .prepare_cached("SELECT * FROM folders ORDER BY path ASC")?
            .query_map([], row_to_folder_info)?
            .collect::<rusqlite::Result<_>>()?;
        let indexed_folders = self
            .db
            .prepare_cached(
                "
        SELECT path, messages, unseen, special_use, last_indexed_at, last_indexed_count
        FROM folders
        ORDER BY path ASC
      ",
            )?
            .query_map([], row_to_indexed_folder)?
            .collect::<rusqlite::Result<_>>()?;
        let read = |key: &str| metadata.get(key).filter(|v| !v.is_empty()).cloned();
        Ok(Snapshot {
            owner_email: read("ownerEmail"),
            updated_at: read("updatedAt"),
            folders,
            indexed_folders,
            messages: Vec::new(),
        })
    }

    fn load_checkpoints(&self) -> Result<Vec<MailboxSyncCheckpoint>> {
        Ok(self
            .db
            .prepare_cached(
                "
        SELECT folder, uid_validity, uid_next, highest_uid, last_sync_at, last_full_sync_at, strategy, changed, fetched, total, backfilled_to_uid, incremental_resume_uid, reconcile_resume_uid
        FROM sync_state
        ORDER BY folder ASC
      ",
            )?
            .query_map([], row_to_checkpoint)?
            .collect::<rusqlite::Result<_>>()?)
    }

    // The message rows, newest first, capped at DEFAULT_SNAPSHOT_LIMIT by default so thread and status builders
    // never materialize the whole mailbox at once.
    fn load_messages(&self, options: &SnapshotLoadOptions) -> Result<Vec<EmailSummary>> {
        let mut conditions = Vec::new();
        let mut params = Vec::new();
        if let Some(folder) = non_empty(options.folder.as_deref()) {
            conditions.push("folder = ?".to_owned());
            params.push(SqlValue::Text(folder.to_owned()));
        }
        if let Some(is_read) = options.is_read {
            conditions.push("is_read = ?".to_owned());
            params.push(SqlValue::Integer(i64::from(is_read)));
        }
        if let Some(from) = parse_date_range(options.since.as_deref(), None)?.from {
            conditions.push("COALESCE(internal_date, date) >= ?".to_owned());
            params.push(SqlValue::Text(iso_string(from)));
        }
        let mut sql = "SELECT * FROM messages".to_owned();
        if !conditions.is_empty() {
            sql.push_str(&format!(" WHERE {}", conditions.join(" AND ")));
        }
        sql.push_str(" ORDER BY COALESCE(internal_date, date) DESC, uid DESC LIMIT ? OFFSET ?");
        let limit = options.limit.unwrap_or(DEFAULT_SNAPSHOT_LIMIT);
        params.push(SqlValue::Integer(i64::try_from(limit).unwrap_or(i64::MAX)));
        params.push(SqlValue::Integer(0));
        emails_query(self.db, &sql, &params)
    }

    fn load_snapshot(&self, options: &SnapshotLoadOptions) -> Result<Snapshot> {
        let mut snapshot = self.load_folders_and_metadata()?;
        snapshot.messages = self.load_messages(options)?;
        Ok(snapshot)
    }

    fn load_messages_by_email_ids(&self, email_ids: &[String]) -> Result<Vec<EmailSummary>> {
        let mut result = Vec::new();
        for chunk in email_ids.chunks(500) {
            let params: Vec<SqlValue> = chunk.iter().map(|id| SqlValue::Text(id.clone())).collect();
            result.extend(emails_query(
                self.db,
                &format!(
                    "SELECT * FROM messages WHERE email_id IN ({})",
                    placeholders(chunk.len())
                ),
                &params,
            )?);
        }
        Ok(result)
    }

    // Each thread's ranking stats over the whole index, kept until this process or another one writes to it.
    fn load_thread_stats(&mut self) -> Result<Arc<Vec<ThreadStat>>> {
        let data_version: i64 = self
            .db
            .pragma_query_value(None, "data_version", |row| row.get(0))?;
        let version = format!("{}:{data_version}", self.write_version);
        if let Some(cached) = self.cache.as_ref()
            && cached.version == version
        {
            return Ok(cached.stats.clone());
        }
        // Kept by the graph as it writes each thread (ADR-037): a row per thread, never the messages.
        let stats = Arc::new(
            self.db
                .prepare_cached(
                    "SELECT thread_key, latest_date, unread_count, pending_on, is_starred, has_attachments
                     FROM thread_stats",
                )?
                .query_map([], |row| {
                    Ok(ThreadStat {
                        key: row.get(0)?,
                        latest_date: row.get(1)?,
                        unread_count: row.get::<_, i64>(2)? as u64,
                        pending_on: match row.get::<_, String>(3)?.as_str() {
                            "you" => PendingOn::You,
                            "them" => PendingOn::Them,
                            _ => PendingOn::Unknown,
                        },
                        is_starred: row.get::<_, i64>(4)? == 1,
                        has_attachments: row.get::<_, i64>(5)? == 1,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?,
        );
        *self.cache = Some(ThreadIndexCache {
            version,
            stats: stats.clone(),
        });
        Ok(stats)
    }

    // The stored thread keys of the messages of `emails`.
    fn known_keys(&self, emails: &[EmailSummary]) -> Result<ThreadMap> {
        let canonicals: Vec<String> = emails
            .iter()
            .map(canonical_message_key)
            .collect::<IndexSet<_>>()
            .into_iter()
            .collect();
        Ok(ThreadMap {
            key_by_message: keys_of(self.db, &canonicals)?,
        })
    }

    // One thread by its key, built from its whole membership.
    fn load_thread_by_key(&mut self, thread_id: &str) -> Result<Option<ThreadDetail>> {
        let email_ids = thread_email_ids(self.db, thread_id)?;
        if email_ids.is_empty() {
            return Ok(None);
        }
        let snapshot = self.load_folders_and_metadata()?;
        let messages = self.load_messages_by_email_ids(&email_ids)?;
        let map = self.known_keys(&messages)?;
        Ok(build_threads(
            &messages,
            &snapshot.folders,
            snapshot.owner_email.as_deref(),
            Some(&map.key_by_message),
        )
        .into_iter()
        .find(|t| t.summary.id == thread_id))
    }

    // A candidate without a persisted thread_id is only resolved through the reference chain when it references
    // something, or something references it (a root has no headers but a reply points at it via In-Reply-To).
    fn has_unresolved_reference_candidate(&self, candidates: &[EmailSummary]) -> Result<bool> {
        for email in candidates {
            if email
                .thread_id
                .as_deref()
                .is_some_and(|t| !t.trim().is_empty())
            {
                continue;
            }
            if non_empty(email.in_reply_to.as_deref()).is_some()
                || email.references.as_ref().is_some_and(|r| !r.is_empty())
            {
                return Ok(true);
            }
            if let Some(message_id) = non_empty(email.message_id.as_deref()) {
                let referenced = self
                    .db
                    .prepare_cached("SELECT 1 FROM messages WHERE in_reply_to = ? LIMIT 1")?
                    .query_row([message_id], |_| Ok(()))
                    .optional()?;
                if referenced.is_some() {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    // Adds every message of the candidates' threads (from the whole-index thread map). Returns the map's keys, which
    // build_threads must use: on a partial set of messages it could land on another key.
    fn add_threads_from_map(
        &mut self,
        by_id: &mut IndexMap<String, EmailSummary>,
    ) -> Result<Arc<ThreadMap>> {
        let emails: Vec<EmailSummary> = by_id.values().cloned().collect();
        let wanted: IndexSet<String> = self
            .known_keys(&emails)?
            .key_by_message
            .into_values()
            .collect();
        let mut email_ids = Vec::new();
        for key in wanted {
            email_ids.extend(thread_email_ids(self.db, &key)?);
        }
        for email in self.load_messages_by_email_ids(&email_ids)? {
            by_id.insert(email.id.clone(), email);
        }
        let all: Vec<EmailSummary> = by_id.values().cloned().collect();
        Ok(Arc::new(self.known_keys(&all)?))
    }

    // The second half of the SQL-prefilter-then-expand pattern: every candidate's persisted thread_id membership
    // (unbounded by DEFAULT_SNAPSHOT_LIMIT), and for reference-chain threads the full membership from the thread map,
    // so a thread is never built from a partial view with a different synthetic id.
    fn expand_candidates_to_full_threads(
        &mut self,
        candidates: Vec<EmailSummary>,
    ) -> Result<(Vec<EmailSummary>, Option<Arc<ThreadMap>>)> {
        let unresolved = self.has_unresolved_reference_candidate(&candidates)?;
        let thread_ids: Vec<String> = candidates
            .iter()
            .filter_map(|e| e.thread_id.as_deref().map(str::trim))
            .filter(|t| !t.is_empty())
            .map(str::to_owned)
            .collect::<IndexSet<_>>()
            .into_iter()
            .collect();
        let mut by_id: IndexMap<String, EmailSummary> =
            candidates.into_iter().map(|e| (e.id.clone(), e)).collect();
        for chunk in thread_ids.chunks(200) {
            let params: Vec<SqlValue> = chunk.iter().map(|t| SqlValue::Text(t.clone())).collect();
            for email in emails_query(
                self.db,
                &format!(
                    "SELECT * FROM messages WHERE thread_id IN ({})",
                    placeholders(chunk.len())
                ),
                &params,
            )? {
                by_id.insert(email.id.clone(), email);
            }
        }
        if unresolved {
            let map = self.add_threads_from_map(&mut by_id)?;
            return Ok((by_id.into_values().collect(), Some(map)));
        }
        Ok((by_id.into_values().collect(), None))
    }

    fn threads_for(
        &self,
        snapshot: &Snapshot,
        messages: &[EmailSummary],
        map: Option<&ThreadMap>,
    ) -> Vec<ThreadDetail> {
        build_threads(
            messages,
            &snapshot.folders,
            snapshot.owner_email.as_deref(),
            map.map(|m| &m.key_by_message),
        )
    }

    fn get_status(&mut self) -> Result<LocalIndexStatus> {
        let snapshot = self.load_folders_and_metadata()?;
        let checkpoints = self.load_checkpoints()?;
        // Real counts: the thread/label builders below read a capped set, but these must not plateau at the cap.
        let mut by_folder: HashMap<String, u64> = HashMap::new();
        {
            let mut stmt = self.db.prepare_cached(
                "SELECT folder, COUNT(*) AS count FROM messages GROUP BY folder
                     UNION ALL SELECT folder, COUNT(*) AS count FROM view_rows GROUP BY folder",
            )?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                by_folder.insert(
                    row.get(0)?,
                    u64::try_from(row.get::<_, i64>(1)?).unwrap_or(0),
                );
            }
        }
        let stored = count(self.db, "SELECT COUNT(*) AS count FROM messages")?;
        let deduped = count(
            self.db,
            "SELECT COUNT(DISTINCT COALESCE(message_id, email_id)) AS count FROM messages",
        )?;
        // From the reply graph and the distinct (folder, labels) pairs, in SQL: the status follows every snapshot,
        // and loading messages here held thousands of rows in memory per window (ADR-034).
        let thread_count = count(
            self.db,
            "SELECT COUNT(DISTINCT thread_key) AS count FROM thread_nodes",
        )?;
        let mut labels: HashSet<String> = HashSet::new();
        {
            let mut stmt = self
                .db
                .prepare_cached("SELECT DISTINCT folder, labels_json FROM messages")?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let folder: String = row.get(0)?;
                let email = EmailSummary {
                    labels: crate::schema::json_array(row.get::<_, Option<String>>(1)?.as_deref()),
                    folder,
                    ..EmailSummary::default()
                };
                let info = snapshot.folders.iter().find(|f| f.path == email.folder);
                labels.extend(
                    crate::threads::normalized_mailbox_labels_for(&email, info)
                        .into_iter()
                        .map(|l| l.to_lowercase()),
                );
            }
        }
        let label_count = labels.len() as u64;
        let age = index_age_minutes(snapshot.updated_at.as_deref());
        Ok(LocalIndexStatus {
            path: self.svc.db_path.to_string_lossy().into_owned(),
            owner_email: snapshot.owner_email.clone(),
            updated_at: snapshot.updated_at.clone(),
            age_minutes: age.map(|a| a as f64),
            stale_threshold_minutes: STALE_THRESHOLD_MINUTES as f64,
            is_stale: is_index_stale(age),
            last_sync_at: snapshot.updated_at.clone(),
            index_freshness_minutes: age.map(|a| a as f64),
            // Selectable folders never synced: mail there is invisible to every index-backed tool.
            unsynced_folders: snapshot
                .folders
                .iter()
                .filter(|f| {
                    f.noselect != Some(true)
                        && !f
                            .flags
                            .iter()
                            .any(|flag| flag.to_lowercase() == "\\noselect")
                        && !checkpoints.iter().any(|c| c.folder == f.path)
                })
                .map(|f| f.path.clone())
                .collect(),
            folder_count: snapshot.folders.len() as u64,
            label_count,
            thread_count,
            stored_message_count: stored,
            deduped_message_count: deduped,
            history: checkpoints
                .iter()
                .map(|c| {
                    let indexed = by_folder.get(&c.folder).copied().unwrap_or(0);
                    let server = c.total;
                    IndexHistoryEntry {
                        folder: c.folder.clone(),
                        indexed_messages: indexed,
                        server_messages: server,
                        percent: server
                            .filter(|s| *s > 0)
                            .map(|s| js_round(indexed as f64 / s as f64 * 100.0).min(100.0)),
                        // A folder with no messages has nothing to walk back through.
                        history_complete: c.history_complete(),
                    }
                })
                .collect(),
            sync_checkpoints: checkpoints,
            folders: snapshot.indexed_folders,
        })
    }

    fn read_last_sync_at(&self) -> Result<Option<String>> {
        Ok(get_metadata(self.db, "updatedAt")?.filter(|v| !v.is_empty()))
    }

    // FTS matched on the longer text too, so the query check that follows must see it.
    fn attach_indexed_bodies(&self, emails: &[EmailSummary]) -> Result<HashMap<String, String>> {
        let mut bodies = HashMap::new();
        for chunk in emails.chunks(400) {
            let params: Vec<SqlValue> =
                chunk.iter().map(|e| SqlValue::Text(e.id.clone())).collect();
            let mut stmt = self.db.prepare(&format!(
                "SELECT email_id, body FROM message_bodies WHERE email_id IN ({})",
                placeholders(chunk.len())
            ))?;
            let rows = stmt.query_map(params_from_iter(params.iter()), |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (id, body) = row?;
                if !body.is_empty() {
                    bodies.insert(id, body);
                }
            }
        }
        Ok(bodies)
    }

    fn search_fts_ids(&self, query: &str, limit: usize) -> (Vec<String>, Option<String>) {
        let Some(match_expr) = fts_match_expr(query) else {
            // Nothing survived parsing: the search could not run, which is not "no results".
            return (
                Vec::new(),
                Some(format!(
                    "Search query \"{query}\" contained no searchable terms — the search did not run."
                )),
            );
        };
        let run = || -> rusqlite::Result<Vec<String>> {
            let mut stmt = self.db.prepare_cached(
                "SELECT email_id FROM messages_fts WHERE messages_fts MATCH ? LIMIT ?",
            )?;
            let ids = stmt
                .query_map(
                    params![match_expr, i64::try_from(limit).unwrap_or(i64::MAX)],
                    |row| row.get::<_, Option<String>>(0),
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(ids.into_iter().map(Option::unwrap_or_default).collect())
        };
        match run() {
            Ok(ids) => (ids, None),
            Err(error) => {
                self.svc.log.warn(
                    "FTS search failed, falling back to metadata scan",
                    CONTEXT,
                    Some(json!({ "query": query, "error": error.to_string() })),
                );
                (
                    Vec::new(),
                    Some(format!(
                        "Full-text search failed for query \"{query}\" (likely invalid FTS5 syntax) — results below are empty, not necessarily \"no matches\". Try a simpler query."
                    )),
                )
            }
        }
    }

    fn load_candidate_emails(
        &self,
        filters: &SearchEmailsInput,
        extra: Option<&SqlFilter>,
        limit_hint: usize,
        warnings: &mut Vec<String>,
    ) -> Result<(Vec<EmailSummary>, HashMap<String, String>)> {
        let mut conditions: Vec<String> = Vec::new();
        let mut params: Vec<SqlValue> = Vec::new();
        let query = non_empty(filters.query.as_deref());
        if let Some(query) = query {
            let (ids, warning) = self.search_fts_ids(query, limit_hint);
            warnings.extend(warning);
            if ids.is_empty() {
                return Ok((Vec::new(), HashMap::new()));
            }
            conditions.push(format!("email_id IN ({})", placeholders(ids.len())));
            params.extend(ids.into_iter().map(SqlValue::Text));
        }
        if let Some(folder) = non_empty(filters.folder.as_deref()) {
            conditions.push("folder = ?".into());
            params.push(SqlValue::Text(folder.to_owned()));
        }
        for (column, value) in [
            ("is_read", filters.is_read),
            ("is_starred", filters.is_starred),
            ("has_attachments", filters.has_attachment),
        ] {
            if let Some(value) = value {
                conditions.push(format!("{column} = ?"));
                params.push(SqlValue::Integer(i64::from(value)));
            }
        }
        add_like(
            &mut conditions,
            &mut params,
            &["subject_key"],
            filters.subject.as_deref(),
        );
        if let Some(domain) = non_empty(filters.sender_domain.as_deref()) {
            conditions.push(
                "email_id IN (SELECT email_id FROM message_keys WHERE from_key LIKE ? ESCAPE '\\')"
                    .into(),
            );
            params.push(SqlValue::Text(format!(
                "%{}%",
                escape_like(&fold_search_text(domain))
            )));
        }
        // from/to/messageId narrow the SQL candidates too, or a match older than the candidate window is missed.
        add_like(
            &mut conditions,
            &mut params,
            &["from_key"],
            filters.from.as_deref(),
        );
        add_like(
            &mut conditions,
            &mut params,
            &["to_key", "cc_key", "bcc_key"],
            filters.to.as_deref(),
        );
        if let Some(message_id) = non_empty(filters.message_id.as_deref()) {
            conditions.push("message_id = ?".into());
            params.push(SqlValue::Text(message_id.to_owned()));
        }
        if let Some(thread_id) = non_empty(filters.thread_id.as_deref()) {
            conditions.push("thread_id = ?".into());
            params.push(SqlValue::Text(thread_id.to_owned()));
        }
        // Compared as strings against full ISO timestamps; the same days and instants as the live IMAP search.
        let range = parse_date_range(filters.date_from.as_deref(), filters.date_to.as_deref())?;
        if let Some(from) = range.from {
            conditions.push("COALESCE(internal_date, date) >= ?".into());
            params.push(SqlValue::Text(iso_string(from)));
        }
        if let Some(until) = range.until {
            conditions.push("COALESCE(internal_date, date) < ?".into());
            params.push(SqlValue::Text(iso_string(until)));
        }
        if let Some(extra) = extra {
            conditions.extend(extra.conditions.iter().cloned());
            params.extend(extra.params.iter().cloned());
        }
        let mut sql = "SELECT * FROM messages".to_owned();
        if !conditions.is_empty() {
            sql.push_str(&format!(" WHERE {}", conditions.join(" AND ")));
        }
        sql.push_str(" ORDER BY COALESCE(internal_date, date) DESC, uid DESC LIMIT ?");
        params.push(SqlValue::Integer(
            i64::try_from(limit_hint).unwrap_or(i64::MAX),
        ));
        let candidates = emails_query(self.db, &sql, &params)?;
        let bodies = if query.is_some() {
            self.attach_indexed_bodies(&candidates)?
        } else {
            HashMap::new()
        };
        Ok((candidates, bodies))
    }

    fn thread_search_result(
        &self,
        thread: ThreadDetail,
        filters: &SearchEmailsInput,
        limit: usize,
        freshness: IndexFreshness,
    ) -> Result<SearchResult> {
        let emails: Vec<EmailSummary> = thread.messages.into_iter().map(|m| m.summary).collect();
        let bodies = if filters.query.is_some() {
            self.attach_indexed_bodies(&emails)?
        } else {
            HashMap::new()
        };
        let without_thread = SearchEmailsInput {
            thread_id: None,
            ..filters.clone()
        };
        let mut matches = Vec::new();
        for email in sort_emails_by_newest(emails) {
            if matches_indexed_search(&email, &without_thread, &bodies)? {
                matches.push((search_relevance_score(&email, filters), email));
            }
        }
        matches.sort_by(|a, b| b.0.total_cmp(&a.0));
        let total = matches.len();
        Ok(SearchResult {
            total,
            has_more: total > limit,
            emails: matches.into_iter().take(limit).map(|(_, e)| e).collect(),
            freshness,
            stale_warning: None,
            warnings: None,
        })
    }

    fn is_indexed(&self, email_id: &str) -> Result<bool> {
        Ok(self
            .db
            .prepare_cached("SELECT 1 FROM messages WHERE email_id = ?")?
            .query_row([email_id], |_| Ok(()))
            .optional()?
            .is_some())
    }

    // Keeps the messages of a thread that meet `extra`.
    fn retain_matching(&self, thread: &mut ThreadDetail, extra: Option<&SqlFilter>) -> Result<()> {
        let Some(extra) = extra.filter(|e| !e.conditions.is_empty()) else {
            return Ok(());
        };
        let ids: Vec<String> = thread
            .messages
            .iter()
            .map(|m| m.summary.id.clone())
            .collect();
        let mut kept = HashSet::new();
        for chunk in ids.chunks(500) {
            let mut params: Vec<SqlValue> =
                chunk.iter().map(|id| SqlValue::Text(id.clone())).collect();
            params.extend(extra.params.iter().cloned());
            let sql = format!(
                "SELECT email_id FROM messages WHERE email_id IN ({}) AND {}",
                placeholders(chunk.len()),
                extra.conditions.join(" AND ")
            );
            let mut stmt = self.db.prepare(&sql)?;
            for id in stmt.query_map(params_from_iter(params.iter()), |row| {
                row.get::<_, String>(0)
            })? {
                kept.insert(id?);
            }
        }
        thread.messages.retain(|m| kept.contains(&m.summary.id));
        Ok(())
    }

    fn search(
        &mut self,
        filters: &SearchEmailsInput,
        extra: Option<&SqlFilter>,
    ) -> Result<SearchResult> {
        let mut normalized = normalize_filters(filters, true);
        // A view is not stored as rows (ADR-038): it is what it shows of the real rows.
        if let Some(folder) = non_empty(normalized.folder.as_deref()).map(str::to_owned)
            && view_folders(self.db, std::iter::once(folder.as_str()))?.contains(&folder)
        {
            let special_use: Option<String> = self
                .db
                .prepare_cached("SELECT special_use FROM folders WHERE path = ?")?
                .query_row([&folder], |row| row.get(0))
                .optional()?
                .flatten();
            normalized.folder = None;
            if folder.starts_with("Labels/") {
                normalized.label = normalize_mailbox_label(Some(&folder));
            } else if folder == "Starred" || special_use.as_deref() == Some("\\Flagged") {
                normalized.is_starred = Some(true);
            }
        }
        let limit = normalized.limit.map_or(50, |l| l as usize);
        let thread_id = normalized
            .thread_id
            .as_deref()
            .filter(|t| !t.trim().is_empty())
            .map(str::to_owned);
        let unrestricted = non_empty(normalized.folder.as_deref()).is_none()
            && normalized.is_read.is_none()
            && non_empty(normalized.date_from.as_deref()).is_none();
        if let Some(thread_id) = &thread_id {
            if unrestricted {
                // No folder/read/date restriction: the thread is built from the whole index, as getThreadById does.
                if let Some(mut thread) = self.load_thread_by_key(thread_id)? {
                    self.retain_matching(&mut thread, extra)?;
                    let freshness = index_freshness_fields(self.read_last_sync_at()?.as_deref());
                    return self.thread_search_result(thread, &normalized, limit, freshness);
                }
            } else {
                // The folder/read/since conditions scope the query, so no snapshot cap is needed.
                let snapshot = self.load_snapshot(&SnapshotLoadOptions {
                    limit: Some(usize::MAX),
                    folder: normalized.folder.clone(),
                    is_read: normalized.is_read,
                    since: normalized.date_from.clone(),
                })?;
                if let Some(mut thread) = self
                    .threads_for(&snapshot, &snapshot.messages, None)
                    .into_iter()
                    .find(|t| &t.summary.id == thread_id)
                {
                    self.retain_matching(&mut thread, extra)?;
                    let freshness = index_freshness_fields(snapshot.updated_at.as_deref());
                    return self.thread_search_result(thread, &normalized, limit, freshness);
                }
            }
        }

        let last_sync_at = self.read_last_sync_at()?;
        let mut warnings = Vec::new();
        let (emails, bodies) =
            self.load_candidate_emails(&normalized, extra, (limit * 10).max(500), &mut warnings)?;
        let mut matches = Vec::new();
        for email in dedupe_emails(emails) {
            if matches_indexed_search(&email, &normalized, &bodies)? {
                let score = search_relevance_score(&email, &normalized);
                let time = js_time(email.internal_date.as_deref(), email.date.as_deref());
                matches.push((score, time, email));
            }
        }
        matches.sort_by(|a, b| {
            b.0.total_cmp(&a.0)
                .then_with(|| sort_time(b.1).total_cmp(&sort_time(a.1)))
                .then_with(|| b.2.uid.cmp(&a.2.uid))
        });
        let total = matches.len();
        let freshness = index_freshness_fields(last_sync_at.as_deref());
        let stale_warning = if freshness.stale == Some(true) {
            Some(format!(
                "Index last synced {} minutes ago; messages received since may be missing. Run sync_emails or use search_emails for live results.",
                freshness.index_freshness_minutes.unwrap_or(0)
            ))
        } else if last_sync_at.is_none() {
            Some(
                "Index has never been synced; run sync_emails before relying on these results."
                    .into(),
            )
        } else {
            None
        };
        Ok(SearchResult {
            total,
            has_more: total > limit,
            emails: matches.into_iter().take(limit).map(|m| m.2).collect(),
            freshness,
            stale_warning,
            warnings: (!warnings.is_empty()).then_some(warnings),
        })
    }

    fn get_labels(&mut self, limit: usize) -> Result<Vec<MailboxLabel>> {
        let snapshot = self.load_snapshot(&SnapshotLoadOptions::default())?;
        let messages = build_mailbox_messages(&snapshot.messages, &snapshot.folders);
        let mut counts: IndexMap<String, (MailboxLabel, HashSet<String>)> = IndexMap::new();
        let new_label = |id: &str, name: &str, kind, special_use: Option<&String>| MailboxLabel {
            id: id.to_owned(),
            name: name.to_owned(),
            kind,
            message_count: 0,
            unread_count: 0,
            thread_count: 0,
            special_use: special_use.cloned(),
        };
        for message in &messages {
            let folder_info = snapshot
                .folders
                .iter()
                .find(|f| f.path == message.summary.folder);
            let special_use = folder_info.and_then(|f| f.special_use.as_ref());
            let mut add =
                |id: String, name: &str, kind: MailboxLabelType, special: Option<&String>| {
                    let entry = counts
                        .entry(id.clone())
                        .or_insert_with(|| (new_label(&id, name, kind, special), HashSet::new()));
                    entry.0.message_count += 1;
                    if !message.summary.is_read {
                        entry.0.unread_count += 1;
                    }
                    entry.1.insert(message.thread_key.clone());
                    entry.0.thread_count = entry.1.len() as u64;
                };
            let folder_name = normalize_mailbox_label(Some(&message.summary.folder))
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| message.summary.folder.clone());
            add(
                format!("folder:{}", folder_name.to_lowercase()),
                &folder_name,
                MailboxLabelType::Folder,
                special_use,
            );
            if let Some(special) = special_use.filter(|s| !s.is_empty()) {
                let friendly = friendly_special_use(special)
                    .filter(|f| !f.is_empty())
                    .unwrap_or_else(|| special.clone());
                add(
                    format!("special:{}", friendly.to_lowercase()),
                    &friendly,
                    MailboxLabelType::SpecialUse,
                    Some(special),
                );
            }
            for label in &message.normalized_labels {
                add(
                    format!("label:{}", label.to_lowercase()),
                    label,
                    MailboxLabelType::Label,
                    None,
                );
            }
        }

        // Folder and special-use counts from SQL, unbounded by the snapshot cap (each maps onto one folder value).
        let mut real: HashMap<String, (u64, u64)> = HashMap::new();
        {
            let mut stmt = self.db.prepare_cached(
                "SELECT folder, COUNT(*) AS count, SUM(CASE WHEN is_read = 0 THEN 1 ELSE 0 END) AS unread FROM messages GROUP BY folder",
            )?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                real.insert(
                    row.get(0)?,
                    (
                        u64::try_from(row.get::<_, i64>(1)?).unwrap_or(0),
                        u64::try_from(row.get::<_, Option<i64>>(2)?.unwrap_or(0)).unwrap_or(0),
                    ),
                );
            }
        }
        for folder in &snapshot.folders {
            let Some(&(message_count, unread_count)) = real.get(&folder.path) else {
                continue;
            };
            let folder_name = normalize_mailbox_label(Some(&folder.path))
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| folder.path.clone());
            let mut upsert = |id: String, name: &str, kind, special: Option<&String>| {
                let entry = counts
                    .entry(id.clone())
                    .or_insert_with(|| (new_label(&id, name, kind, special), HashSet::new()));
                entry.0.message_count = message_count;
                entry.0.unread_count = unread_count;
            };
            upsert(
                format!("folder:{}", folder_name.to_lowercase()),
                &folder_name,
                MailboxLabelType::Folder,
                folder.special_use.as_ref(),
            );
            if let Some(special) = folder.special_use.as_ref().filter(|s| !s.is_empty()) {
                let friendly = friendly_special_use(special)
                    .filter(|f| !f.is_empty())
                    .unwrap_or_else(|| special.clone());
                upsert(
                    format!("special:{}", friendly.to_lowercase()),
                    &friendly,
                    MailboxLabelType::SpecialUse,
                    Some(special),
                );
            }
        }

        let mut labels: Vec<MailboxLabel> = counts.into_values().map(|(l, _)| l).collect();
        labels.sort_by(|a, b| {
            b.message_count
                .cmp(&a.message_count)
                .then_with(|| locale_compare(&a.name, &b.name))
        });
        labels.truncate(limit);
        Ok(labels)
    }

    fn get_threads(&mut self, input: &ThreadsQuery) -> Result<ThreadPage> {
        let snapshot = self.load_folders_and_metadata()?;
        let folder = non_empty(input.folder.as_deref());
        let label = non_empty(input.label.as_deref());
        let query = non_empty(input.query.as_deref());
        let mut messages_capped = false;
        let (messages, map) = if folder.is_some() || label.is_some() || query.is_some() {
            // Filter in SQL first, then expand to whole threads, so a thread outside the newest
            // DEFAULT_SNAPSHOT_LIMIT messages is still found when a filter is given.
            let mut conditions = Vec::new();
            let mut params = Vec::new();
            if let Some(folder) = folder {
                conditions.push("folder = ?".to_owned());
                params.push(SqlValue::Text(folder.to_owned()));
            }
            if let Some(label) = label {
                let (sql, values) = folded_like(&["folder_key", "labels_key"], label);
                conditions.push(sql);
                params.extend(values);
            }
            if let Some(query) = query {
                let (sql, values) = folded_like(
                    &[
                        "subject_key",
                        "from_key",
                        "to_key",
                        "cc_key",
                        "bcc_key",
                        "labels_key",
                    ],
                    query,
                );
                conditions.push(sql);
                params.extend(values);
            }
            let candidates = emails_query(
                self.db,
                &format!("SELECT * FROM messages WHERE {}", conditions.join(" AND ")),
                &params,
            )?;
            self.expand_candidates_to_full_threads(candidates)?
        } else {
            // No filter: keep the cap, but say so (paging an unscoped view needs a thread index).
            let messages = self.load_messages(&SnapshotLoadOptions::default())?;
            messages_capped = messages.len() >= DEFAULT_SNAPSHOT_LIMIT;
            (messages, None)
        };

        // Every message's subject is checked, not just the latest's: the SQL prefilter may have matched the root of a
        // thread whose newest reply has another subject.
        let threads: Vec<ThreadDetail> = self
            .threads_for(&snapshot, &messages, map.as_deref())
            .into_iter()
            .filter(|thread| {
                if let Some(label) = label
                    && !thread
                        .summary
                        .normalized_labels
                        .iter()
                        .any(|l| search_equals(l, label))
                {
                    return false;
                }
                if let Some(query) = query {
                    let haystack = thread
                        .summary
                        .participants
                        .iter()
                        .map(|p| {
                            format!(
                                "{} {}",
                                p.name.as_deref().unwrap_or(""),
                                p.address.as_deref().unwrap_or("")
                            )
                        })
                        .chain(thread.summary.normalized_labels.iter().cloned())
                        .collect::<Vec<_>>()
                        .join("\n");
                    let any_message = thread
                        .messages
                        .iter()
                        .any(|m| search_includes(&m.summary.subject, query));
                    if !any_message && !search_includes(&haystack, query) {
                        return false;
                    }
                }
                true
            })
            .collect();

        let limit = input.limit.unwrap_or(100);
        let total = threads.len();
        let (offset, end, has_more) = page_bounds(total, input.offset, limit);
        Ok(ThreadPage {
            total,
            has_more,
            offset,
            next_offset: has_more.then_some(end),
            threads: slice_page(&threads, offset, end)
                .iter()
                .map(|t| shape_thread_for_list(to_value(t)))
                .collect(),
            freshness: index_freshness_fields(snapshot.updated_at.as_deref()),
            messages_capped: messages_capped.then_some(true),
        })
    }

    fn get_actionable_threads(&mut self, input: &ActionableQuery) -> Result<ThreadPage> {
        let snapshot = self.load_folders_and_metadata()?;
        let pending_filter = input.pending_on.unwrap_or_default();
        let limit = input.limit.unwrap_or(50);
        let unread_only = input.unread_only != Some(false);
        let label = non_empty(input.label.as_deref());
        let query = non_empty(input.query.as_deref());
        let mut messages_capped = false;
        let (messages, map) = if unread_only || label.is_some() || query.is_some() {
            let mut conditions = Vec::new();
            let mut params = Vec::new();
            if unread_only {
                conditions.push("is_read = 0".to_owned());
            }
            if let Some(label) = label {
                let (sql, values) = folded_like(&["folder_key", "labels_key"], label);
                conditions.push(sql);
                params.extend(values);
            }
            if let Some(query) = query {
                let (sql, values) = folded_like(
                    &["subject_key", "preview_key", "from_key", "labels_key"],
                    query,
                );
                conditions.push(sql);
                params.extend(values);
            }
            let candidates = emails_query(
                self.db,
                &format!("SELECT * FROM messages WHERE {}", conditions.join(" AND ")),
                &params,
            )?;
            self.expand_candidates_to_full_threads(candidates)?
        } else {
            let messages = self.load_messages(&SnapshotLoadOptions::default())?;
            messages_capped = messages.len() >= DEFAULT_SNAPSHOT_LIMIT;
            (messages, None)
        };

        let owner = snapshot.owner_email.as_deref();
        let mut actionable: Vec<ActionableThreadSummary> = self
            .threads_for(&snapshot, &messages, map.as_deref())
            .iter()
            .map(|thread| to_actionable_summary(thread, owner))
            .filter(|thread| {
                if unread_only && thread.summary.unread_count == 0 {
                    return false;
                }
                if !pending_filter.admits(thread.pending_on) {
                    return false;
                }
                if let Some(label) = label
                    && !thread
                        .summary
                        .normalized_labels
                        .iter()
                        .any(|l| search_equals(l, label))
                {
                    return false;
                }
                if let Some(query) = query {
                    let haystack = std::iter::once(thread.summary.subject.clone())
                        .chain(std::iter::once(
                            thread.latest_preview.clone().unwrap_or_default(),
                        ))
                        .chain(thread.latest_from.iter().map(|v| {
                            format!(
                                "{} {}",
                                v.name.as_deref().unwrap_or(""),
                                v.address.as_deref().unwrap_or("")
                            )
                        }))
                        .chain(thread.summary.normalized_labels.iter().cloned())
                        .collect::<Vec<_>>()
                        .join("\n");
                    if !search_includes(&haystack, query) {
                        return false;
                    }
                }
                true
            })
            .collect();
        actionable.sort_by(|a, b| {
            compare_scored(
                (a.score, js_time(a.summary.latest_date.as_deref(), None)),
                (b.score, js_time(b.summary.latest_date.as_deref(), None)),
            )
        });

        let total = actionable.len();
        let (offset, end, has_more) = page_bounds(total, input.offset, limit);
        Ok(ThreadPage {
            total,
            has_more,
            offset,
            next_offset: has_more.then_some(end),
            threads: slice_page(&actionable, offset, end)
                .iter()
                .map(shaped_actionable)
                .collect(),
            freshness: index_freshness_fields(snapshot.updated_at.as_deref()),
            messages_capped: messages_capped.then_some(true),
        })
    }

    fn get_inbox_digest(&mut self, input: &DigestQuery) -> Result<Value> {
        let snapshot = self.load_folders_and_metadata()?;
        let owner = snapshot.owner_email.clone();
        let min_age_hours = input.min_age_hours.unwrap_or(24.0);
        let limit = input.limit.unwrap_or(10);

        // Recent activity: a digest is about what is recent, so the capped read is right here.
        let recent = self.load_messages(&SnapshotLoadOptions::default())?;
        let mut all: Vec<ActionableThreadSummary> = self
            .threads_for(&snapshot, &recent, None)
            .iter()
            .map(|t| to_actionable_summary(t, owner.as_deref()))
            .collect();
        all.sort_by(|a, b| {
            compare_scored(
                (a.score, js_time(a.summary.latest_date.as_deref(), None)),
                (b.score, js_time(b.summary.latest_date.as_deref(), None)),
            )
        });

        // Stale-awaiting-you looks for OLD threads, so it ranks every thread of the index.
        let now = now_millis() as f64;
        let threshold = min_age_hours * 3_600_000.0;
        let stats = self.load_thread_stats()?;
        let mut stale: Vec<(f64, &ThreadStat)> = stats
            .iter()
            .filter(|stat| {
                stat.pending_on == PendingOn::You
                    && non_empty(stat.latest_date.as_deref()).is_some()
                    && now - js_time(stat.latest_date.as_deref(), None) >= threshold
            })
            .map(|stat| (actionable_score(stat), stat))
            .collect();
        stale.sort_by(|a, b| {
            compare_scored(
                (a.0, js_time(a.1.latest_date.as_deref(), None)),
                (b.0, js_time(b.1.latest_date.as_deref(), None)),
            )
        });
        let stale_count = stale.len();
        let mut stale_threads = Vec::new();
        for (_, stat) in stale.iter().take(limit) {
            if let Some(thread) = self.load_thread_by_key(&stat.key)? {
                stale_threads.push(shaped_actionable(&to_actionable_summary(
                    &thread,
                    owner.as_deref(),
                )));
            }
        }

        let mut out = Map::new();
        out.insert("generatedAt".into(), Value::String(now_iso()));
        insert_opt(&mut out, "indexUpdatedAt", snapshot.updated_at.clone());
        out.insert(
            "counts".into(),
            json!({
                "totalThreads": all.len(),
                "unreadThreads": all.iter().filter(|t| t.summary.unread_count > 0).count(),
                "pendingOnYou": all.iter().filter(|t| t.pending_on == PendingOn::You).count(),
                "pendingOnThem": all.iter().filter(|t| t.pending_on == PendingOn::Them).count(),
                "starredThreads": all.iter().filter(|t| t.latest_is_starred).count(),
                "attachmentThreads": all.iter().filter(|t| t.latest_has_attachments).count(),
                "staleAwaitingYou": stale_count,
            }),
        );
        if recent.len() >= DEFAULT_SNAPSHOT_LIMIT {
            out.insert("countsCapped".into(), Value::Bool(true));
            out.insert(
                "countsNote".into(),
                Value::String(format!(
                    "counts and topThreads cover only the newest {DEFAULT_SNAPSHOT_LIMIT} indexed messages; counts.staleAwaitingYou covers the whole index (every thread ever), so it is not comparable with them."
                )),
            );
        }
        merge(
            &mut out,
            &index_freshness_fields(snapshot.updated_at.as_deref()),
        );
        out.insert(
            "topThreads".into(),
            Value::Array(all.iter().take(limit).map(shaped_actionable).collect()),
        );
        out.insert("staleAwaitingYou".into(), Value::Array(stale_threads));
        Ok(Value::Object(out))
    }

    fn get_follow_up_candidates(&mut self, input: &FollowUpQuery) -> Result<Value> {
        let snapshot = self.load_folders_and_metadata()?;
        let owner = snapshot.owner_email.clone();
        let min_age_hours = input.min_age_hours.unwrap_or(24.0);
        let pending_on = input.pending_on.unwrap_or(PendingFilter::You);
        let threshold = min_age_hours * 3_600_000.0;
        let now = now_millis() as f64;
        let limit = input.limit.unwrap_or(25);

        // Ranked from the per-thread stats of the whole index: this looks for OLD threads, which the capped newest-N
        // read cannot reach. Only the returned page is built in full.
        let stats = self.load_thread_stats()?;
        let mut ranked: Vec<(&ThreadStat, f64, Option<f64>)> = stats
            .iter()
            .map(|stat| {
                let age = non_empty(stat.latest_date.as_deref()).and_then(|_| {
                    let latest = js_time(stat.latest_date.as_deref(), None);
                    (!latest.is_nan()).then(|| js_round((now - latest) / 3_600_000.0).max(0.0))
                });
                (stat, actionable_score(stat), age)
            })
            .filter(|(stat, _, _)| {
                if !pending_filter_admits(pending_on, stat.pending_on) {
                    return false;
                }
                if non_empty(stat.latest_date.as_deref()).is_some()
                    && now - js_time(stat.latest_date.as_deref(), None) < threshold
                {
                    return false;
                }
                true
            })
            .collect();
        ranked.sort_by(|a, b| {
            b.2.unwrap_or(0.0)
                .total_cmp(&a.2.unwrap_or(0.0))
                .then_with(|| b.1.total_cmp(&a.1))
        });

        let total = ranked.len();
        let (offset, end, has_more) = page_bounds(total, input.offset, limit);
        let mut page = Vec::new();
        for (stat, _, age) in slice_page(&ranked, offset, end).iter().copied() {
            let Some(thread) = self.load_thread_by_key(&stat.key)? else {
                continue;
            };
            let summary = to_actionable_summary(&thread, owner.as_deref());
            let action = match summary.pending_on {
                PendingOn::You => "reply",
                PendingOn::Them => "follow_up",
                PendingOn::Unknown => "review",
            };
            let mut value = to_value(&summary);
            if let Value::Object(map) = &mut value {
                insert_opt(map, "ageHours", age.map(|a| a as i64));
                map.insert("suggestedAction".into(), Value::String(action.into()));
            }
            page.push(shape_thread_for_list(value));
        }

        let mut out = Map::new();
        out.insert("generatedAt".into(), Value::String(now_iso()));
        insert_opt(&mut out, "indexUpdatedAt", snapshot.updated_at.clone());
        out.insert("minAgeHours".into(), json!(min_age_hours));
        out.insert("pendingOn".into(), Value::String(pending_on.name().into()));
        out.insert("total".into(), json!(total));
        out.insert("hasMore".into(), Value::Bool(has_more));
        out.insert("offset".into(), json!(offset));
        if has_more {
            out.insert("nextOffset".into(), json!(end));
        }
        merge(
            &mut out,
            &index_freshness_fields(snapshot.updated_at.as_deref()),
        );
        out.insert("threads".into(), Value::Array(page));
        Ok(Value::Object(out))
    }

    fn find_document_threads(&mut self, input: &DocumentQuery) -> Result<Value> {
        let snapshot = self.load_folders_and_metadata()?;
        let category = input.category.unwrap_or_default();
        let limit = input.limit.unwrap_or(25);
        let keywords = category.keywords();

        // A superset in SQL over the same haystack the per-attachment check reads, then whole threads. The keywords
        // are lower-case English, so the native LOWER() is exact here and much cheaper than FOLD().
        let condition = "(LOWER(attachments_json) LIKE ? ESCAPE '\\' OR LOWER(subject) LIKE ? ESCAPE '\\' OR LOWER(preview) LIKE ? ESCAPE '\\' OR LOWER(attachment_text) LIKE ? ESCAPE '\\')";
        let conditions = vec![condition; keywords.len()].join(" OR ");
        let params: Vec<SqlValue> = keywords
            .iter()
            .flat_map(|k| std::iter::repeat_n(SqlValue::Text(format!("%{}%", escape_like(k))), 4))
            .collect();
        let candidates = emails_query(
            self.db,
            &format!("SELECT * FROM messages WHERE has_attachments = 1 AND ({conditions})"),
            &params,
        )?;
        let (messages, map) = self.expand_candidates_to_full_threads(candidates)?;

        let mut matches: Vec<(usize, f64, Value)> = Vec::new();
        for thread in self.threads_for(&snapshot, &messages, map.as_deref()) {
            let documents: Vec<Value> = thread
                .messages
                .iter()
                .flat_map(|message| {
                    let s = &message.summary;
                    s.attachments
                        .iter()
                        .filter(|a| {
                            let haystack = [
                                a.filename.clone().unwrap_or_default(),
                                a.content_type.clone().unwrap_or_default(),
                                attachment_kind_name(a.kind),
                                s.subject.clone(),
                                s.preview.clone().unwrap_or_default(),
                                s.attachment_text.clone().unwrap_or_default(),
                            ]
                            .join(" ")
                            .to_lowercase();
                            keywords.iter().any(|k| haystack.contains(k))
                        })
                        .map(|a| {
                            let mut doc = Map::new();
                            doc.insert(
                                "emailId".into(),
                                Value::String(message.primary_email_id.clone()),
                            );
                            doc.insert("subject".into(), Value::String(s.subject.clone()));
                            insert_opt(&mut doc, "filename", a.filename.clone());
                            insert_opt(&mut doc, "kind", a.kind);
                            insert_opt(&mut doc, "contentType", a.content_type.clone());
                            Value::Object(doc)
                        })
                        .collect::<Vec<_>>()
                })
                .collect();
            if documents.is_empty() {
                continue;
            }
            if let Some(query) = non_empty(input.query.as_deref()) {
                let haystack = std::iter::once(thread.summary.subject.clone())
                    .chain(documents.iter().map(|d| {
                        format!(
                            "{} {}",
                            d["filename"].as_str().unwrap_or(""),
                            d["subject"].as_str().unwrap_or("")
                        )
                    }))
                    .collect::<Vec<_>>()
                    .join("\n");
                if !search_includes(&haystack, query) {
                    continue;
                }
            }
            let time = js_time(thread.summary.latest_date.as_deref(), None);
            let count = documents.len();
            let mut value = to_value(&thread);
            if let Value::Object(map) = &mut value {
                map.insert("documents".into(), Value::Array(documents));
            }
            matches.push((count, time, value));
        }
        matches.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| sort_time(b.1).total_cmp(&sort_time(a.1)))
        });

        let total = matches.len();
        let mut out = Map::new();
        out.insert("generatedAt".into(), Value::String(now_iso()));
        insert_opt(&mut out, "indexUpdatedAt", snapshot.updated_at.clone());
        out.insert("category".into(), Value::String(category.name().into()));
        out.insert("total".into(), json!(total));
        out.insert("hasMore".into(), Value::Bool(total > limit));
        out.insert(
            "threads".into(),
            Value::Array(matches.into_iter().take(limit).map(|m| m.2).collect()),
        );
        Ok(Value::Object(out))
    }

    fn get_meeting_prep(&mut self, input: &MeetingPrepQuery) -> Result<Value> {
        let snapshot = self.load_folders_and_metadata()?;
        let owner = snapshot.owner_email.clone();
        let person = non_empty(input.person.as_deref());
        let domain = non_empty(input.domain.as_deref()).map(str::to_lowercase);
        let limit = input.limit.unwrap_or(10);

        let mut conditions = Vec::new();
        let mut params = Vec::new();
        if let Some(person) = person {
            let (sql, values) = folded_like(&["from_key", "to_key", "cc_key"], person);
            conditions.push(sql);
            params.extend(values);
        }
        if let Some(domain) = &domain {
            let needle = SqlValue::Text(format!("%@{}%", escape_like(domain)));
            conditions.push("email_id IN (SELECT email_id FROM message_keys WHERE from_key LIKE ? ESCAPE '\\' OR to_key LIKE ? ESCAPE '\\' OR cc_key LIKE ? ESCAPE '\\')".to_owned());
            params.extend([needle.clone(), needle.clone(), needle]);
        }
        let mut messages_capped = false;
        let (messages, map) = if conditions.is_empty() {
            let messages = self.load_messages(&SnapshotLoadOptions::default())?;
            messages_capped = messages.len() >= DEFAULT_SNAPSHOT_LIMIT;
            (messages, None)
        } else {
            let candidates = emails_query(
                self.db,
                &format!("SELECT * FROM messages WHERE {}", conditions.join(" OR ")),
                &params,
            )?;
            self.expand_candidates_to_full_threads(candidates)?
        };

        let threads: Vec<ThreadDetail> = self
            .threads_for(&snapshot, &messages, map.as_deref())
            .into_iter()
            .filter(|thread| {
                thread.summary.participants.iter().any(|p| {
                    let address = p.address.as_deref().unwrap_or("");
                    let text = format!("{} {address}", p.name.as_deref().unwrap_or(""));
                    person.is_some_and(|needle| search_includes(&text, needle))
                        || domain
                            .as_deref()
                            .is_some_and(|d| extract_domain(address).as_deref() == Some(d))
                })
            })
            .take(limit)
            .collect();

        let latest_inbound: Vec<Value> = threads
            .iter()
            .filter_map(|thread| {
                thread.messages.iter().rev().find(|m| {
                    !is_outgoing_message(&m.summary.from, Some(&m.summary.folder), owner.as_deref())
                })
            })
            .take(limit)
            .map(|m| {
                let mut entry = Map::new();
                entry.insert("emailId".into(), Value::String(m.primary_email_id.clone()));
                entry.insert("subject".into(), Value::String(m.summary.subject.clone()));
                entry.insert("from".into(), to_value(&m.summary.from));
                insert_opt(
                    &mut entry,
                    "date",
                    non_empty(m.summary.internal_date.as_deref())
                        .or(non_empty(m.summary.date.as_deref())),
                );
                insert_opt(&mut entry, "preview", m.summary.preview.clone());
                Value::Object(entry)
            })
            .collect();

        let mut filters = Map::new();
        insert_opt(&mut filters, "person", input.person.clone());
        insert_opt(&mut filters, "domain", input.domain.clone());
        let mut out = Map::new();
        out.insert("generatedAt".into(), Value::String(now_iso()));
        insert_opt(&mut out, "indexUpdatedAt", snapshot.updated_at.clone());
        out.insert("filters".into(), Value::Object(filters));
        out.insert("totalThreads".into(), json!(threads.len()));
        out.insert(
            "threads".into(),
            Value::Array(threads.iter().map(to_value).collect()),
        );
        out.insert("latestInbound".into(), Value::Array(latest_inbound));
        if messages_capped {
            out.insert("messagesCapped".into(), Value::Bool(true));
        }
        Ok(Value::Object(out))
    }
}

fn pending_filter_admits(filter: PendingFilter, pending: PendingOn) -> bool {
    filter.admits(pending)
}

#[cfg(test)]
mod tests {
    use super::*;

    // From local-index-accent-search.test.mjs: the FOLD function on the service's own connection.
    #[test]
    fn fold_keeps_null_and_folds_text() {
        let dir = tempfile::tempdir().unwrap();
        let config: ProtonMailConfig = serde_json::from_value(json!({
            "smtp": { "host": "h", "port": 1, "secure": false, "username": "owner@example.com" },
            "imap": { "host": "h", "port": 1, "secure": false, "username": "owner@example.com" },
            "dataDir": dir.path().display().to_string(), "debug": false, "cacheEnabled": true,
            "analyticsEnabled": true, "autoSync": false, "syncInterval": 5, "accounts": [],
            "runtime": { "readOnly": false, "allowSend": true, "allowRemoteDraftSync": true, "allowedActions": [],
                "startupSync": false, "autoSyncFull": false, "autoSyncLimitPerFolder": 100, "idleWatchEnabled": false,
                "idleMaxSeconds": 30, "confirmDestructive": false, "allowEmptyFolder": false,
                "restrictOutboundToSelf": false, "maxInlineBytes": 0, "opDelayMs": 0, "sendDelaySeconds": 0 },
        }))
        .unwrap();
        let service = LocalIndexService::new(config);
        let (null, folded) = service
            .with_session(|s| {
                let null: Option<String> = s.db.query_row("SELECT FOLD(NULL)", [], |r| r.get(0))?;
                let folded: String = s.db.query_row("SELECT FOLD('Łódź')", [], |r| r.get(0))?;
                Ok((null, folded))
            })
            .unwrap();
        assert_eq!(null, None);
        assert_eq!(folded, "lodz");
    }

    fn test_config(dir: &Path) -> ProtonMailConfig {
        serde_json::from_value(json!({
            "smtp": { "host": "h", "port": 1, "secure": false, "username": "owner@example.com" },
            "imap": { "host": "h", "port": 1, "secure": false, "username": "owner@example.com" },
            "dataDir": dir.display().to_string(), "debug": false, "cacheEnabled": true,
            "analyticsEnabled": true, "autoSync": false, "syncInterval": 5, "accounts": [],
            "runtime": { "readOnly": false, "allowSend": true, "allowRemoteDraftSync": true, "allowedActions": [],
                "startupSync": false, "autoSyncFull": false, "autoSyncLimitPerFolder": 100, "idleWatchEnabled": false,
                "idleMaxSeconds": 30, "confirmDestructive": false, "allowEmptyFolder": false,
                "restrictOutboundToSelf": false, "maxInlineBytes": 0, "opDelayMs": 0, "sendDelaySeconds": 0 },
        }))
        .unwrap()
    }

    fn mail(folder: &str, uid: u32, n: u32) -> EmailSummary {
        let from = if folder == "Sent" {
            "owner@example.com".to_owned()
        } else {
            format!("p{}@example.com", n % 7)
        };
        let date = format!("2026-03-{:02}T10:{:02}:00.000Z", 1 + n % 27, n % 60);
        EmailSummary {
            id: create_email_id(folder, uid, Some("1")),
            folder: folder.into(),
            uid,
            seq: uid,
            message_id: Some(format!("<m{n}@example.com>")),
            in_reply_to: (!n.is_multiple_of(3)).then(|| format!("<m{}@example.com>", n - n % 3)),
            references: (!n.is_multiple_of(3))
                .then(|| vec![format!("<m{}@example.com>", n - n % 3)]),
            subject: format!(
                "{}Topic {}",
                if n.is_multiple_of(3) { "" } else { "Re: " },
                n / 3
            ),
            from: vec![EmailAddress {
                name: None,
                address: Some(from),
            }],
            to: vec![EmailAddress {
                name: None,
                address: Some("owner@example.com".into()),
            }],
            date: Some(date.clone()),
            internal_date: Some(date),
            is_read: n.is_multiple_of(4),
            is_starred: n.is_multiple_of(5),
            has_attachments: n.is_multiple_of(6),
            ..EmailSummary::default()
        }
    }

    // The stats the graph keeps are the ones building every thread of the index gives (the computation they replace).
    #[test]
    fn stored_thread_stats_equal_the_stats_of_every_thread_built_whole() {
        let dir = tempfile::tempdir().unwrap();
        let service = LocalIndexService::new(test_config(dir.path()));
        let folders: Vec<FolderInfo> = ["INBOX", "Sent", "Archive"]
            .iter()
            .map(|path| FolderInfo {
                path: (*path).into(),
                name: (*path).into(),
                delimiter: "/".into(),
                special_use: Some(format!(
                    "\\{}",
                    if *path == "INBOX" { "Inbox" } else { path }
                )),
                listed: true,
                subscribed: true,
                noselect: None,
                flags: Vec::new(),
                messages: None,
                unseen: None,
                uid_next: None,
            })
            .collect();
        let write = |emails: Vec<EmailSummary>, folder_stats: Vec<MailboxSyncCheckpoint>| {
            service
                .record_snapshot(&SnapshotInput {
                    folders: folders.clone(),
                    folder_list_complete: true,
                    emails,
                    synced_at: "2026-03-28T00:00:00.000Z".into(),
                    folder_stats,
                })
                .unwrap();
        };
        // Threads of three across INBOX and Sent, a copy of some in Archive, written in several windows: the replies
        // before the messages they answer, so threads join up as their roots arrive.
        let order: Vec<u32> = (0..120u32)
            .filter(|&n| !n.is_multiple_of(3))
            .chain((0..120u32).filter(|&n| n.is_multiple_of(3)))
            .collect();
        for window in order.chunks(25) {
            write(
                window
                    .iter()
                    .map(|&n| mail(if n % 7 == 3 { "Sent" } else { "INBOX" }, n + 1, n))
                    .collect(),
                Vec::new(),
            );
        }
        write(
            (0..120)
                .step_by(11)
                .map(|n| mail("Archive", n + 1, n))
                .collect(),
            Vec::new(),
        );
        // A flag sweep of INBOX: some read, some starred, two gone.
        // UIDs 31-33 are one whole thread (messages 30-32): it goes.
        let present: Vec<u32> = (1..=120)
            .filter(|&uid: &u32| !uid.is_multiple_of(50) && !(31..=33).contains(&uid))
            .collect();
        write(
            Vec::new(),
            vec![MailboxSyncCheckpoint {
                folder: "INBOX".into(),
                strategy: Some(SyncStrategy::Recent),
                flag_sweep: Some(pmb_core::types::FlagSweep {
                    unseen: present
                        .iter()
                        .copied()
                        .filter(|uid| uid.is_multiple_of(3))
                        .collect(),
                    flagged: present
                        .iter()
                        .copied()
                        .filter(|uid| uid.is_multiple_of(8))
                        .collect(),
                    present,
                    range: None,
                }),
                ..MailboxSyncCheckpoint::default()
            }],
        );
        let (stored, built) = service
            .with_session(|s| {
                let stored: Vec<(String, Option<String>, u64, String, bool, bool)> = s
                    .load_thread_stats()?
                    .iter()
                    .map(|t| {
                        let pending = crate::graph::pending_on_name(t.pending_on).to_owned();
                        (
                            t.key.clone(),
                            t.latest_date.clone(),
                            t.unread_count,
                            pending,
                            t.is_starred,
                            t.has_attachments,
                        )
                    })
                    .collect();
                let snapshot = s.load_folders_and_metadata()?;
                let all = emails_query(s.db, "SELECT * FROM messages", &[])?;
                let owner = snapshot.owner_email.as_deref();
                let map = s.known_keys(&all)?;
                let built: Vec<(String, Option<String>, u64, String, bool, bool)> =
                    build_threads(&all, &snapshot.folders, owner, Some(&map.key_by_message))
                        .iter()
                        .map(|thread| {
                            let t = crate::threads::thread_stat(thread, owner);
                            let pending = crate::graph::pending_on_name(t.pending_on).to_owned();
                            (
                                t.key,
                                t.latest_date,
                                t.unread_count,
                                pending,
                                t.is_starred,
                                t.has_attachments,
                            )
                        })
                        .collect();
                Ok((stored, built))
            })
            .unwrap();
        let sorted = |mut v: Vec<(String, Option<String>, u64, String, bool, bool)>| {
            v.sort();
            v
        };
        assert!(built.len() > 30, "{}", built.len());
        assert_eq!(sorted(stored), sorted(built));
    }
}
