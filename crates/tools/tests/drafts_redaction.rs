//! What draft listings hide, and list_drafts across accounts (reference list-drafts-attachment-redaction, the draft
//! part of account-filter and of the multi-account draft routing).
#![allow(clippy::unwrap_used)]

#[path = "sending_rig.rs"]
mod rig;

use base64::Engine;
use pmb_core::types::DraftRecord;
use pmb_tools::drafts_support::redact_draft_attachments_for_listing;
use rig::{SendRig, runtime};
use serde_json::{Value, json};

fn draft(attachments: Value) -> DraftRecord {
    serde_json::from_value(json!({
        "id": "draft-1", "status": "draft", "mode": "compose", "createdAt": "2026-01-01T00:00:00.000Z",
        "updatedAt": "2026-01-01T00:00:00.000Z", "to": ["someone@example.com"], "cc": [], "bcc": [],
        "subject": "Test", "body": "Body", "isHtml": false, "draftMessageId": "<draft-1@local>",
        "attachments": attachments, "remoteSyncState": "local_only"
    }))
    .unwrap()
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

#[test]
fn listing_strips_base64_content_and_reports_the_byte_size() {
    let content = b64(&vec![b'x'; 1_000_000]);
    let original = draft(json!([{
        "filename": "big.bin", "content": content, "contentType": "application/octet-stream",
        "cid": "c1", "contentDisposition": "attachment"
    }]));
    let redacted = redact_draft_attachments_for_listing(&original);
    let attachment = &redacted["attachments"][0];
    assert_eq!(attachment["content"], "");
    assert_eq!(attachment["size"], 1_000_000);
    assert_eq!(attachment["filename"], "big.bin");
    assert_eq!(attachment["contentType"], "application/octet-stream");
    assert_eq!(attachment["cid"], "c1");
    assert_eq!(attachment["contentDisposition"], "attachment");
    assert!(redacted.to_string().len() < content.len() / 10);
    assert_eq!(
        original.attachments[0].content, content,
        "the stored draft is untouched"
    );
}

#[test]
fn listing_a_draft_without_attachments() {
    assert_eq!(
        redact_draft_attachments_for_listing(&draft(json!([])))["attachments"],
        json!([])
    );
}

#[test]
fn listing_keeps_every_other_field() {
    let original = draft(json!([{ "filename": "a.txt", "content": "aGVsbG8=" }]));
    let redacted = redact_draft_attachments_for_listing(&original);
    assert_eq!(redacted["attachments"][0]["size"], 5);
    let mut full = serde_json::to_value(&original).unwrap();
    full["attachments"] = redacted["attachments"].clone();
    assert_eq!(redacted, full);
}

#[tokio::test]
async fn list_drafts_and_get_draft_hide_attachment_bytes_unless_asked() {
    let rig = SendRig::start(&["owner@example.com"], runtime()).await;
    let content = b64(b"hello world");
    let created = rig
        .call(
            "create_draft",
            json!({ "to": "t@example.com", "subject": "S", "body": "y".repeat(2000), "syncToRemote": false,
                    "attachments": [{ "filename": "a.txt", "content": content }] }),
        )
        .await;
    assert_eq!(
        created.json["attachments"][0]["content"], "",
        "{}",
        created.text
    );
    let listed = rig.call("list_drafts", json!({})).await;
    let first = &listed.json["drafts"][0];
    assert_eq!(first["attachments"][0]["content"], "");
    assert_eq!(first["attachments"][0]["size"], 11);
    assert_eq!(first["bodyTruncated"], true);
    assert_eq!(listed.json["total"], 1);
    let plain = rig
        .call("get_draft", json!({ "draftId": created.json["id"] }))
        .await;
    assert_eq!(plain.json["attachments"][0]["content"], "");
    assert_eq!(
        plain.json["body"].as_str().unwrap().len(),
        2000,
        "get_draft keeps the whole body"
    );
    let full = rig
        .call(
            "get_draft",
            json!({ "draftId": created.json["id"], "includeAttachmentContent": true }),
        )
        .await;
    assert_eq!(full.json["attachments"][0]["content"], content);
}

// account-filter.test.mjs: drafts follow the account; a draft created with `from` lives in that account's store.
#[tokio::test]
async fn drafts_are_stored_per_account_and_listed_across_them() {
    let rig = SendRig::start(&["personal@example.com", "work@example.com"], runtime()).await;
    let personal = rig
        .call("create_draft", json!({ "to": "x@example.com", "subject": "Personal draft", "body": "b", "syncToRemote": false }))
        .await;
    let work = rig
        .call(
            "create_draft",
            json!({ "to": "x@example.com", "subject": "Work draft", "body": "b", "from": "work@example.com", "syncToRemote": false }),
        )
        .await;
    assert!(!personal.json["id"].as_str().unwrap().contains("::"));
    let work_id = work.json["id"].as_str().unwrap().to_owned();
    assert!(
        work_id.starts_with(&format!("{}::", rig.slug(1))),
        "{work_id}"
    );
    assert!(
        rig.dir(1).join("drafts.json").exists(),
        "stored in the work account's own data dir"
    );

    let subjects = |listed: &Value| {
        let mut subjects: Vec<String> = listed["drafts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["subject"].as_str().unwrap().to_owned())
            .collect();
        subjects.sort();
        subjects
    };
    assert_eq!(
        subjects(&rig.call("list_drafts", json!({})).await.json),
        ["Personal draft", "Work draft"]
    );
    assert_eq!(
        subjects(
            &rig.call("list_drafts", json!({ "account": "work@example.com" }))
                .await
                .json
        ),
        ["Work draft"]
    );
    let read = rig.call("get_draft", json!({ "draftId": work_id })).await;
    assert_eq!(read.json["subject"], "Work draft");
    assert_eq!(read.json["id"], work_id);
}
