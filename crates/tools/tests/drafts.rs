//! The draft tools against fake Bridge and SMTP servers (reference send-draft-unknown-outcome.test.mjs and the draft
//! halves of the tool tests).
#![allow(clippy::unwrap_used)]

#[path = "sending_rig.rs"]
mod rig;

use pmb_mail::testing::fake_smtp::FakeSmtpOptions;
use rig::{SendRig, Spec, mailbox, runtime};
use serde_json::json;

async fn new_draft(rig: &SendRig, extra: serde_json::Value) -> String {
    let mut args = json!({ "to": "pat@client.example", "subject": "Offer", "body": "Hello", "syncToRemote": false });
    if let Some(extra) = extra.as_object() {
        for (key, value) in extra {
            args[key] = value.clone();
        }
    }
    let created = rig.call("create_draft", args).await;
    assert!(!created.error, "{}", created.text);
    created.json["id"].as_str().unwrap().to_owned()
}

// send-draft-unknown-outcome.test.mjs: a definite rejection makes the draft sendable again; a dropped connection
// after the data does not.
#[tokio::test]
async fn a_rejected_send_reverts_the_draft_so_it_can_be_sent_again() {
    let mut spec = Spec::new("owner@example.com", mailbox(Vec::new()));
    spec.smtp = FakeSmtpOptions {
        reject_rcpt: vec!["pat@client.example".into()],
        ..FakeSmtpOptions::default()
    };
    let rig = SendRig::build(vec![spec], runtime()).await;
    let rejected = new_draft(&rig, json!({})).await;
    let first = rig
        .call(
            "send_draft",
            json!({ "draftId": rejected, "confirmed": true }),
        )
        .await;
    assert!(first.error, "{}", first.text);
    assert!(first.text.contains("550"), "{}", first.text);
    let draft = rig.call("get_draft", json!({ "draftId": rejected })).await;
    assert_eq!(
        draft.json["status"], "draft",
        "a definite rejection makes the draft sendable again"
    );
}

#[tokio::test]
async fn a_connection_dropped_during_data_leaves_the_draft_locked() {
    let mut spec = Spec::new("owner@example.com", mailbox(Vec::new()));
    spec.cut_after = Some(200_000);
    let rig = SendRig::build(vec![spec], runtime()).await;
    // Big enough that the cut lands in the middle of DATA.
    let attachment = base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        vec![7u8; 600_000],
    );
    let unsure = new_draft(
        &rig,
        json!({ "attachments": [{ "filename": "big.bin", "content": attachment }] }),
    )
    .await;
    let first = rig
        .call(
            "send_draft",
            json!({ "draftId": unsure, "confirmed": true }),
        )
        .await;
    assert!(first.error);
    assert!(
        first
            .text
            .contains("Check the Sent folder before sending again"),
        "{}",
        first.text
    );
    let before = rig.sent(0).len();
    let second = rig
        .call(
            "send_draft",
            json!({ "draftId": unsure, "confirmed": true }),
        )
        .await;
    assert!(second.error, "the draft is locked: a retry is refused");
    assert_eq!(
        rig.sent(0).len(),
        before,
        "nothing was handed to SMTP the second time"
    );
    let draft = rig.call("get_draft", json!({ "draftId": unsure })).await;
    assert_eq!(draft.json["status"], "sending");
}
