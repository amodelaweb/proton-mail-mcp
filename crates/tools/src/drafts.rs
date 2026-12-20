//! `tools/drafts.ts`: drafts: create (new, reply, forward, thread reply), list, read, edit, sync to the Drafts folder,
//! delete, send and schedule.
//!
//! A draft lives in the store of one account (its id carries that account's slug for non-primary accounts); a `from`
//! naming another configured account stores a new draft there, and send_draft / schedule_draft send through the
//! account the draft's `from` names. Sending re-checks the approved content, refuses a second delivery (already sent,
//! or a pending scheduled send), claims the draft atomically, and leaves it locked when the outcome is unknown.

use std::time::Instant;

use pmb_core::args::{
    optional_address_list, optional_attachment_list, optional_clearable_string, optional_string,
    parse_body_edits, require_address_list, require_string,
};
use pmb_core::helpers::{
    ensure_valid_emails, normalize_limit, optional_boolean, parse_emails, project_fields,
    with_account_prefix,
};
use pmb_core::js::now_iso;
use pmb_core::logger::logger;
use pmb_core::runtime_policy::{
    ensure_destructive_confirmed, ensure_mailbox_write_allowed, ensure_outbound_recipients_allowed,
    ensure_remote_draft_sync_allowed, ensure_send_allowed, resolve_remote_draft_sync,
};
use pmb_core::types::{
    AuditEntry, AuditStatus, DeliveryQueueKind, DeliveryQueueStatus, DraftMode, DraftRecord,
    DraftSendResult, DraftStatus, EmailAttachmentInput, EmailDetail, SendEmailInput,
};
use pmb_mail::smtp::send_outcome_is_unknown;
use pmb_services::approval::{
    BoundKind, DigestableDraft, assert_approved_content_unchanged, draft_approval_digest,
};
use pmb_services::draft_store::{CreateDraftInput, DraftPatch, apply_body_edits};
use serde_json::{Value, json};

use crate::actions::{
    DraftSync, clear_remote_draft, pick_reply_target_from_thread, sync_draft_to_remote,
};
use crate::audit::{sanitize_audit_value, with_audit};
use crate::compose::{
    build_forward_html, build_forward_text, build_reply_html, build_reply_text, draft_html_body,
    forward_draft_quote, get_reply_recipients, prefixed_subject, reply_draft_quote,
    reply_references, unique_addresses,
};
use crate::context::{Bundle, ToolContext};
use crate::dispatch::Call;
use crate::drafts_support::{
    draft_for_response, draft_patch_fields, dry_run_send_result, is_noop_draft_patch,
    redact_draft_attachments_for_listing,
};
use crate::error::{ToolError, ToolResult};
use crate::index_refresh::{RefreshInput, maybe_refresh_local_index, on_index};
use crate::resources::{draft_source, email_source, email_source_of, thread_source};
use crate::results::{Source, create_text_result, text_result};
use crate::sending::{
    Sent, check_unknown_send, ensure_send_confirmed, flag, original_attachments, priority_of,
    read_original, read_original_for_forward, require_valid_from, require_valid_reply_to,
    sent_copy_token, shown,
};

/// Test seam for the window between the delegation gate's read of a draft and the send handler's own read (another
/// call can change the draft or taint the session in between). Compiled only for tests.
#[cfg(any(test, feature = "testing"))]
pub mod testing {
    use std::collections::HashMap;
    use std::sync::{LazyLock, Mutex, PoisonError};

    use pmb_core::types::DraftRecord;

    use crate::context::ToolContext;

    pub type AfterRead = Box<dyn Fn(&ToolContext, &mut DraftRecord) + Send + Sync>;

    static HOOKS: LazyLock<Mutex<HashMap<String, AfterRead>>> = LazyLock::new(Default::default);

    /// Runs `hook` once, on the draft send_draft / schedule_draft read for draft `draft_id` (the stored, unprefixed id).
    pub fn after_handler_read(draft_id: &str, hook: AfterRead) {
        HOOKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(draft_id.to_owned(), hook);
    }

    pub(crate) fn run(ctx: &ToolContext, draft: &mut DraftRecord) {
        let hook = HOOKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&draft.id);
        if let Some(hook) = hook {
            hook(ctx, draft);
        }
    }
}

pub async fn handle(ctx: &ToolContext, call: &Call) -> Option<ToolResult> {
    let result = match call.name.as_str() {
        "create_draft" => Box::pin(create_draft(ctx, call)).await,
        "create_reply_draft" => Box::pin(create_reply_draft(ctx, call)).await,
        "create_forward_draft" => Box::pin(create_forward_draft(ctx, call)).await,
        "list_drafts" => Box::pin(list_drafts(ctx, call)).await,
        "list_remote_drafts" => Box::pin(list_remote_drafts(ctx, call)).await,
        "get_draft" => Box::pin(get_draft(ctx, call)).await,
        "update_draft" => Box::pin(update_draft(ctx, call)).await,
        "sync_draft_to_remote" => Box::pin(sync_draft(ctx, call)).await,
        "delete_draft" => Box::pin(delete_draft(ctx, call)).await,
        "create_thread_reply_draft" => Box::pin(create_thread_reply_draft(ctx, call)).await,
        "send_draft" => Box::pin(send_draft(ctx, call)).await,
        "schedule_draft" => Box::pin(schedule_draft(ctx, call)).await,
        _ => return None,
    };
    Some(result)
}

/// The draft as the caller sees it (ids prefixed), with `remoteSync` when there is one, as JSON.
fn presented(
    ctx: &ToolContext,
    bundle: &Bundle,
    draft: DraftRecord,
    remote_sync: Option<Value>,
) -> Value {
    let mut value = serde_json::to_value(ctx.present_draft(bundle, draft)).unwrap_or(Value::Null);
    if let Some(remote_sync) = remote_sync {
        value["remoteSync"] = remote_sync;
    }
    value
}

/// After a local write: the remote sync the runtime policy allows (syncToRemote, default on), or why it was skipped.
async fn sync_after_write(
    ctx: &ToolContext,
    call: &Call,
    bundle: &Bundle,
    draft: DraftRecord,
) -> ToolResult<Value> {
    let decision =
        resolve_remote_draft_sync(&ctx.config.runtime, flag(&call.args, "syncToRemote", true)?);
    let (draft, remote_sync) = if decision.enabled {
        let synced = remote_sync(bundle, &draft).await?;
        (synced.draft, Some(to_json(&synced.remote_sync)))
    } else {
        (draft, None)
    };
    let remote_sync = remote_sync.or_else(|| {
        decision
            .reason
            .map(|message| json!({ "ok": false, "skipped": true, "message": message }))
    });
    Ok(presented(ctx, bundle, draft, remote_sync))
}

fn draft_source_of(draft: &Value) -> Source {
    let id = draft["id"].as_str().unwrap_or("");
    Source {
        uri: crate::resources::build_draft_resource_uri(id),
        name: id.into(),
        title: draft["subject"].as_str().map(str::to_owned),
    }
}

/// The citation of the draft's copy in the Drafts folder, when it has one.
fn remote_source(draft: &Value) -> Option<Source> {
    let email_id = draft["remoteDraft"]["emailId"]
        .as_str()
        .filter(|id| !id.is_empty())?;
    email_source_of(&json!({ "id": email_id, "subject": draft["subject"] }))
}

fn detail_source(detail: &EmailDetail) -> Source {
    email_source(&detail.summary.id, &detail.summary.subject)
}

/// The account a new draft is stored in: the one `from` names, else `default`.
fn draft_bundle(ctx: &ToolContext, from: Option<&str>, default: &Bundle) -> Bundle {
    from.and_then(|address| ctx.accounts.by_address(address))
        .cloned()
        .unwrap_or_else(|| default.clone())
}

/// Creates the draft in `bundle`'s store and syncs it, audited.
async fn create_and_sync(
    ctx: &ToolContext,
    call: &Call,
    bundle: &Bundle,
    input: CreateDraftInput,
) -> ToolResult<Value> {
    with_audit(&ctx.primary().audit, &call.name, &call.args, async {
        let draft = bundle.drafts.create_draft(input)?;
        sync_after_write(ctx, call, bundle, draft).await
    })
    .await
}

async fn create_draft(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    // A local draft write: read-only mode stops it too, not only the remote sync.
    ensure_mailbox_write_allowed(&ctx.config.runtime)?;
    let to = parse_emails(optional_address_list(args, "to").as_deref());
    let cc = parse_emails(optional_address_list(args, "cc").as_deref());
    let bcc = parse_emails(optional_address_list(args, "bcc").as_deref());
    let subject = require_string(args, "subject")?;
    let body = require_string(args, "body")?;
    let reply_to = optional_string(args, "replyTo");
    let from = optional_string(args, "from");
    let attachments = optional_attachment_list(args.get("attachments"))?;
    let priority = optional_string(args, "priority");
    ensure_valid_emails(&to, "to")?;
    ensure_valid_emails(&cc, "cc")?;
    ensure_valid_emails(&bcc, "bcc")?;
    require_valid_reply_to(reply_to.as_deref())?;
    require_valid_from(from.as_deref())?;
    let bundle = draft_bundle(ctx, from.as_deref(), ctx.primary());
    let input = CreateDraftInput {
        mode: Some(DraftMode::Compose),
        to,
        cc,
        bcc,
        subject,
        body,
        is_html: flag(args, "isHtml", false)?,
        priority: priority_of(priority.as_deref()),
        reply_to,
        from,
        in_reply_to: None,
        references: None,
        attachments: attachments.unwrap_or_default(),
        source_email_id: None,
        source_message_id: None,
        notes: optional_string(args, "notes"),
        quote: None,
    };
    let result = create_and_sync(ctx, call, &bundle, input).await?;
    let sources: Vec<Source> = std::iter::once(draft_source_of(&result))
        .chain(remote_source(&result))
        .collect();
    Ok(create_text_result(
        &draft_for_response(result),
        false,
        &sources,
    ))
}

/// The reply's recipients (validated, never empty) for create_reply_draft and create_thread_reply_draft.
fn reply_recipients(
    ctx: &ToolContext,
    call: &Call,
    detail: &EmailDetail,
    owner: &str,
) -> ToolResult<(Vec<String>, Vec<String>, Vec<String>)> {
    let args = &call.args;
    let reply_all = flag(args, "replyAll", false)?;
    let extra_cc = parse_emails(optional_address_list(args, "cc").as_deref());
    let extra_bcc = parse_emails(optional_address_list(args, "bcc").as_deref());
    let (to, cc) = get_reply_recipients(detail, owner, reply_all, &ctx.all_account_addresses());
    let cc = unique_addresses(&[cc, extra_cc].concat());
    let to = unique_addresses(&to);
    ensure_valid_emails(&to, "to")?;
    ensure_valid_emails(&cc, "cc")?;
    ensure_valid_emails(&extra_bcc, "bcc")?;
    if to.is_empty() {
        return Err(ToolError::invalid_params(
            "Unable to infer reply recipient.",
        ));
    }
    Ok((to, cc, extra_bcc))
}

/// A reply draft to `detail`: an HTML draft gets an HTML quote (a "> " quote in HTML collapses into one line).
fn reply_draft_input(
    call: &Call,
    detail: &EmailDetail,
    body: &str,
    recipients: (Vec<String>, Vec<String>, Vec<String>),
    attachments: Option<Vec<EmailAttachmentInput>>,
) -> ToolResult<CreateDraftInput> {
    let args = &call.args;
    let is_html = flag(args, "isHtml", false)?;
    let (to, cc, bcc) = recipients;
    Ok(CreateDraftInput {
        mode: Some(DraftMode::Reply),
        to,
        cc,
        bcc,
        subject: prefixed_subject(&detail.summary.subject, "Re:"),
        body: if is_html {
            build_reply_html(detail, body)
        } else {
            build_reply_text(detail, body)
        },
        is_html,
        priority: None,
        reply_to: None,
        // A `from` that is an alias but not a configured account must still be stored, so send_draft uses it.
        from: optional_string(args, "from"),
        in_reply_to: detail.summary.message_id.clone(),
        references: reply_references(detail),
        attachments: attachments.unwrap_or_default(),
        source_email_id: Some(detail.summary.id.clone()),
        source_message_id: detail.summary.message_id.clone(),
        notes: optional_string(args, "notes"),
        quote: (!is_html).then(|| reply_draft_quote(detail)),
    })
}

async fn create_reply_draft(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    ensure_mailbox_write_allowed(&ctx.config.runtime)?;
    let (read_bundle, email_id) =
        ctx.resolve_account_for_email_id(&require_string(args, "emailId")?)?;
    let detail = read_original(&read_bundle.imap, &email_id, "create_reply_draft").await?;
    let body = require_string(args, "body")?;
    flag(args, "isHtml", false)?;
    let attachments = optional_attachment_list(args.get("attachments"))?;
    let recipients = reply_recipients(ctx, call, &detail, &read_bundle.config.smtp.username)?;
    // Without `from` the reply is drafted as the account the original belongs to.
    let bundle = draft_bundle(ctx, optional_string(args, "from").as_deref(), &read_bundle);
    let input = reply_draft_input(call, &detail, &body, recipients, attachments)?;
    let result = create_and_sync(ctx, call, &bundle, input).await?;
    let sources: Vec<Source> = [draft_source_of(&result), detail_source(&detail)]
        .into_iter()
        .chain(remote_source(&result))
        .collect();
    Ok(create_text_result(
        &draft_for_response(result),
        false,
        &sources,
    ))
}

async fn create_forward_draft(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    ensure_mailbox_write_allowed(&ctx.config.runtime)?;
    let (read_bundle, email_id) =
        ctx.resolve_account_for_email_id(&require_string(args, "emailId")?)?;
    // The original's own attachments travel with the forward unless includeAttachments is false.
    let (detail, fetched) = read_original_for_forward(
        &read_bundle.imap,
        &email_id,
        "create_forward_draft",
        flag(args, "includeAttachments", true)?,
    )
    .await?;
    let to = parse_emails(Some(&require_address_list(args, "to")?));
    let cc = parse_emails(optional_address_list(args, "cc").as_deref());
    let bcc = parse_emails(optional_address_list(args, "bcc").as_deref());
    let added = optional_attachment_list(args.get("attachments"))?.unwrap_or_default();
    ensure_valid_emails(&to, "to")?;
    ensure_valid_emails(&cc, "cc")?;
    ensure_valid_emails(&bcc, "bcc")?;
    let mut attachments = original_attachments(&detail, fetched, None);
    attachments.extend(added);
    let bundle = draft_bundle(ctx, optional_string(args, "from").as_deref(), &read_bundle);
    let is_html = flag(args, "isHtml", false)?;
    let note = optional_string(args, "body");
    let input = CreateDraftInput {
        mode: Some(DraftMode::Forward),
        to,
        cc,
        bcc,
        subject: prefixed_subject(&detail.summary.subject, "Fwd:"),
        body: if is_html {
            build_forward_html(&detail, note.as_deref())
        } else {
            build_forward_text(&detail, note.as_deref())
        },
        is_html,
        priority: None,
        reply_to: None,
        from: optional_string(args, "from"),
        in_reply_to: None,
        references: None,
        attachments,
        source_email_id: Some(detail.summary.id.clone()),
        source_message_id: detail.summary.message_id.clone(),
        notes: optional_string(args, "notes"),
        quote: (!is_html).then(|| forward_draft_quote(&detail)),
    };
    let result = create_and_sync(ctx, call, &bundle, input).await?;
    let sources: Vec<Source> = [draft_source_of(&result), detail_source(&detail)]
        .into_iter()
        .chain(remote_source(&result))
        .collect();
    Ok(create_text_result(
        &draft_for_response(result),
        false,
        &sources,
    ))
}

async fn list_drafts(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    let include_sent = flag(args, "includeSent", false)?;
    ctx.resolve_account_arg(args)?;
    // Every account's drafts, newest change first; one account keeps its own order and bare ids.
    let mut drafts: Vec<DraftRecord> = Vec::new();
    if ctx.accounts.all().len() == 1 {
        drafts = ctx.primary().drafts.list_drafts(include_sent)?;
    } else {
        for bundle in ctx.selected_bundles(args)? {
            for draft in bundle.drafts.list_drafts(include_sent)? {
                drafts.push(ctx.present_draft(&bundle, draft));
            }
        }
        drafts.sort_by(|left, right| right.updated_at.cmp(&left.updated_at));
    }
    let offset = normalize_limit(args.get("offset"), 0, 0, 10_000)? as usize;
    let limit = normalize_limit(args.get("limit"), 20, 1, 10_000)? as usize;
    let total = drafts.len();
    let page: Vec<&DraftRecord> = drafts.iter().skip(offset).take(limit).collect();
    let sources: Vec<Source> = page.iter().map(|draft| draft_source(draft)).collect();
    let listed: Vec<Value> = page
        .iter()
        .map(|draft| draft_for_response(serde_json::to_value(draft).unwrap_or(Value::Null)))
        .collect();
    Ok(create_text_result(
        &json!({
            "total": total,
            "offset": offset,
            "returned": listed.len(),
            "hasMore": offset + listed.len() < total,
            "drafts": listed,
        }),
        false,
        &sources,
    ))
}

async fn list_remote_drafts(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    let bundle = ctx
        .resolve_account_arg(args)?
        .unwrap_or_else(|| ctx.primary().clone());
    let slug = ctx.response_slug(&bundle);
    let limit = normalize_limit(args.get("limit"), 50, 1, 250)?;
    let offset = normalize_limit(args.get("offset"), 0, 0, 10_000)?;
    let page = bundle
        .imap
        .list_remote_drafts(limit as u32, offset as u32)
        .await?;
    let emails: Vec<Value> = page
        .emails
        .iter()
        .map(|email| {
            let mut value = serde_json::to_value(email).unwrap_or(Value::Null);
            value["id"] = json!(with_account_prefix(slug, &email.id));
            value
        })
        .collect();
    let sources: Vec<Source> = emails.iter().filter_map(email_source_of).collect();
    let mut result = serde_json::to_value(&page).unwrap_or(Value::Null);
    result["emails"] = Value::Array(project_fields(emails, None));
    Ok(create_text_result(&result, false, &sources))
}

async fn get_draft(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    let (bundle, id) = ctx.resolve_account_for_draft_id(&require_string(args, "draftId")?)?;
    let draft = ctx.present_draft(&bundle, bundle.drafts.get_draft(&id)?);
    // Attachment bytes only on request (one 1 MiB attachment is ~1M tokens, serialized twice).
    let response = if flag(args, "includeAttachmentContent", false)? {
        let mut value = serde_json::to_value(&draft).unwrap_or(Value::Null);
        if let Some(map) = value.as_object_mut() {
            map.shift_remove("quote");
        }
        value
    } else {
        redact_draft_attachments_for_listing(&draft)
    };
    let value = serde_json::to_value(&draft).unwrap_or(Value::Null);
    let sources: Vec<Source> = std::iter::once(draft_source(&draft))
        .chain(remote_source(&value))
        .collect();
    Ok(create_text_result(&response, false, &sources))
}

async fn update_draft(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    ensure_mailbox_write_allowed(&ctx.config.runtime)?;
    let (bundle, id) = ctx.resolve_account_for_draft_id(&require_string(args, "draftId")?)?;
    let list = |key: &str| {
        args.contains_key(key)
            .then(|| parse_emails(optional_address_list(args, key).as_deref()))
    };
    let (to, cc, bcc) = (list("to"), list("cc"), list("bcc"));
    // An explicit body:"" or replyTo:"" clears the field.
    let body = optional_clearable_string(args, "body");
    let body_edits = match args.get("bodyEdits") {
        None => None,
        Some(raw) => {
            parse_body_edits(Some(raw))?;
            Some(raw.clone())
        }
    };
    if body_edits.is_some() && body.is_some() {
        return Err(ToolError::invalid_params(
            "Pass either body (replace the whole body) or bodyEdits (change fragments), not both.",
        ));
    }
    let reply_to = optional_clearable_string(args, "replyTo");
    let from = optional_string(args, "from");
    let priority = optional_string(args, "priority");
    let attachments = match args.get("attachments") {
        None => None,
        Some(raw) => optional_attachment_list(Some(raw))?,
    };
    for (list, field) in [(&to, "to"), (&cc, "cc"), (&bcc, "bcc")] {
        if let Some(list) = list {
            ensure_valid_emails(list, field)?;
        }
    }
    require_valid_reply_to(reply_to.as_deref().filter(|r| !r.is_empty()))?;
    require_valid_from(from.as_deref())?;
    let patch = DraftPatch {
        to,
        cc,
        bcc,
        subject: optional_string(args, "subject"),
        body,
        body_edits,
        is_html: optional_boolean(args.get("isHtml"))?,
        priority: priority_of(priority.as_deref()),
        reply_to,
        from,
        in_reply_to: None,
        references: None,
        attachments,
        notes: optional_string(args, "notes"),
    };
    let mut body_edits_applied: Option<usize> = None;
    let result = with_audit(&ctx.primary().audit, &call.name, args, async {
        let existing = bundle.drafts.get_draft(&id)?;
        // For the no-op check only: what the body would become. The store re-applies the edits to the stored body
        // under its own lock, so a concurrent edit of another fragment is never overwritten.
        let mut fields = draft_patch_fields(&patch);
        if let Some(edits) = &patch.body_edits {
            let preview = apply_body_edits(&existing.body, edits)
                .map_err(|error| ToolError::invalid_params(error.to_string()))?;
            body_edits_applied = Some(preview.replacements);
            fields.shift_remove("bodyEdits");
            fields.insert("body".into(), json!(preview.body));
        }
        let noop = is_noop_draft_patch(&existing, &fields);
        // Only a remote copy known to be current is left alone; a failed or missing sync is retried.
        if noop && existing.remote_sync_state == pmb_core::types::RemoteSyncState::Synced {
            return Ok(presented(
                ctx,
                &bundle,
                existing,
                Some(json!({ "ok": true, "skipped": true, "message": "No changes — draft left as is, remote copy already in sync." })),
            ));
        }
        let draft = if noop {
            existing
        } else {
            bundle.drafts.update_draft(&id, patch.clone())?
        };
        sync_after_write(ctx, call, &bundle, draft).await
    })
    .await?;
    let sources: Vec<Source> = std::iter::once(draft_source_of(&result))
        .chain(remote_source(&result))
        .collect();
    let mut response = draft_for_response(result);
    if let Some(applied) = body_edits_applied {
        response["bodyEditsApplied"] = json!(applied);
    }
    Ok(create_text_result(&response, false, &sources))
}

async fn sync_draft(ctx: &ToolContext, call: &Call) -> ToolResult {
    ensure_remote_draft_sync_allowed(&ctx.config.runtime)?;
    let (bundle, id) = ctx.resolve_account_for_draft_id(&require_string(&call.args, "draftId")?)?;
    let draft = bundle.drafts.get_draft(&id)?;
    let (synced, remote_sync) = with_audit(&ctx.primary().audit, &call.name, &call.args, async {
        let synced = remote_sync(&bundle, &draft).await?;
        Ok((synced.draft, to_json(&synced.remote_sync)))
    })
    .await?;
    let value = presented(ctx, &bundle, synced, None);
    let sources: Vec<Source> = std::iter::once(draft_source_of(&value))
        .chain(remote_source(&value))
        .collect();
    let mut response = draft_for_response(value);
    response["remoteSync"] = remote_sync;
    Ok(create_text_result(&response, false, &sources))
}

/// The remote copy's cleanup after a delete or a send: done when the policy allows remote draft writes, else skipped
/// (and said so when there is a copy).
async fn remote_cleanup(
    ctx: &ToolContext,
    bundle: &Bundle,
    draft: DraftRecord,
) -> ToolResult<(DraftRecord, Option<Value>)> {
    if resolve_remote_draft_sync(&ctx.config.runtime, true).enabled {
        let cleared = clear_remote_draft(&bundle.drafts, &bundle.imap, &draft).await?;
        return Ok((cleared.draft, cleared.remote_delete.as_ref().map(to_json)));
    }
    let has_copy = draft
        .remote_draft
        .as_ref()
        .and_then(|r| r.email_id.as_deref())
        .is_some_and(|id| !id.is_empty());
    let skipped = has_copy.then(|| json!({ "ok": false, "skipped": true, "message": "Remote draft cleanup skipped by runtime policy." }));
    Ok((draft, skipped))
}

fn to_json(value: &impl serde::Serialize) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

/// The draft uploaded to the account's Drafts folder under its sync lock.
async fn remote_sync(bundle: &Bundle, draft: &DraftRecord) -> ToolResult<DraftSync> {
    sync_draft_to_remote(&bundle.drafts, &bundle.smtp, &bundle.imap, draft).await
}

fn approved_unchanged(call: &Call, draft: &DraftRecord) -> ToolResult<()> {
    let digest = draft_approval_digest(&DigestableDraft::from(draft));
    assert_approved_content_unchanged(
        call.approval.as_ref(),
        BoundKind::Draft,
        &digest,
        &call.name,
    )?;
    Ok(())
}

async fn delete_draft(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    ensure_mailbox_write_allowed(&ctx.config.runtime)?;
    let (bundle, id) = ctx.resolve_account_for_draft_id(&require_string(args, "draftId")?)?;
    let draft = bundle.drafts.get_draft(&id)?;
    approved_unchanged(call, &draft)?;
    ensure_destructive_confirmed(
        &ctx.config.runtime,
        Some(flag(args, "confirmed", false)?),
        &format!("Permanently delete draft: {}", draft.id),
    )?;
    let deleted = with_audit(&ctx.primary().audit, &call.name, args, async {
        let (draft, remote_delete) = remote_cleanup(ctx, &bundle, draft).await?;
        let result = bundle.drafts.delete_draft(&draft.id)?;
        let mut value = json!({
            "id": with_account_prefix(ctx.response_slug(&bundle), &result.id),
            "removed": result.removed,
        });
        if let Some(remote_delete) = remote_delete {
            value["remoteDelete"] = remote_delete;
        }
        Ok(value)
    })
    .await?;
    Ok(text_result(&deleted))
}

async fn create_thread_reply_draft(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    ensure_mailbox_write_allowed(&ctx.config.runtime)?;
    // A thread id is valid only in the account that produced it ("<slug>::" prefix): every read goes there.
    let (bundle, thread_id) =
        ctx.resolve_account_for_email_id(&require_string(args, "threadId")?)?;
    maybe_refresh_local_index(
        &bundle.imap,
        &bundle.index,
        RefreshInput {
            force: flag(args, "syncBefore", false)?,
            folder: Some("INBOX".into()),
            full: false,
            limit_per_folder: Some(100),
        },
    )
    .await?;
    let thread = on_index(&bundle.index, move |index| {
        index.get_thread_by_id(&thread_id)
    })
    .await?;
    let target = pick_reply_target_from_thread(
        &thread,
        &bundle.config.smtp.username,
        flag(args, "preferLatestInbound", true)?,
    )
    .map(|message| message.primary_email_id.clone())
    .filter(|id| !id.is_empty())
    .ok_or_else(|| {
        ToolError::invalid_params("Unable to resolve a reply target from the thread.")
    })?;
    let detail = read_original(&bundle.imap, &target, "create_thread_reply_draft").await?;
    let body = require_string(args, "body")?;
    flag(args, "isHtml", false)?;
    let attachments = optional_attachment_list(args.get("attachments"))?;
    let recipients = reply_recipients(ctx, call, &detail, &bundle.config.smtp.username)?;
    // Without `from` the reply is drafted as the thread's own account.
    let draft_bundle = draft_bundle(ctx, optional_string(args, "from").as_deref(), &bundle);
    let input = reply_draft_input(call, &detail, &body, recipients, attachments)?;
    let thread_key = thread.summary.id.clone();
    let result = with_audit(&ctx.primary().audit, &call.name, args, async {
        let draft = draft_bundle.drafts.create_draft(input)?;
        let mut value = sync_after_write(ctx, call, &draft_bundle, draft).await?;
        value["threadId"] = json!(thread_key);
        Ok(value)
    })
    .await?;
    let sources: Vec<Source> = [
        draft_source_of(&result),
        thread_source(&thread.summary.id, &thread.summary.subject),
        detail_source(&detail),
    ]
    .into_iter()
    .chain(remote_source(&result))
    .collect();
    Ok(create_text_result(
        &draft_for_response(result),
        false,
        &sources,
    ))
}

/// What send_draft / schedule_draft hand to SMTP: the draft as stored, signature never added (the draft content is
/// what the user saw and approved).
fn draft_payload(draft: &DraftRecord) -> SendEmailInput {
    SendEmailInput {
        to: draft.to.clone(),
        cc: Some(draft.cc.clone()),
        bcc: Some(draft.bcc.clone()),
        subject: draft.subject.clone(),
        body: draft.body.clone(),
        is_html: Some(draft.is_html),
        priority: draft.priority,
        reply_to: draft.reply_to.clone(),
        from: draft.from.clone(),
        in_reply_to: draft.in_reply_to.clone(),
        references: draft.references.clone(),
        attachments: Some(draft.attachments.clone()),
        html_body: draft_html_body(draft),
        append_signature: Some(false),
        ..SendEmailInput::default()
    }
}

fn draft_recipients(draft: &DraftRecord) -> Vec<String> {
    draft
        .to
        .iter()
        .chain(&draft.cc)
        .chain(&draft.bcc)
        .cloned()
        .collect()
}

/// The recipients of a stored draft must still be addresses and pass the outbound restriction of the sending account.
fn check_draft_recipients(
    ctx: &ToolContext,
    send_bundle: &Bundle,
    draft: &DraftRecord,
) -> ToolResult<()> {
    ensure_valid_emails(&draft.to, "to")?;
    ensure_valid_emails(&draft.cc, "cc")?;
    ensure_valid_emails(&draft.bcc, "bcc")?;
    require_valid_reply_to(draft.reply_to.as_deref().filter(|r| !r.is_empty()))?;
    ensure_outbound_recipients_allowed(
        &ctx.config.runtime,
        &send_bundle.config.smtp.username,
        &draft_recipients(draft),
    )?;
    Ok(())
}

/// The account a stored draft is sent through: the one its `from` names, else the one that stores it.
fn sending_bundle(ctx: &ToolContext, draft: &DraftRecord, store: &Bundle) -> Bundle {
    draft_bundle(ctx, draft.from.as_deref(), store)
}

fn record_audit(ctx: &ToolContext, call: &Call, entry: AuditEntry, failure: &str, draft_id: &str) {
    if let Err(error) = ctx.primary().audit.record(&entry) {
        logger().error(
            failure,
            "MCPServer",
            Some(json!({ "draftId": draft_id, "error": error.to_string(), "tool": call.name })),
        );
    }
}

fn audit_entry(
    call: &Call,
    status: AuditStatus,
    started: Instant,
    result: Option<Value>,
    error: Option<String>,
) -> AuditEntry {
    AuditEntry {
        timestamp: now_iso(),
        tool: call.name.clone(),
        status,
        duration_ms: Some(started.elapsed().as_millis() as u64),
        input: Some(sanitize_audit_value(&Value::Object(call.args.clone()))),
        result,
        error,
        seq: None,
        prev_hash: None,
        hash: None,
        chain_start: None,
    }
}

async fn send_draft(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    ensure_send_confirmed(ctx, args, &format!("Send draft {}", shown(args, "draftId")))?;
    ensure_send_allowed(&ctx.config.runtime)?;
    let (store_bundle, id) = ctx.resolve_account_for_draft_id(&require_string(args, "draftId")?)?;
    #[cfg_attr(not(any(test, feature = "testing")), allow(unused_mut))]
    let mut draft = store_bundle.drafts.get_draft(&id)?;
    #[cfg(any(test, feature = "testing"))]
    testing::run(ctx, &mut draft);
    // What goes out is this read; the person approved the draft as it was when asked.
    approved_unchanged(call, &draft)?;
    // The draft stays in its store; only the SMTP call goes through the account its `from` names.
    let send_bundle = sending_bundle(ctx, &draft, &store_bundle);
    if draft.status == DraftStatus::Sent {
        return Err(ToolError::invalid_params(format!(
            "Draft {} was already sent (at {}) — sending it again would deliver it twice. Use create_draft to compose a new message instead.",
            draft.id,
            draft.sent_at.as_deref().unwrap_or("an earlier time")
        )));
    }
    let pending = store_bundle
        .delivery_queue
        .list()
        .await?
        .into_iter()
        .find(|record| {
            record.source_draft_id.as_deref() == Some(draft.id.as_str())
                && record.status == DeliveryQueueStatus::Pending
        });
    if let Some(pending) = pending {
        return Err(ToolError::invalid_params(format!(
            "This draft already has a pending scheduled send (id {}, sendAt {}). Sending now would deliver it twice. Cancel that scheduled send with cancel_send first, or wait for it to fire.",
            with_account_prefix(ctx.response_slug(&store_bundle), &pending.id),
            pending.send_at
        )));
    }
    check_draft_recipients(ctx, &send_bundle, &draft)?;
    let mut payload = draft_payload(&draft);
    // Made before SMTP, so a send whose outcome is unknown can be looked for in Sent.
    let message_id = payload
        .message_id
        .get_or_insert_with(pmb_mail::smtp::new_message_id)
        .clone();
    if flag(args, "dryRun", false)? {
        return Ok(create_text_result(
            &dry_run_send_result(&payload),
            false,
            &[draft_source(&draft)],
        ));
    }
    // A grant's use is spent here, with the recipients of the draft as it is now.
    ctx.delegation
        .claim(
            ctx,
            call,
            &call.name,
            &send_bundle,
            &draft_recipients(&draft),
            None,
        )
        .await?;
    // Atomic: only the call that turns "draft" into "sending" under the store's lock reaches SMTP.
    store_bundle.drafts.claim_for_sending(&draft.id)?;

    // SMTP is called outside withAudit: an audit write failing after a successful send must not look like a failed
    // send (and revert an already-sent draft to resendable).
    let started = Instant::now();
    let result = match send_bundle.smtp.send_email(&payload).await {
        Ok(result) => result,
        Err(error) => {
            // Not when the outcome is unknown (a timeout, or the connection dropped after the data): the server may
            // have accepted it, so the draft stays locked in "sending" until the user checked the Sent folder.
            let unknown = send_outcome_is_unknown(&error);
            if !unknown {
                store_bundle.drafts.revert_sending(&draft.id)?;
            }
            record_audit(
                ctx,
                call,
                audit_entry(
                    call,
                    AuditStatus::Error,
                    started,
                    None,
                    Some(error.to_string()),
                ),
                "Failed to record audit log for a failed send_draft",
                &draft.id,
            );
            if !unknown {
                return Err(error.into());
            }
            if let Sent::Delivered(result) =
                check_unknown_send(&send_bundle.imap, &payload, message_id, &error).await
            {
                result
            } else {
                // The connection error is left out: a connection-looking error is replaced by the generic advice,
                // which would hide this. It is in the audit log.
                return Err(ToolError::message(
                    "The send failed after the message may have reached the server, and it is not in Sent yet. Check the Sent folder before sending again: the draft stays locked as \"sending\" so it cannot go out twice, and can be deleted once you know.",
                ));
            }
        }
    };
    record_audit(
        ctx,
        call,
        audit_entry(
            call,
            AuditStatus::Success,
            started,
            Some(sanitize_audit_value(
                &serde_json::to_value(&result).unwrap_or(Value::Null),
            )),
            None,
        ),
        "Failed to record audit log for a successful send_draft — the email was already sent, so the draft is not being reverted",
        &draft.id,
    );
    let sent = store_bundle.drafts.mark_sent(
        &draft.id,
        DraftSendResult {
            message_id: Some(result.message_id.clone()),
            accepted: result.accepted.clone(),
            rejected: result.rejected.clone(),
            response: result.response.clone(),
        },
    )?;
    let (sent, remote_delete) = remote_cleanup(ctx, &store_bundle, sent).await?;
    let sent = ctx.present_draft(&store_bundle, sent);
    // Citation lookups are best-effort: the mail is already out and the draft marked sent.
    let mut sources = vec![draft_source(&sent)];
    if let Some(source_id) = sent.source_email_id.as_deref().filter(|id| !id.is_empty())
        && let Ok(original) = store_bundle.imap.get_email_by_id(source_id).await
    {
        sources.push(detail_source(&original));
    }
    let sent_copy = sent_copy_token(&send_bundle.imap, &result.message_id).await;
    let mut value = json!({
        "draftId": sent.id,
        "status": sent.status,
        "messageId": result.message_id,
        "accepted": result.accepted,
        "rejected": result.rejected,
        "response": result.response,
    });
    if let Some(remote_delete) = remote_delete {
        value["remoteDelete"] = remote_delete;
    }
    value["sentCopy"] = json!(sent_copy);
    Ok(create_text_result(&value, false, &sources))
}

async fn schedule_draft(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    ensure_destructive_confirmed(
        &ctx.config.runtime,
        Some(flag(args, "confirmed", false)?),
        &format!("Schedule draft {} to send later", shown(args, "draftId")),
    )?;
    ensure_send_allowed(&ctx.config.runtime)?;
    let (store_bundle, id) = ctx.resolve_account_for_draft_id(&require_string(args, "draftId")?)?;
    #[cfg_attr(not(any(test, feature = "testing")), allow(unused_mut))]
    let mut draft = store_bundle.drafts.get_draft(&id)?;
    #[cfg(any(test, feature = "testing"))]
    testing::run(ctx, &mut draft);
    approved_unchanged(call, &draft)?;
    // The queue of the account the draft's `from` names fires the send; the duplicate check looks at the same queue.
    let send_bundle = sending_bundle(ctx, &draft, &store_bundle);
    if draft.status == DraftStatus::Sent {
        return Err(ToolError::invalid_params(format!(
            "Draft {} was already sent — scheduling it again would deliver it twice. Use create_draft to compose a new message instead.",
            draft.id
        )));
    }
    // An early exit only: the queue's enqueue enforces one pending send per draft under its lock.
    let pending = send_bundle
        .delivery_queue
        .list()
        .await?
        .into_iter()
        .find(|record| {
            record.source_draft_id.as_deref() == Some(draft.id.as_str())
                && record.status == DeliveryQueueStatus::Pending
        });
    if let Some(pending) = pending {
        return Err(ToolError::invalid_params(format!(
            "This draft already has a pending scheduled send (id {}, sendAt {}). Scheduling it again would deliver it twice. Cancel the existing one with cancel_send first if you want a different sendAt.",
            with_account_prefix(ctx.response_slug(&send_bundle), &pending.id),
            pending.send_at
        )));
    }
    let send_at = require_string(args, "sendAt")?;
    let Some(when) = pmb_core::dates::parse_when(&send_at, None) else {
        return Err(ToolError::invalid_params(format!(
            "sendAt is not a valid ISO 8601 timestamp: {send_at}"
        )));
    };
    if when.timestamp_millis() <= pmb_core::js::now_millis() {
        return Err(ToolError::invalid_params(
            "sendAt must be in the future. Use send_draft to send immediately.",
        ));
    }
    check_draft_recipients(ctx, &send_bundle, &draft)?;
    ctx.delegation
        .claim(
            ctx,
            call,
            &call.name,
            &send_bundle,
            &draft_recipients(&draft),
            None,
        )
        .await?;
    let queued = with_audit(&ctx.primary().audit, &call.name, args, async {
        Ok(send_bundle
            .delivery_queue
            .enqueue(
                draft_payload(&draft),
                &pmb_core::js::iso_string(when),
                DeliveryQueueKind::ScheduledSend,
                Some(&draft.id),
                // The draft stays in its own account's store even when `from` routes the send elsewhere.
                Some(&store_bundle.account.slug),
            )
            .await?)
    })
    .await?;
    Ok(text_result(&json!({
        "queued": true,
        "id": with_account_prefix(ctx.response_slug(&send_bundle), &queued.id),
        "draftId": with_account_prefix(ctx.response_slug(&store_bundle), &draft.id),
        "sendAt": queued.send_at,
        "note": "The draft's content was snapshotted now and queued. This server must stay running for the send to fire at sendAt — if restarted first, it fires on next startup instead. The draft record itself is not automatically marked sent; use cancel_send with this id to abort before it fires.",
    })))
}
