//! What a send tool's dry run previews against what the real call sends, and what list_scheduled_sends shows
//! (reference dry-run-payload, list-scheduled-sends-attachment-redaction, multi-account-server-dispatch's
//! list_scheduled_sends paging).
#![allow(clippy::unwrap_used)]

#[path = "sending_rig.rs"]
mod rig;

use base64::Engine;
use pmb_core::helpers::create_email_id;
use pmb_core::types::{EmailAttachmentInput, SendEmailInput};
use pmb_mail::testing::fake_bridge::message_from_source;
use pmb_tools::drafts_support::{redact_queue_record_attachments, redact_send_payload};
use rig::{SendRig, Spec, data_text, mailbox, runtime};
use serde_json::{Value, json};

const ADDRESS: &str = "owner@example.com";

fn b64(text: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(text)
}

/// "Numbers" from Ann, in a References chain, with a PDF attached.
fn original() -> Vec<u8> {
    [
        "From: Ann <ann@example.com>".to_owned(),
        format!("To: {ADDRESS}, dan@example.com"),
        "Subject: Numbers".into(),
        "Date: Fri, 20 Nov 2026 10:00:00 +0000".into(),
        "Message-ID: <orig@example.com>".into(),
        "References: <Root@protonmail.internalid>".into(),
        "MIME-Version: 1.0".into(),
        "Content-Type: multipart/mixed; boundary=\"b1\"".into(),
        String::new(),
        "--b1".into(),
        "Content-Type: text/plain; charset=utf-8".into(),
        String::new(),
        "q".repeat(2000),
        "--b1".into(),
        "Content-Type: application/pdf; name=\"report.pdf\"".into(),
        "Content-Disposition: attachment; filename=\"report.pdf\"".into(),
        "Content-Transfer-Encoding: base64".into(),
        String::new(),
        b64("%PDF"),
        "--b1--".into(),
        String::new(),
    ]
    .join("\r\n")
    .into_bytes()
}

async fn rig_with(send_delay_seconds: u32) -> SendRig {
    let mut runtime = runtime();
    runtime.allow_remote_draft_sync = false;
    runtime.send_delay_seconds = send_delay_seconds;
    let message = message_from_source(1, &original(), Vec::new(), chrono::Utc::now());
    SendRig::build(vec![Spec::new(ADDRESS, mailbox(vec![message]))], runtime).await
}

fn email_id() -> String {
    create_email_id("INBOX", 1, Some("1"))
}

fn attachment() -> Value {
    json!({ "filename": "note.txt", "contentType": "text/plain", "content": b64("hello") })
}

fn with(mut args: Value, key: &str, value: Value) -> Value {
    args[key] = value;
    args
}

fn sorted(mut values: Vec<String>) -> Vec<String> {
    values.sort();
    values
}

/// The dry run of `args` sends nothing; the real call then sends to exactly the previewed recipients, with the
/// previewed subject. Returns the preview and the sent message.
async fn dry_then_real(rig: &SendRig, tool: &str, args: Value) -> (Value, String) {
    let dry = rig
        .call(tool, with(args.clone(), "dryRun", json!(true)))
        .await;
    assert!(!dry.error, "{tool}: {}", dry.text);
    assert!(rig.sent(0).is_empty(), "{tool}: a dry run sends nothing");
    let real = rig.call(tool, with(args, "confirmed", json!(true))).await;
    assert!(!real.error, "{tool}: {}", real.text);
    let sent = rig.sent(0);
    assert_eq!(sent.len(), 1, "{tool}");
    let would: Vec<String> = ["to", "cc", "bcc"]
        .iter()
        .flat_map(|key| dry.json["wouldSendTo"][key].as_array().unwrap().clone())
        .map(|v| v.as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        sorted(would),
        sorted(sent[0].rcpt.clone()),
        "{tool}: previewed recipients are the real ones"
    );
    let data = data_text(&sent[0]);
    let subject = dry.json["message"]["subject"].as_str().unwrap();
    assert!(
        data.contains(&format!("Subject: {subject}")),
        "{tool}: {data}"
    );
    (dry.json, data)
}

#[tokio::test]
async fn send_email_dry_run_previews_the_real_send() {
    let rig = rig_with(0).await;
    let (dry, _) = dry_then_real(
        &rig,
        "send_email",
        json!({ "to": "bob@example.com", "cc": "carol@example.com", "subject": "Hi", "markdownBody": "**hi**", "attachments": [attachment()], "priority": "high" }),
    )
    .await;
    assert_eq!(dry["message"]["htmlBodyOmitted"], true);
    assert_eq!(dry["message"]["attachments"][0]["content"], "");
    assert_eq!(dry["message"]["attachments"][0]["size"], 5);
    assert_eq!(dry["message"]["priority"], "high");
}

#[tokio::test]
async fn reply_to_email_dry_run_previews_the_real_send() {
    let rig = rig_with(0).await;
    let (dry, _) = dry_then_real(
        &rig,
        "reply_to_email",
        json!({ "emailId": email_id(), "body": "Thanks", "bcc": "eve@example.com" }),
    )
    .await;
    assert_eq!(dry["wouldSendTo"]["bcc"], json!(["eve@example.com"]));
    assert_eq!(
        dry["message"]["bodyTruncated"], true,
        "the 2000-char quote is cut in the preview"
    );
}

#[tokio::test]
async fn reply_all_email_dry_run_previews_the_real_send() {
    let rig = rig_with(0).await;
    let (dry, _) = dry_then_real(
        &rig,
        "reply_all_email",
        json!({ "emailId": email_id(), "body": "Thanks all" }),
    )
    .await;
    assert_eq!(dry["wouldSendTo"]["cc"], json!(["dan@example.com"]));
}

#[tokio::test]
async fn forward_email_dry_run_previews_the_real_send_with_the_original_attachment() {
    let rig = rig_with(0).await;
    let (dry, data) = dry_then_real(
        &rig,
        "forward_email",
        json!({ "emailId": email_id(), "to": "bob@example.com", "body": "FYI", "attachments": [attachment()] }),
    )
    .await;
    let names: Vec<&str> = dry["message"]["attachments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["filename"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        ["report.pdf", "note.txt"],
        "the original's attachment first, then the added one"
    );
    assert!(
        data.contains("report.pdf") && data.contains("note.txt"),
        "{data}"
    );
}

#[tokio::test]
async fn send_draft_dry_run_previews_the_real_send() {
    let rig = rig_with(0).await;
    let created = rig
        .call(
            "create_draft",
            json!({ "to": "bob@example.com", "subject": "Draft", "body": "d".repeat(900), "attachments": [attachment()], "syncToRemote": false }),
        )
        .await;
    let (dry, _) =
        dry_then_real(&rig, "send_draft", json!({ "draftId": created.json["id"] })).await;
    assert_eq!(dry["message"]["bodyLength"], 900);
    assert_eq!(dry["message"]["attachments"][0]["size"], 5);
}

#[tokio::test]
async fn replies_carry_the_whole_references_chain_as_written() {
    for tool in ["reply_to_email", "reply_all_email"] {
        let rig = rig_with(0).await;
        let dry = rig
            .call(
                tool,
                json!({ "emailId": email_id(), "body": "Thanks", "dryRun": true }),
            )
            .await;
        assert_eq!(
            dry.json["message"]["references"],
            json!(["<Root@protonmail.internalid>", "<orig@example.com>"]),
            "{tool}"
        );
        assert_eq!(dry.json["message"]["inReplyTo"], "<orig@example.com>");
        rig.call(tool, json!({ "emailId": email_id(), "body": "Thanks" }))
            .await;
        let data = data_text(&rig.sent(0)[0]);
        assert!(
            data.contains("<Root@protonmail.internalid>"),
            "{tool}: ids keep their case: {data}"
        );
    }
}

#[test]
fn the_preview_leaves_bytes_and_the_html_copy_out_and_cuts_a_long_body() {
    let preview = redact_send_payload(&SendEmailInput {
        to: vec!["a@example.com".into()],
        subject: "s".into(),
        body: "x".repeat(600),
        html_body: Some("<p>x</p>".into()),
        attachments: Some(vec![EmailAttachmentInput {
            filename: "note.txt".into(),
            content: b64("hello"),
            content_type: Some("text/plain".into()),
            cid: None,
            content_disposition: None,
        }]),
        ..SendEmailInput::default()
    });
    assert_eq!(preview["attachments"][0]["content"], "");
    assert_eq!(preview["attachments"][0]["size"], 5);
    assert!(preview.get("htmlBody").is_none());
    assert_eq!(preview["htmlBodyOmitted"], true);
    assert_eq!(preview["bodyLength"], 600);
    assert_eq!(preview["bodyTruncated"], true);
}

// ---- list-scheduled-sends-attachment-redaction.test.mjs ----

fn record(attachments: Option<Value>, status: &str) -> Value {
    let mut payload = json!({ "to": ["someone@example.com"], "subject": "Test", "body": "Body", "isHtml": false });
    if let Some(attachments) = attachments {
        payload["attachments"] = attachments;
    }
    json!({
        "id": "queue-1", "kind": "scheduled_send", "createdAt": "2026-01-01T00:00:00.000Z",
        "sendAt": "2026-01-02T00:00:00.000Z", "status": status, "payload": payload,
    })
}

#[test]
fn queue_records_lose_their_attachment_bytes_and_keep_the_size() {
    let content = base64::engine::general_purpose::STANDARD.encode("x".repeat(1_000_000));
    let original = record(
        Some(
            json!([{ "filename": "big.bin", "content": content, "contentType": "application/octet-stream", "cid": "c1", "contentDisposition": "attachment" }]),
        ),
        "pending",
    );
    let redacted = redact_queue_record_attachments(original.clone());
    let attachment = &redacted["payload"]["attachments"][0];
    assert_eq!(attachment["content"], "");
    assert_eq!(attachment["size"], 1_000_000);
    assert_eq!(attachment["filename"], "big.bin");
    assert!(redacted.to_string().len() < content.len() / 10);
    assert_eq!(
        original["payload"]["attachments"][0]["content"],
        content.as_str(),
        "the original is untouched"
    );
}

#[test]
fn a_canceled_record_is_redacted_like_a_pending_one() {
    let content = base64::engine::general_purpose::STANDARD.encode("y".repeat(500_000));
    let redacted = redact_queue_record_attachments(record(
        Some(json!([{ "filename": "f.bin", "content": content }])),
        "canceled",
    ));
    assert_eq!(redacted["payload"]["attachments"][0]["content"], "");
    assert_eq!(redacted["status"], "canceled");
}

#[test]
fn a_record_without_attachments_is_unchanged() {
    let original = record(None, "pending");
    assert_eq!(redact_queue_record_attachments(original.clone()), original);
}

#[test]
fn every_other_field_is_kept() {
    let original = record(
        Some(json!([{ "filename": "a.txt", "content": "aGVsbG8=" }])),
        "pending",
    );
    let redacted = redact_queue_record_attachments(original.clone());
    for (key, value) in original.as_object().unwrap() {
        if key != "payload" {
            assert_eq!(&redacted[key], value, "{key}");
        }
    }
    for (key, value) in original["payload"].as_object().unwrap() {
        if key != "attachments" {
            assert_eq!(&redacted["payload"][key], value, "payload.{key}");
        }
    }
}

#[tokio::test]
async fn list_scheduled_sends_redacts_attachments_in_the_tool_result() {
    let rig = rig_with(60).await;
    let queued = rig
        .call(
            "send_email",
            json!({ "to": "bob@example.com", "subject": "s", "body": "b", "attachments": [attachment()] }),
        )
        .await;
    assert_eq!(queued.json["queued"], true, "{}", queued.text);
    let listed = rig.call("list_scheduled_sends", json!({})).await;
    assert_eq!(
        listed.json["items"][0]["payload"]["attachments"][0]["content"],
        ""
    );
    assert_eq!(
        listed.json["items"][0]["payload"]["attachments"][0]["size"],
        5
    );
}

// ---- multi-account-server-dispatch.test.mjs: list_scheduled_sends paging ----

#[tokio::test]
async fn list_scheduled_sends_is_bounded_newest_first_and_pages() {
    let rig = SendRig::start(&["owner@example.com", "second@example.com"], {
        let mut runtime = runtime();
        runtime.send_delay_seconds = 3600;
        runtime
    })
    .await;
    for i in 0..55 {
        let answer = rig
            .call(
                "send_email",
                json!({ "to": "x@example.com", "subject": format!("s{i}"), "body": "b", "from": "second@example.com" }),
            )
            .await;
        assert_eq!(answer.json["queued"], true, "{}", answer.text);
    }
    let first = rig.call("list_scheduled_sends", json!({})).await.json;
    assert_eq!(first["total"], 55);
    assert_eq!(first["returned"], 50);
    assert_eq!(first["hasMore"], true);
    assert_eq!(
        first["items"][0]["payload"]["subject"], "s54",
        "newest first"
    );
    assert!(
        first["items"][0]["id"]
            .as_str()
            .unwrap()
            .starts_with(&format!("{}::", rig.slug(1))),
        "a secondary account's queue id carries its slug"
    );
    let second = rig
        .call("list_scheduled_sends", json!({ "offset": 50 }))
        .await
        .json;
    assert_eq!(second["returned"], 5);
    assert_eq!(second["hasMore"], false);
    let all = rig
        .call("list_scheduled_sends", json!({ "limit": 10000 }))
        .await
        .json;
    assert_eq!(all["returned"], 55);
}
