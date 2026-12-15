//! `tools/undo.ts`: undo for bulk operations (bulk_move, bulk_update_flags, bulk_delete with permanent:true,
//! apply_rules). Before the operation runs, what it will touch goes into the account's undo journal; once it ran, what
//! happened to each message is added. undo_plan with the undoId puts back only that, under the current runtime
//! policy. A moved message has a new UID, so the journal keeps the new id and, as a fallback, the Message-ID header.

use std::collections::{HashMap, HashSet};
use std::future::Future;

use chrono::Utc;
use pmb_core::helpers::create_email_id;
use pmb_core::logger::logger;
use pmb_core::runtime_policy::{
    ensure_email_action_allowed, ensure_flag_change_allowed, ensure_mailbox_write_allowed,
};
use pmb_core::types::{BulkOperationResult, EmailAction, ProtonRuntimeConfig, UndoSummary};
use pmb_services::undo_journal::{
    JournalItem, JournalStatus, MovedTo, UndoJournal, UndoTool, is_reversible,
};
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::actions::ensure_move_target_allowed;
use crate::context::{Bundle, ToolContext};
use crate::dispatch::Call;
use crate::error::{ToolError, ToolResult};

fn lower(value: &str) -> String {
    value.to_lowercase()
}

fn non_empty(list: Option<&Vec<String>>) -> bool {
    list.is_some_and(|list| !list.is_empty())
}

pub fn summarize(bundle: &Bundle, journal: &UndoJournal) -> UndoSummary {
    let reversible = journal
        .items
        .iter()
        .filter(|item| is_reversible(item))
        .count() as u64;
    let irreversible = if journal.irreversible.is_some() {
        journal
            .items
            .iter()
            .filter(|item| item.ok == Some(true))
            .count()
    } else {
        journal
            .items
            .iter()
            .filter(|item| non_empty(item.irreversible.as_ref()))
            .count()
    } as u64;
    let mut notes: Vec<String> = Vec::new();
    if let Some(why) = &journal.irreversible {
        notes.push(format!("{why}: this cannot be undone"));
    } else if irreversible > 0 {
        notes.push(format!(
            "{irreversible} message(s) also had a change that cannot be put back (a forward, a permanent delete)"
        ));
    }
    if journal.irreversible.is_none() && reversible > 0 {
        notes.push(format!(
            "undo_plan with undoId {} puts the rest back",
            journal.id
        ));
    }
    UndoSummary {
        undo_id: journal.id.clone(),
        expires_at: bundle.undo_journal.expires_at(journal).unwrap_or_default(),
        reversible,
        irreversible,
        note: (!notes.is_empty()).then(|| notes.join("; ")),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct BulkJournalParams {
    /// bulk_move, bulk_update_flags or bulk_delete.
    pub tool: UndoTool,
    pub folder: String,
    pub uids: Vec<u32>,
    pub uid_validity: Option<String>,
    pub target_folder: Option<String>,
    pub flags_to_add: Vec<String>,
    pub flags_to_remove: Vec<String>,
}

/// Runs a real bulk operation with undo data: the messages are read and the journal stored first (if that fails,
/// nothing has changed), then `run`, then each message's outcome is written down. The result carries `undo`.
pub async fn run_with_undo<F>(
    bundle: &Bundle,
    params: &BulkJournalParams,
    run: F,
) -> ToolResult<BulkOperationResult>
where
    F: Future<Output = ToolResult<BulkOperationResult>>,
{
    if params.uids.is_empty() {
        return run.await;
    }
    let folder = &params.folder;
    let uid_validity = params.uid_validity.as_deref();
    let permanent = params.tool == UndoTool::BulkDelete;
    let snapshot = if permanent {
        None
    } else {
        Some(
            bundle
                .imap
                .snapshot_messages(folder, &params.uids, uid_validity)
                .await?,
        )
    };
    // A UID the server does not know is not journaled: the operation reports it as failed.
    let journaled: Vec<(u32, JournalItem)> = params
        .uids
        .iter()
        .filter(|uid| {
            snapshot
                .as_ref()
                .is_none_or(|known| known.contains_key(uid))
        })
        .map(|&uid| {
            let seen = snapshot.as_ref().and_then(|known| known.get(&uid));
            let item = JournalItem {
                email_id: create_email_id(folder, uid, uid_validity),
                folder: folder.clone(),
                message_id: seen.and_then(|s| s.message_id.clone()),
                flags_before: seen.map(|s| s.flags.clone()),
                ..JournalItem::default()
            };
            (uid, item)
        })
        .collect();
    let journal = bundle.undo_journal.begin(
        params.tool,
        journaled.iter().map(|(_, item)| item.clone()).collect(),
        permanent.then(|| "permanently deleted, not even Trash holds a copy".to_owned()),
        Utc::now(),
    )?;

    let result = run.await?;

    // The operation has happened: failing to write its outcome must not turn it into an error (the caller would retry).
    let by_uid: HashMap<u32, _> = result
        .results
        .iter()
        .map(|entry| (entry.uid, entry))
        .collect();
    let outcomes: Vec<JournalItem> = journaled
        .into_iter()
        .map(|(uid, item)| {
            let Some(entry) = by_uid.get(&uid) else {
                return JournalItem {
                    ok: Some(false),
                    error: Some("no outcome reported".into()),
                    ..item
                };
            };
            if !entry.ok {
                return JournalItem {
                    ok: Some(false),
                    error: entry.error.clone(),
                    ..item
                };
            }
            if permanent {
                return JournalItem {
                    ok: Some(true),
                    ..item
                };
            }
            if params.tool == UndoTool::BulkMove {
                return JournalItem {
                    ok: Some(true),
                    moved_to: Some(MovedTo {
                        folder: params.target_folder.clone().unwrap_or_default(),
                        email_id: entry.target_email_id.clone().filter(|id| !id.is_empty()),
                        extra: Map::new(),
                    }),
                    ..item
                };
            }
            let before: HashSet<String> = item
                .flags_before
                .iter()
                .flatten()
                .map(|f| lower(f))
                .collect();
            let not_applied: HashSet<String> = entry
                .not_applied
                .iter()
                .flatten()
                .map(|f| lower(f))
                .collect();
            let flags_added = params
                .flags_to_add
                .iter()
                .filter(|f| !before.contains(&lower(f)) && !not_applied.contains(&lower(f)))
                .cloned()
                .collect();
            let flags_removed = params
                .flags_to_remove
                .iter()
                .filter(|f| before.contains(&lower(f)) && !not_applied.contains(&lower(f)))
                .cloned()
                .collect();
            JournalItem {
                ok: Some(true),
                flags_added: Some(flags_added),
                flags_removed: Some(flags_removed),
                ..item
            }
        })
        .collect();
    match bundle.undo_journal.complete(&journal.id, outcomes) {
        Ok(done) => Ok(BulkOperationResult {
            undo: Some(summarize(bundle, &done)),
            ..result
        }),
        Err(error) => {
            logger().error(
                "Could not write the undo outcome",
                "UndoJournal",
                Some(json!({ "undoId": journal.id, "error": error.to_string() })),
            );
            Ok(result)
        }
    }
}

/// What a response says about undo: one journal as `undoId`, several (one per account) as a list.
pub fn undo_response(summaries: &[UndoSummary]) -> Map<String, Value> {
    let mut out = Map::new();
    match summaries {
        [] => {}
        [only] => {
            out.insert("undoId".into(), json!(only.undo_id));
            out.insert("undoExpiresAt".into(), json!(only.expires_at));
            if let Some(note) = &only.note {
                out.insert("undoNote".into(), json!(note));
            }
        }
        many => {
            out.insert("undo".into(), json!(many));
        }
    }
    out
}

/// Moves a message back from where the operation put it: by the new id first; if that no longer works, by its
/// Message-ID in that folder, acting only on a single match.
async fn move_back(bundle: &Bundle, item: &JournalItem) -> ToolResult<Option<String>> {
    let imap = &bundle.imap;
    let from = item
        .moved_to
        .as_ref()
        .map(|m| m.folder.clone())
        .unwrap_or_default();
    if let Some(new_id) = item
        .moved_to
        .as_ref()
        .and_then(|m| m.email_id.as_deref())
        .filter(|id| !id.is_empty())
    {
        match imap.move_email(new_id, &item.folder, None).await {
            Ok(moved) => return Ok(moved.target_email_id),
            Err(error) if item.message_id.as_deref().is_none_or(str::is_empty) => {
                return Err(error.into());
            }
            Err(_) => {}
        }
    }
    let Some(message_id) = item.message_id.as_deref().filter(|id| !id.is_empty()) else {
        return Err(ToolError::message(
            "no new id and no Message-ID were recorded, so the message cannot be found again",
        ));
    };
    let uids = imap.find_uids_by_message_id(&from, message_id).await?;
    match uids.as_slice() {
        [] => Err(ToolError::message(format!(
            "the message is no longer in {from}"
        ))),
        [uid] => {
            let validity = imap.get_mailbox_uid_validity(&from).await?;
            let found = create_email_id(&from, *uid, validity.as_deref());
            Ok(imap
                .move_email(&found, &item.folder, None)
                .await?
                .target_email_id)
        }
        many => Err(ToolError::message(format!(
            "{} messages in {from} carry the same Message-ID, so the right one cannot be told apart",
            many.len()
        ))),
    }
}

/// Puts one message back, step by step. `work` is updated as each step succeeds, so a retry continues where this one
/// stopped.
async fn undo_item(
    bundle: &Bundle,
    runtime: &ProtonRuntimeConfig,
    work: &mut JournalItem,
    confirmed: bool,
) -> ToolResult<()> {
    let imap = &bundle.imap;
    if work.moved_to.is_some() {
        ensure_email_action_allowed(runtime, EmailAction::Move)?;
        ensure_move_target_allowed(runtime, &[imap.as_ref()], Some(&work.folder)).await?;
        let restored = move_back(bundle, work).await?;
        work.moved_to = None;
        match restored.filter(|id| !id.is_empty()) {
            Some(id) => work.email_id = id,
            None => {
                if non_empty(work.flags_added.as_ref())
                    || non_empty(work.flags_removed.as_ref())
                    || non_empty(work.labels_added.as_ref())
                    || non_empty(work.labels_removed.as_ref())
                {
                    let uids = match work.message_id.as_deref().filter(|id| !id.is_empty()) {
                        Some(message_id) => {
                            imap.find_uids_by_message_id(&work.folder, message_id)
                                .await?
                        }
                        None => Vec::new(),
                    };
                    let [uid] = uids.as_slice() else {
                        return Err(ToolError::message(
                            "the message was moved back, but its new id could not be found, so its flags and labels were left as they are",
                        ));
                    };
                    let validity = imap.get_mailbox_uid_validity(&work.folder).await?;
                    work.email_id = create_email_id(&work.folder, *uid, validity.as_deref());
                }
            }
        }
    }
    let restore_flags = work.flags_removed.clone().unwrap_or_default();
    let clear_flags = work.flags_added.clone().unwrap_or_default();
    if !restore_flags.is_empty() || !clear_flags.is_empty() {
        ensure_flag_change_allowed(runtime, &restore_flags, &clear_flags, Some(confirmed))?;
        let outcome = imap
            .update_message_flags(&work.email_id, &restore_flags, &clear_flags, None)
            .await?;
        if !outcome.not_applied.is_empty() {
            return Err(ToolError::message(format!(
                "the server did not change: {}",
                outcome.not_applied.join(", ")
            )));
        }
        work.flags_added = None;
        work.flags_removed = None;
    }
    if let Some(labels) = work.labels_added.clone().filter(|l| !l.is_empty()) {
        ensure_mailbox_write_allowed(runtime)?;
        let outcome = imap
            .update_message_labels(&work.email_id, &[], &labels, None)
            .await?;
        if !outcome.not_found.is_empty() {
            let message = format!(
                "could not take the label off: {}",
                outcome.not_found.join(", ")
            );
            work.labels_added = Some(outcome.not_found);
            return Err(ToolError::message(message));
        }
        work.labels_added = None;
    }
    if let Some(labels) = work.labels_removed.clone().filter(|l| !l.is_empty()) {
        ensure_mailbox_write_allowed(runtime)?;
        let outcome = imap
            .update_message_labels(&work.email_id, &labels, &[], None)
            .await?;
        if !outcome.not_found.is_empty() {
            let message = format!(
                "could not put the label back: {}",
                outcome.not_found.join(", ")
            );
            work.labels_removed = Some(outcome.not_found);
            return Err(ToolError::message(message));
        }
        work.labels_removed = None;
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UndoFailure {
    #[serde(rename = "emailId")]
    pub email_id: String,
    pub error: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UndoOutcome {
    pub undo_id: String,
    pub tool: UndoTool,
    pub undone: u64,
    pub failed: Vec<UndoFailure>,
    /// Messages whose operation failed in the first place (nothing to put back).
    pub not_done: u64,
    /// Messages that also had a change that cannot be put back.
    pub irreversible: u64,
    pub status: JournalStatus,
}

/// Undoes a journal under the account's own policy.
pub async fn undo_journal(
    bundle: &Bundle,
    undo_id: &str,
    confirmed: bool,
) -> ToolResult<UndoOutcome> {
    undo_journal_with(bundle, &bundle.config.runtime, undo_id, confirmed).await
}

/// Undoes a journal under `runtime`: a tool call passes its session's policy, which may be stricter than the
/// account's.
pub async fn undo_journal_with(
    bundle: &Bundle,
    runtime: &ProtonRuntimeConfig,
    undo_id: &str,
    confirmed: bool,
) -> ToolResult<UndoOutcome> {
    let service = &bundle.undo_journal;
    let journal = service.begin_undo(undo_id, Utc::now())?;
    let mut items: Vec<JournalItem> = Vec::new();
    let mut undone = 0;
    let mut failed = Vec::new();
    for item in &journal.items {
        if !is_reversible(item) {
            items.push(item.clone());
            continue;
        }
        let mut work = item.clone();
        match undo_item(bundle, runtime, &mut work, confirmed).await {
            Ok(()) => {
                items.push(JournalItem {
                    undone: Some(true),
                    undo_error: None,
                    ..work
                });
                undone += 1;
            }
            Err(error) => {
                let message = error.to_string();
                items.push(JournalItem {
                    undo_error: Some(message.clone()),
                    ..work
                });
                failed.push(UndoFailure {
                    email_id: item.email_id.clone(),
                    error: message,
                });
            }
        }
    }
    let not_done = items.iter().filter(|item| item.ok == Some(false)).count() as u64;
    let irreversible = items
        .iter()
        .filter(|item| non_empty(item.irreversible.as_ref()))
        .count() as u64;
    let saved = service.finish_undo(undo_id, items, Utc::now())?;
    Ok(UndoOutcome {
        undo_id: undo_id.to_owned(),
        tool: journal.tool,
        undone,
        failed,
        not_done,
        irreversible,
        status: saved.status,
    })
}

/// undo.ts has no tool of its own.
pub async fn handle(_ctx: &ToolContext, _call: &Call) -> Option<ToolResult> {
    None
}
