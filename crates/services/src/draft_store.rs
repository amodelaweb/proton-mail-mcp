//! Local drafts (`drafts.json`): created, edited, claimed for sending and marked sent; synced to the remote Drafts
//! folder by the tool layer. Always read from disk under the file lock, so a second server process on the same data
//! directory is never invisible and its writes are never overwritten from a stale copy.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use pmb_core::account_identity::ensure_account_identity_matches;
use pmb_core::dates::parse_js_date;
use pmb_core::file_lock::with_file_lock;
use pmb_core::helpers::extract_domain;
use pmb_core::js::{now_iso, now_millis};
use pmb_core::logger::{error_data, logger};
use pmb_core::own_record::own_record;
use pmb_core::types::{
    DraftMode, DraftQuote, DraftRecord, DraftSendResult, DraftStatus, EmailAttachmentInput,
    Priority, ProtonMailConfig, RemoteDraftRef, RemoteSyncState,
};
use serde::Serialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::error::{Result, ServiceError};
use crate::store::{clean_orphaned_temp_files, read_json_store, save_json_store};

const SOURCE: &str = "DraftStoreService";

// Every key of a serialized DraftRecord.
const DRAFT_FIELDS: [&str; 27] = [
    "id",
    "status",
    "mode",
    "createdAt",
    "updatedAt",
    "sentAt",
    "to",
    "cc",
    "bcc",
    "subject",
    "body",
    "isHtml",
    "priority",
    "replyTo",
    "from",
    "inReplyTo",
    "references",
    "draftMessageId",
    "attachments",
    "sourceEmailId",
    "sourceMessageId",
    "notes",
    "quote",
    "remoteSyncState",
    "remoteSyncError",
    "remoteDraft",
    "lastSendResult",
];

// A "sent" draft is a finished record: kept 30 days, then pruned on the next write. Active drafts are never pruned.
const SENT_DRAFT_RETENTION_MS: i64 = 30 * 24 * 60 * 60 * 1000;

/// Hash of every draft field that ends up in the remote MIME.
pub fn draft_sync_fingerprint(draft: &DraftRecord) -> String {
    // JSON.stringify of an array writes an absent value as null.
    let fields = json!([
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
        draft.draft_message_id,
        draft.attachments,
    ]);
    hex::encode(Sha256::digest(fields.to_string().as_bytes()))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BodyEditResult {
    pub body: String,
    pub replacements: usize,
}

/// Applies `[{find, replace, all?}]` edits, in order, to a draft body. All-or-nothing: an edit that cannot be applied
/// unambiguously is an error and the caller keeps the original body. `edits` is the raw tool argument.
pub fn apply_body_edits(body: &str, edits: &Value) -> Result<BodyEditResult> {
    let edits = match edits.as_array() {
        Some(edits) if !edits.is_empty() => edits,
        _ => {
            return Err(ServiceError::message(
                "bodyEdits must be a non-empty array of {find, replace} objects.",
            ));
        }
    };
    let mut current = body.to_owned();
    let mut replacements = 0;
    for (index, edit) in edits.iter().enumerate() {
        let label = format!("bodyEdits[{index}]");
        let find = match edit.get("find").and_then(Value::as_str) {
            Some(find) if !find.is_empty() => find,
            _ => {
                return Err(ServiceError::message(format!(
                    "{label}.find must be a non-empty string."
                )));
            }
        };
        let Some(replace) = edit.get("replace").and_then(Value::as_str) else {
            return Err(ServiceError::message(format!(
                "{label}.replace must be a string (use \"\" to delete the text)."
            )));
        };
        let occurrences = current.matches(find).count();
        if occurrences == 0 {
            return Err(ServiceError::message(format!(
                "{label}: the text to replace was not found in the draft body (edits apply in order, so an earlier edit may have changed it)."
            )));
        }
        if occurrences > 1 && edit.get("all") != Some(&Value::Bool(true)) {
            return Err(ServiceError::message(format!(
                "{label}: the text to replace appears {occurrences} times — include more surrounding text to make it unique, or set all:true to replace every occurrence."
            )));
        }
        current = current.replace(find, replace);
        replacements += occurrences;
    }
    Ok(BodyEditResult {
        body: current,
        replacements,
    })
}

#[derive(Debug, Clone, Default)]
pub struct CreateDraftInput {
    pub mode: Option<DraftMode>,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub subject: String,
    pub body: String,
    pub is_html: bool,
    pub priority: Option<Priority>,
    pub reply_to: Option<String>,
    pub from: Option<String>,
    pub in_reply_to: Option<String>,
    pub references: Option<Vec<String>>,
    pub attachments: Vec<EmailAttachmentInput>,
    pub source_email_id: Option<String>,
    pub source_message_id: Option<String>,
    pub notes: Option<String>,
    pub quote: Option<DraftQuote>,
}

/// An edit of a draft: `None` keeps the stored value.
#[derive(Debug, Clone, Default)]
pub struct DraftPatch {
    pub to: Option<Vec<String>>,
    pub cc: Option<Vec<String>>,
    pub bcc: Option<Vec<String>>,
    pub subject: Option<String>,
    pub body: Option<String>,
    /// Find/replace edits (raw tool argument) applied to the STORED body under the store lock, so concurrent edits
    /// of different fragments both land. Mutually exclusive with `body`.
    pub body_edits: Option<Value>,
    pub is_html: Option<bool>,
    pub priority: Option<Priority>,
    pub reply_to: Option<String>,
    pub from: Option<String>,
    pub in_reply_to: Option<String>,
    pub references: Option<Vec<String>>,
    pub attachments: Option<Vec<EmailAttachmentInput>>,
    pub notes: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeleteDraftResult {
    pub id: String,
    pub removed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ClearDraftsResult {
    pub path: String,
    pub removed: bool,
}

/// `drafts.json`: `{version, updatedAt?, drafts}` plus any other key the file had. Records stay raw JSON (normalized)
/// so fields this version does not know survive a rewrite.
struct DraftFile {
    rest: Map<String, Value>,
    updated_at: Option<Value>,
    drafts: Map<String, Value>,
}

impl DraftFile {
    fn get(&self, id: &str) -> Result<Option<DraftRecord>> {
        own_record(&self.drafts, id)
            .map(|value| serde_json::from_value(value.clone()))
            .transpose()
            .map_err(Into::into)
    }

    /// Writes `draft` over the stored record field by field, so keys this version does not know stay where they were.
    fn put(&mut self, draft: &DraftRecord, updated_at: &str) -> Result<()> {
        self.updated_at = Some(Value::String(updated_at.to_owned()));
        let Value::Object(known) = serde_json::to_value(draft)? else {
            return Ok(()); // INFALLIBLE: a struct serializes to an object.
        };
        let record = self
            .drafts
            .entry(draft.id.clone())
            .or_insert_with(|| Value::Object(Map::new()));
        if !record.is_object() {
            *record = Value::Object(Map::new());
        }
        if let Value::Object(record) = record {
            // An optional field that is now unset is absent from `known`: it is removed, as `undefined` is in JS.
            record
                .retain(|key, _| !DRAFT_FIELDS.contains(&key.as_str()) || known.contains_key(key));
            for (key, value) in known {
                record.insert(key, value);
            }
        }
        Ok(())
    }

    fn to_json(&self) -> Value {
        let mut out = Map::new();
        out.insert(
            "version".into(),
            self.rest.get("version").cloned().unwrap_or(json!(1)),
        );
        if let Some(updated_at) = &self.updated_at {
            out.insert("updatedAt".into(), updated_at.clone());
        }
        out.insert("drafts".into(), Value::Object(self.drafts.clone()));
        for (key, value) in &self.rest {
            out.entry(key.clone()).or_insert_with(|| value.clone());
        }
        Value::Object(out)
    }
}

fn is_falsy(value: Option<&Value>) -> bool {
    matches!(value, None | Some(Value::Null) | Some(Value::Bool(false)))
        || value.and_then(Value::as_str) == Some("")
        || value.and_then(Value::as_f64) == Some(0.0)
}

pub struct DraftStoreService {
    data_dir: PathBuf,
    account_email: String,
    draft_path: PathBuf,
    identity_checked: AtomicBool,
}

impl DraftStoreService {
    pub fn new(config: &ProtonMailConfig) -> Self {
        let data_dir = PathBuf::from(&config.data_dir);
        Self {
            draft_path: data_dir.join("drafts.json"),
            data_dir,
            account_email: config.smtp.username.clone(),
            identity_checked: AtomicBool::new(false),
        }
    }

    pub fn list_drafts(&self, include_sent: bool) -> Result<Vec<DraftRecord>> {
        let store = self.load()?;
        let mut drafts = Vec::new();
        for id in store.drafts.keys() {
            // A record this version cannot read (a field of the wrong type) is left out of the list but kept in the
            // file; getDraft on its id reports why.
            let draft = match store.get(id) {
                Ok(Some(draft)) => draft,
                Ok(None) => continue,
                Err(error) => {
                    logger().warn(
                        &format!("Skipping unreadable draft {id}"),
                        SOURCE,
                        Some(json!({ "error": error.to_string() })),
                    );
                    continue;
                }
            };
            // A draft stuck in "sending" (a crash between claim and markSent) still needs a human: listed.
            if include_sent || draft.status != DraftStatus::Sent {
                drafts.push(draft);
            }
        }
        drafts.sort_by(|left, right| right.updated_at.cmp(&left.updated_at));
        Ok(drafts)
    }

    pub fn get_draft(&self, id: &str) -> Result<DraftRecord> {
        self.load()?
            .get(id)?
            .ok_or_else(|| ServiceError::message(format!("Draft not found for id {id}")))
    }

    pub fn create_draft(&self, input: CreateDraftInput) -> Result<DraftRecord> {
        self.with_lock(|| {
            let mut store = self.load_unlocked()?;
            let now = now_iso();
            let draft = DraftRecord {
                id: uuid::Uuid::new_v4().to_string(),
                status: DraftStatus::Draft,
                mode: input.mode.unwrap_or(DraftMode::Compose),
                created_at: now.clone(),
                updated_at: now.clone(),
                sent_at: None,
                to: input.to,
                cc: input.cc,
                bcc: input.bcc,
                subject: input.subject,
                body: input.body,
                is_html: input.is_html,
                priority: input.priority,
                reply_to: input.reply_to,
                from: input.from,
                in_reply_to: input.in_reply_to,
                references: input.references,
                draft_message_id: self.create_draft_message_id(),
                attachments: input.attachments,
                source_email_id: input.source_email_id,
                source_message_id: input.source_message_id,
                notes: input.notes,
                quote: input.quote,
                remote_sync_state: RemoteSyncState::LocalOnly,
                remote_sync_error: None,
                remote_draft: None,
                last_send_result: None,
            };
            store.put(&draft, &now)?;
            self.save(&mut store)?;
            Ok(draft)
        })
    }

    pub fn update_draft(&self, id: &str, patch: DraftPatch) -> Result<DraftRecord> {
        self.update_existing(id, |existing, _| {
            // The SMTP transaction runs on the version claimForSending snapshotted: a newer one saved now would be
            // recorded as "sent" by markSent although it was never delivered.
            if existing.status == DraftStatus::Sending {
                return Err(ServiceError::message(format!(
                    "Draft {id} is being sent right now — wait for the send to finish (or fail) before editing it."
                )));
            }
            if existing.status == DraftStatus::Sent {
                return Err(ServiceError::message(format!(
                    "Draft {id} has already been sent and can no longer be edited — create a new draft instead."
                )));
            }
            let mut next = existing;
            if let Some(to) = patch.to {
                next.to = to;
            }
            if let Some(cc) = patch.cc {
                next.cc = cc;
            }
            if let Some(bcc) = patch.bcc {
                next.bcc = bcc;
            }
            if let Some(subject) = patch.subject {
                next.subject = subject;
            }
            if let Some(edits) = &patch.body_edits {
                next.body = apply_body_edits(&next.body, edits)?.body;
            } else if let Some(body) = patch.body {
                next.body = body;
            }
            if let Some(is_html) = patch.is_html {
                next.is_html = is_html;
            }
            next.priority = patch.priority.or(next.priority);
            next.reply_to = patch.reply_to.or(next.reply_to);
            next.from = patch.from.or(next.from);
            next.in_reply_to = patch.in_reply_to.or(next.in_reply_to);
            next.references = patch.references.or(next.references);
            if let Some(attachments) = patch.attachments {
                next.attachments = attachments;
            }
            next.notes = patch.notes.or(next.notes);
            // A local edit makes the remote copy stale; remoteDraft is kept so the next sync updates that copy.
            if next.remote_sync_state == RemoteSyncState::Synced {
                next.remote_sync_state = RemoteSyncState::LocalOnly;
            }
            Ok(next)
        })
    }

    pub fn mark_sent(&self, id: &str, result: DraftSendResult) -> Result<DraftRecord> {
        self.update_existing(id, |mut draft, now| {
            draft.status = DraftStatus::Sent;
            draft.sent_at = Some(now.to_owned());
            draft.last_send_result = Some(result);
            Ok(draft)
        })
    }

    /// Claims a draft for sending: only a "draft" becomes "sending", under the lock that reads it, so two
    /// concurrent sends (or a send after a scheduled send fired) cannot both reach SMTP.
    pub fn claim_for_sending(&self, id: &str) -> Result<DraftRecord> {
        self.update_existing(id, |mut draft, _| {
            if draft.status != DraftStatus::Draft {
                return Err(ServiceError::message(format!(
                    "Draft {id} is not sendable (status: {})",
                    status_name(draft.status)
                )));
            }
            draft.status = DraftStatus::Sending;
            Ok(draft)
        })
    }

    /// Returns a failed send's claim to "draft"; only while the record is still "sending".
    pub fn revert_sending(&self, id: &str) -> Result<()> {
        self.with_lock(|| {
            let mut store = self.load_unlocked()?;
            let Some(mut draft) = store.get(id)? else {
                return Ok(());
            };
            if draft.status != DraftStatus::Sending {
                return Ok(());
            }
            let updated_at = now_iso();
            draft.status = DraftStatus::Draft;
            draft.updated_at = updated_at.clone();
            store.put(&draft, &updated_at)?;
            self.save(&mut store)
        })
    }

    /// `synced_fingerprint` is the fingerprint of the version actually uploaded: if the stored draft changed since,
    /// it is not marked synced, but the remote ref is still recorded so the next sync updates that copy.
    pub fn mark_remote_synced(
        &self,
        id: &str,
        remote_draft: RemoteDraftRef,
        synced_fingerprint: Option<&str>,
    ) -> Result<DraftRecord> {
        self.update_existing(id, |mut draft, _| {
            let still_current = synced_fingerprint
                .is_none_or(|fingerprint| draft_sync_fingerprint(&draft) == fingerprint);
            draft.remote_sync_state = if still_current {
                RemoteSyncState::Synced
            } else {
                RemoteSyncState::LocalOnly
            };
            draft.remote_sync_error = None;
            draft.remote_draft = Some(remote_draft);
            Ok(draft)
        })
    }

    pub fn mark_remote_sync_error(&self, id: &str, message: &str) -> Result<DraftRecord> {
        self.update_existing(id, |mut draft, _| {
            draft.remote_sync_state = RemoteSyncState::SyncFailed;
            draft.remote_sync_error = Some(message.to_owned());
            Ok(draft)
        })
    }

    pub fn clear_remote_sync(&self, id: &str) -> Result<DraftRecord> {
        self.update_existing(id, |mut draft, _| {
            draft.remote_sync_state = RemoteSyncState::LocalOnly;
            draft.remote_sync_error = None;
            draft.remote_draft = None;
            Ok(draft)
        })
    }

    pub fn delete_draft(&self, id: &str) -> Result<DeleteDraftResult> {
        self.with_lock(|| {
            let mut store = self.load_unlocked()?;
            if own_record(&store.drafts, id).is_none() {
                return Ok(DeleteDraftResult {
                    id: id.to_owned(),
                    removed: false,
                });
            }
            store.drafts.shift_remove(id);
            store.updated_at = Some(Value::String(now_iso()));
            self.save(&mut store)?;
            Ok(DeleteDraftResult {
                id: id.to_owned(),
                removed: true,
            })
        })
    }

    /// Deletes the store file. Runs the account check first: a mismatched account must not delete another
    /// account's drafts even when this is the instance's first call.
    pub fn clear(&self) -> Result<ClearDraftsResult> {
        self.with_lock(|| {
            self.check_identity()?;
            let path = self.draft_path.display().to_string();
            match std::fs::remove_file(&self.draft_path) {
                Ok(()) => Ok(ClearDraftsResult {
                    path,
                    removed: true,
                }),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    Ok(ClearDraftsResult {
                        path,
                        removed: false,
                    })
                }
                Err(error) => {
                    logger().warn(
                        "Failed to clear draft store",
                        SOURCE,
                        Some(error_data(&error)),
                    );
                    Err(error.into())
                }
            }
        })
    }

    /// Serializes remote (IMAP) syncs of ONE draft, in this process and across processes. A separate lock from the
    /// store's: an upload can take seconds and must not block every other draft operation.
    pub fn with_draft_sync_lock<T>(&self, id: &str, f: impl FnOnce() -> Result<T>) -> Result<T> {
        let mut path = self.draft_path.clone().into_os_string();
        path.push(format!(".sync-{id}"));
        with_file_lock(Path::new(&path), f)
    }

    fn update_existing(
        &self,
        id: &str,
        change: impl FnOnce(DraftRecord, &str) -> Result<DraftRecord>,
    ) -> Result<DraftRecord> {
        self.with_lock(|| {
            let mut store = self.load_unlocked()?;
            let existing = store
                .get(id)?
                .ok_or_else(|| ServiceError::message(format!("Draft not found for id {id}")))?;
            let updated_at = now_iso();
            let mut next = change(existing, &updated_at)?;
            next.updated_at = updated_at.clone();
            store.put(&next, &updated_at)?;
            self.save(&mut store)?;
            Ok(next)
        })
    }

    fn with_lock<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        with_file_lock(&self.draft_path, f)
    }

    fn load(&self) -> Result<DraftFile> {
        self.with_lock(|| self.load_unlocked())
    }

    fn check_identity(&self) -> Result<()> {
        if !self.identity_checked.load(Ordering::Acquire) {
            ensure_account_identity_matches(&self.data_dir, &self.account_email)?;
            self.identity_checked.store(true, Ordering::Release);
        }
        Ok(())
    }

    fn load_unlocked(&self) -> Result<DraftFile> {
        self.check_identity()?;
        clean_orphaned_temp_files(&self.draft_path, SOURCE);
        let mut rest = Map::new();
        rest.insert("version".into(), json!(1));
        let mut updated_at = None;
        let mut drafts = Map::new();
        if let Some(Value::Object(parsed)) = read_json_store::<Value>(&self.draft_path, SOURCE)? {
            for (key, value) in parsed {
                match key.as_str() {
                    "drafts" => {
                        if let Value::Object(map) = value {
                            drafts = map;
                        }
                    }
                    "updatedAt" => updated_at = Some(value).filter(|v| !v.is_null()),
                    _ => {
                        rest.insert(key, value);
                    }
                }
            }
        }
        for draft in drafts.values_mut() {
            self.normalize_draft(draft);
        }
        Ok(DraftFile {
            rest,
            updated_at,
            drafts,
        })
    }

    fn normalize_draft(&self, draft: &mut Value) {
        let Value::Object(map) = draft else {
            return;
        };
        if is_falsy(map.get("draftMessageId")) {
            map.insert(
                "draftMessageId".into(),
                Value::String(self.create_draft_message_id()),
            );
        }
        if is_falsy(map.get("remoteSyncState")) {
            map.insert("remoteSyncState".into(), json!("local_only"));
        }
        for key in ["attachments", "cc", "bcc", "to"] {
            if matches!(map.get(key), None | Some(Value::Null)) {
                map.insert(key.into(), json!([]));
            }
        }
    }

    fn save(&self, store: &mut DraftFile) -> Result<()> {
        prune_sent_drafts(store);
        save_json_store(&self.draft_path, &store.to_json())
    }

    fn create_draft_message_id(&self) -> String {
        let domain = extract_domain(&self.account_email)
            .filter(|domain| !domain.is_empty())
            .unwrap_or_else(|| "localhost".into());
        format!("<draft-{}@{domain}>", uuid::Uuid::new_v4())
    }
}

fn status_name(status: DraftStatus) -> &'static str {
    match status {
        DraftStatus::Draft => "draft",
        DraftStatus::Sending => "sending",
        DraftStatus::Sent => "sent",
    }
}

// On the write path only, so a read never rewrites the file.
fn prune_sent_drafts(store: &mut DraftFile) {
    let cutoff = now_millis() - SENT_DRAFT_RETENTION_MS;
    store.drafts.retain(|_, draft| {
        if draft.get("status").and_then(Value::as_str) != Some("sent") {
            return true;
        }
        let reference = draft
            .get("sentAt")
            .and_then(Value::as_str)
            .or_else(|| draft.get("createdAt").and_then(Value::as_str));
        match reference.and_then(parse_js_date) {
            Some(time) => time.timestamp_millis() >= cutoff,
            None => true,
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_edits_one_several_in_order_and_deletion() {
        let edits = json!([{ "find": "Anna", "replace": "Ben" }]);
        assert_eq!(
            apply_body_edits("Hello Anna, see you", &edits).unwrap(),
            BodyEditResult {
                body: "Hello Ben, see you".into(),
                replacements: 1
            }
        );
        let edits = json!([{ "find": "a", "replace": "x" }, { "find": "x b", "replace": "y" }]);
        assert_eq!(apply_body_edits("a b c", &edits).unwrap().body, "y c");
        let edits = json!([{ "find": ", drop that", "replace": "" }]);
        assert_eq!(
            apply_body_edits("keep this, drop that", &edits)
                .unwrap()
                .body,
            "keep this"
        );
    }

    #[test]
    fn body_edits_missing_or_ambiguous_find() {
        let err =
            |body: &str, edits: Value| apply_body_edits(body, &edits).unwrap_err().to_string();
        assert!(err("abc", json!([{ "find": "zzz", "replace": "x" }])).contains("not found"));
        assert!(
            err("ab ab", json!([{ "find": "ab", "replace": "x" }])).contains("appears 2 times")
        );
        let all = apply_body_edits(
            "ab ab",
            &json!([{ "find": "ab", "replace": "x", "all": true }]),
        )
        .unwrap();
        assert_eq!((all.body.as_str(), all.replacements), ("x x", 2));
    }

    #[test]
    fn body_edits_all_or_nothing_and_malformed() {
        let err =
            |body: &str, edits: Value| apply_body_edits(body, &edits).unwrap_err().to_string();
        assert!(
            err(
                "one two",
                json!([{ "find": "one", "replace": "1" }, { "find": "missing", "replace": "x" }])
            )
            .contains("bodyEdits[1]")
        );
        assert!(err("abc", json!([])).contains("non-empty array"));
        assert!(
            err("abc", json!([{ "find": "", "replace": "x" }]))
                .contains("find must be a non-empty string")
        );
        assert!(err("abc", json!([{ "find": "a" }])).contains("replace must be a string"));
    }

    #[test]
    fn body_edits_count_emoji_and_accents_as_text() {
        let out = apply_body_edits(
            "😀 é 😀",
            &json!([{ "find": "😀", "replace": "ü", "all": true }]),
        )
        .unwrap();
        assert_eq!((out.body.as_str(), out.replacements), ("ü é ü", 2));
    }
}
