//! `tools/audit.ts`: recording what a tool did in the audit log, with secrets and message text taken out of the
//! arguments. (The audit tools themselves, get_audit_logs and verify_audit_log, live in `diagnostics`.)

use std::future::Future;
use std::sync::LazyLock;
use std::time::Instant;

use pmb_core::js::{now_iso, utf16_len};
use pmb_core::logger::logger;
use pmb_core::types::{AuditEntry, AuditStatus};
use pmb_services::audit::AuditService;
use regex::Regex;
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::context::ToolContext;
use crate::dispatch::Call;
use crate::error::ToolResult;

/// Bounded on purpose: an audited result can be deep.
pub const AUDIT_MAX_DEPTH: usize = 8;

/// Message text and the parts of a received message a result could carry are redacted by key.
pub const AUDIT_REDACTED_KEYS: [&str; 25] = [
    "body",
    "bodies",
    "html",
    "text",
    "htmlBody",
    "textBody",
    "markdownBody",
    "customMessage",
    "notes",
    "bodyEdits",
    "raw",
    "rawBase64",
    "base64",
    "content",
    "find",
    "replace",
    "signature",
    // Text typed for outgoing mail or about it: the autoresponder's note, a forward's note, an invite comment.
    "outgoingNote",
    "comment",
    "forwardNote",
    "note",
    // A preview or attachment text can hold a code or a secret.
    "preview",
    "snippet",
    "attachmentText",
    "latestPreview",
];

static AUDIT_SECRET_KEY: LazyLock<Regex> = LazyLock::new(|| {
    // INFALLIBLE: a fixed pattern.
    #[allow(clippy::expect_used)]
    Regex::new(r"(?i)pass(word|wd|phrase)?$|secret|token|api[-_]?key|authoriz|credential|cookie|private[-_]?key")
        .expect("valid pattern")
});

fn is_redacted_key(key: &str) -> bool {
    AUDIT_REDACTED_KEYS.contains(&key) || AUDIT_SECRET_KEY.is_match(key)
}

/// `sanitizeAuditValue`: long strings and redacted keys replaced, attachments reduced to their names, depth capped.
pub fn sanitize_audit_value(value: &Value) -> Value {
    sanitize(value, 0)
}

fn sanitize(value: &Value, depth: usize) -> Value {
    match value {
        Value::String(text) => {
            let length = utf16_len(text);
            if length > 300 {
                json!(format!("[redacted:{length} chars]"))
            } else {
                value.clone()
            }
        }
        Value::Array(_) | Value::Object(_) if depth >= AUDIT_MAX_DEPTH => json!("[max depth]"),
        Value::Array(items) => {
            Value::Array(items.iter().map(|item| sanitize(item, depth + 1)).collect())
        }
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, entry) in map {
                let cleaned = if is_redacted_key(key) {
                    json!("[redacted]")
                } else if key == "bundle" {
                    json!("[account bundle]")
                } else if key == "attachments" && entry.is_array() {
                    Value::Array(
                        entry
                            .as_array()
                            .into_iter()
                            .flatten()
                            .map(|attachment| {
                                // undefined fields vanish from the JSON line, as JSON.stringify drops them.
                                let mut kept = Map::new();
                                for field in ["filename", "contentType", "cid"] {
                                    if let Some(value) = attachment.get(field) {
                                        kept.insert(field.into(), value.clone());
                                    }
                                }
                                Value::Object(kept)
                            })
                            .collect(),
                    )
                } else {
                    sanitize(entry, depth + 1)
                };
                out.insert(key.clone(), cleaned);
            }
            Value::Object(out)
        }
        _ => value.clone(),
    }
}

/// `withAudit`: runs the operation and records it (success with the sanitized result, or the error). Writing the entry
/// is bookkeeping: a failure there is logged and swallowed, never turned into a tool error.
pub async fn with_audit<T, F>(
    audit: &AuditService,
    tool: &str,
    input: &Map<String, Value>,
    operation: F,
) -> ToolResult<T>
where
    T: Serialize,
    F: Future<Output = ToolResult<T>>,
{
    let started = Instant::now();
    let outcome = operation.await;
    // The whole tool call, reads before the operation included; the operation alone outside one.
    let took = pmb_mail::simple_imap::call_elapsed().unwrap_or_else(|| started.elapsed());
    let duration_ms = Some(took.as_millis() as u64);
    let input = Some(sanitize_audit_value(&Value::Object(input.clone())));
    let entry = match &outcome {
        Ok(result) => AuditEntry {
            timestamp: now_iso(),
            tool: tool.into(),
            status: AuditStatus::Success,
            duration_ms,
            input,
            result: Some(sanitize_audit_value(
                &serde_json::to_value(result).unwrap_or(Value::Null),
            )),
            error: None,
            seq: None,
            prev_hash: None,
            hash: None,
            chain_start: None,
        },
        Err(error) => AuditEntry {
            timestamp: now_iso(),
            tool: tool.into(),
            status: AuditStatus::Error,
            duration_ms,
            input,
            result: None,
            error: Some(error.to_string()),
            seq: None,
            prev_hash: None,
            hash: None,
            chain_start: None,
        },
    };
    if let Err(error) = audit.record(&entry) {
        logger().error(
            "Could not write the audit entry",
            "MCPServer",
            Some(json!({ "tool": tool, "error": error.to_string() })),
        );
    }
    outcome
}

/// audit.ts has no tool of its own.
pub async fn handle(_ctx: &ToolContext, _call: &Call) -> Option<ToolResult> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_text_secrets_and_long_strings() {
        let value = json!({
            "to": "a@b.c",
            "body": "secret text",
            "apiKey": "k",
            "password": "p",
            "subject": "x".repeat(301),
            "attachments": [{ "filename": "a.pdf", "content": "AAAA", "contentType": "application/pdf" }],
            "bundle": { "x": 1 },
        });
        let cleaned = sanitize_audit_value(&value);
        assert_eq!(cleaned["to"], "a@b.c");
        assert_eq!(cleaned["body"], "[redacted]");
        assert_eq!(cleaned["apiKey"], "[redacted]");
        assert_eq!(cleaned["password"], "[redacted]");
        assert_eq!(cleaned["subject"], "[redacted:301 chars]");
        assert_eq!(
            cleaned["attachments"],
            json!([{ "filename": "a.pdf", "contentType": "application/pdf" }])
        );
        assert_eq!(cleaned["bundle"], "[account bundle]");
    }

    #[test]
    fn depth_is_capped() {
        let mut value = json!("leaf");
        for _ in 0..12 {
            value = json!({ "next": value });
        }
        let mut cleaned = sanitize_audit_value(&value);
        let mut depth = 0;
        while let Some(next) = cleaned.get("next") {
            cleaned = next.clone();
            depth += 1;
        }
        assert_eq!(cleaned, "[max depth]");
        assert_eq!(depth, AUDIT_MAX_DEPTH);
    }
}
