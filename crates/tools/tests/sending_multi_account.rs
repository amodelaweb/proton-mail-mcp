//! `from` routing across accounts (reference multi-account-send.test.mjs, end to end): a `from` naming a configured
//! account sends through that account's own SMTP login (Bridge's Split Addresses); any other `from` is a header on
//! the primary's connection.
#![allow(clippy::unwrap_used)]

#[path = "sending_rig.rs"]
mod rig;

use pmb_core::helpers::create_email_id;
use rig::{SendRig, Spec, data_text, mailbox, message, runtime};
use serde_json::json;

async fn two_accounts() -> SendRig {
    SendRig::build(
        vec![
            Spec::new("owner@example.com", mailbox(Vec::new())),
            Spec::new(
                "alias@example.com",
                mailbox(vec![message(1, "Hello", "ann@example.com")]),
            ),
        ],
        runtime(),
    )
    .await
}

#[tokio::test]
async fn a_from_naming_another_account_sends_through_that_accounts_smtp() {
    let rig = two_accounts().await;
    let answer = rig
        .call(
            "send_email",
            json!({ "to": "bob@example.com", "subject": "s", "body": "b", "from": "ALIAS@example.com" }),
        )
        .await;
    assert!(!answer.error, "{}", answer.text);
    assert!(rig.sent(0).is_empty(), "not the primary's connection");
    let sent = rig.sent(1);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].auth.as_ref().unwrap().user, "alias@example.com");
    assert_eq!(
        answer.json["sentCopy"], "[sent-copy:verified]",
        "checked in that account's own Sent"
    );
}

#[tokio::test]
async fn a_from_that_is_no_account_is_a_header_on_the_primary() {
    let rig = two_accounts().await;
    let answer = rig
        .call(
            "send_email",
            json!({ "to": "bob@example.com", "subject": "s", "body": "b", "from": "other@example.com" }),
        )
        .await;
    assert!(!answer.error, "{}", answer.text);
    let sent = rig.sent(0);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].auth.as_ref().unwrap().user, "owner@example.com");
    assert!(data_text(&sent[0]).contains("other@example.com"));
    assert!(rig.sent(1).is_empty());
}

#[tokio::test]
async fn a_reply_reads_and_sends_through_the_account_of_its_email_id() {
    let rig = two_accounts().await;
    let id = format!(
        "{}::{}",
        rig.slug(1),
        create_email_id("INBOX", 1, Some("1"))
    );
    let answer = rig
        .call("reply_to_email", json!({ "emailId": id, "body": "thanks" }))
        .await;
    assert!(!answer.error, "{}", answer.text);
    assert_eq!(answer.json["repliedTo"], id);
    assert!(rig.sent(0).is_empty());
    assert_eq!(rig.sent(1).len(), 1);
    assert_eq!(rig.sent(1)[0].rcpt, ["ann@example.com"]);
}

#[tokio::test]
async fn an_undo_window_queues_on_the_sending_accounts_own_queue() {
    let mut runtime = runtime();
    runtime.send_delay_seconds = 60;
    let rig = SendRig::start(&["owner@example.com", "alias@example.com"], runtime).await;
    let answer = rig
        .call(
            "send_email",
            json!({ "to": "bob@example.com", "subject": "s", "body": "b", "from": "alias@example.com" }),
        )
        .await;
    let id = answer.json["id"].as_str().unwrap().to_owned();
    assert!(id.starts_with(&format!("{}::", rig.slug(1))), "{id}");
    let canceled = rig.call("cancel_send", json!({ "id": id })).await;
    assert!(!canceled.error, "{}", canceled.text);
    assert_eq!(canceled.json["id"], id);
    assert_eq!(canceled.json["status"], "canceled");
}
