//! `tools/actions.ts`: what the mailbox-changing tools do once they have an account and an id: run one action or a
//! batch, preview it, check the sent copy, guard moves into Trash/Archive, and keep a draft in step with the Drafts
//! folder.

use std::sync::Arc;

use pmb_core::helpers::{is_outgoing_message, parse_email_id};
use pmb_core::logger::logger;
use pmb_core::runtime_policy::ensure_email_action_allowed;
use pmb_core::types::{
    BatchActionEntry, BatchActionResult, DraftRecord, EmailAction, MailboxMessage,
    ProtonRuntimeConfig, SendEmailInput, ThreadDetail,
};
use pmb_mail::simple_imap::SentCopyResult;
use pmb_mail::{MailError, SimpleImapService, SmtpService};
use pmb_services::draft_store::{DraftStoreService, draft_sync_fingerprint};
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::context::ToolContext;
use crate::dispatch::Call;
use crate::error::{ToolError, ToolResult, code};
use crate::resources::build_email_resource_uri;
use crate::results::Source;

/// Moving into Trash is trashing and into Archive is archiving: the move tools need that permission too for those
/// destinations, or an ALLOWED_ACTIONS list without "trash"/"archive" could be sidestepped by a move. A call spanning
/// accounts is checked against each account's own folders (their names may differ).
pub async fn ensure_move_target_allowed(
    runtime: &ProtonRuntimeConfig,
    accounts: &[&SimpleImapService],
    target_folder: Option<&str>,
) -> ToolResult<()> {
    let Some(target) = target_folder.filter(|t| !t.is_empty()) else {
        return Ok(());
    };
    let mut trash = Vec::new();
    for imap in accounts {
        trash.push(imap.is_trash_folder(target).await);
        if trash.last() == Some(&Some(true)) {
            break;
        }
    }
    ensure_role_target_allowed(runtime, EmailAction::Trash, "Trash", target, &trash)?;
    if !runtime.allowed_actions.contains(&EmailAction::Archive) {
        let mut archive = Vec::new();
        for imap in accounts {
            archive.push(imap.is_archive_folder(target).await);
            if archive.last() == Some(&Some(true)) {
                break;
            }
        }
        ensure_role_target_allowed(runtime, EmailAction::Archive, "Archive", target, &archive)?;
    }
    Ok(())
}

fn ensure_role_target_allowed(
    runtime: &ProtonRuntimeConfig,
    action: EmailAction,
    role: &str,
    target: &str,
    checks: &[Option<bool>],
) -> ToolResult<()> {
    let mut unknown = false;
    for check in checks {
        match check {
            Some(true) => {
                ensure_email_action_allowed(runtime, action)?;
                return Ok(());
            }
            None => unknown = true,
            Some(false) => {}
        }
    }
    // Not being able to tell must not open a way round the permission: with the action not allowed, refuse.
    if unknown && !runtime.allowed_actions.contains(&action) {
        return Err(ToolError::Mcp {
            code: code::INTERNAL_ERROR,
            message: format!(
                "Cannot tell whether {target} is the {role} folder (the folder list could not be read), and the {} action is not allowed. Try again when Bridge answers.",
                action.as_str()
            ),
        });
    }
    Ok(())
}

/// restore takes mail back out of Trash, Spam or Archive; out of any other folder it is a plain move and needs that
/// permission.
pub async fn ensure_restore_source_allowed(
    runtime: &ProtonRuntimeConfig,
    imap: &SimpleImapService,
    email_ids: &[String],
) -> ToolResult<()> {
    if runtime.allowed_actions.contains(&EmailAction::Move) {
        return Ok(());
    }
    let mut folders: Vec<String> = Vec::new();
    for email_id in email_ids {
        let folder = parse_email_id(email_id)?.folder;
        if !folders.contains(&folder) {
            folders.push(folder);
        }
    }
    for folder in folders {
        if !imap.is_restore_source_folder(&folder).await {
            ensure_email_action_allowed(runtime, EmailAction::Move)?;
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteSync {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DraftSync {
    pub draft: DraftRecord,
    pub remote_sync: RemoteSync,
}

/// Syncs run one at a time per draft and re-read the draft once they hold the lock: a sync queued behind another sees
/// the remoteDraft the first recorded (so it updates that copy instead of APPENDing a second) and uploads the latest
/// content.
pub async fn sync_draft_to_remote(
    drafts: &Arc<DraftStoreService>,
    smtp: &Arc<SmtpService>,
    imap: &Arc<SimpleImapService>,
    draft: &DraftRecord,
) -> ToolResult<DraftSync> {
    let (store, smtp_service, imap_service, fallback) =
        (drafts.clone(), smtp.clone(), imap.clone(), draft.clone());
    let runtime = tokio::runtime::Handle::current();
    // The sync lock is a blocking file lock: hold it on a blocking thread and run the upload from there.
    let locked = tokio::task::spawn_blocking(move || {
        let id = fallback.id.clone();
        store.with_draft_sync_lock(&id, || {
            let current = store.get_draft(&id).unwrap_or(fallback);
            Ok(runtime.block_on(sync_draft_to_remote_locked(
                &store,
                &smtp_service,
                &imap_service,
                &current,
            )))
        })
    })
    .await
    .map_err(|error| ToolError::message(error.to_string()))?;
    match locked {
        Ok(outcome) => outcome,
        // Only the lock itself failing gets here: the upload's own failures are recorded inside.
        Err(error) => {
            let message = error.to_string();
            logger().warn(
                "Draft remote sync could not start",
                "MCPServer",
                Some(json!({ "draftId": draft.id, "error": message })),
            );
            Ok(DraftSync {
                draft: drafts.mark_remote_sync_error(&draft.id, &message)?,
                remote_sync: RemoteSync {
                    ok: false,
                    email_id: None,
                    message: Some(message),
                },
            })
        }
    }
}

pub async fn sync_draft_to_remote_locked(
    drafts: &DraftStoreService,
    smtp: &SmtpService,
    imap: &SimpleImapService,
    draft: &DraftRecord,
) -> ToolResult<DraftSync> {
    let upload = async {
        let input = SendEmailInput {
            to: draft.to.clone(),
            cc: Some(draft.cc.clone()),
            bcc: Some(draft.bcc.clone()),
            subject: draft.subject.clone(),
            body: draft.body.clone(),
            is_html: Some(draft.is_html),
            priority: draft.priority,
            reply_to: draft.reply_to.clone(),
            // The remote preview and the eventual sender must match for a draft saved under an alias.
            from: draft.from.clone(),
            in_reply_to: draft.in_reply_to.clone(),
            references: draft.references.clone(),
            message_id: Some(draft.draft_message_id.clone()),
            attachments: Some(draft.attachments.clone()),
            html_body: crate::compose::draft_html_body(draft),
            // Draft content is final, as in send_draft: a signature here would differ from what is sent, or double.
            append_signature: Some(false),
            ..SendEmailInput::default()
        };
        let raw = smtp.build_raw_message(&input, true).await?;
        let existing = draft.remote_draft.as_ref().and_then(|r| r.email_id.clone());
        let remote = imap
            .upsert_remote_draft(&raw, &draft.draft_message_id, existing.as_deref())
            .await?;
        Ok::<_, MailError>(remote)
    };
    match upload.await {
        Ok(remote) => {
            let email_id = remote.email_id.clone();
            let fingerprint = draft_sync_fingerprint(draft);
            Ok(DraftSync {
                draft: drafts.mark_remote_synced(&draft.id, remote, Some(&fingerprint))?,
                remote_sync: RemoteSync {
                    ok: true,
                    email_id,
                    message: None,
                },
            })
        }
        Err(error) => {
            let message = error.to_string();
            logger().warn(
                "Draft remote sync failed",
                "MCPServer",
                Some(json!({ "draftId": draft.id, "error": message })),
            );
            Ok(DraftSync {
                draft: drafts.mark_remote_sync_error(&draft.id, &message)?,
                remote_sync: RemoteSync {
                    ok: false,
                    email_id: None,
                    message: Some(message),
                },
            })
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RemoteDelete {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DraftClear {
    pub draft: DraftRecord,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_delete: Option<RemoteDelete>,
}

/// Deletes the draft's copy in the Drafts folder, if it has one; a failure is reported, not thrown.
pub async fn clear_remote_draft(
    drafts: &DraftStoreService,
    imap: &SimpleImapService,
    draft: &DraftRecord,
) -> ToolResult<DraftClear> {
    let Some(email_id) = draft
        .remote_draft
        .as_ref()
        .and_then(|r| r.email_id.as_deref())
        .filter(|id| !id.is_empty())
    else {
        return Ok(DraftClear {
            draft: draft.clone(),
            remote_delete: None,
        });
    };
    match imap.delete_remote_draft(email_id).await {
        Ok(_) => Ok(DraftClear {
            draft: drafts.clear_remote_sync(&draft.id)?,
            remote_delete: Some(RemoteDelete {
                ok: true,
                message: None,
            }),
        }),
        Err(error) => {
            let message = error.to_string();
            logger().warn(
                "Remote draft cleanup failed",
                "MCPServer",
                Some(json!({ "draftId": draft.id, "error": message })),
            );
            Ok(DraftClear {
                draft: draft.clone(),
                remote_delete: Some(RemoteDelete {
                    ok: false,
                    message: Some(message),
                }),
            })
        }
    }
}

fn to_value(value: &impl Serialize) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

/// One action on one message. An id without an embedded UIDVALIDITY is unverifiable, and the IMAP methods do not
/// block on it.
pub async fn run_email_action(
    imap: &SimpleImapService,
    email_id: &str,
    action: EmailAction,
    target_folder: Option<&str>,
) -> ToolResult<Value> {
    let uid_validity = parse_email_id(email_id)?.uid_validity;
    let v = uid_validity.as_deref();
    Ok(match action {
        EmailAction::MarkRead => to_value(&imap.mark_email_read(email_id, true, v).await?),
        EmailAction::MarkUnread => to_value(&imap.mark_email_read(email_id, false, v).await?),
        EmailAction::Star => to_value(&imap.star_email(email_id, true, v).await?),
        EmailAction::Unstar => to_value(&imap.star_email(email_id, false, v).await?),
        EmailAction::Archive => to_value(&imap.archive_email(email_id, v).await?),
        EmailAction::Trash => to_value(&imap.trash_email(email_id, v).await?),
        EmailAction::Restore => to_value(&imap.restore_email(email_id, target_folder, v).await?),
        EmailAction::Move => {
            let Some(target) = target_folder.filter(|t| !t.is_empty()) else {
                return Err(ToolError::invalid_params(
                    "targetFolder is required for action 'move'.",
                ));
            };
            to_value(&imap.move_email(email_id, target, v).await?)
        }
        EmailAction::Delete => to_value(&imap.delete_email(email_id, v).await?),
    })
}

/// Citations for the ids an action result names (`targetEmailId`, then `emailId`, each once).
pub fn email_source_from_action_result(result: &Value) -> Vec<Source> {
    let Some(map) = result.as_object() else {
        return Vec::new();
    };
    let mut ids: Vec<String> = Vec::new();
    for key in ["targetEmailId", "emailId"] {
        if let Some(Value::String(value)) = map.get(key) {
            let id = value.trim();
            if !id.is_empty() && !ids.iter().any(|known| known == id) {
                ids.push(id.to_owned());
            }
        }
    }
    ids.into_iter()
        .map(|id| Source {
            uri: build_email_resource_uri(&id),
            title: Some(format!("Email {id}")),
            name: id,
        })
        .collect()
}

pub struct BatchInput<'a> {
    pub email_ids: &'a [String],
    pub action: EmailAction,
    pub target_folder: Option<&'a str>,
    pub continue_on_error: bool,
    pub dry_run: bool,
}

/// Runs (or previews) the action on each id in turn, each bounded by the per-item timeout so one wedged IMAP call
/// becomes that item's failure (and a fresh connection for the next) instead of hanging the whole call.
pub async fn apply_batch_email_action(
    imap: &SimpleImapService,
    input: BatchInput<'_>,
) -> ToolResult<BatchActionResult> {
    let mut entries: Vec<BatchActionEntry> = Vec::new();
    for email_id in input.email_ids {
        let work = async {
            let outcome = if input.dry_run {
                Box::pin(preview_email_action(
                    imap,
                    email_id,
                    input.action,
                    input.target_folder,
                ))
                .await
                .map(Value::Object)
            } else {
                Box::pin(run_email_action(
                    imap,
                    email_id,
                    input.action,
                    input.target_folder,
                ))
                .await
            };
            outcome.map_err(|error| MailError::failed(error.to_string()))
        };
        // Past a move's own bound and the check of its outcome after a timeout, which this must not cut short.
        let bound = imap.single_move_budget_ms();
        let message = format!(
            "Timed out after {bound}ms running {} on {email_id}",
            input.action.as_str()
        );
        match Box::pin(imap.with_timeout(work, bound, &message)).await {
            Ok(result) => entries.push(BatchActionEntry {
                email_id: email_id.clone(),
                ok: true,
                action: input.action,
                result: Some(result),
                error: None,
            }),
            Err(error) => {
                entries.push(BatchActionEntry {
                    email_id: email_id.clone(),
                    ok: false,
                    action: input.action,
                    result: None,
                    error: Some(error.to_string()),
                });
                if !input.continue_on_error {
                    break;
                }
            }
        }
    }
    let succeeded = entries.iter().filter(|entry| entry.ok).count() as u64;
    let not_attempted = input.email_ids[entries.len()..].to_vec();
    Ok(BatchActionResult {
        action: input.action,
        total: input.email_ids.len() as u64,
        succeeded,
        failed: entries.len() as u64 - succeeded,
        results: entries,
        not_attempted: (!not_attempted.is_empty()).then_some(not_attempted),
    })
}

/// What the action would do to the message, without doing it.
pub async fn preview_email_action(
    imap: &SimpleImapService,
    email_id: &str,
    action: EmailAction,
    target_folder: Option<&str>,
) -> ToolResult<Map<String, Value>> {
    let detail = imap.get_email_by_id(email_id).await?;
    let mail = &detail.summary;
    let given = target_folder.filter(|t| !t.is_empty());
    let target = match action {
        EmailAction::Archive => "Archive".to_owned(),
        EmailAction::Trash => "Trash".to_owned(),
        EmailAction::Restore => given.unwrap_or("INBOX").to_owned(),
        EmailAction::Move => given.map_or_else(|| mail.folder.clone(), str::to_owned),
        EmailAction::Delete => "(expunged)".to_owned(),
        _ => mail.folder.clone(),
    };
    let mut preview = Map::new();
    preview.insert("emailId".into(), json!(email_id));
    preview.insert("previewOnly".into(), json!(true));
    preview.insert("action".into(), json!(action));
    preview.insert("currentFolder".into(), json!(mail.folder));
    preview.insert("targetFolder".into(), json!(target));
    preview.insert("subject".into(), json!(mail.subject));
    preview.insert("from".into(), json!(mail.from));
    let date = mail
        .internal_date
        .clone()
        .filter(|d| !d.is_empty())
        .or(mail.date.clone());
    if let Some(date) = date {
        preview.insert("date".into(), json!(date));
    }
    preview.insert("hasAttachments".into(), json!(mail.has_attachments));
    preview.insert("isRead".into(), json!(mail.is_read));
    preview.insert("isStarred".into(), json!(mail.is_starred));
    Ok(preview)
}

fn outgoing(message: &MailboxMessage, owner: &str) -> bool {
    is_outgoing_message(
        &message.summary.from,
        Some(&message.summary.folder),
        Some(owner),
    )
}

fn date_of(message: &MailboxMessage) -> Option<String> {
    let mail = &message.summary;
    mail.internal_date
        .clone()
        .filter(|d| !d.is_empty())
        .or(mail.date.clone())
}

fn put(map: &mut Map<String, Value>, key: &str, value: Option<impl serde::Serialize>) {
    if let Some(value) = value {
        map.insert(key.into(), json!(value));
    }
}

/// Who the thread waits on, what to do next, the latest message each way, and its attachments.
pub fn build_thread_brief(thread: &ThreadDetail, owner_email: &str) -> Value {
    let messages = &thread.messages;
    let latest_inbound = messages.iter().rev().find(|m| !outgoing(m, owner_email));
    let latest_outbound = messages.iter().rev().find(|m| outgoing(m, owner_email));
    let pending_on = match messages.last() {
        Some(latest) if outgoing(latest, owner_email) => "them",
        Some(_) => "you",
        None => "unknown",
    };
    let summary = &thread.summary;
    let mut brief = Map::new();
    brief.insert("threadId".into(), json!(summary.id));
    brief.insert("subject".into(), json!(summary.subject));
    brief.insert("messageCount".into(), json!(summary.message_count));
    brief.insert("unreadCount".into(), json!(summary.unread_count));
    put(&mut brief, "latestDate", summary.latest_date.as_ref());
    brief.insert("normalizedLabels".into(), json!(summary.normalized_labels));
    brief.insert("participants".into(), json!(summary.participants));
    brief.insert("pendingOn".into(), json!(pending_on));
    brief.insert(
        "likelyNextAction".into(),
        json!(match pending_on {
            "you" => "reply",
            "them" => "wait_or_follow_up",
            _ => "review",
        }),
    );
    let side = |message: &MailboxMessage, key: &str, people: &Value| {
        let mut entry = Map::new();
        entry.insert("emailId".into(), json!(message.primary_email_id));
        entry.insert(key.into(), people.clone());
        put(&mut entry, "date", date_of(message));
        put(&mut entry, "preview", message.summary.preview.as_ref());
        Value::Object(entry)
    };
    if let Some(message) = latest_inbound {
        brief.insert(
            "latestInbound".into(),
            side(message, "from", &json!(message.summary.from)),
        );
    }
    if let Some(message) = latest_outbound {
        brief.insert(
            "latestOutbound".into(),
            side(message, "to", &json!(message.summary.to)),
        );
    }
    let attachments: Vec<Value> = messages
        .iter()
        .flat_map(|message| {
            message.summary.attachments.iter().map(|attachment| {
                let mut entry = Map::new();
                entry.insert("emailId".into(), json!(message.primary_email_id));
                put(&mut entry, "filename", attachment.filename.as_ref());
                put(&mut entry, "kind", attachment.kind.as_ref());
                put(&mut entry, "contentType", attachment.content_type.as_ref());
                Value::Object(entry)
            })
        })
        .collect();
    brief.insert("attachments".into(), Value::Array(attachments));
    Value::Object(brief)
}

/// The message to reply to: the latest inbound one when asked and there is one, else the latest message.
pub fn pick_reply_target_from_thread<'a>(
    thread: &'a ThreadDetail,
    owner_email: &str,
    prefer_latest_inbound: bool,
) -> Option<&'a MailboxMessage> {
    let messages = &thread.messages;
    if prefer_latest_inbound
        && let Some(inbound) = messages.iter().rev().find(|m| !outgoing(m, owner_email))
    {
        return Some(inbound);
    }
    messages.last()
}

/// Best effort, one bounded call (sent_copy_verify resolves the Sent folder itself): only feeds the
/// `[sent-copy:verified]` hint, so failing to verify quickly leaves it unverified, never a failure.
pub async fn verify_sent_copy(imap: &SimpleImapService, message_id: &str) -> SentCopyResult {
    imap.sent_copy_verify(message_id, "Sent", 8_000).await
}

/// `/TRYCREATE|NONEXISTENT/i` on the error text: the move target does not exist.
pub fn is_missing_target_folder_error(error: &(impl std::fmt::Display + ?Sized)) -> bool {
    let message = error.to_string().to_ascii_uppercase();
    message.contains("TRYCREATE") || message.contains("NONEXISTENT")
}

/// actions.ts has no tool of its own.
pub async fn handle(_ctx: &ToolContext, _call: &Call) -> Option<ToolResult> {
    None
}
