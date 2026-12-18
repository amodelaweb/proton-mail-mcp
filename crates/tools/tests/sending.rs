//! The sending tools against fake Bridge and SMTP servers: send_email, reply_to_email, reply_all_email, forward_email,
//! cancel_send (reference reply-forward-undo-send.test.mjs and the send halves of the tool tests).
#![allow(clippy::unwrap_used)]

#[path = "sending_rig.rs"]
mod rig;

use pmb_core::helpers::create_email_id;
use rig::{SendRig, Spec, data_text, mailbox, message, runtime};
use serde_json::json;

fn inbox_id(uid: u32) -> String {
    create_email_id("INBOX", uid, Some("1"))
}

async fn one_account(send_delay_seconds: u32) -> SendRig {
    let mut runtime = runtime();
    runtime.send_delay_seconds = send_delay_seconds;
    SendRig::build(
        vec![Spec::new(
            "owner@example.com",
            mailbox(vec![message(1, "Hello", "ann@example.com")]),
        )],
        runtime,
    )
    .await
}

#[tokio::test]
async fn send_email_goes_out_and_its_copy_in_sent_is_verified() {
    let rig = one_account(0).await;
    let answer = rig
        .call(
            "send_email",
            json!({ "to": "bob@example.com", "subject": "Hi", "body": "Hello Bob" }),
        )
        .await;
    assert!(!answer.error, "{}", answer.text);
    assert_eq!(answer.json["accepted"], json!(["bob@example.com"]));
    assert_eq!(answer.json["sentCopy"], "[sent-copy:verified]");
    let sent = rig.sent(0);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].rcpt, ["bob@example.com"]);
    assert!(data_text(&sent[0]).contains("Hello Bob"));
}

// reply-forward-undo-send.test.mjs: PROTONMAIL_SEND_DELAY_SECONDS covers replies and forwards too.
async fn queues_and_cancels(tool: &str, args: serde_json::Value) {
    let rig = one_account(60).await;
    let answer = rig.call(tool, args).await;
    assert_eq!(answer.json["queued"], true, "{}", answer.text);
    assert!(
        rig.sent(0).is_empty(),
        "no SMTP call before the window elapses"
    );
    let listed = rig.call("list_scheduled_sends", json!({})).await;
    let record = &listed.json["items"][0];
    assert_eq!(record["status"], "pending");
    assert_eq!(record["kind"], "undo_send");
    if tool != "forward_email" {
        assert_eq!(
            record["payload"]["inReplyTo"], "<m1@fake.bridge>",
            "threading survives the queue"
        );
    }
    let canceled = rig
        .call("cancel_send", json!({ "id": answer.json["id"] }))
        .await;
    assert!(
        canceled.text.to_lowercase().contains("cancel"),
        "{}",
        canceled.text
    );
    let listed = rig.call("list_scheduled_sends", json!({})).await;
    assert_eq!(listed.json["items"][0]["status"], "canceled");
}

async fn zero_window_sends_now(tool: &str, mut args: serde_json::Value) {
    let rig = one_account(60).await;
    args["undoWindowSeconds"] = json!(0);
    let answer = rig.call(tool, args).await;
    assert!(!answer.error, "{}", answer.text);
    assert_eq!(rig.sent(0).len(), 1);
}

#[tokio::test]
async fn reply_to_email_queues_with_a_delay_and_can_be_canceled() {
    queues_and_cancels(
        "reply_to_email",
        json!({ "emailId": inbox_id(1), "body": "thanks" }),
    )
    .await;
}

#[tokio::test]
async fn reply_all_email_queues_with_a_delay_and_can_be_canceled() {
    queues_and_cancels(
        "reply_all_email",
        json!({ "emailId": inbox_id(1), "body": "thanks" }),
    )
    .await;
}

#[tokio::test]
async fn forward_email_queues_with_a_delay_and_can_be_canceled() {
    queues_and_cancels(
        "forward_email",
        json!({ "emailId": inbox_id(1), "to": "bob@example.com", "body": "fyi" }),
    )
    .await;
}

#[tokio::test]
async fn reply_to_email_with_a_zero_window_sends_immediately() {
    zero_window_sends_now(
        "reply_to_email",
        json!({ "emailId": inbox_id(1), "body": "thanks" }),
    )
    .await;
}

#[tokio::test]
async fn reply_all_email_with_a_zero_window_sends_immediately() {
    zero_window_sends_now(
        "reply_all_email",
        json!({ "emailId": inbox_id(1), "body": "thanks" }),
    )
    .await;
}

#[tokio::test]
async fn forward_email_with_a_zero_window_sends_immediately() {
    zero_window_sends_now(
        "forward_email",
        json!({ "emailId": inbox_id(1), "to": "bob@example.com", "body": "fyi" }),
    )
    .await;
}

#[tokio::test]
async fn without_a_delay_reply_to_email_sends_immediately() {
    let rig = one_account(0).await;
    let answer = rig
        .call(
            "reply_to_email",
            json!({ "emailId": inbox_id(1), "body": "thanks" }),
        )
        .await;
    assert!(!answer.error, "{}", answer.text);
    let sent = rig.sent(0);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].rcpt, ["ann@example.com"]);
    let data = data_text(&sent[0]);
    assert!(data.contains("Subject: Re: Hello"), "{data}");
    assert!(data.contains("In-Reply-To: <m1@fake.bridge>"), "{data}");
    assert_eq!(answer.json["repliedTo"], inbox_id(1));
}

// Production: a reply whose read of the original timed out was sent again by the agent as a new email, which lost the
// thread and the quote. The error says nothing went out and to retry the same tool.
#[tokio::test]
async fn a_reply_or_forward_whose_original_cannot_be_read_says_nothing_was_sent_and_to_retry_it() {
    let thread = "would leave the thread and drop the quoted original.";
    let forward = "would drop the original message and its attachments.";
    for (tool, args, expected) in [
        (
            "reply_to_email",
            json!({ "body": "thanks" }),
            format!("Nothing was sent. Retry reply_to_email; sending a new email instead {thread}"),
        ),
        (
            "reply_all_email",
            json!({ "body": "thanks" }),
            format!(
                "Nothing was sent. Retry reply_all_email; sending a new email instead {thread}"
            ),
        ),
        (
            "forward_email",
            json!({ "to": "bob@example.com", "body": "fyi" }),
            format!("Nothing was sent. Retry forward_email; sending a new email instead {forward}"),
        ),
        (
            "create_reply_draft",
            json!({ "body": "thanks" }),
            format!(
                "No draft was saved. Retry create_reply_draft; drafting a new email instead {thread}"
            ),
        ),
        (
            "create_forward_draft",
            json!({ "to": "bob@example.com", "body": "fyi" }),
            format!(
                "No draft was saved. Retry create_forward_draft; drafting a new email instead {forward}"
            ),
        ),
    ] {
        let rig = one_account(0).await;
        rig.bridges[0].fail_next("UID FETCH", "NO fetch broke");
        let mut args = args;
        args["emailId"] = json!(inbox_id(1));
        let answer = rig.call(tool, args).await;
        assert!(answer.error, "{tool}: {}", answer.text);
        assert!(
            answer.text.contains("fetch broke"),
            "{tool}: {}",
            answer.text
        );
        assert!(answer.text.contains(&expected), "{tool}: {}", answer.text);
        assert!(rig.sent(0).is_empty(), "{tool}");
    }
}

// An SMTP timeout used to come back as an error although the message may have gone out, and the agent sent it again.
// The send is now looked for in Sent by the Message-ID it was given before SMTP.

async fn send_with(spec: Spec, socket_timeout_ms: u64, body: &str) -> (SendRig, rig::Answer) {
    let rig = SendRig::build(vec![spec], runtime()).await;
    rig.dispatcher
        .context()
        .accounts
        .primary()
        .smtp
        .set_socket_timeout(std::time::Duration::from_millis(socket_timeout_ms));
    let answer = rig
        .call(
            "send_email",
            json!({ "to": "bob@example.com", "subject": "Hi", "body": body, "confirmed": true }),
        )
        .await;
    (rig, answer)
}

#[tokio::test]
async fn a_send_the_server_answers_too_late_is_found_in_sent_and_reported_sent() {
    let mut spec = Spec::new("owner@example.com", mailbox(Vec::new()));
    spec.smtp.data_reply_delay_ms = 3_000;
    let (rig, answer) = send_with(spec, 500, "Hello Bob").await;
    assert!(!answer.error, "{}", answer.text);
    assert_eq!(
        answer.json["sentCopy"], "[sent-copy:verified]",
        "{}",
        answer.text
    );
    assert_eq!(answer.json["accepted"], json!(["bob@example.com"]));
    let sent = rig.sent(0);
    assert_eq!(sent.len(), 1, "sent once, never again");
    assert!(data_text(&sent[0]).contains(answer.json["messageId"].as_str().unwrap()));
}

#[tokio::test]
async fn a_send_dropped_during_its_data_and_not_in_sent_is_unconfirmed_not_failed() {
    let mut spec = Spec::new("owner@example.com", mailbox(Vec::new()));
    // Big enough that the cut lands in the middle of DATA.
    spec.cut_after = Some(200_000);
    let (rig, answer) = send_with(spec, 120_000, &"x".repeat(600_000)).await;
    assert!(!answer.error, "{}", answer.text);
    assert_eq!(answer.json["sent"], "unconfirmed", "{}", answer.text);
    assert!(
        answer.text.contains("check Sent for Message-ID"),
        "{}",
        answer.text
    );
    assert!(rig.sent(0).is_empty());
}

#[tokio::test]
async fn a_send_refused_before_its_data_is_a_plain_error() {
    let mut spec = Spec::new("owner@example.com", mailbox(Vec::new()));
    spec.smtp.reject_rcpt = vec!["bob@example.com".into()];
    let (rig, answer) = send_with(spec, 120_000, "Hello Bob").await;
    assert!(answer.error, "{}", answer.text);
    assert!(answer.text.contains("rejected"), "{}", answer.text);
    assert!(!answer.text.contains("unconfirmed"), "{}", answer.text);
    assert!(rig.sent(0).is_empty());
}
