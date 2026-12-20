//! Shared data types. Field names serialize exactly as the TypeScript app wrote them (camelCase, absent when unset),
//! so JSON stores written by either app read in the other.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProtonConnectionConfig {
    pub host: String,
    pub port: u16,
    pub secure: bool,
    /// True when `secure` was set on purpose. Without it SMTP starts with implicit TLS and switches once to STARTTLS
    /// if the port answers in plaintext.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secure_explicit: Option<bool>,
    pub username: String,
    #[serde(default, skip_serializing)]
    pub password: String,
}

/// One configured Proton address: the primary account or an additional Split Addresses login.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountConfig {
    pub address: String,
    pub slug: String,
    pub imap: ProtonConnectionConfig,
    pub smtp: ProtonConnectionConfig,
    pub data_dir: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_sync_folder: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProtonMailConfig {
    pub smtp: ProtonConnectionConfig,
    pub imap: ProtonConnectionConfig,
    pub data_dir: String,
    pub debug: bool,
    pub cache_enabled: bool,
    pub analytics_enabled: bool,
    pub auto_sync: bool,
    pub sync_interval: u32,
    pub runtime: ProtonRuntimeConfig,
    /// `accounts[0]` is always the primary account, identical to the top-level imap/smtp/dataDir.
    pub accounts: Vec<AccountConfig>,
}

impl ProtonMailConfig {
    /// Where saves and exports may write: PROTONMAIL_ALLOW_FILE_DOWNLOAD_DIR, else `<data dir>/attachments` (the one
    /// folder of the data directory that is not server state).
    pub fn download_dir(&self) -> std::path::PathBuf {
        match self
            .runtime
            .allow_file_download_dir
            .as_deref()
            .map(str::trim)
            .filter(|dir| !dir.is_empty())
        {
            Some(dir) => dir.into(),
            None => std::path::Path::new(&self.data_dir)
                .join(crate::server_state_paths::ATTACHMENTS_FOLDER),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct EmailAddress {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EmailAttachmentInput {
    pub filename: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_disposition: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SnoozeStatus {
    Pending,
    Waking,
    Woken,
    Canceled,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnoozeRecord {
    pub id: String,
    pub created_at: String,
    pub wake_at: String,
    pub status: SnoozeStatus,
    pub original_folder: String,
    pub current_email_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub woken_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_count: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimed_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EmailTemplateRecord {
    pub id: String,
    pub name: String,
    pub subject: String,
    pub body: String,
    pub is_html: bool,
    pub variables: Vec<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryQueueKind {
    UndoSend,
    ScheduledSend,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeliveryQueueStatus {
    Pending,
    Sending,
    Sent,
    Canceled,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeliveryQueueRecord {
    pub id: String,
    pub kind: DeliveryQueueKind,
    pub created_at: String,
    pub send_at: String,
    pub status: DeliveryQueueStatus,
    pub payload: SendEmailInput,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent_message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_draft_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_draft_store_slug: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimed_at: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Priority {
    High,
    Normal,
    Low,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IcalEvent {
    pub method: String,
    pub content: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendEmailInput {
    pub to: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cc: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bcc: Option<Vec<String>>,
    pub subject: String,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_html: Option<bool>,
    /// Pre-rendered HTML body, sent as multipart/alternative with `body` as the plain-text fallback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub html_body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sanitize_html: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<Priority>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_reply_to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub references: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachments: Option<Vec<EmailAttachmentInput>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_read_receipt: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub append_signature: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ical_event: Option<IcalEvent>,
    /// Extra headers, e.g. Auto-Submitted on an automatic reply. Their order is not observable to Bridge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AttachmentKind {
    Document,
    Image,
    Calendar,
    Signature,
    Archive,
    Message,
    Text,
    Other,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EmailAttachmentSummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disposition: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checksum: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_inline: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<AttachmentKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_calendar_invite: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_signature: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EmailSummary {
    pub id: String,
    pub folder: String,
    pub uid: u32,
    pub seq: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_reply_to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub references: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    pub subject: String,
    pub from: Vec<EmailAddress>,
    pub to: Vec<EmailAddress>,
    pub cc: Vec<EmailAddress>,
    pub bcc: Vec<EmailAddress>,
    pub reply_to: Vec<EmailAddress>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub internal_date: Option<String>,
    pub is_read: bool,
    pub is_starred: bool,
    pub flags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    /// Text beyond the preview, for the full-text index only; never returned by a tool.
    #[serde(skip)]
    pub index_text: Option<String>,
    pub has_attachments: bool,
    pub attachments: Vec<EmailAttachmentSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachment_text: Option<String>,
    pub labels: Vec<String>,
    /// None means the headers were not captured, not "not automated".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_automated: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_to: Option<String>,
    /// The message's content, for the local store only (ADR-039): set by a sync that read the source, never returned
    /// by a tool.
    #[serde(skip)]
    pub stored_body: Option<Box<StoredBody>>,
}

/// What the local store keeps of a message beyond its summary, so a read needs no Bridge (ADR-039): the plain text
/// part, the HTML part and every header. Attachments are not kept; their list is in the summary.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StoredBody {
    pub text: Option<String>,
    pub html: Option<String>,
    pub headers: serde_json::Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum HtmlBody {
    Html(String),
    /// `false`: the message has no HTML part.
    Absent(bool),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EmailDetail {
    #[serde(flatten)]
    pub summary: EmailSummary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub html: Option<HtmlBody>,
    pub headers: serde_json::Map<String, Value>,
    /// `Some(false)`: some label folders were not checked in time, so `labels` may miss some. Absent: complete.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub labels_complete: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DraftMode {
    Compose,
    Reply,
    Forward,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DraftStatus {
    Draft,
    Sending,
    Sent,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DraftSendResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    pub accepted: Vec<String>,
    pub rejected: Vec<String>,
    pub response: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteDraftRef {
    pub folder: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    pub synced_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale_draft_cleanup_error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteSyncState {
    LocalOnly,
    Synced,
    SyncFailed,
}

/// `text` is the tail the quote added to a plain-text draft body; `html` is the same quote with the original's own HTML.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DraftQuote {
    pub text: String,
    pub html: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DraftRecord {
    pub id: String,
    pub status: DraftStatus,
    pub mode: DraftMode,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent_at: Option<String>,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub subject: String,
    pub body: String,
    pub is_html: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<Priority>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_reply_to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub references: Option<Vec<String>>,
    pub draft_message_id: String,
    pub attachments: Vec<EmailAttachmentInput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_email_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    /// The quoted original of a plain-text reply or forward draft, so sending adds an HTML alternative with it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote: Option<DraftQuote>,
    pub remote_sync_state: RemoteSyncState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_sync_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_draft: Option<RemoteDraftRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_send_result: Option<DraftSendResult>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailboxMessageLocation {
    pub email_id: String,
    pub folder: String,
    pub uid: u32,
    pub labels: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub special_use: Option<String>,
    pub is_read: bool,
    pub is_starred: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailboxMessage {
    #[serde(flatten)]
    pub summary: EmailSummary,
    pub canonical_id: String,
    pub primary_email_id: String,
    pub thread_key: String,
    pub mailbox_role: String,
    pub normalized_labels: Vec<String>,
    pub locations: Vec<MailboxMessageLocation>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MailboxLabelType {
    Folder,
    Label,
    SpecialUse,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailboxLabel {
    pub id: String,
    pub name: String,
    #[serde(rename = "type")]
    pub kind: MailboxLabelType,
    pub message_count: u64,
    pub unread_count: u64,
    pub thread_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub special_use: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadSummary {
    pub id: String,
    pub subject: String,
    pub message_count: u64,
    pub unread_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_date: Option<String>,
    pub participants: Vec<EmailAddress>,
    pub normalized_labels: Vec<String>,
    pub message_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadDetail {
    #[serde(flatten)]
    pub summary: ThreadSummary,
    pub messages: Vec<MailboxMessage>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PendingOn {
    You,
    Them,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionableThreadSummary {
    #[serde(flatten)]
    pub summary: ThreadSummary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_email_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_preview: Option<String>,
    pub latest_from: Vec<EmailAddress>,
    pub latest_is_read: bool,
    pub latest_is_starred: bool,
    pub latest_has_attachments: bool,
    pub pending_on: PendingOn,
    pub score: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EmailAction {
    MarkRead,
    MarkUnread,
    Star,
    Unstar,
    Archive,
    Trash,
    Restore,
    Move,
    Delete,
}

impl EmailAction {
    pub const ALL: [EmailAction; 9] = [
        Self::MarkRead,
        Self::MarkUnread,
        Self::Star,
        Self::Unstar,
        Self::Archive,
        Self::Trash,
        Self::Restore,
        Self::Move,
        Self::Delete,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::MarkRead => "mark_read",
            Self::MarkUnread => "mark_unread",
            Self::Star => "star",
            Self::Unstar => "unstar",
            Self::Archive => "archive",
            Self::Trash => "trash",
            Self::Restore => "restore",
            Self::Move => "move",
            Self::Delete => "delete",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|action| action.as_str() == value)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchActionEntry {
    pub email_id: String,
    pub ok: bool,
    pub action: EmailAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchActionResult {
    pub action: EmailAction,
    pub total: u64,
    pub succeeded: u64,
    pub failed: u64,
    pub results: Vec<BatchActionEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_attempted: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentContentResult {
    pub email_id: String,
    pub attachment: EmailAttachmentSummary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CitationSource {
    pub uri: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locator: Option<serde_json::Map<String, Value>>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FolderInfo {
    pub path: String,
    pub name: String,
    pub delimiter: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub special_use: Option<String>,
    pub listed: bool,
    pub subscribed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub noselect: Option<bool>,
    pub flags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub messages: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unseen: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid_next: Option<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BulkMatchCriteria {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_read: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_starred: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_larger: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_smaller: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BulkOperationEntry {
    pub uid: u32,
    pub email_id: String,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_applied: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_email_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BulkOperationResult {
    pub dry_run: bool,
    pub total: u64,
    pub succeeded: u64,
    pub failed: u64,
    pub not_found: u64,
    pub results: Vec<BulkOperationEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undo: Option<UndoSummary>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UndoSummary {
    pub undo_id: String,
    pub expires_at: String,
    pub reversible: u64,
    pub irreversible: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SenderDirection {
    #[serde(rename = "received")]
    Received,
    #[serde(rename = "self")]
    SelfSent,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SenderFrequency {
    pub address: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub count: u64,
    pub direction: SenderDirection,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SortOrder {
    Asc,
    Desc,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetEmailsInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_uid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort_by_uid: Option<SortOrder>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_snippet: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchEmailsInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cc: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bcc: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_domain: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_attachment: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachment_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_read: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_starred: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mailbox_role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date_to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_snippet: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_larger: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_smaller: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub list_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncStrategy {
    Empty,
    Recent,
    Full,
    Incremental,
    IncrementalWindow,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FlagSweep {
    pub present: Vec<u32>,
    pub unseen: Vec<u32>,
    pub flagged: Vec<u32>,
    /// The UIDs swept (a reconcile window, ADR-031); `None`: the whole folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<(u32, u32)>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailboxSyncCheckpoint {
    pub folder: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid_validity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid_next: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub highest_uid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_sync_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_full_sync_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strategy: Option<SyncStrategy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fetched: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range_start_uid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range_end_uid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backfilled_to_uid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_observed_empty: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incremental_resume_uid: Option<u32>,
    /// A reconcile of covered history in progress (ADR-031): the next window ends just below this UID. It never
    /// lowers `backfilled_to_uid`, which says how much history the index holds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reconcile_resume_uid: Option<u32>,
    /// In memory only, never persisted.
    #[serde(skip)]
    pub flag_sweep: Option<FlagSweep>,
}

impl MailboxSyncCheckpoint {
    /// Every message of the folder is in the index, as of this checkpoint's view of it (`uid_next`): history walked
    /// back to UID 1 (or the folder was empty), and no newer mail left to catch up.
    pub fn history_complete(&self) -> bool {
        self.strategy == Some(SyncStrategy::Empty)
            || (self.backfilled_to_uid.is_some_and(|uid| uid <= 1)
                && self.incremental_resume_uid.is_none()
                && self.reaches(self.uid_next))
    }

    /// The high-water mark reaches the top of a folder whose next UID is `uid_next` (unknown counts as reached).
    pub fn reaches(&self, uid_next: Option<u32>) -> bool {
        uid_next.is_none_or(|next| {
            self.highest_uid
                .is_some_and(|highest| u64::from(highest) + 1 >= u64::from(next))
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexHistoryEntry {
    pub folder: String,
    pub indexed_messages: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_messages: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percent: Option<f64>,
    pub history_complete: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexFolderStatus {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub messages: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unseen: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub special_use: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_indexed_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_indexed_count: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalIndexStatus {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub age_minutes: Option<f64>,
    pub stale_threshold_minutes: f64,
    pub is_stale: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_sync_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index_freshness_minutes: Option<f64>,
    pub unsynced_folders: Vec<String>,
    pub folder_count: u64,
    pub label_count: u64,
    pub thread_count: u64,
    pub stored_message_count: u64,
    pub deduped_message_count: u64,
    pub sync_checkpoints: Vec<MailboxSyncCheckpoint>,
    pub history: Vec<IndexHistoryEntry>,
    pub folders: Vec<IndexFolderStatus>,
}

/// Ordered from the strictest: `min` of two modes is the stricter one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SafetyMode {
    ReadOnly,
    Drafts,
    Assisted,
    Full,
}

impl SafetyMode {
    pub const NAMES: [&'static str; 4] = ["read-only", "drafts", "assisted", "full"];

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "read-only" => Some(Self::ReadOnly),
            "drafts" => Some(Self::Drafts),
            "assisted" => Some(Self::Assisted),
            "full" => Some(Self::Full),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApprovalMode {
    Off,
    Elicit,
    Require,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DelegationMode {
    Off,
    On,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProtonRuntimeConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval: Option<ApprovalMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_timeout_seconds: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegation: Option<DelegationMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<SafetyMode>,
    pub read_only: bool,
    pub allow_send: bool,
    pub allow_remote_draft_sync: bool,
    pub allowed_actions: Vec<EmailAction>,
    pub startup_sync: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_sync_folder: Option<String>,
    pub auto_sync_full: bool,
    pub auto_sync_limit_per_folder: u32,
    pub idle_watch_enabled: bool,
    pub idle_max_seconds: u32,
    pub confirm_destructive: bool,
    pub allow_empty_folder: bool,
    pub restrict_outbound_to_self: bool,
    /// PROTONMAIL_DOWNLOAD_DIR (alias PROTONMAIL_ALLOW_FILE_DOWNLOAD_DIR): where saves, exports and local download
    /// links write. Unset: `<data dir>/attachments`, see [`ProtonMailConfig::download_dir`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_file_download_dir: Option<String>,
    /// PROTONMAIL_DOWNLOAD_STORE: where a download link's file lives.
    #[serde(default)]
    pub download_store: DownloadStoreConfig,
    /// In KB despite the historical name (PROTONMAIL_MAX_INLINE_KB).
    pub max_inline_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls_ca_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls_insecure_hosts: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shorten_links: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pdf_max_mb: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pdf_max_pages: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ocr_command: Option<String>,
    /// Built-in OCR when no ocr_command is set (PROTONMAIL_OCR, default on; ADR-010).
    #[serde(default = "default_true")]
    pub builtin_ocr: bool,
    /// Mail text in tool results between per-call boundaries, bodies datamarked, markers stripped from arguments
    /// (PROTONMAIL_UNTRUSTED_MARKING, default on; ADR-020).
    #[serde(default = "default_true")]
    pub untrusted_marking: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pdf_browser: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index_attachments: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index_body_chars: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_triage_plans: Option<u32>,
    pub op_delay_ms: u64,
    /// Undo-send window: 0 sends immediately.
    pub send_delay_seconds: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embeddings: Option<EmbeddingsConfig>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EmbeddingsApi {
    Ollama,
    Openai,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EmbeddingsConfig {
    pub url: String,
    pub api: EmbeddingsApi,
    pub model: String,
    pub allow_remote: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FailureKind {
    Auth,
    Transient,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackgroundSyncStatus {
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leader: Option<bool>,
    pub running: bool,
    pub interval_minutes: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    pub full: bool,
    pub limit_per_folder: u32,
    pub startup_sync: bool,
    pub idle_enabled: bool,
    pub idle_watching: bool,
    pub idle_max_seconds: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_success_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_idle_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_idle_change_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_idle_event_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_idle_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_failure_kind: Option<FailureKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_failure_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backoff_until: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_run_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContactStats {
    pub address: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub incoming: u64,
    pub outgoing: u64,
    pub total_messages: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_contact_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VolumeTrendPoint {
    pub date: String,
    pub count: u64,
    pub unread_count: u64,
    pub starred_count: u64,
    pub attachment_count: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Debug,
    Info,
    Warn,
    Error,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LogEntry {
    pub timestamp: String,
    pub level: LogLevel,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AuditStatus {
    Success,
    Error,
}

/// One audit log line. Field order matters: the hash chain hashes the serialized entry, so keep the order the
/// TypeScript app wrote (timestamp, tool, status, durationMs, input, result, error, seq, prevHash, hash, chainStart).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditEntry {
    pub timestamp: String,
    pub tool: String,
    pub status: AuditStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prev_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chain_start: Option<bool>,
}

fn default_true() -> bool {
    true
}

/// Where download links keep their files (ADR-028).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum DownloadStoreConfig {
    /// The download directory: served by `mcp --http` under `/files/<token>`, else named by its path.
    #[default]
    Local,
    /// An S3-compatible bucket: the file is uploaded and the link is a presigned GET URL.
    S3(S3StoreConfig),
}

/// PROTONMAIL_S3_*. The secret is never serialized nor printed.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct S3StoreConfig {
    pub endpoint: String,
    pub bucket: String,
    pub region: String,
    /// Prepended to every key, e.g. `mail/`.
    pub prefix: String,
    pub access_key_id: String,
    #[serde(default, skip_serializing)]
    pub secret_access_key: String,
    /// `https://host/bucket/key` instead of `https://bucket.host/key` (MinIO, Garage and most self-hosted stores).
    pub path_style: bool,
}

impl std::fmt::Debug for S3StoreConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3StoreConfig")
            .field("endpoint", &self.endpoint)
            .field("bucket", &self.bucket)
            .field("region", &self.region)
            .field("prefix", &self.prefix)
            .field("access_key_id", &self.access_key_id)
            .field("secret_access_key", &"[redacted]")
            .field("path_style", &self.path_style)
            .finish()
    }
}

/// `proton-mail-mcp mcp --http` (ADR-016): where it listens and how bearer tokens are checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpServerConfig {
    /// PROTONMAIL_HTTP_LISTEN, default 127.0.0.1:8787.
    pub listen: std::net::SocketAddr,
    /// PROTONMAIL_PUBLIC_URL: the MCP endpoint as clients reach it, and the OAuth resource identifier.
    pub public_url: String,
    /// `None` only with PROTONMAIL_HTTP_INSECURE_NO_AUTH=true on a loopback address.
    pub oauth: Option<OAuthResourceConfig>,
    /// Browser origins allowed to call (PROTONMAIL_HTTP_ALLOWED_ORIGINS); the public URL's origin is always allowed.
    pub allowed_origins: Vec<String>,
}

/// The OAuth resource server settings (PROTONMAIL_OAUTH_*).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthResourceConfig {
    pub issuer: String,
    /// The token's `aud` must contain one of these. Default: the public URL (RFC 8707).
    pub audiences: Vec<String>,
    /// `None`: discovered from the issuer's metadata.
    pub jwks_url: Option<String>,
    /// Empty: any subject. Matched against the `sub` claim.
    pub allowed_subjects: Vec<String>,
    /// Empty: any group. Matched against the `groups` claim.
    pub allowed_groups: Vec<String>,
    pub scopes: OAuthScopes,
    /// Where a token's safety mode comes from (PROTONMAIL_OAUTH_MODE_FROM).
    pub mode_from: ModeSource,
    /// The IdP's pre-registered public client (PROTONMAIL_OAUTH_CLIENT_ID). Set: this server publishes its own
    /// authorization-server metadata and answers registration with this id (ADR-021).
    pub client_id: Option<String>,
}

/// The claim that picks a token's safety mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModeSource {
    /// `scope` (or `scp`), with [`OAuthScopes`].
    Scope,
    /// A group claim (`claim`, default `groups`); each group name grants a mode.
    Groups {
        claim: String,
        groups: Vec<(String, SafetyMode)>,
    },
}

/// The scope that grants each safety mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthScopes {
    pub read: String,
    pub draft: String,
    pub assist: String,
    pub send: String,
}

impl Default for OAuthScopes {
    fn default() -> Self {
        Self {
            read: "mail.read".into(),
            draft: "mail.draft".into(),
            assist: "mail.assist".into(),
            send: "mail.send".into(),
        }
    }
}

impl OAuthScopes {
    /// Each scope with the mode it grants, from the narrowest.
    pub fn by_mode(&self) -> [(&str, SafetyMode); 4] {
        [
            (&self.read, SafetyMode::ReadOnly),
            (&self.draft, SafetyMode::Drafts),
            (&self.assist, SafetyMode::Assisted),
            (&self.send, SafetyMode::Full),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn email_summary_round_trips_the_typescript_shape() {
        let json = r#"{"id":"INBOX::1","folder":"INBOX","uid":1,"seq":1,"subject":"Hi","from":[{"name":"Ann","address":"ann@example.com"}],"to":[],"cc":[],"bcc":[],"replyTo":[],"isRead":false,"isStarred":true,"flags":["\\Flagged"],"hasAttachments":false,"attachments":[],"labels":[],"isAutomated":false}"#;
        let parsed: EmailSummary = serde_json::from_str(json).unwrap();
        assert!(parsed.is_starred);
        assert_eq!(parsed.is_automated, Some(false));
        assert_eq!(serde_json::to_string(&parsed).unwrap(), json);
    }

    #[test]
    fn enums_use_the_typescript_spellings() {
        assert_eq!(
            serde_json::to_string(&SafetyMode::ReadOnly).unwrap(),
            "\"read-only\""
        );
        assert_eq!(
            serde_json::to_string(&DeliveryQueueKind::UndoSend).unwrap(),
            "\"undo_send\""
        );
        assert_eq!(
            serde_json::to_string(&SenderDirection::SelfSent).unwrap(),
            "\"self\""
        );
        assert_eq!(
            serde_json::to_string(&SyncStrategy::IncrementalWindow).unwrap(),
            "\"incremental_window\""
        );
        assert_eq!(
            EmailAction::parse("mark_unread"),
            Some(EmailAction::MarkUnread)
        );
    }
}
