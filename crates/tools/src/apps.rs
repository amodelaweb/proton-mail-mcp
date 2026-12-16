//! The mail app (MCP Apps extension `io.modelcontextprotocol/ui`, docs/mcp-apps.md): `show_email` and `show_mailbox`
//! render in the client's sandboxed frame from `ui://proton-mail-mcp/mail.html`, and the app calls `get_email_view`
//! (visible to the app only) for a message's sanitized document, and `prepare_chat_message` (app only) for the text
//! of what its buttons and comments post to the chat. Every action the app offers is an ordinary
//! `tools/call` of an existing tool, so modes, approvals, taint gates and the audit log apply unchanged. Definitions
//! in tools_ext/apps.json.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use base64::Engine;
use futures::FutureExt;
use futures::future::join_all;
use pmb_core::args::{optional_string, require_string};
use pmb_core::helpers::{normalize_boolean, normalize_limit, optional_integer};
use pmb_core::mail_security::SecurityLevel;
use pmb_core::mail_view::{excerpt, excerpt_checksum, render_view, view_text};
use pmb_core::types::{EmailAddress, EmailAttachmentSummary, HtmlBody};
use pmb_services::mail_watch::MailWatchService;
use serde_json::{Map, Value, json};

use crate::context::{Args, ToolContext};
use crate::dispatch::{Call, assess_detail};
use crate::error::{ToolError, ToolResult};
use crate::resources::email_source;
use crate::results::create_text_result;

/// The extension's identifier in `capabilities.extensions`.
pub const UI_EXTENSION: &str = "io.modelcontextprotocol/ui";
/// The MIME type of an MCP App's HTML resource.
pub const APP_MIME_TYPE: &str = "text/html;profile=mcp-app";
/// The one app: a mailbox list and a message viewer.
pub const APP_URI: &str = "ui://proton-mail-mcp/mail.html";
/// `structuredContent.view` of a result the app renders: untrusted-text marking (ADR-020) leaves such a view model
/// unmarked, since it goes to the app and not to the model (which reads the marked text part).
pub use pmb_core::untrusted::{UI_VIEW_KEY as VIEW_KEY, UI_VIEW_VALUE as VIEW_VALUE};
/// Tools only the app may call; a client without the extension does not list them.
pub const APP_ONLY_TOOLS: &[&str] = &["get_email_view", "prepare_chat_message"];
const APP_HTML: &str = include_str!("apps/mail.html");

// Remote images fetched for one message when the reader asks: count, size of one, and time for all.
const MAX_REMOTE_IMAGES: usize = 40;
const MAX_REMOTE_IMAGE_BYTES: usize = 2 * 1024 * 1024;
const REMOTE_IMAGES_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_REDIRECTS: usize = 3;
// What the model reads of a shown message; the app shows the whole body from get_email_view.
const SHOWN_BODY_CHARS: u64 = 20_000;
const MAX_SHOWN_BODY_CHARS: u64 = 50_000;
/// Largest show_* result, before untrusted-text marking adds its boundaries: Claude does not hydrate the view of a
/// result over about 150,000 characters (it hands the result to its code sandbox as a file instead).
pub const MAX_SHOWN_RESULT_CHARS: usize = 100_000;
const MAX_PREVIEW_CHARS: usize = 300;

fn result_chars(result: &Value) -> usize {
    serde_json::to_string(result).map_or(0, |text| text.chars().count())
}

pub async fn handle(ctx: &ToolContext, call: &Call) -> Option<ToolResult> {
    match call.name.as_str() {
        "show_email" => Some(show_email(ctx, &call.args).boxed().await),
        "show_mailbox" => Some(show_mailbox(ctx, &call.args).boxed().await),
        "get_email_view" => Some(get_email_view(ctx, &call.args).boxed().await),
        "prepare_chat_message" => Some(prepare_chat_message(&call.args)),
        "get_email_excerpt" => Some(get_email_excerpt(ctx, &call.args).boxed().await),
        _ => None,
    }
}

/// `resources/read` of the app: its HTML (embedded in the binary; nothing is fetched at run time) under the default
/// CSP of the extension, which allows no network origin at all.
pub fn read_app_resource(uri: &str) -> Option<Value> {
    (uri == APP_URI).then(|| {
        json!({ "contents": [{
            "uri": APP_URI,
            "mimeType": APP_MIME_TYPE,
            "text": APP_HTML,
            // No origin at all: images arrive as data: URLs from the server, remote ones only through get_email_view.
            "_meta": { "ui": { "prefersBorder": true, "csp": { "connectDomains": [], "resourceDomains": [] } } },
        }] })
    })
}

/// What the session may do from the app; the server's own gates decide again on every call.
fn policy(ctx: &ToolContext) -> Value {
    let runtime = &ctx.config.runtime;
    let reason = runtime
        .read_only
        .then_some("This session is read-only: the server refuses mailbox changes and sending.");
    json!({
        "canModify": !runtime.read_only,
        "canSend": runtime.allow_send && !runtime.read_only,
        "allowedActions": runtime.allowed_actions.iter().map(|action| action.as_str()).collect::<Vec<_>>(),
        "reason": reason,
    })
}

/// get_email_by_id with the body the model reads capped; the app renders the message itself.
async fn show_email(ctx: &ToolContext, args: &Args) -> ToolResult {
    let mut read = Map::new();
    read.insert("emailId".into(), json!(require_string(args, "emailId")?));
    let mut cap = optional_integer(args.get("maxBodyLength"), 1, 500_000)?
        .map_or(SHOWN_BODY_CHARS, |n| n as u64)
        .min(MAX_SHOWN_BODY_CHARS);
    loop {
        read.insert("maxBodyLength".into(), json!(cap));
        let result = crate::reading::handle(ctx, &Call::new("get_email_by_id", read.clone()))
            .await
            .unwrap_or_else(|| Err(ToolError::message("get_email_by_id is not routed")))?;
        // Headers and the security block are small; a body that still does not fit is cut further.
        if result_chars(&result) <= MAX_SHOWN_RESULT_CHARS || cap <= 1_000 {
            return Ok(result);
        }
        cap /= 2;
    }
}

fn address(value: &EmailAddress) -> Value {
    json!({ "name": value.name, "address": value.address })
}

fn row(email: &Value) -> Value {
    let pick = |key: &str| email.get(key).cloned().unwrap_or(Value::Null);
    let from = match email.get("from") {
        Some(Value::Array(list)) => list.first().cloned().unwrap_or(Value::Null),
        Some(other) => other.clone(),
        None => Value::Null,
    };
    json!({
        "id": pick("id"),
        "folder": pick("folder"),
        "subject": pick("subject"),
        "from": from,
        "date": email.get("date").or_else(|| email.get("internalDate")).cloned().unwrap_or(Value::Null),
        "preview": email.get("preview").and_then(Value::as_str).map(|text| text.chars().take(MAX_PREVIEW_CHARS).collect::<String>()),
        "isRead": pick("isRead"),
        "isStarred": pick("isStarred"),
        "hasAttachments": pick("hasAttachments"),
        "labels": pick("labels"),
    })
}

const SEARCH_FILTERS: &[&str] = &[
    "query",
    "from",
    "to",
    "subject",
    "label",
    "senderDomain",
    "isRead",
    "isStarred",
    "hasAttachment",
    "dateFrom",
    "dateTo",
];

/// A folder's newest mail from the server (get_emails), or with any filter a search of the local index
/// (search_indexed_emails); rows are cut down to what the list shows.
async fn show_mailbox(ctx: &ToolContext, args: &Args) -> ToolResult {
    let limit = normalize_limit(args.get("limit"), 25, 1, 100)?;
    let mut inner = Map::new();
    for key in ["account", "folder"] {
        if let Some(value) = args.get(key) {
            inner.insert(key.into(), value.clone());
        }
    }
    inner.insert("limit".into(), json!(limit));
    let searching = SEARCH_FILTERS.iter().any(|key| args.contains_key(*key));
    let tool = if let Some(raw) = optional_string(args, "watchId") {
        // A watch's matches: its stored search_mail filters, over mail that arrived after it was made.
        let (bundle, wanted) = crate::watches::watch_target(ctx, args, &raw)?;
        let watch = MailWatchService::new(&bundle.config).get(&wanted)?;
        inner = watch.query;
        inner.insert("account".into(), json!(bundle.account.slug));
        inner.insert("dateFrom".into(), json!(watch.created_at));
        inner.insert("limit".into(), json!(limit));
        inner.insert(
            "watchId".into(),
            json!(ctx.prefixed_id_for(&bundle, &watch.id)),
        );
        "search_mail"
    } else if searching {
        for key in SEARCH_FILTERS {
            if let Some(value) = args.get(*key) {
                inner.insert((*key).into(), value.clone());
            }
        }
        "search_indexed_emails"
    } else {
        inner.entry("folder").or_insert_with(|| json!("INBOX"));
        if let Some(offset) = args.get("offset") {
            inner.insert("offset".into(), offset.clone());
        }
        inner.insert("includeSnippet".into(), json!(true));
        "get_emails"
    };
    let mut call_args = inner.clone();
    call_args.remove("watchId");
    let call = Call::new(tool, call_args);
    let routed = if tool == "search_mail" {
        crate::search_v2::handle(ctx, &call).await
    } else {
        crate::reading::handle(ctx, &call).await
    };
    let result =
        routed.unwrap_or_else(|| Err(ToolError::message(format!("{tool} is not routed"))))?;
    if result.get("isError") == Some(&json!(true)) {
        return Ok(result);
    }
    let found = &result["structuredContent"];
    let emails: Vec<Value> = found["emails"]
        .as_array()
        .map(|emails| emails.iter().map(row).collect())
        .unwrap_or_default();
    let mut filters = inner;
    filters.remove("includeSnippet");
    filters.remove("limit");
    let sources: Vec<_> = emails
        .iter()
        .filter_map(|email| {
            Some(email_source(
                email["id"].as_str()?,
                email["subject"].as_str().unwrap_or(""),
            ))
        })
        .collect();
    let mut emails = emails;
    let mut sources = sources;
    let mut has_more = found.get("hasMore").cloned().unwrap_or(json!(false));
    loop {
        let output = json!({
            VIEW_KEY: VIEW_VALUE,
            "mailbox": { "source": tool, "filters": filters, "limit": limit },
            "returned": emails.len(),
            "hasMore": has_more,
            "emails": emails,
            "policy": policy(ctx),
        });
        let result = create_text_result(&output, false, &sources);
        // Too big for the host to show: the last rows wait for "Load more".
        if result_chars(&result) <= MAX_SHOWN_RESULT_CHARS || emails.is_empty() {
            return Ok(result);
        }
        let keep = emails.len() * 3 / 4;
        emails.truncate(keep);
        sources.truncate(keep);
        has_more = json!(true);
    }
}

fn attachment_json(attachment: &EmailAttachmentSummary) -> Value {
    json!({
        "id": attachment.id,
        "filename": attachment.filename,
        "contentType": attachment.content_type,
        "size": attachment.size,
    })
}

/// The viewer's data for one message. Its result goes to the app, not to the model.
async fn get_email_view(ctx: &ToolContext, args: &Args) -> ToolResult {
    let raw = require_string(args, "emailId")?;
    let load_remote = normalize_boolean(args.get("loadRemoteImages"), false)?;
    let (bundle, email_id) = ctx.resolve_account_for_email_id(&raw)?;
    let detail = bundle.imap.get_email_by_id(&email_id).await?;
    let id = ctx.prefixed_id_for(&bundle, &detail.summary.id);
    // Shown is read: the same rating and the same mark as get_email_by_id.
    let security = assess_detail(&detail);
    if security.level != SecurityLevel::Ok {
        ctx.taint.mark(&id, &security);
    }
    let html = match &detail.html {
        Some(HtmlBody::Html(html)) => Some(html.as_str()),
        _ => None,
    };
    let text = detail.text.as_deref();
    let mut view = render_view(html, text, &HashMap::new());
    let mut loaded = 0;
    if load_remote && !view.remote_images.is_empty() {
        let images = fetch_remote_images(&view.remote_images).await;
        loaded = images.len();
        view = render_view(html, text, &images);
    }
    let mut hosts: Vec<String> = view
        .remote_images
        .iter()
        .filter_map(|address| Some(url::Url::parse(address).ok()?.host_str()?.to_owned()))
        .collect();
    hosts.sort();
    hosts.dedup();
    let summary = &detail.summary;
    // Images the body shows (cid:) are not listed with the attachments; the app offers them to ask Claude about.
    let (images, attachments): (Vec<_>, Vec<_>) =
        summary.attachments.iter().partition(|attachment| {
            attachment.is_inline == Some(true)
                || (attachment.cid.is_some()
                    && attachment.disposition.as_deref() != Some("attachment"))
        });
    let output = json!({
        VIEW_KEY: VIEW_VALUE,
        "email": {
            "id": id,
            "folder": summary.folder,
            "subject": summary.subject,
            "from": summary.from.iter().map(address).collect::<Vec<_>>(),
            "to": summary.to.iter().map(address).collect::<Vec<_>>(),
            "cc": summary.cc.iter().map(address).collect::<Vec<_>>(),
            "replyTo": summary.reply_to.iter().map(address).collect::<Vec<_>>(),
            "date": summary.date.clone().or_else(|| summary.internal_date.clone()),
            "isRead": summary.is_read,
            "isStarred": summary.is_starred,
            "labels": summary.labels,
            "attachments": attachments.iter().map(|attachment| attachment_json(attachment)).collect::<Vec<_>>(),
            "risk": (security.level != SecurityLevel::Ok).then(|| json!({
                "level": security.level,
                "reasons": security.reasons,
            })),
        },
        "body": {
            "document": view.document,
            "links": view.links,
            "remoteImages": { "blocked": view.remote_images.len(), "loaded": loaded, "hosts": hosts },
            "droppedImages": view.dropped_images,
            "images": images.iter().map(|attachment| attachment_json(attachment)).collect::<Vec<_>>(),
            "text": view_text(html, text),
        },
        "policy": policy(ctx),
    });
    // The text is all a client without the app would see; the document is for the app.
    Ok(json!({
        "content": [{ "type": "text", "text": format!("The mail app's view of {id}.") }],
        "structuredContent": output,
    }))
}

/// The buttons that hand an email to Claude: (action, the fixed request the user sends). The app shows the same
/// words on the button; docs/mcp-apps.md lists them.
pub const PROMPTS: &[(&str, &str)] = &[
    ("summarize", "Summarize this email."),
    (
        "reply",
        "Draft a reply to this email. Save it as a draft and show it to me; don't send it.",
    ),
    (
        "actions",
        "List the action items, dates and deadlines in this email.",
    ),
    (
        "file",
        "Suggest labels or a folder for this email, and file it once I agree.",
    ),
    (
        "unsubscribe",
        "Help me unsubscribe from this sender. Show me what you would do before doing it.",
    ),
    ("related", "Find emails related to this one."),
    (
        "phishing",
        "Is this email phishing or a scam? Check the sender, the links and the authentication results.",
    ),
    ("explain_attachment", "Explain this attachment."),
    ("explain_image", "Explain this image."),
];
/// Longest instruction a comment carries; a longer one is cut.
pub const MAX_INSTRUCTION_CHARS: usize = 2000;
/// What Claude accepts in one `ui/message`: at most this many characters, no more than 3 line breaks in a row, no
/// invisible characters, no blank block.
pub const MAX_CHAT_MESSAGE_CHARS: usize = 8000;

// Format and other invisible characters (zero-width, bidi controls, variation selectors, tags, fillers).
fn is_invisible(c: char) -> bool {
    matches!(c,
        '\u{00AD}' | '\u{034F}' | '\u{061C}' | '\u{115F}' | '\u{1160}' | '\u{17B4}' | '\u{17B5}'
        | '\u{180B}'..='\u{180F}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{206F}'
        | '\u{3164}' | '\u{FE00}'..='\u{FE0F}' | '\u{FEFF}' | '\u{FFA0}' | '\u{FFF0}'..='\u{FFF8}'
        | '\u{1D173}'..='\u{1D17A}' | '\u{E0000}'..='\u{E0FFF}')
}

/// The user's instruction as Claude accepts it in a message: invisible characters and other controls removed
/// (line breaks and tabs kept), at most 3 line breaks in a row, trimmed and cut to `MAX_INSTRUCTION_CHARS`.
fn chat_text(raw: &str) -> String {
    let visible: String = raw
        .replace("\r\n", "\n")
        .chars()
        .filter(|&c| !is_invisible(c) && (!c.is_control() || c == '\n' || c == '\t'))
        .collect();
    let mut out = String::new();
    let mut breaks = 0;
    for c in visible.trim().chars() {
        breaks = if c == '\n' { breaks + 1 } else { 0 };
        if breaks <= 3 {
            out.push(c);
        }
    }
    out.chars()
        .take(MAX_INSTRUCTION_CHARS)
        .collect::<String>()
        .trim_end()
        .to_owned()
}
const MAX_REFERENCED_EMAILS: usize = 50;

// An id the server minted ("FOLDER::UID::...", "<slug>::..."): printed in backticks, so it may hold neither a
// backtick nor a line break, and it is short. Ids name the user's own folders; nothing in them comes from a sender.
fn reference_id(value: &Value, what: &str) -> ToolResult<String> {
    let id = value.as_str().unwrap_or_default();
    if id.is_empty()
        || id.chars().count() > 300
        || id
            .chars()
            .any(|c| c == '`' || c.is_control() || is_invisible(c))
    {
        return Err(ToolError::invalid_params(format!(
            "{what} is not an id this server gave out."
        )));
    }
    Ok(id.to_owned())
}

/// The text of a `ui/message` (a turn in the user's name) or `ui/update-model-context` the app sends. It is built
/// here, from fixed words, the user's own instruction and server-minted references only: a subject, a name, a body or
/// an image's alt text never goes in, so nothing a sender wrote can speak with the user's authority. Claude reads
/// what the references name through the ordinary tools, where mail text arrives marked as untrusted.
fn prepare_chat_message(args: &Args) -> ToolResult {
    let action = require_string(args, "action")?;
    let ids = match args.get("emailIds") {
        Some(Value::Array(ids)) if !ids.is_empty() && ids.len() <= MAX_REFERENCED_EMAILS => ids
            .iter()
            .map(|id| reference_id(id, "emailIds"))
            .collect::<ToolResult<Vec<_>>>()?,
        _ => {
            return Err(ToolError::invalid_params(format!(
                "emailIds must list 1 to {MAX_REFERENCED_EMAILS} email ids."
            )));
        }
    };
    let quoted = ids
        .iter()
        .map(|id| format!("`{id}`"))
        .collect::<Vec<_>>()
        .join(", ");
    let attachment = args
        .get("attachmentId")
        .map(|id| reference_id(id, "attachmentId"))
        .transpose()?;
    let selection = match args.get("selection") {
        None | Some(Value::Null) => None,
        Some(selection) => {
            let number = |key: &str| selection.get(key).and_then(Value::as_u64);
            let checksum = selection
                .get("checksum")
                .and_then(Value::as_str)
                .unwrap_or_default();
            match (number("start"), number("end")) {
                (Some(start), Some(end))
                    if start < end
                        && ids.len() == 1
                        && pmb_core::regex!(r"^[0-9a-f]{8}$").is_match(checksum) =>
                {
                    Some((start, end, checksum.to_owned()))
                }
                _ => {
                    return Err(ToolError::invalid_params(
                        "selection needs start < end, an 8-hex-digit checksum and exactly one email id.",
                    ));
                }
            }
        }
    };
    let instruction = args
        .get("instruction")
        .and_then(Value::as_str)
        .map(chat_text)
        .filter(|text| !text.is_empty());
    let plural = ids.len() > 1;
    let reference = match (&selection, &attachment) {
        (Some((start, end, checksum)), _) => format!(
            "Excerpt: characters {start} to {end} of email {quoted}, checksum `{checksum}` (read it with get_email_excerpt)."
        ),
        (None, Some(attachment)) => format!(
            "Attachment `{attachment}` of email {quoted} (read it with get_attachment_text, or get_attachment_content for an image)."
        ),
        (None, None) if plural => format!("Emails: {quoted} (read them with get_emails_by_ids)."),
        (None, None) => format!("Email: {quoted} (read it with get_email_by_id)."),
    };
    let text = match action.as_str() {
        "context" if plural => format!(
            "In the mail app the user has selected {} emails: {quoted}. Requests about \"these emails\" mean them; read them with get_emails_by_ids.",
            ids.len()
        ),
        "context" => format!(
            "In the mail app the user has email {quoted} open. Requests about \"this email\" mean it; read it with get_email_by_id."
        ),
        "comment" => {
            let Some(instruction) = instruction else {
                return Err(ToolError::invalid_params(
                    "A comment needs the user's instruction.",
                ));
            };
            format!("{instruction}\n\n{reference}")
        }
        _ => {
            let Some((_, request)) = PROMPTS.iter().find(|(key, _)| *key == action) else {
                return Err(ToolError::invalid_params(format!(
                    "Unknown action: {action}."
                )));
            };
            let request = if plural {
                request
                    .replace("this email", "these emails")
                    .replace("this one", "these")
            } else {
                (*request).to_owned()
            };
            format!("{request}\n\n{reference}")
        }
    };
    // Claude's limit for a ui/message (and so for the context, built the same way).
    if text.chars().count() > MAX_CHAT_MESSAGE_CHARS {
        return Err(ToolError::invalid_params(format!(
            "The message would be longer than {MAX_CHAT_MESSAGE_CHARS} characters: reference fewer emails."
        )));
    }
    Ok(json!({
        "content": [{ "type": "text", "text": "Prepared the message for the chat." }],
        "structuredContent": { VIEW_KEY: VIEW_VALUE, "text": text },
    }))
}

/// Characters `start..end` of an email's text (as the mail app's comment view counts them), checked against the
/// checksum the app computed when the user selected them.
async fn get_email_excerpt(ctx: &ToolContext, args: &Args) -> ToolResult {
    let raw = require_string(args, "emailId")?;
    let start = optional_integer(args.get("start"), 0, 10_000_000)?.unwrap_or(0) as usize;
    let end = optional_integer(args.get("end"), 1, 10_000_000)?
        .ok_or_else(|| ToolError::invalid_params("end is required."))? as usize;
    let checksum = require_string(args, "checksum")?;
    let (bundle, email_id) = ctx.resolve_account_for_email_id(&raw)?;
    let detail = bundle.imap.get_email_by_id(&email_id).await?;
    let id = ctx.prefixed_id_for(&bundle, &detail.summary.id);
    let security = assess_detail(&detail);
    if security.level != SecurityLevel::Ok {
        ctx.taint.mark(&id, &security);
    }
    let html = match &detail.html {
        Some(HtmlBody::Html(html)) => Some(html.as_str()),
        _ => None,
    };
    let text = view_text(html, detail.text.as_deref());
    let Some(found) =
        excerpt(&text, start, end).filter(|found| excerpt_checksum(found) == checksum)
    else {
        return Err(ToolError::invalid_params(
            "That excerpt does not match the email's text (wrong range or checksum). Read the whole email with get_email_by_id.",
        ));
    };
    let mut output = Map::new();
    output.insert("id".into(), json!(id));
    output.insert("start".into(), json!(start));
    output.insert("end".into(), json!(end));
    output.insert("text".into(), json!(found));
    if security.level != SecurityLevel::Ok {
        output.insert(
            "risk".into(),
            serde_json::to_value(&security).unwrap_or(Value::Null),
        );
    }
    Ok(create_text_result(
        &Value::Object(output),
        false,
        &[email_source(&id, &detail.summary.subject)],
    ))
}

/// Whether an address is on the public internet: a remote image must never make this server reach the user's own
/// machine or network (the sender chooses the address).
fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_documentation()
                || a == 0
                || a >= 240
                || (a == 100 && (64..128).contains(&b))
                || (a == 198 && (b == 18 || b == 19))
                || (a == 192 && b == 0))
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public(IpAddr::V4(v4));
            }
            let first = v6.segments()[0];
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (first & 0xfe00) == 0xfc00
                || (first & 0xffc0) == 0xfe80
                || first == 0x2001 && v6.segments()[1] == 0xdb8
                || v6.segments()[..6] == [0x64, 0xff9b, 0, 0, 0, 0])
        }
    }
}

/// The image type its first bytes say it is; anything else (SVG, HTML, ...) is refused.
fn sniff_image(bytes: &[u8]) -> Option<&'static str> {
    match bytes {
        [0x89, b'P', b'N', b'G', ..] => Some("image/png"),
        [0xff, 0xd8, 0xff, ..] => Some("image/jpeg"),
        [b'G', b'I', b'F', b'8', ..] => Some("image/gif"),
        [
            b'R',
            b'I',
            b'F',
            b'F',
            _,
            _,
            _,
            _,
            b'W',
            b'E',
            b'B',
            b'P',
            ..,
        ] => Some("image/webp"),
        [b'B', b'M', ..] => Some("image/bmp"),
        _ => None,
    }
}

/// One remote image as a `data:` URL: http(s) only, every hop's host resolved and required public, the connection
/// pinned to the checked address, no proxy, no cookies, no redirect left unchecked, a size cap and a raster type.
async fn fetch_image(address: &str) -> Option<String> {
    let mut url = url::Url::parse(address).ok()?;
    for _ in 0..=MAX_REDIRECTS {
        if !matches!(url.scheme(), "http" | "https") {
            return None;
        }
        let host = url.host_str()?.to_owned();
        let port = url.port_or_known_default()?;
        let resolved: Vec<SocketAddr> =
            tokio::net::lookup_host((host.trim_matches(['[', ']']), port))
                .await
                .ok()?
                .collect();
        if resolved.is_empty() || !resolved.iter().all(|addr| is_public(addr.ip())) {
            return None;
        }
        pmb_core::tls::install_default_provider();
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .resolve(&host, resolved[0])
            .timeout(REMOTE_IMAGES_TIMEOUT)
            .build()
            .ok()?;
        let mut response = client.get(url.clone()).send().await.ok()?;
        if response.status().is_redirection() {
            let location = response.headers().get("location")?.to_str().ok()?;
            url = url.join(location).ok()?;
            continue;
        }
        if !response.status().is_success() {
            return None;
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.ok()? {
            bytes.extend_from_slice(&chunk);
            if bytes.len() > MAX_REMOTE_IMAGE_BYTES {
                return None;
            }
        }
        let mime = sniff_image(&bytes)?;
        return Some(format!(
            "data:{mime};base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&bytes)
        ));
    }
    None
}

async fn fetch_remote_images(addresses: &[String]) -> HashMap<String, String> {
    let fetches = addresses
        .iter()
        .take(MAX_REMOTE_IMAGES)
        .map(|address| async move { Some((address.clone(), fetch_image(address).await?)) });
    tokio::time::timeout(REMOTE_IMAGES_TIMEOUT, join_all(fetches))
        .await
        .map(|found| found.into_iter().flatten().collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_public_addresses_may_be_fetched() {
        for private in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "255.255.255.255",
            "224.0.0.1",
            "198.18.0.1",
            "192.0.0.8",
            "::1",
            "::",
            "fc00::1",
            "fd12::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "64:ff9b::a00:1",
            "2001:db8::1",
        ] {
            assert!(!is_public(private.parse().unwrap()), "{private}");
        }
        for public in [
            "93.184.216.34",
            "1.1.1.1",
            "2606:4700:4700::1111",
            "::ffff:8.8.8.8",
        ] {
            assert!(is_public(public.parse().unwrap()), "{public}");
        }
    }

    #[test]
    fn the_app_sends_to_the_chat_only_what_the_server_prepared() {
        // One ui/message and one ui/update-model-context call, each with the text prepare_chat_message returned.
        assert_eq!(APP_HTML.matches("\"ui/message\"").count(), 1);
        assert_eq!(APP_HTML.matches("\"ui/update-model-context\"").count(), 1);
        assert!(APP_HTML.contains(
            r#"request("ui/message", { role: "user", content: [{ type: "text", text }] })"#
        ));
        assert!(APP_HTML.contains(
            r#"request("ui/update-model-context", { content: [{ type: "text", text }] })"#
        ));
        assert_eq!(APP_HTML.matches("const text = await prepared(").count(), 2);
    }

    #[test]
    fn only_raster_images_are_accepted() {
        assert_eq!(sniff_image(b"\x89PNG\r\n\x1a\n"), Some("image/png"));
        assert_eq!(sniff_image(b"GIF89a"), Some("image/gif"));
        assert_eq!(sniff_image(b"RIFF\0\0\0\0WEBPVP8 "), Some("image/webp"));
        assert_eq!(sniff_image(b"<svg onload=alert(1)>"), None);
        assert_eq!(sniff_image(b"<html>"), None);
    }

    #[tokio::test]
    async fn a_loopback_or_non_http_image_is_never_fetched() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepted = tokio::spawn(async move {
            tokio::time::timeout(Duration::from_millis(500), listener.accept())
                .await
                .is_ok()
        });
        assert_eq!(
            fetch_image(&format!("http://127.0.0.1:{port}/p.png")).await,
            None
        );
        assert_eq!(
            fetch_image(&format!("http://localhost:{port}/p.png")).await,
            None
        );
        assert_eq!(fetch_image("file:///etc/passwd").await, None);
        assert!(
            !accepted.await.unwrap(),
            "the loopback server was contacted"
        );
    }

    #[test]
    fn the_app_resource_is_the_embedded_html_with_the_app_mime_type() {
        let resource = read_app_resource(APP_URI).unwrap();
        let content = &resource["contents"][0];
        assert_eq!(content["mimeType"], APP_MIME_TYPE);
        assert_eq!(content["text"], APP_HTML);
        // No origin is declared: the app has no network access at all.
        assert_eq!(
            content["_meta"]["ui"]["csp"],
            json!({ "connectDomains": [], "resourceDomains": [] })
        );
        assert!(read_app_resource("ui://proton-mail-mcp/other.html").is_none());
        assert!(APP_HTML.starts_with("<!DOCTYPE html>"));
        // Nothing in the bundle loads from the network.
        for remote in [
            "src=\"http",
            "href=\"http",
            "@import",
            "url(http",
            "fetch(",
            "XMLHttpRequest",
            "WebSocket",
        ] {
            assert!(!APP_HTML.contains(remote), "{remote}");
        }
    }
}
