//! send_draft and schedule_draft never deliver a draft twice, route through the account the draft's `from` names,
//! and the local draft writes respect read-only mode (reference draft-send-guards tool-level cases, the draft rows of
//! read-only-local-writes, the draft routing of multi-account-send).
#![allow(clippy::unwrap_used)]

#[path = "sending_rig.rs"]
mod rig;

use pmb_core::helpers::create_email_id;
use rig::{SendRig, Spec, mailbox, message, runtime};
use serde_json::{Value, json};

async fn create(rig: &SendRig, extra: Value) -> String {
    let mut args = json!({ "to": "someone@example.com", "subject": "Hi", "body": "body", "syncToRemote": false });
    for (key, value) in extra.as_object().unwrap() {
        args[key] = value.clone();
    }
    let created = rig.call("create_draft", args).await;
    assert!(!created.error, "{}", created.text);
    created.json["id"].as_str().unwrap().to_owned()
}

fn in_an_hour() -> String {
    (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339()
}

#[tokio::test]
async fn two_concurrent_sends_of_one_draft_reach_smtp_once() {
    let rig = SendRig::start(&["owner@example.com"], runtime()).await;
    let id = create(&rig, json!({})).await;
    let args = json!({ "draftId": id, "confirmed": true });
    let (a, b) = tokio::join!(
        rig.call("send_draft", args.clone()),
        rig.call("send_draft", args)
    );
    assert_eq!(
        [a.error, b.error].iter().filter(|e| **e).count(),
        1,
        "{} / {}",
        a.text,
        b.text
    );
    let refused = if a.error { &a } else { &b };
    assert!(
        regex::Regex::new("(?i)not sendable|already sent")
            .unwrap()
            .is_match(&refused.text),
        "{}",
        refused.text
    );
    assert_eq!(rig.sent(0).len(), 1);
    let draft = rig.call("get_draft", json!({ "draftId": id })).await;
    assert_eq!(draft.json["status"], "sent");
}

#[tokio::test]
async fn a_sent_draft_is_neither_sent_nor_scheduled_again() {
    let rig = SendRig::start(&["owner@example.com"], runtime()).await;
    let id = create(&rig, json!({})).await;
    let sent = rig
        .call("send_draft", json!({ "draftId": id, "confirmed": true }))
        .await;
    assert!(!sent.error, "{}", sent.text);
    assert_eq!(sent.json["status"], "sent");
    assert_eq!(sent.json["sentCopy"], "[sent-copy:verified]");
    let again = rig
        .call("send_draft", json!({ "draftId": id, "confirmed": true }))
        .await;
    assert!(again.text.contains("was already sent"), "{}", again.text);
    let scheduled = rig
        .call(
            "schedule_draft",
            json!({ "draftId": id, "sendAt": in_an_hour(), "confirmed": true }),
        )
        .await;
    assert!(
        scheduled.text.contains("was already sent"),
        "{}",
        scheduled.text
    );
    assert_eq!(rig.sent(0).len(), 1);
}

#[tokio::test]
async fn a_pending_scheduled_send_blocks_send_draft_and_a_second_schedule() {
    let rig = SendRig::start(&["owner@example.com"], runtime()).await;
    let id = create(&rig, json!({})).await;
    let queued = rig
        .call(
            "schedule_draft",
            json!({ "draftId": id, "sendAt": in_an_hour(), "confirmed": true }),
        )
        .await;
    assert_eq!(queued.json["queued"], true, "{}", queued.text);
    assert_eq!(queued.json["draftId"], id);
    let now = rig
        .call("send_draft", json!({ "draftId": id, "confirmed": true }))
        .await;
    assert!(
        now.text.contains("already has a pending scheduled send"),
        "{}",
        now.text
    );
    let twice = rig
        .call(
            "schedule_draft",
            json!({ "draftId": id, "sendAt": in_an_hour(), "confirmed": true }),
        )
        .await;
    assert!(
        twice.text.contains("already has a pending scheduled send"),
        "{}",
        twice.text
    );
    assert!(rig.sent(0).is_empty());
    // Once canceled, the draft can go out.
    let canceled = rig
        .call("cancel_send", json!({ "id": queued.json["id"] }))
        .await;
    assert!(!canceled.error, "{}", canceled.text);
    let sent = rig
        .call("send_draft", json!({ "draftId": id, "confirmed": true }))
        .await;
    assert!(!sent.error, "{}", sent.text);
}

#[tokio::test]
async fn schedule_draft_wants_a_future_valid_time() {
    let rig = SendRig::start(&["owner@example.com"], runtime()).await;
    let id = create(&rig, json!({})).await;
    let past = rig
        .call(
            "schedule_draft",
            json!({ "draftId": id, "sendAt": "2020-01-01T00:00:00Z", "confirmed": true }),
        )
        .await;
    assert!(
        past.text.contains("sendAt must be in the future"),
        "{}",
        past.text
    );
    let junk = rig
        .call(
            "schedule_draft",
            json!({ "draftId": id, "sendAt": "next tuesday-ish", "confirmed": true }),
        )
        .await;
    assert!(
        junk.text.contains("not a valid ISO 8601 timestamp"),
        "{}",
        junk.text
    );
}

#[tokio::test]
async fn dry_run_and_confirmation_gate_send_draft() {
    let mut runtime = runtime();
    runtime.confirm_destructive = true;
    let rig = SendRig::start(&["owner@example.com"], runtime).await;
    let id = create(&rig, json!({})).await;
    let unconfirmed = rig.call("send_draft", json!({ "draftId": id })).await;
    assert!(
        unconfirmed.text.contains("Confirmation required"),
        "{}",
        unconfirmed.text
    );
    let preview = rig
        .call("send_draft", json!({ "draftId": id, "dryRun": true }))
        .await;
    assert_eq!(preview.json["dryRun"], true, "{}", preview.text);
    assert_eq!(
        preview.json["wouldSendTo"]["to"],
        json!(["someone@example.com"])
    );
    let delete = rig.call("delete_draft", json!({ "draftId": id })).await;
    assert!(
        delete.text.contains("Confirmation required"),
        "{}",
        delete.text
    );
    assert!(rig.sent(0).is_empty());
}

#[tokio::test]
async fn send_and_schedule_need_send_permission_and_respect_the_outbound_restriction() {
    let mut no_send = runtime();
    no_send.allow_send = false;
    let rig = SendRig::start(&["owner@example.com"], no_send).await;
    let id = create(&rig, json!({})).await;
    let sent = rig
        .call("send_draft", json!({ "draftId": id, "confirmed": true }))
        .await;
    assert!(
        sent.text.contains("Send operations are disabled"),
        "{}",
        sent.text
    );

    let mut restricted = runtime();
    restricted.restrict_outbound_to_self = true;
    let rig = SendRig::start(&["owner@example.com"], restricted).await;
    let id = create(&rig, json!({})).await;
    let sent = rig
        .call("send_draft", json!({ "draftId": id, "confirmed": true }))
        .await;
    assert!(
        sent.text.contains("Cannot send to: someone@example.com"),
        "{}",
        sent.text
    );
    let scheduled = rig
        .call(
            "schedule_draft",
            json!({ "draftId": id, "sendAt": in_an_hour(), "confirmed": true }),
        )
        .await;
    assert!(
        scheduled.text.contains("Cannot send to"),
        "{}",
        scheduled.text
    );
    let to_self = create(&rig, json!({ "to": "owner+notes@example.com" })).await;
    let ok = rig
        .call(
            "send_draft",
            json!({ "draftId": to_self, "confirmed": true }),
        )
        .await;
    assert!(!ok.error, "{}", ok.text);
}

// multi-account-send: a draft stored on the primary whose `from` is another configured account goes out through
// that account's SMTP connection; the draft stays where it is.
#[tokio::test]
async fn send_draft_goes_through_the_account_the_draft_from_names() {
    let rig = SendRig::start(&["owner@example.com", "alias@example.com"], runtime()).await;
    let id = create(&rig, json!({})).await;
    let updated = rig
        .call(
            "update_draft",
            json!({ "draftId": id, "from": "alias@example.com", "syncToRemote": false }),
        )
        .await;
    assert!(!updated.error, "{}", updated.text);
    let sent = rig
        .call("send_draft", json!({ "draftId": id, "confirmed": true }))
        .await;
    assert!(!sent.error, "{}", sent.text);
    assert!(
        rig.sent(0).is_empty(),
        "not through the primary's connection"
    );
    assert_eq!(rig.sent(1).len(), 1);
    assert_eq!(rig.sent(1)[0].from.as_deref(), Some("alias@example.com"));
    assert_eq!(sent.json["draftId"], id, "the draft keeps its (primary) id");
}

#[tokio::test]
async fn schedule_draft_queues_on_the_account_the_draft_from_names() {
    let rig = SendRig::start(&["owner@example.com", "alias@example.com"], runtime()).await;
    let id = create(&rig, json!({ "from": "alias@example.com" })).await;
    assert!(
        id.starts_with(&format!("{}::", rig.slug(1))),
        "stored by the alias account: {id}"
    );
    let queued = rig
        .call(
            "schedule_draft",
            json!({ "draftId": id, "sendAt": in_an_hour(), "confirmed": true }),
        )
        .await;
    assert!(!queued.error, "{}", queued.text);
    assert!(
        queued.json["id"]
            .as_str()
            .unwrap()
            .starts_with(&format!("{}::", rig.slug(1)))
    );
    let listed = rig
        .call(
            "list_scheduled_sends",
            json!({ "account": "alias@example.com" }),
        )
        .await;
    assert_eq!(listed.json["total"], 1, "{}", listed.text);
    assert_eq!(listed.json["items"][0]["kind"], "scheduled_send");
}

// read-only-local-writes.test.mjs: local draft writes are mailbox writes too.
#[tokio::test]
async fn read_only_mode_stops_every_local_draft_write() {
    let mut read_only = runtime();
    read_only.read_only = true;
    let rig = SendRig::build(
        vec![Spec::new(
            "owner@example.com",
            mailbox(vec![message(1, "Hello", "ann@example.com")]),
        )],
        read_only,
    )
    .await;
    let email_id = create_email_id("INBOX", 1, Some("1"));
    for (tool, args) in [
        (
            "create_draft",
            json!({ "subject": "hi", "body": "hi", "syncToRemote": false }),
        ),
        (
            "create_reply_draft",
            json!({ "emailId": email_id, "body": "thanks", "syncToRemote": false }),
        ),
        (
            "create_forward_draft",
            json!({ "emailId": email_id, "to": "bob@example.com", "syncToRemote": false }),
        ),
        (
            "update_draft",
            json!({ "draftId": "does-not-exist", "subject": "renamed" }),
        ),
        (
            "delete_draft",
            json!({ "draftId": "does-not-exist", "confirmed": true }),
        ),
        (
            "create_thread_reply_draft",
            json!({ "threadId": "thread-1", "body": "thanks", "syncToRemote": false }),
        ),
        ("cancel_send", json!({ "id": "does-not-exist" })),
    ] {
        let answer = rig.call(tool, args).await;
        assert!(
            answer.error && answer.text.contains("read-only mode"),
            "{tool}: {}",
            answer.text
        );
    }
    assert!(
        !rig.dir(0).join("drafts.json").exists(),
        "nothing was written"
    );
}

#[tokio::test]
async fn without_read_only_the_same_calls_pass_the_gate() {
    let rig = SendRig::build(
        vec![Spec::new(
            "owner@example.com",
            mailbox(vec![message(1, "Hello", "ann@example.com")]),
        )],
        runtime(),
    )
    .await;
    let email_id = create_email_id("INBOX", 1, Some("1"));
    for (tool, args) in [
        (
            "create_draft",
            json!({ "subject": "hi", "body": "hi", "syncToRemote": false }),
        ),
        (
            "create_reply_draft",
            json!({ "emailId": email_id, "body": "thanks", "syncToRemote": false }),
        ),
        (
            "create_forward_draft",
            json!({ "emailId": email_id, "to": "bob@example.com", "syncToRemote": false }),
        ),
        (
            "update_draft",
            json!({ "draftId": "does-not-exist", "subject": "renamed" }),
        ),
        (
            "delete_draft",
            json!({ "draftId": "does-not-exist", "confirmed": true }),
        ),
        ("cancel_send", json!({ "id": "does-not-exist" })),
    ] {
        let answer = rig.call(tool, args).await;
        assert!(
            !answer.text.contains("read-only mode"),
            "{tool}: {}",
            answer.text
        );
    }
}
