//! `tools/drafts-support.ts`: what a draft or send response hides (attachment bytes, long bodies, the HTML copy), what
//! counts as no change, and a send tool's dry run. No tool of its own (writeAttachmentToDownloadDir is
//! `attachments::write_attachment_to_download_dir`).

use pmb_core::js::{utf16_len, utf16_prefix};
use pmb_core::types::{DraftRecord, SendEmailInput};
use pmb_services::draft_store::DraftPatch;
use serde_json::{Map, Value, json};

use crate::context::ToolContext;
use crate::dispatch::Call;
use crate::error::ToolResult;

/// How much of a body survives into a mutation or listing response: enough to recognize the draft, short enough that
/// a long quoted thread does not dominate the response. get_draft keeps the whole body.
pub const DRAFT_BODY_PREVIEW_LENGTH: usize = 500;

/// `Buffer.byteLength(content, "base64")`: the decoded size, from the length and the padding.
fn base64_byte_length(content: &str) -> usize {
    let bytes = content.as_bytes();
    let mut length = utf16_len(content);
    if length > 0 && bytes.last() == Some(&b'=') {
        length -= 1;
    }
    if length > 1 && bytes.get(length - 1) == Some(&b'=') {
        length -= 1;
    }
    (length * 3) >> 2
}

/// Attachments as metadata only: the content is emptied and its size given. Base64 content is serialized twice per
/// result; one large attachment would otherwise overflow the client's read buffer on every listing.
fn redact_attachments(attachments: &[Value]) -> Value {
    Value::Array(
        attachments
            .iter()
            .map(|attachment| {
                let field = |key: &str| attachment.get(key).cloned();
                let mut out = Map::new();
                for key in ["filename", "contentType", "cid", "contentDisposition"] {
                    if let Some(value) = field(key).filter(|v| !v.is_null()) {
                        out.insert(key.into(), value);
                    }
                }
                out.insert("content".into(), json!(""));
                let content = attachment
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                out.insert("size".into(), json!(base64_byte_length(content)));
                Value::Object(out)
            })
            .collect(),
    )
}

/// A draft for a listing or mutation response: attachment bytes removed (get_attachment_content has them).
pub fn redact_draft_attachments_for_listing(draft: &DraftRecord) -> Value {
    let mut value = serde_json::to_value(draft).unwrap_or(Value::Null);
    redact_draft_value(&mut value);
    value
}

/// [`redact_draft_attachments_for_listing`] on a draft that is already JSON (one with extra keys such as remoteSync).
pub fn redact_draft_value(value: &mut Value) {
    // The stored quote repeats the original (and its HTML) that the body already shows.
    if let Some(map) = value.as_object_mut() {
        map.shift_remove("quote");
    }
    if let Some(attachments) = value.get("attachments").and_then(Value::as_array) {
        let redacted = redact_attachments(attachments);
        value["attachments"] = redacted;
    }
}

/// A body over [`DRAFT_BODY_PREVIEW_LENGTH`] (UTF-16 units) is cut, with an ellipsis, `bodyLength` and
/// `bodyTruncated`. The caller supplied the body itself or already has it.
pub fn truncate_draft_body_for_response(mut value: Value) -> Value {
    let Some(body) = value.get("body").and_then(Value::as_str) else {
        return value;
    };
    let length = utf16_len(body);
    if length <= DRAFT_BODY_PREVIEW_LENGTH {
        return value;
    }
    let cut = format!("{}…", utf16_prefix(body, DRAFT_BODY_PREVIEW_LENGTH));
    if let Some(map) = value.as_object_mut() {
        map.insert("body".into(), json!(cut));
        map.insert("bodyLength".into(), json!(length));
        map.insert("bodyTruncated".into(), json!(true));
    }
    value
}

/// A draft as create/update/list responses show it: attachments redacted, body truncated.
pub fn draft_for_response(value: Value) -> Value {
    let mut value = value;
    redact_draft_value(&mut value);
    truncate_draft_body_for_response(value)
}

/// What a patch sets, keyed like the stored draft (`None` fields left out), for [`is_noop_draft_patch`].
pub fn draft_patch_fields(patch: &DraftPatch) -> Map<String, Value> {
    let mut out = Map::new();
    let mut put = |key: &str, value: Option<Value>| {
        if let Some(value) = value {
            out.insert(key.into(), value);
        }
    };
    put("to", patch.to.as_ref().map(|v| json!(v)));
    put("cc", patch.cc.as_ref().map(|v| json!(v)));
    put("bcc", patch.bcc.as_ref().map(|v| json!(v)));
    put("subject", patch.subject.as_ref().map(|v| json!(v)));
    put("body", patch.body.as_ref().map(|v| json!(v)));
    put("bodyEdits", patch.body_edits.clone());
    put("isHtml", patch.is_html.map(|v| json!(v)));
    put("priority", patch.priority.map(|v| json!(v)));
    put("replyTo", patch.reply_to.as_ref().map(|v| json!(v)));
    put("from", patch.from.as_ref().map(|v| json!(v)));
    put("inReplyTo", patch.in_reply_to.as_ref().map(|v| json!(v)));
    put("references", patch.references.as_ref().map(|v| json!(v)));
    put("attachments", patch.attachments.as_ref().map(|v| json!(v)));
    put("notes", patch.notes.as_ref().map(|v| json!(v)));
    out
}

/// True when applying `patch` would leave the draft as it is: the store write and the remote resync are skipped. A
/// field the draft does not have counts as "" when the patch sets a string.
pub fn is_noop_draft_patch(existing: &DraftRecord, patch: &Map<String, Value>) -> bool {
    let current = serde_json::to_value(existing).unwrap_or(Value::Null);
    patch.iter().all(|(key, value)| {
        if value.is_null() {
            return true;
        }
        match current.get(key).filter(|v| !v.is_null()) {
            Some(stored) => json_text(stored) == json_text(value),
            None => value.is_string() && value.as_str() == Some(""),
        }
    })
}

// JSON.stringify compares key order too; serde_json's map equality does not.
fn json_text(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

/// A send payload cut down for a tool response: the body to a preview, without the HTML copy or attachment bytes.
pub fn redact_send_payload(payload: &SendEmailInput) -> Value {
    let mut value = serde_json::to_value(payload).unwrap_or(Value::Null);
    let body_too_long = utf16_len(&payload.body) > DRAFT_BODY_PREVIEW_LENGTH;
    let has_html_body = payload.html_body.as_deref().is_some_and(|h| !h.is_empty());
    let has_attachments = payload.attachments.as_ref().is_some_and(|a| !a.is_empty());
    if !has_attachments && !body_too_long && !has_html_body {
        return value;
    }
    if body_too_long {
        value = truncate_draft_body_for_response(value);
    }
    if let Some(map) = value.as_object_mut() {
        if has_html_body {
            // send_email(markdownBody) keeps the whole rendered HTML here: a second copy of the message.
            map.shift_remove("htmlBody");
            map.insert("htmlBodyOmitted".into(), json!(true));
        }
        if has_attachments
            && let Some(attachments) = map.get("attachments").and_then(Value::as_array)
        {
            let redacted = redact_attachments(attachments);
            map.insert("attachments".into(), redacted);
        }
    }
    value
}

/// A delivery-queue record for list_scheduled_sends: its payload as [`redact_send_payload`] (canceled ones too).
pub fn redact_queue_record_attachments(mut record: Value) -> Value {
    let payload = record
        .get("payload")
        .and_then(|p| serde_json::from_value::<SendEmailInput>(p.clone()).ok());
    if let Some(payload) = payload {
        record["payload"] = redact_send_payload(&payload);
    }
    record
}

/// What a send tool's dryRun returns: the payload the real call would hand to SMTP.
pub fn dry_run_send_result(payload: &SendEmailInput) -> Value {
    json!({
        "dryRun": true,
        "wouldSendTo": {
            "to": payload.to,
            "cc": payload.cc.clone().unwrap_or_default(),
            "bcc": payload.bcc.clone().unwrap_or_default(),
        },
        "message": redact_send_payload(payload),
        "note": "No email was sent.",
    })
}

/// drafts-support.ts has no tool of its own.
pub async fn handle(_ctx: &ToolContext, _call: &Call) -> Option<ToolResult> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_sizes_follow_node() {
        assert_eq!(base64_byte_length(""), 0);
        assert_eq!(base64_byte_length("aGk="), 2);
        assert_eq!(base64_byte_length("aGVsbG8="), 5);
        assert_eq!(base64_byte_length("aGVsbG8h"), 6);
        assert_eq!(base64_byte_length("YQ=="), 1);
    }
}
