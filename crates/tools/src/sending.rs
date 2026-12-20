//! `tools/sending.ts`: sending mail: new messages, replies, forwards, answering an invitation, unsubscribing, the test
//! mail, and cancelling or listing scheduled sends.
//!
//! Every send path runs the same gates in the reference's order: confirmDestructive (a dryRun counts as confirmed),
//! read-only / PROTONMAIL_ALLOW_SEND, recipient validation, RESTRICT_OUTBOUND_TO_SELF with the sending account as
//! "self", then the delegation claim right before the mail is sent or queued (undo-send window).

use pmb_core::args::{
    optional_address_list, optional_attachment_list, optional_string, require_address_list,
    require_string,
};
use pmb_core::helpers::{
    ensure_valid_emails, is_valid_email, normalize_boolean, normalize_limit, parse_emails,
    render_markdown, with_account_prefix,
};
use pmb_core::ical_reply::{
    InviteReplyOptions, InviteResponse, ParsedInvite, build_invite_reply, find_my_attendee,
    parse_invite,
};
use pmb_core::runtime_policy::{
    ensure_destructive_confirmed, ensure_mailbox_write_allowed, ensure_outbound_recipients_allowed,
    ensure_send_allowed,
};
use pmb_core::types::{EmailAttachmentInput, EmailDetail, IcalEvent, Priority, SendEmailInput};
use pmb_mail::simple_imap::{ForwardAttachment, SimpleImapService};
use pmb_mail::smtp::{SendResult, apply_signature, new_message_id, send_outcome_is_unknown};
use serde_json::{Map, Value, json};

use crate::actions::verify_sent_copy;
use crate::audit::with_audit;
use crate::compose::{
    build_forward_html, build_forward_text, build_plain_forward_html, build_plain_reply_html,
    build_reply_html, build_reply_text, extract_unsubscribe_info, get_reply_recipients,
    prefixed_subject, reply_references, unique_addresses,
};
use crate::context::{Args, Bundle, ToolContext};
use crate::dispatch::Call;
use crate::drafts_support::{dry_run_send_result, redact_queue_record_attachments};
use crate::error::{ToolError, ToolResult};
use crate::merge::sort_by_date_desc;
use crate::resources::email_source;
use crate::results::{create_text_result, text_result};

/// Calendar providers that route replies through their own gateway: the organizer of an iCloud invitation is an
/// address at Apple's iMIP relay while the message comes from noreply@email.apple.com, so no mismatch warning.
const CALENDAR_RELAY_DOMAINS: [&str; 1] = ["imip.me.com"];

pub async fn handle(ctx: &ToolContext, call: &Call) -> Option<ToolResult> {
    let result = match call.name.as_str() {
        "send_email" => Box::pin(send_email(ctx, call)).await,
        "cancel_send" => Box::pin(cancel_send(ctx, call)).await,
        "list_scheduled_sends" => Box::pin(list_scheduled_sends(ctx, call)).await,
        "unsubscribe_sender" => Box::pin(unsubscribe_sender(ctx, call)).await,
        "send_test_email" => Box::pin(send_test_email(ctx, call)).await,
        "reply_to_email" => Box::pin(reply(ctx, call, false)).await,
        "reply_all_email" => Box::pin(reply(ctx, call, true)).await,
        "respond_to_invite" => Box::pin(respond_to_invite(ctx, call)).await,
        "forward_email" => Box::pin(forward_email(ctx, call)).await,
        _ => return None,
    };
    Some(result)
}

pub(crate) fn flag(args: &Args, key: &str, default: bool) -> ToolResult<bool> {
    Ok(normalize_boolean(args.get(key), default)?)
}

/// JavaScript's `String(value)` for an argument: an array is its items joined with ",".
pub(crate) fn js_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "null".into(),
        Value::Array(items) => items
            .iter()
            .map(|item| {
                if item.is_null() {
                    String::new()
                } else {
                    js_text(item)
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".into(),
        other => other.to_string(),
    }
}

/// `String(args[key] ?? "?")`, for the text of a confirmation question.
pub(crate) fn shown(args: &Args, key: &str) -> String {
    match args.get(key) {
        None | Some(Value::Null) => "?".into(),
        Some(value) => js_text(value),
    }
}

/// confirmDestructive for a send tool: `confirmed`, or a dryRun (a preview sends nothing).
pub(crate) fn ensure_send_confirmed(
    ctx: &ToolContext,
    args: &Args,
    description: &str,
) -> ToolResult<()> {
    let confirmed = flag(args, "confirmed", false)? || flag(args, "dryRun", false)?;
    ensure_destructive_confirmed(&ctx.config.runtime, Some(confirmed), description)?;
    Ok(())
}

pub(crate) fn priority_of(value: Option<&str>) -> Option<Priority> {
    match value {
        Some("high") => Some(Priority::High),
        Some("low") => Some(Priority::Low),
        Some("normal") => Some(Priority::Normal),
        _ => None,
    }
}

fn require_valid(value: Option<&str>, message: &str) -> ToolResult<()> {
    match value {
        Some(address) if !is_valid_email(address) => Err(ToolError::invalid_params(message)),
        _ => Ok(()),
    }
}

pub(crate) fn require_valid_from(from: Option<&str>) -> ToolResult<()> {
    require_valid(from, "from must be a valid email address.")
}

pub(crate) fn require_valid_reply_to(reply_to: Option<&str>) -> ToolResult<()> {
    require_valid(reply_to, "replyTo must be a valid email address.")
}

/// `[sent-copy:verified]` when the sent message shows up in Sent quickly, else `[sent-copy:unverified]`; never a
/// failure (the mail already went out).
pub(crate) async fn sent_copy_token(imap: &SimpleImapService, message_id: &str) -> &'static str {
    if !message_id.is_empty() && verify_sent_copy(imap, message_id).await.found {
        "[sent-copy:verified]"
    } else {
        "[sent-copy:unverified]"
    }
}

/// How long a send tool may spend before SMTP (reading the original, building the message), not counting a person's
/// approval: past it, the send is given up before anything goes out, so a client that stops waiting at 60 s does not
/// miss a send that went through.
pub const PRE_SEND_BUDGET_MS: u64 = 35_000;

fn ensure_time_to_send(tool: &str) -> ToolResult<()> {
    match pmb_mail::simple_imap::call_work_elapsed() {
        Some(took) if took.as_millis() as u64 > PRE_SEND_BUDGET_MS => {
            let what = if tool.contains("reply") || tool.contains("forward") {
                "reading the original"
            } else {
                "preparing the message"
            };
            Err(ToolError::message(format!(
                "Nothing was sent: {what} took too long ({}s, over the {}s allowed before sending). Retry {tool}.",
                took.as_secs(),
                PRE_SEND_BUDGET_MS / 1000
            )))
        }
        _ => Ok(()),
    }
}

/// What a send tool answers with: the send's result, or, when its outcome stayed unknown, the answer saying so.
pub(crate) enum Sent {
    Delivered(SendResult),
    Unconfirmed(Value),
}

/// Sends with the audit. A send whose outcome is unknown (no reply in time, or the connection dropped after the
/// message was handed over) is looked for in Sent by its Message-ID, made here before SMTP for that: found is the
/// send's success, not found is reported as unconfirmed, never as a failure. Nothing is ever sent again (it could
/// arrive twice). A refusal before the message was handed over stays an error: nothing went out.
async fn audited_send(
    ctx: &ToolContext,
    call: &Call,
    bundle: &Bundle,
    payload: &SendEmailInput,
) -> ToolResult<Sent> {
    let mut payload = payload.clone();
    let message_id = payload
        .message_id
        .get_or_insert_with(new_message_id)
        .clone();
    let sent = with_audit(&ctx.primary().audit, &call.name, &call.args, async {
        ensure_time_to_send(&call.name)?;
        Ok(bundle.smtp.send_email(&payload).await?)
    })
    .await;
    match sent {
        Err(error) if error.as_mail().is_some_and(send_outcome_is_unknown) => {
            Ok(check_unknown_send(&bundle.imap, &payload, message_id, &error).await)
        }
        sent => sent.map(Sent::Delivered),
    }
}

/// The outcome of a send SMTP left unknown, from Sent (`verify_sent_copy`'s bounded poll).
pub(crate) async fn check_unknown_send(
    imap: &SimpleImapService,
    payload: &SendEmailInput,
    message_id: String,
    error: &impl std::fmt::Display,
) -> Sent {
    if verify_sent_copy(imap, &message_id).await.found {
        let accepted = payload
            .to
            .iter()
            .chain(payload.cc.iter().flatten())
            .chain(payload.bcc.iter().flatten())
            .cloned()
            .collect();
        return Sent::Delivered(SendResult {
            message_id,
            accepted,
            rejected: Vec::new(),
            response: format!("Found in Sent after the server did not answer ({error})"),
        });
    }
    Sent::Unconfirmed(text_result(&json!({
        "sent": "unconfirmed",
        "messageId": message_id,
        "message": format!(
            "Not confirmed: the server did not confirm the send ({error}) and the message is not in Sent yet. It may still arrive: check Sent for Message-ID {message_id} before sending again."
        ),
    })))
}

fn send_fields(result: &SendResult) -> [(&'static str, Value); 4] {
    [
        ("messageId", json!(result.message_id)),
        ("accepted", json!(result.accepted)),
        ("rejected", json!(result.rejected)),
        ("response", json!(result.response)),
    ]
}

fn object(entries: impl IntoIterator<Item = (&'static str, Value)>) -> Value {
    Value::Object(
        entries
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value))
            .collect(),
    )
}

/// The body a send tool was given: `markdownBody` renders to a separate HTML part (the Markdown is the plain text and
/// isHtml is ignored), else `body` (required unless `body_optional`).
struct GivenBody {
    body: Option<String>,
    is_html: bool,
    html_body: Option<String>,
}

fn given_body(args: &Args, body_optional: bool) -> ToolResult<GivenBody> {
    if let Some(markdown) = optional_string(args, "markdownBody") {
        let html = render_markdown(&markdown).html;
        return Ok(GivenBody {
            body: Some(markdown),
            is_html: false,
            html_body: Some(html),
        });
    }
    let body = if body_optional {
        optional_string(args, "body")
    } else {
        Some(require_string(args, "body")?)
    };
    Ok(GivenBody {
        body,
        is_html: flag(args, "isHtml", false)?,
        html_body: None,
    })
}

async fn send_email(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    let runtime = &ctx.config.runtime;
    ensure_send_confirmed(
        ctx,
        args,
        &format!(
            "Send email to {} — \"{}\"",
            shown(args, "to"),
            shown(args, "subject")
        ),
    )?;
    ensure_send_allowed(runtime)?;
    let to = parse_emails(Some(&require_address_list(args, "to")?));
    let cc = parse_emails(optional_address_list(args, "cc").as_deref());
    let bcc = parse_emails(optional_address_list(args, "bcc").as_deref());
    let subject = require_string(args, "subject")?;
    let given = given_body(args, false)?;
    let priority = optional_string(args, "priority");
    let reply_to = optional_string(args, "replyTo");
    let from_name = optional_string(args, "fromName");
    let from = optional_string(args, "from");
    let sanitize_html = flag(args, "sanitizeHtml", true)?;
    let attachments = optional_attachment_list(args.get("attachments"))?;

    ensure_valid_emails(&to, "to")?;
    ensure_valid_emails(&cc, "cc")?;
    ensure_valid_emails(&bcc, "bcc")?;
    require_valid_reply_to(reply_to.as_deref())?;
    require_valid_from(from.as_deref())?;
    let dry_run = flag(args, "dryRun", false)?;

    // A `from` matching a configured account routes through that account's own SMTP connection (Bridge's Split
    // Addresses: each address is its own login) and counts as "self"; any other `from` is a header override on the
    // primary's connection (a genuine alias reachable only that way).
    let send_bundle = from
        .as_deref()
        .and_then(|address| ctx.accounts.by_address(address))
        .cloned();
    let self_address = send_bundle
        .as_ref()
        .map_or(&ctx.config.smtp.username, |bundle| {
            &bundle.config.smtp.username
        });
    let recipients: Vec<String> = to.iter().chain(&cc).chain(&bcc).cloned().collect();
    ensure_outbound_recipients_allowed(runtime, self_address, &recipients)?;

    let payload = SendEmailInput {
        to: to.clone(),
        cc: Some(cc),
        bcc: Some(bcc),
        subject,
        body: given.body.unwrap_or_default(),
        is_html: Some(given.is_html),
        html_body: given.html_body,
        from_name,
        from,
        sanitize_html: Some(sanitize_html),
        priority: Some(priority_of(priority.as_deref()).unwrap_or(Priority::Normal)),
        reply_to,
        attachments,
        request_read_receipt: Some(flag(args, "requestReadReceipt", false)?),
        append_signature: Some(flag(args, "appendSignature", true)?),
        ..SendEmailInput::default()
    };
    if dry_run {
        return Ok(text_result(&dry_run_send_result(&payload)));
    }

    // PROTONMAIL_SEND_DELAY_SECONDS > 0 queues instead of sending (cancel_send until it fires); undoWindowSeconds
    // overrides it for this one send, 0 included.
    let undo_window_seconds = ctx.resolve_undo_window_seconds(args)?;
    let effective = send_bundle.unwrap_or_else(|| ctx.primary().clone());
    ctx.delegation
        .claim(ctx, call, &call.name, &effective, &recipients, None)
        .await?;
    if undo_window_seconds > 0 {
        // The queue of the sending account, so it fires through that account's SMTP; its id carries that slug.
        return ctx
            .queue_undo_send(
                &effective,
                payload,
                undo_window_seconds,
                &call.name,
                args,
                Map::new(),
            )
            .await;
    }

    let result = match audited_send(ctx, call, &effective, &payload).await? {
        Sent::Delivered(result) => result,
        Sent::Unconfirmed(answer) => return Ok(answer),
    };
    let sent_copy = sent_copy_token(&effective.imap, &result.message_id).await;
    Ok(text_result(&object(
        send_fields(&result)
            .into_iter()
            .chain([("sentCopy", json!(sent_copy))]),
    )))
}

async fn cancel_send(ctx: &ToolContext, call: &Call) -> ToolResult {
    ensure_mailbox_write_allowed(&ctx.config.runtime)?;
    // A queue id carries the slug of the account whose queue holds it.
    let (bundle, rest) = ctx.resolve_account_for_queue_id(&require_string(&call.args, "id")?)?;
    let result = with_audit(&ctx.primary().audit, &call.name, &call.args, async {
        Ok(bundle.delivery_queue.cancel(&rest).await?)
    })
    .await?;
    let mut value = serde_json::to_value(&result).unwrap_or(Value::Null);
    value["id"] = json!(with_account_prefix(ctx.response_slug(&bundle), &result.id));
    Ok(text_result(&value))
}

async fn list_scheduled_sends(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    let status_filter = optional_string(args, "status");
    let bundles = ctx.selected_bundles(args)?;
    let per_account = with_audit(&ctx.primary().audit, &call.name, args, async {
        let lists = futures::future::try_join_all(
            bundles
                .iter()
                .map(|bundle| async move { bundle.delivery_queue.list().await }),
        )
        .await?;
        Ok(lists)
    })
    .await?;
    let mut tagged: Vec<Value> = Vec::new();
    for (bundle, items) in bundles.iter().zip(per_account) {
        for item in items {
            let mut value = serde_json::to_value(&item).unwrap_or(Value::Null);
            value["id"] = json!(with_account_prefix(ctx.response_slug(bundle), &item.id));
            tagged.push(value);
        }
    }
    let mut matching: Vec<Value> = tagged
        .into_iter()
        .filter(|item| {
            status_filter
                .as_deref()
                .is_none_or(|status| item["status"].as_str() == Some(status))
        })
        .collect();
    // Reversed first: the sort is stable, so records sharing a createdAt millisecond come out latest-inserted first.
    matching.reverse();
    sort_by_date_desc(&mut matching, |item| item["createdAt"].as_str());
    let offset = normalize_limit(args.get("offset"), 0, 0, 100_000)? as usize;
    let limit = normalize_limit(args.get("limit"), 50, 1, 10_000)? as usize;
    let total = matching.len();
    let page: Vec<Value> = matching
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(redact_queue_record_attachments)
        .collect();
    Ok(text_result(&json!({
        "total": total,
        "offset": offset,
        "returned": page.len(),
        "hasMore": offset + page.len() < total,
        "items": page,
    })))
}

async fn unsubscribe_sender(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    let runtime = &ctx.config.runtime;
    let (bundle, email_id) = ctx.resolve_account_for_email_id(&require_string(args, "emailId")?)?;
    let detail = bundle.imap.get_email_by_id(&email_id).await?;
    let info = extract_unsubscribe_info(&detail);
    let Some(mailto) = info.mailto.clone() else {
        if let Some(url) = &info.url {
            return Err(ToolError::invalid_params(format!(
                "This message's List-Unsubscribe header only has an https link, not a mailto address — this server never auto-fetches unsubscribe URLs. Open it yourself: {url}"
            )));
        }
        return Err(ToolError::invalid_params(
            "This message has no List-Unsubscribe header — nothing to unsubscribe from.",
        ));
    };
    ensure_destructive_confirmed(
        runtime,
        Some(flag(args, "confirmed", false)?),
        &format!(
            "Send unsubscribe email to {mailto} for message \"{}\"",
            detail.summary.subject
        ),
    )?;
    ensure_send_allowed(runtime)?;
    // The address comes from an untrusted inbound header: same outbound restriction as every other send.
    ensure_outbound_recipients_allowed(
        runtime,
        &ctx.config.smtp.username,
        std::slice::from_ref(&mailto),
    )?;
    let payload = SendEmailInput {
        to: vec![mailto.clone()],
        subject: info
            .mailto_subject
            .clone()
            .unwrap_or_else(|| "unsubscribe".into()),
        body: info
            .mailto_body
            .clone()
            .unwrap_or_else(|| "unsubscribe".into()),
        is_html: Some(false),
        ..SendEmailInput::default()
    };
    let result = match audited_send(ctx, call, &bundle, &payload).await? {
        Sent::Delivered(result) => result,
        Sent::Unconfirmed(answer) => return Ok(answer),
    };
    Ok(text_result(&json!({
        "emailId": ctx.prefixed_id_for(&bundle, &detail.summary.id),
        "unsubscribedVia": mailto,
        "messageId": result.message_id,
        "accepted": result.accepted,
        "rejected": result.rejected,
    })))
}

async fn send_test_email(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    let runtime = &ctx.config.runtime;
    let to = require_string(args, "to")?;
    if !is_valid_email(&to) {
        return Err(ToolError::invalid_params(
            "to must be a valid email address.",
        ));
    }
    let from = optional_string(args, "from");
    require_valid_from(from.as_deref())?;
    ensure_destructive_confirmed(
        runtime,
        Some(flag(args, "confirmed", false)?),
        &format!("Send test email to {to}"),
    )?;
    ensure_send_allowed(runtime)?;
    ensure_outbound_recipients_allowed(
        runtime,
        &ctx.config.smtp.username,
        std::slice::from_ref(&to),
    )?;
    // Same account-routing-or-header-override fallback as send_email.
    let send_bundle = from
        .as_deref()
        .and_then(|address| ctx.accounts.by_address(address))
        .cloned();
    let smtp = send_bundle
        .as_ref()
        .map_or(&ctx.primary().smtp, |bundle| &bundle.smtp);
    let header_from = if send_bundle.is_some() {
        None
    } else {
        from.as_deref()
    };
    let custom = optional_string(args, "customMessage");
    let result = with_audit(&ctx.primary().audit, &call.name, args, async {
        Ok(smtp
            .send_test_email(&to, custom.as_deref(), header_from)
            .await?)
    })
    .await?;
    Ok(text_result(&object(send_fields(&result))))
}

/// The user's own text with the signature (before the quoted original, not after it), then the quote: an HTML body
/// gets the HTML quote (the original is untrusted text and must be escaped), and a Markdown reply's separate HTML part
/// gets the same original merged in.
fn quoted_reply(
    detail: &EmailDetail,
    given: &GivenBody,
    append_signature: bool,
    include_quote: bool,
) -> (String, Option<String>) {
    let signed = apply_signature(
        given.body.as_deref().unwrap_or(""),
        given.html_body.as_deref(),
        Some(append_signature),
        given.is_html,
    );
    if !include_quote {
        return (signed.body, signed.html_body);
    }
    let body = if given.is_html {
        build_reply_html(detail, &signed.body)
    } else {
        build_reply_text(detail, &signed.body)
    };
    let html = match signed.html_body {
        Some(html) => Some(build_reply_html(detail, &html)),
        None if !given.is_html => Some(build_plain_reply_html(detail, &signed.body)),
        None => None,
    };
    (body, html)
}

/// reply_to_email and reply_all_email: read through the message's own account, and send through it unless `from`
/// names another configured account.
async fn reply(ctx: &ToolContext, call: &Call, all: bool) -> ToolResult {
    let args = &call.args;
    let runtime = &ctx.config.runtime;
    let description = if all {
        format!("Reply-all to email {}", shown(args, "emailId"))
    } else {
        format!("Reply to email {}", shown(args, "emailId"))
    };
    ensure_send_confirmed(ctx, args, &description)?;
    ensure_send_allowed(runtime)?;
    let (read_bundle, email_id) =
        ctx.resolve_account_for_email_id(&require_string(args, "emailId")?)?;
    let tool = if all {
        "reply_all_email"
    } else {
        "reply_to_email"
    };
    let detail = read_original(&read_bundle.imap, &email_id, tool).await?;
    let given = given_body(args, false)?;
    let reply_all = all || flag(args, "replyAll", false)?;
    let from_name = optional_string(args, "fromName");
    let from = optional_string(args, "from");
    require_valid_from(from.as_deref())?;
    let send_bundle = from
        .as_deref()
        .and_then(|address| ctx.accounts.by_address(address))
        .cloned()
        .unwrap_or_else(|| read_bundle.clone());
    let sanitize_html = flag(args, "sanitizeHtml", true)?;
    let attachments = optional_attachment_list(args.get("attachments"))?;
    let extra_cc = parse_emails(optional_address_list(args, "cc").as_deref());
    let extra_bcc = parse_emails(optional_address_list(args, "bcc").as_deref());
    let (reply_to, reply_cc) = get_reply_recipients(
        &detail,
        &read_bundle.config.smtp.username,
        reply_all,
        &ctx.all_account_addresses(),
    );
    let cc = unique_addresses(&[reply_cc, extra_cc].concat());
    let to = unique_addresses(&reply_to);
    ensure_valid_emails(&to, "to")?;
    ensure_valid_emails(&cc, "cc")?;
    ensure_valid_emails(&extra_bcc, "bcc")?;
    if to.is_empty() {
        return Err(ToolError::invalid_params(if all {
            "Unable to infer reply recipients."
        } else {
            "Unable to infer reply recipient."
        }));
    }
    let dry_run = flag(args, "dryRun", false)?;
    let recipients: Vec<String> = to.iter().chain(&cc).chain(&extra_bcc).cloned().collect();
    let (include_quote, append_signature) = if all {
        // reply_all_email checks the outbound restriction before reading these, as the reference does.
        ensure_outbound_recipients_allowed(
            runtime,
            &send_bundle.config.smtp.username,
            &recipients,
        )?;
        (
            flag(args, "includeQuote", true)?,
            flag(args, "appendSignature", true)?,
        )
    } else {
        let flags = (
            flag(args, "includeQuote", true)?,
            flag(args, "appendSignature", true)?,
        );
        ensure_outbound_recipients_allowed(
            runtime,
            &send_bundle.config.smtp.username,
            &recipients,
        )?;
        flags
    };
    let (body, html_body) = quoted_reply(&detail, &given, append_signature, include_quote);
    let payload = SendEmailInput {
        to: to.clone(),
        cc: Some(cc.clone()),
        bcc: Some(extra_bcc),
        subject: prefixed_subject(&detail.summary.subject, "Re:"),
        body,
        is_html: Some(given.is_html),
        html_body,
        from_name,
        from,
        sanitize_html: Some(sanitize_html),
        in_reply_to: detail.summary.message_id.clone(),
        references: reply_references(&detail),
        attachments,
        // Already applied, before the quote.
        append_signature: Some(false),
        ..SendEmailInput::default()
    };
    let replied_to = ctx.prefixed_id_for(&read_bundle, &detail.summary.id);
    let source = email_source(&replied_to, &detail.summary.subject);
    if dry_run {
        let preview = dry_run_send_result(&payload);
        // reply_all_email's preview carries no citation.
        let sources = if all { Vec::new() } else { vec![source] };
        return Ok(create_text_result(&preview, false, &sources));
    }
    let undo_window = ctx.resolve_undo_window_seconds(args)?;
    ctx.delegation
        .claim(
            ctx,
            call,
            &call.name,
            &send_bundle,
            &recipients,
            Some(&read_bundle),
        )
        .await?;
    if undo_window > 0 {
        let extra = [
            ("repliedTo", json!(replied_to)),
            ("to", json!(to)),
            ("cc", json!(cc)),
        ];
        return ctx
            .queue_undo_send(
                &send_bundle,
                payload,
                undo_window,
                &call.name,
                args,
                extra.into_iter().map(|(k, v)| (k.to_owned(), v)).collect(),
            )
            .await;
    }
    let result = match audited_send(ctx, call, &send_bundle, &payload).await? {
        Sent::Delivered(result) => result,
        Sent::Unconfirmed(answer) => return Ok(answer),
    };
    let sent_copy = sent_copy_token(&send_bundle.imap, &result.message_id).await;
    let value = object(
        [
            ("repliedTo", json!(replied_to)),
            ("to", json!(to)),
            ("cc", json!(cc)),
        ]
        .into_iter()
        .chain(send_fields(&result))
        .chain([("sentCopy", json!(sent_copy))]),
    );
    Ok(create_text_result(&value, false, &[source]))
}

fn is_invite_attachment(attachment: &pmb_core::types::EmailAttachmentSummary) -> bool {
    attachment.is_calendar_invite == Some(true)
        || attachment.kind == Some(pmb_core::types::AttachmentKind::Calendar)
        || attachment
            .content_type
            .as_deref()
            .is_some_and(|t| t.to_lowercase().contains("text/calendar"))
        || attachment
            .filename
            .as_deref()
            .is_some_and(|f| f.to_lowercase().ends_with(".ics"))
}

fn domain_of(address: &str) -> String {
    address.rsplit('@').next().unwrap_or("").to_lowercase()
}

async fn respond_to_invite(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    let runtime = &ctx.config.runtime;
    ensure_send_confirmed(
        ctx,
        args,
        &format!("Answer calendar invitation {}", shown(args, "emailId")),
    )?;
    ensure_send_allowed(runtime)?;
    let (bundle, email_id) = ctx.resolve_account_for_email_id(&require_string(args, "emailId")?)?;
    let response = match require_string(args, "response")?.as_str() {
        "accept" => InviteResponse::Accept,
        "decline" => InviteResponse::Decline,
        "tentative" => InviteResponse::Tentative,
        _ => {
            return Err(ToolError::invalid_params(
                "response must be accept, decline or tentative.",
            ));
        }
    };
    let response_text = require_string(args, "response")?;
    let comment = optional_string(args, "comment");
    if comment
        .as_deref()
        .is_some_and(|c| pmb_core::js::utf16_len(c) > 1000)
    {
        return Err(ToolError::invalid_params(
            "comment must be at most 1000 characters.",
        ));
    }
    let detail = bundle.imap.get_email_by_id(&email_id).await?;
    let candidates: Vec<String> = detail
        .summary
        .attachments
        .iter()
        .filter(|attachment| is_invite_attachment(attachment))
        .filter_map(|attachment| attachment.id.clone().filter(|id| !id.is_empty()))
        .collect();
    if candidates.is_empty() {
        return Err(ToolError::invalid_params(
            "This message has no calendar invitation attachment.",
        ));
    }
    let mut invite: Option<ParsedInvite> = None;
    let mut problem: Option<String> = None;
    for candidate in &candidates {
        let content = bundle
            .imap
            .get_attachment_content(&email_id, candidate, true, false)
            .await?;
        let bytes = base64::Engine::decode(
            &base64::engine::general_purpose::STANDARD,
            content.base64.as_deref().unwrap_or(""),
        )
        .unwrap_or_default();
        match parse_invite(&String::from_utf8_lossy(&bytes)) {
            Ok(parsed) => {
                invite = Some(parsed);
                break;
            }
            Err(error) => {
                problem.get_or_insert(error.0);
            }
        }
    }
    let Some(invite) = invite else {
        return Err(ToolError::invalid_params(problem.unwrap_or_else(|| {
            "No invitation could be read from this message.".into()
        })));
    };
    // Answer as the account that holds the message, never another one (a hostile invitation could otherwise make a
    // different mailbox answer). Only an attendee address that is exactly that account names the attendee.
    let answering_as = bundle.config.smtp.username.clone();
    let my_attendee = find_my_attendee(&invite, |address| {
        address.to_lowercase() == answering_as.to_lowercase()
    });
    let reply = build_invite_reply(
        &invite,
        &InviteReplyOptions {
            attendee_address: &answering_as,
            attendee_name: my_attendee.and_then(|a| a.name.as_deref()),
            response,
            comment: comment.as_deref(),
            now: None,
        },
    );
    let invite_to = vec![reply.to.clone()];
    ensure_valid_emails(&invite_to, "to")?;
    ensure_outbound_recipients_allowed(runtime, &answering_as, &invite_to)?;
    let sender_domains: Vec<String> = detail
        .summary
        .from
        .iter()
        .map(|entry| domain_of(entry.address.as_deref().unwrap_or("")))
        .collect();
    let organizer_domain = domain_of(&invite.organizer.address);
    let organizer_mismatch = !sender_domains.contains(&organizer_domain)
        && !CALENDAR_RELAY_DOMAINS.contains(&organizer_domain.as_str());
    let mut summary = Map::new();
    summary.insert(
        "event".into(),
        json!(
            invite
                .summary
                .clone()
                .unwrap_or_else(|| "(no title)".into())
        ),
    );
    if organizer_mismatch {
        summary.insert("warning".into(), json!(format!("The organizer ({}) is not the sender of this message; the answer goes to the organizer, so check that you trust them.", invite.organizer.address)));
    }
    summary.insert("organizer".into(), json!(invite.organizer.address));
    summary.insert("answeringAs".into(), json!(answering_as));
    summary.insert("response".into(), json!(response_text));
    if let Some(partstat) = my_attendee.and_then(|a| a.partstat.clone()) {
        summary.insert("previousStatus".into(), json!(partstat));
    }
    if invite.has_recurrence {
        summary.insert(
            "note".into(),
            json!("This invitation repeats; the answer applies to the whole series."),
        );
    }
    let payload = SendEmailInput {
        to: invite_to.clone(),
        subject: reply.subject.clone(),
        body: reply.body.clone(),
        in_reply_to: detail.summary.message_id.clone(),
        references: reply_references(&detail),
        ical_event: Some(IcalEvent {
            method: "REPLY".into(),
            content: reply.ics.clone(),
        }),
        append_signature: Some(false),
        ..SendEmailInput::default()
    };
    if flag(args, "dryRun", false)? {
        let mut preview = summary;
        if let Value::Object(dry) = dry_run_send_result(&payload) {
            preview.extend(dry);
        }
        return Ok(text_result(&Value::Object(preview)));
    }
    let undo_window = ctx.resolve_undo_window_seconds(args)?;
    if undo_window > 0 {
        let mut extra = Map::new();
        extra.insert("to".into(), json!(invite_to));
        extra.extend(summary);
        return ctx
            .queue_undo_send(&bundle, payload, undo_window, &call.name, args, extra)
            .await;
    }
    let result = match audited_send(ctx, call, &bundle, &payload).await? {
        Sent::Delivered(result) => result,
        Sent::Unconfirmed(answer) => return Ok(answer),
    };
    let mut value = summary;
    value.insert("to".into(), json!(invite_to));
    value.insert("subject".into(), json!(reply.subject));
    value.insert("messageId".into(), json!(result.message_id));
    value.insert("accepted".into(), json!(result.accepted));
    value.insert("rejected".into(), json!(result.rejected));
    value.insert("response_".into(), json!(result.response));
    let source = email_source(
        &ctx.prefixed_id_for(&bundle, &detail.summary.id),
        &detail.summary.subject,
    );
    Ok(create_text_result(&Value::Object(value), false, &[source]))
}

/// The original a reply or forward (sent or drafted) is built from, read before anything is sent or saved. A failure
/// says so, and that a new email instead loses what the tool carries over: an agent falls back to send_email otherwise.
pub(crate) async fn read_original(
    imap: &SimpleImapService,
    email_id: &str,
    tool: &str,
) -> ToolResult<EmailDetail> {
    imap.get_email_by_id(email_id)
        .await
        .map_err(|error| original_read_error(error, tool))
}

/// `read_original`, with the content of the original's attachments from that same read when `with_attachments`: a
/// forward reads the message once, not once more per attachment.
pub(crate) async fn read_original_for_forward(
    imap: &SimpleImapService,
    email_id: &str,
    tool: &str,
    with_attachments: bool,
) -> ToolResult<(EmailDetail, Vec<(String, ForwardAttachment)>)> {
    if !with_attachments {
        return Ok((read_original(imap, email_id, tool).await?, Vec::new()));
    }
    imap.get_email_with_attachments(email_id)
        .await
        .map_err(|error| original_read_error(error, tool))
}

fn original_read_error(mut error: pmb_mail::MailError, tool: &str) -> ToolError {
    // A bad id is the caller's to fix, and its error already says how.
    if !error.is_invalid_argument() {
        let (done, instead) = if tool.contains("draft") {
            ("No draft was saved", "drafting")
        } else {
            ("Nothing was sent", "sending")
        };
        let lost = if tool.contains("forward") {
            "drop the original message and its attachments"
        } else {
            "leave the thread and drop the quoted original"
        };
        error.message = format!(
            "{}. {done}. Retry {tool}; {instead} a new email instead would {lost}.",
            error.message.trim_end_matches('.')
        );
    }
    error.into()
}

/// The original message's own attachments, for a forward: all of them, or the MIME parts listed in `parts`, in the
/// message's order, from the content `read_original_for_forward` returned.
pub(crate) fn original_attachments(
    detail: &EmailDetail,
    mut fetched: Vec<(String, ForwardAttachment)>,
    parts: Option<&[String]>,
) -> Vec<EmailAttachmentInput> {
    detail
        .summary
        .attachments
        .iter()
        .filter(|attachment| {
            parts.is_none_or(|parts| {
                attachment
                    .part
                    .as_ref()
                    .is_some_and(|part| parts.contains(part))
            })
        })
        .filter_map(|attachment| {
            let id = attachment.id.as_deref().filter(|id| !id.is_empty())?;
            let at = fetched
                .iter()
                .position(|(fetched_id, _)| fetched_id == id)?;
            let (_, attachment) = fetched.swap_remove(at);
            Some(EmailAttachmentInput {
                filename: attachment.filename,
                content: attachment.content,
                content_type: attachment.content_type,
                cid: attachment.cid,
                content_disposition: attachment.content_disposition,
            })
        })
        .collect()
}

async fn forward_email(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    let runtime = &ctx.config.runtime;
    ensure_send_confirmed(
        ctx,
        args,
        &format!(
            "Forward email {} to {}",
            shown(args, "emailId"),
            shown(args, "to")
        ),
    )?;
    ensure_send_allowed(runtime)?;
    let (read_bundle, email_id) =
        ctx.resolve_account_for_email_id(&require_string(args, "emailId")?)?;
    let include_attachments = flag(args, "includeAttachments", true)?;
    let (detail, fetched) = read_original_for_forward(
        &read_bundle.imap,
        &email_id,
        "forward_email",
        include_attachments,
    )
    .await?;
    let to = parse_emails(Some(&require_address_list(args, "to")?));
    let cc = parse_emails(optional_address_list(args, "cc").as_deref());
    let bcc = parse_emails(optional_address_list(args, "bcc").as_deref());
    let given = given_body(args, true)?;
    let from_name = optional_string(args, "fromName");
    let from = optional_string(args, "from");
    require_valid_from(from.as_deref())?;
    let send_bundle = from
        .as_deref()
        .and_then(|address| ctx.accounts.by_address(address))
        .cloned()
        .unwrap_or_else(|| read_bundle.clone());
    let sanitize_html = flag(args, "sanitizeHtml", true)?;
    // `attachments` are new files to add; the original's own attachments come from includeAttachments/attachmentParts.
    let added = optional_attachment_list(args.get("attachments"))?.unwrap_or_default();
    let attachment_parts: Option<Vec<String>> = match args.get("attachmentParts") {
        Some(Value::Array(parts)) => Some(parts.iter().map(js_text).collect()),
        _ => None,
    };
    ensure_valid_emails(&to, "to")?;
    ensure_valid_emails(&cc, "cc")?;
    ensure_valid_emails(&bcc, "bcc")?;
    let dry_run = flag(args, "dryRun", false)?;
    let recipients: Vec<String> = to.iter().chain(&cc).chain(&bcc).cloned().collect();
    ensure_outbound_recipients_allowed(runtime, &send_bundle.config.smtp.username, &recipients)?;
    let mut attachments = original_attachments(&detail, fetched, attachment_parts.as_deref());
    attachments.extend(added);
    // The signature goes after the user's own note, before the forwarded block.
    let signed = apply_signature(
        given.body.as_deref().unwrap_or(""),
        given.html_body.as_deref(),
        Some(flag(args, "appendSignature", true)?),
        given.is_html,
    );
    let html_body = match signed.html_body.as_deref() {
        Some(html) => Some(build_forward_html(&detail, Some(html))),
        None if !given.is_html => Some(build_plain_forward_html(&detail, Some(&signed.body))),
        None => None,
    };
    let body = if given.is_html {
        build_forward_html(&detail, Some(&signed.body))
    } else {
        build_forward_text(&detail, Some(&signed.body))
    };
    let payload = SendEmailInput {
        to: to.clone(),
        cc: Some(cc.clone()),
        bcc: Some(bcc),
        subject: prefixed_subject(&detail.summary.subject, "Fwd:"),
        body,
        is_html: Some(given.is_html),
        html_body,
        from_name,
        from,
        sanitize_html: Some(sanitize_html),
        attachments: Some(attachments),
        append_signature: Some(false),
        ..SendEmailInput::default()
    };
    if dry_run {
        return Ok(text_result(&dry_run_send_result(&payload)));
    }
    let forwarded = ctx.prefixed_id_for(&read_bundle, &detail.summary.id);
    let undo_window = ctx.resolve_undo_window_seconds(args)?;
    ctx.delegation
        .claim(
            ctx,
            call,
            &call.name,
            &send_bundle,
            &recipients,
            Some(&read_bundle),
        )
        .await?;
    if undo_window > 0 {
        let extra = [
            ("forwardedMessage", json!(forwarded)),
            ("to", json!(to)),
            ("cc", json!(cc)),
        ];
        return ctx
            .queue_undo_send(
                &send_bundle,
                payload,
                undo_window,
                &call.name,
                args,
                extra.into_iter().map(|(k, v)| (k.to_owned(), v)).collect(),
            )
            .await;
    }
    let result = match audited_send(ctx, call, &send_bundle, &payload).await? {
        Sent::Delivered(result) => result,
        Sent::Unconfirmed(answer) => return Ok(answer),
    };
    let sent_copy = sent_copy_token(&send_bundle.imap, &result.message_id).await;
    let value = object(
        [
            ("forwardedMessage", json!(forwarded)),
            ("to", json!(to)),
            ("cc", json!(cc)),
        ]
        .into_iter()
        .chain(send_fields(&result))
        .chain([("sentCopy", json!(sent_copy))]),
    );
    let source = email_source(&forwarded, &detail.summary.subject);
    Ok(create_text_result(&value, false, &[source]))
}
