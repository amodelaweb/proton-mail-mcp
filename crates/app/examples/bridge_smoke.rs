//! `scripts/bridge-smoke.ts` (`cargo run -p proton-mail-mcp --example bridge_smoke`): a smoke run against a real
//! Bridge for developers, never shipped. It reads, indexes, drafts locally and
//! cleans up after itself; it sends, syncs remote drafts and moves mail only with PROTONMAIL_SMOKE_ALLOW_MUTATIONS=true
//! and a runtime policy that allows it (the policy always wins). Prints one JSON report, exits 1 on the first failure.

use std::collections::HashMap;

use anyhow::{anyhow, bail};
use pmb_core::{
    config::{ProcessEnv, build_config},
    js::iso_string,
    types::{
        DraftMode, DraftSendResult, EmailDetail, GetEmailsInput, SearchEmailsInput, SendEmailInput,
        ThreadDetail,
    },
};
use pmb_index::{
    ActionableQuery, DigestQuery, FollowUpQuery, PendingFilter, SnapshotInput, ThreadsQuery,
};
use pmb_mail::simple_imap::{SaveAttachmentsInput, SyncEmailsInput};
use pmb_services::draft_store::{CreateDraftInput, DraftPatch};
use pmb_tools::{
    Dispatcher,
    compose::{address_values, format_address_list, get_reply_recipients},
    context::AccountBundle,
};
use serde_json::{Value, json};

fn prefixed_subject(subject: &str, prefix: &str) -> String {
    let trimmed = subject.trim();
    if trimmed.to_lowercase().starts_with(&prefix.to_lowercase()) {
        trimmed.to_owned()
    } else {
        format!("{prefix} {trimmed}")
    }
}

fn original_text(detail: &EmailDetail) -> String {
    detail
        .text
        .clone()
        .filter(|t| !t.is_empty())
        .or_else(|| detail.summary.preview.clone())
        .unwrap_or_default()
}

fn date_of(detail: &EmailDetail) -> Option<String> {
    [&detail.summary.date, &detail.summary.internal_date]
        .into_iter()
        .find_map(|d| d.clone().filter(|d| !d.is_empty()))
}

fn build_reply_text(detail: &EmailDetail, body: &str) -> String {
    let from = format_address_list(&detail.summary.from);
    let quoted: Vec<String> = original_text(detail)
        .split('\n')
        .map(|line| format!("> {}", line.strip_suffix('\r').unwrap_or(line)))
        .collect();
    [
        body.trim().to_owned(),
        String::new(),
        format!(
            "On {}, {} wrote:",
            date_of(detail).unwrap_or_else(|| "an unknown date".into()),
            if from.is_empty() {
                "the sender".into()
            } else {
                from
            }
        ),
        quoted.join("\n"),
    ]
    .join("\n")
}

fn build_forward_text(detail: &EmailDetail, body: &str) -> String {
    let lines = [
        body.trim().to_owned(),
        String::new(),
        "---------- Forwarded message ---------".into(),
        format!("From: {}", format_address_list(&detail.summary.from)),
        format!("Date: {}", date_of(detail).unwrap_or_default()),
        format!("Subject: {}", detail.summary.subject),
        format!("To: {}", format_address_list(&detail.summary.to)),
        if detail.summary.cc.is_empty() {
            String::new()
        } else {
            format!("Cc: {}", format_address_list(&detail.summary.cc))
        },
        String::new(),
        original_text(detail),
    ];
    // An empty line stays only after a non-empty one.
    lines
        .iter()
        .enumerate()
        .filter(|(i, line)| !line.is_empty() || (*i > 0 && !lines[i - 1].is_empty()))
        .map(|(_, line)| line.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn send_input(draft: &pmb_core::types::DraftRecord, message_id: bool) -> SendEmailInput {
    SendEmailInput {
        to: draft.to.clone(),
        cc: Some(draft.cc.clone()),
        bcc: Some(draft.bcc.clone()),
        subject: draft.subject.clone(),
        body: draft.body.clone(),
        is_html: Some(draft.is_html),
        priority: draft.priority,
        reply_to: draft.reply_to.clone(),
        in_reply_to: draft.in_reply_to.clone(),
        references: draft.references.clone(),
        message_id: message_id.then(|| draft.draft_message_id.clone()),
        attachments: Some(draft.attachments.clone()),
        ..SendEmailInput::default()
    }
}

async fn snapshot(
    bundle: &AccountBundle,
    checkpoints: bool,
) -> anyhow::Result<(
    pmb_mail::simple_imap::CollectResult,
    pmb_core::types::LocalIndexStatus,
)> {
    let checkpoints: Option<HashMap<_, _>> = if checkpoints {
        Some(
            bundle
                .index
                .get_sync_checkpoint_map()?
                .into_iter()
                .collect(),
        )
    } else {
        None
    };
    let collected = bundle
        .imap
        .collect_emails_for_index(SyncEmailsInput {
            folder: Some("INBOX".into()),
            limit_per_folder: Some(100),
            include_attachment_text: Some(true),
            checkpoints,
            ..SyncEmailsInput::default()
        })
        .await?;
    let status = bundle.index.record_snapshot(&SnapshotInput {
        folders: collected.folders.clone(),
        folder_list_complete: true,
        emails: collected.emails.clone(),
        synced_at: collected.synced_at.clone(),
        folder_stats: collected.folder_stats.clone(),
    })?;
    Ok((collected, status))
}

async fn smoke(bundle: &AccountBundle) -> anyhow::Result<Value> {
    let config = &bundle.config;
    let owner = config.smtp.username.trim().to_lowercase();
    let env = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    let self_to = env("PROTONMAIL_SMOKE_SELF_TO").unwrap_or_else(|| config.smtp.username.clone());
    let forward_to = env("PROTONMAIL_SMOKE_FORWARD_TO").unwrap_or_else(|| self_to.clone());
    // The runtime policy always wins over the smoke flag: a read-only or send-disabled config never sends.
    let allow_mutations = env("PROTONMAIL_SMOKE_ALLOW_MUTATIONS").as_deref() == Some("true")
        && !config.runtime.read_only
        && config.runtime.allow_send
        && config.runtime.allow_remote_draft_sync;
    let mutation_email_id = env("PROTONMAIL_SMOKE_MUTATION_EMAIL_ID");
    let unique = iso_string(chrono::Utc::now()).replace([':', '.'], "-");

    bundle.smtp.verify_connection().await?;
    bundle.imap.ping().await?;
    let recent = bundle
        .imap
        .get_emails(&GetEmailsInput {
            folder: Some("INBOX".into()),
            limit: Some(20),
            offset: Some(0),
            ..GetEmailsInput::default()
        })
        .await?;
    let reply_target_summary = recent
        .emails
        .iter()
        .find(|email| {
            !address_values(&email.from)
                .iter()
                .any(|a| a.trim().to_lowercase() == owner)
        })
        .ok_or_else(|| anyhow!("Unable to find a recent inbound email for reply draft coverage"))?;

    let (first, index_status) = snapshot(bundle, false).await?;
    let (second, incremental_status) = snapshot(bundle, true).await?;
    let strategies: Vec<String> = second
        .folder_stats
        .iter()
        .map(|f| {
            serde_json::to_value(f.strategy)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_else(|| "undefined".into())
        })
        .collect();
    if strategies
        .iter()
        .any(|s| s != "incremental" && s != "incremental_window")
    {
        bail!(
            "Expected incremental second-pass sync strategies, received: {}",
            strategies.join(", ")
        );
    }
    let integrity = bundle.index.run_integrity_check()?;
    if !integrity.ok {
        bail!("SQLite integrity check failed: {}", integrity.integrity);
    }
    let digest = bundle.index.get_inbox_digest(&DigestQuery {
        limit: Some(5),
        min_age_hours: Some(24.0),
    })?;
    let follow_ups = bundle.index.get_follow_up_candidates(&FollowUpQuery {
        limit: Some(5),
        min_age_hours: Some(24.0),
        pending_on: Some(PendingFilter::Any),
        offset: None,
    })?;
    let idle_probe = bundle
        .imap
        .wait_for_mailbox_changes(Some("INBOX"), Some(3000))
        .await?;
    let attachment_text_hits = second
        .emails
        .iter()
        .filter(|e| {
            e.attachment_text
                .as_deref()
                .is_some_and(|t| !t.trim().is_empty())
        })
        .count();

    let actionable = bundle.index.get_actionable_threads(&ActionableQuery {
        limit: Some(100),
        unread_only: Some(false),
        ..ActionableQuery::default()
    })?;
    let has_target = |thread: &&Value| {
        thread["messageIds"]
            .as_array()
            .is_some_and(|ids| ids.iter().any(|id| id == reply_target_summary.id.as_str()))
    };
    let reply_actionable = actionable.threads.iter().find(has_target).cloned();
    let indexed = bundle.index.get_threads(&ThreadsQuery {
        limit: Some(250),
        ..ThreadsQuery::default()
    })?;
    let thread_summary = reply_actionable
        .clone()
        .or_else(|| indexed.threads.iter().find(has_target).cloned())
        .ok_or_else(|| anyhow!("Unable to resolve indexed thread coverage for the reply target"))?;
    let thread: ThreadDetail = bundle
        .index
        .get_thread_by_id(thread_summary["id"].as_str().unwrap_or_default())?;
    // The latest inbound message, else the last one.
    let target_message = thread
        .messages
        .iter()
        .rev()
        .find(|m| {
            !m.summary.from.iter().any(|a| {
                a.address
                    .as_deref()
                    .is_some_and(|a| a.trim().to_lowercase() == owner)
            })
        })
        .or_else(|| thread.messages.last())
        .filter(|m| !m.primary_email_id.is_empty())
        .ok_or_else(|| {
            anyhow!("Actionable thread reply target did not produce a primaryEmailId")
        })?;
    let reply_target = bundle
        .imap
        .get_email_by_id(&target_message.primary_email_id)
        .await?;
    let (reply_to, reply_cc) =
        get_reply_recipients(&reply_target, &config.smtp.username, false, &[]);
    if reply_to.is_empty() {
        bail!("Reply draft target did not produce a recipient");
    }

    let drafts = &bundle.drafts;
    let reply_draft = drafts.create_draft(CreateDraftInput {
        mode: Some(DraftMode::Reply),
        to: reply_to,
        cc: reply_cc,
        subject: prefixed_subject(&reply_target.summary.subject, "Re:"),
        body: build_reply_text(&reply_target, "Reply smoke check."),
        in_reply_to: reply_target.summary.message_id.clone(),
        references: reply_target.summary.message_id.clone().map(|id| vec![id]),
        source_email_id: Some(reply_target.summary.id.clone()),
        source_message_id: reply_target.summary.message_id.clone(),
        notes: Some("Created by bridge smoke test".into()),
        ..CreateDraftInput::default()
    })?;
    let updated_reply = drafts.update_draft(
        &reply_draft.id,
        DraftPatch {
            notes: Some("Updated by bridge smoke test".into()),
            ..DraftPatch::default()
        },
    )?;
    let reply_raw = bundle
        .smtp
        .build_raw_message(&send_input(&updated_reply, true), false)
        .await?;
    let mut reply_remote = None;
    let mut synced_reply = updated_reply.clone();
    if allow_mutations {
        let remote = bundle
            .imap
            .upsert_remote_draft(&reply_raw, &updated_reply.draft_message_id, None)
            .await?;
        synced_reply = drafts.mark_remote_synced(&updated_reply.id, remote.clone(), None)?;
        reply_remote = Some(remote);
    }

    let compose = drafts.create_draft(CreateDraftInput {
        mode: Some(DraftMode::Compose),
        to: vec![self_to.clone()],
        subject: format!("ProtonMail MCP draft smoke {unique}"),
        body: format!("Compose draft smoke at {}.", iso_string(chrono::Utc::now())),
        notes: Some("Sendable compose draft for smoke coverage".into()),
        ..CreateDraftInput::default()
    })?;
    let compose_raw = bundle
        .smtp
        .build_raw_message(&send_input(&compose, true), false)
        .await?;
    let mut compose_remote = None;
    let mut compose_send = None;
    let mut sent_compose = compose.clone();
    let mut forward_send = None;
    let mut thread_email_ids: Vec<String> = Vec::new();
    if allow_mutations {
        let remote = bundle
            .imap
            .upsert_remote_draft(&compose_raw, &compose.draft_message_id, None)
            .await?;
        let synced = drafts.mark_remote_synced(&compose.id, remote.clone(), None)?;
        compose_remote = Some(remote);
        let sent = bundle.smtp.send_email(&send_input(&synced, false)).await?;
        sent_compose = drafts.mark_sent(
            &synced.id,
            DraftSendResult {
                message_id: Some(sent.message_id.clone()),
                accepted: sent.accepted.clone(),
                rejected: sent.rejected.clone(),
                response: sent.response.clone(),
            },
        )?;
        if let Some(email_id) = sent_compose
            .remote_draft
            .as_ref()
            .and_then(|r| r.email_id.clone())
        {
            bundle.imap.delete_remote_draft(&email_id).await?;
            sent_compose = drafts.clear_remote_sync(&sent_compose.id)?;
        }
        compose_send = Some(sent);
        forward_send = Some(
            bundle
                .smtp
                .send_email(&SendEmailInput {
                    to: vec![forward_to.clone()],
                    subject: prefixed_subject(&reply_target.summary.subject, "Fwd:"),
                    body: build_forward_text(&reply_target, "Forward smoke check."),
                    is_html: Some(false),
                    ..SendEmailInput::default()
                })
                .await?,
        );
        for message in &thread.messages {
            if !thread_email_ids.contains(&message.primary_email_id) {
                thread_email_ids.push(message.primary_email_id.clone());
            }
        }
        for starred in [true, false] {
            for id in &thread_email_ids {
                bundle.imap.star_email(id, starred, None).await?;
            }
        }
        if let Some(email_id) = synced_reply
            .remote_draft
            .as_ref()
            .and_then(|r| r.email_id.clone())
        {
            bundle.imap.delete_remote_draft(&email_id).await?;
            drafts.clear_remote_sync(&synced_reply.id)?;
        }
    }

    let sample = bundle
        .imap
        .search_emails(&SearchEmailsInput {
            has_attachment: Some(true),
            limit: Some(10),
            ..SearchEmailsInput::default()
        })
        .await?;
    let attachments = match sample.emails.first() {
        Some(email) => {
            let output = std::path::Path::new(&config.data_dir).join("smoke-attachments");
            let saved = bundle
                .imap
                .save_attachments(&SaveAttachmentsInput {
                    email_id: email.id.clone(),
                    output_path: Some(output.display().to_string()),
                    include_inline: true,
                    filename_contains: None,
                    content_type: None,
                })
                .await?;
            let _ = std::fs::remove_dir_all(&output);
            json!({ "emailId": saved.email_id, "savedCount": saved.saved.len() })
        }
        None => json!({ "skipped": true }),
    };

    let deleted_reply = drafts.delete_draft(&synced_reply.id)?;
    let deleted_compose = drafts.delete_draft(&sent_compose.id)?;
    let remote_drafts = bundle.imap.list_remote_drafts(10, 0).await?;

    let mutations = match (allow_mutations, &mutation_email_id) {
        (true, Some(id)) => {
            let step = |result: &pmb_mail::simple_imap::MoveResult, what: &str| {
                result
                    .target_email_id
                    .clone()
                    .ok_or_else(|| anyhow!("{what} step did not return a targetEmailId"))
            };
            let archived = step(&bundle.imap.archive_email(id, None).await?, "Archive")?;
            let restored = step(
                &bundle
                    .imap
                    .restore_email(&archived, Some("INBOX"), None)
                    .await?,
                "Restore-after-archive",
            )?;
            let trashed = step(&bundle.imap.trash_email(&restored, None).await?, "Trash")?;
            let back = step(
                &bundle
                    .imap
                    .restore_email(&trashed, Some("INBOX"), None)
                    .await?,
                "Restore-after-trash",
            )?;
            json!({ "archiveTarget": archived, "restoreAfterArchive": restored, "trashTarget": trashed, "restoreAfterTrash": back })
        }
        (true, None) => {
            json!({ "skipped": true, "reason": "PROTONMAIL_SMOKE_MUTATION_EMAIL_ID not set" })
        }
        _ => json!({ "skipped": true }),
    };

    let len = |key: &str| {
        digest
            .get(key)
            .and_then(Value::as_array)
            .map_or(0, Vec::len)
    };
    Ok(json!({
        "checkedAt": iso_string(chrono::Utc::now()),
        "index": {
            "firstSyncAt": index_status.updated_at,
            "updatedAt": incremental_status.updated_at,
            "storedMessageCount": incremental_status.stored_message_count,
            "dedupedMessageCount": incremental_status.deduped_message_count,
            "threadCount": incremental_status.thread_count,
            "actionableThreadCount": actionable.total,
        },
        "sync": { "firstPass": first.folder_stats, "secondPass": second.folder_stats, "attachmentTextHits": attachment_text_hits },
        "diagnostics": {
            "integrity": integrity,
            "idleProbe": idle_probe,
            "digest": { "counts": digest.get("counts").cloned().unwrap_or(json!({})), "topThreadCount": len("topThreads"), "staleAwaitingYouCount": len("staleAwaitingYou") },
            "followUps": { "total": follow_ups.get("total").cloned().unwrap_or(json!(0)), "returned": follow_ups.get("threads").and_then(Value::as_array).map_or(0, Vec::len) },
        },
        "actionableThread": {
            "matchedActionableThread": reply_actionable.is_some(),
            "threadId": thread.summary.id,
            "pendingOn": reply_actionable.as_ref().and_then(|t| t.get("pendingOn").cloned()).unwrap_or(json!("unknown")),
            "score": reply_actionable.as_ref().and_then(|t| t.get("score").cloned()).unwrap_or(Value::Null),
            "latestEmailId": reply_actionable.as_ref().and_then(|t| t.get("latestEmailId").cloned()).unwrap_or(Value::Null),
        },
        "replyDraft": {
            "threadId": thread.summary.id,
            "targetEmailId": reply_target.summary.id,
            "createdDraftId": reply_draft.id,
            "remoteDraftEmailId": reply_remote.and_then(|r| r.email_id),
            "deletedDraft": deleted_reply.removed,
        },
        "composeDraft": {
            "createdDraftId": compose.id,
            "remoteDraftEmailId": compose_remote.and_then(|r| r.email_id),
            "sentMessageId": compose_send.map(|s| s.message_id),
            "deletedDraft": deleted_compose.removed,
        },
        "forward": if allow_mutations {
            json!({ "to": forward_to, "sourceEmailId": reply_target.summary.id, "messageId": forward_send.map(|s| s.message_id) })
        } else {
            json!({ "skipped": true, "reason": "mutations disabled" })
        },
        "threadActions": { "threadId": thread.summary.id, "starredThenUnstarred": thread_email_ids.len() },
        "remoteDrafts": { "listed": remote_drafts.emails.len() },
        "attachments": attachments,
        "sendAndRemoteSync": if allow_mutations {
            json!({ "performed": true })
        } else {
            json!({ "skipped": true, "reason": "mutations disabled (requires PROTONMAIL_SMOKE_ALLOW_MUTATIONS=true, PROTONMAIL_READ_ONLY=false, PROTONMAIL_ALLOW_SEND=true, PROTONMAIL_ALLOW_REMOTE_DRAFT_SYNC=true)" })
        },
        "mutations": mutations,
    }))
}

async fn run() -> anyhow::Result<()> {
    let dispatcher = Dispatcher::new(build_config(&ProcessEnv)?)?;
    let outcome = smoke(dispatcher.context().accounts.primary()).await;
    dispatcher.shutdown().await;
    println!("{}", serde_json::to_string_pretty(&outcome?)?);
    Ok(())
}

fn main() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .thread_stack_size(8 * 1024 * 1024)
        .enable_all()
        .build();
    let result = match runtime {
        Ok(runtime) => runtime.block_on(run()),
        Err(error) => Err(error.into()),
    };
    if let Err(error) = result {
        eprintln!("{error:#}");
        std::process::exit(1);
    }
}
