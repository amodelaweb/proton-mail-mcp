//! The gates every send and draft write passes (reference send-test-email-guards, dry-run-confirmation,
//! outbound-restriction-consolidation, read-only-local-writes).
#![allow(clippy::unwrap_used)]

#[path = "sending_rig.rs"]
mod rig;

use pmb_core::helpers::create_email_id;
use pmb_core::types::ProtonRuntimeConfig;
use pmb_mail::testing::fake_smtp::FakeSmtpOptions;
use rig::{SendRig, Spec, mailbox, message, runtime};
use serde_json::{Value, json};

const OWNER: &str = "owner@example.com";

fn inbox_id() -> String {
    create_email_id("INBOX", 1, Some("1"))
}

async fn rig_from(from: &str, change: impl FnOnce(&mut ProtonRuntimeConfig)) -> SendRig {
    let mut runtime = runtime();
    change(&mut runtime);
    SendRig::build(
        vec![Spec::new(OWNER, mailbox(vec![message(1, "Hello", from)]))],
        runtime,
    )
    .await
}

// ---- send-test-email-guards.test.mjs ----

fn guarded(runtime: &mut ProtonRuntimeConfig) {
    runtime.confirm_destructive = true;
    runtime.restrict_outbound_to_self = true;
}

#[tokio::test]
async fn send_test_email_without_confirmation_stops_before_smtp() {
    let rig = rig_from("ann@example.com", guarded).await;
    let answer = rig
        .call("send_test_email", json!({ "to": "external@evil.example" }))
        .await;
    assert!(answer.error);
    assert!(
        answer.text.contains("Confirmation required"),
        "{}",
        answer.text
    );
    assert!(rig.sent(0).is_empty());
}

#[tokio::test]
async fn send_test_email_confirmed_to_an_external_recipient_is_still_restricted() {
    let rig = rig_from("ann@example.com", guarded).await;
    let answer = rig
        .call(
            "send_test_email",
            json!({ "to": "external@evil.example", "confirmed": true }),
        )
        .await;
    assert!(answer.error);
    assert!(
        answer.text.contains("RESTRICT_OUTBOUND_TO_SELF"),
        "{}",
        answer.text
    );
    assert!(rig.sent(0).is_empty());
}

#[tokio::test]
async fn send_test_email_confirmed_to_self_goes_out() {
    let rig = rig_from("ann@example.com", guarded).await;
    let answer = rig
        .call("send_test_email", json!({ "to": OWNER, "confirmed": true }))
        .await;
    assert!(!answer.error, "{}", answer.text);
    assert_eq!(rig.sent(0).len(), 1);
    assert!(answer.json["messageId"].as_str().unwrap().starts_with('<'));
}

// ---- dry-run-confirmation.test.mjs ----

#[tokio::test]
async fn a_dry_run_previews_without_the_confirmation_a_real_send_needs() {
    let rig = rig_from("ann@example.com", |r| r.confirm_destructive = true).await;
    let args = json!({ "to": "a@example.com", "subject": "s", "body": "b" });
    let real = rig.call("send_email", args.clone()).await;
    assert!(real.error);
    assert!(
        real.text.contains("Confirmation required"),
        "the real call still asks"
    );
    let mut dry_args = args;
    dry_args["dryRun"] = json!(true);
    let dry = rig.call("send_email", dry_args).await;
    assert!(!dry.error, "{}", dry.text);
    assert_eq!(dry.json["dryRun"], true);
    assert!(rig.sent(0).is_empty());
}

// ---- outbound-restriction-consolidation.test.mjs: a "+tag" self address passes RESTRICT_OUTBOUND_TO_SELF ----

async fn restricted() -> SendRig {
    rig_from("owner+tag@example.com", |r| {
        r.restrict_outbound_to_self = true
    })
    .await
}

#[tokio::test]
async fn send_email_allows_a_tag_alias_of_self() {
    let rig = restricted().await;
    let answer = rig
        .call(
            "send_email",
            json!({ "to": "owner+tag@example.com", "subject": "hi", "body": "hi", "dryRun": true }),
        )
        .await;
    assert_eq!(answer.json["dryRun"], true, "{}", answer.text);
}

#[tokio::test]
async fn reply_tools_and_forward_allow_a_tag_alias_of_self() {
    let rig = restricted().await;
    for (tool, mut args) in [
        ("reply_to_email", json!({ "body": "thanks" })),
        ("reply_all_email", json!({ "body": "thanks" })),
        ("forward_email", json!({ "to": "owner+tag@example.com" })),
    ] {
        args["emailId"] = json!(inbox_id());
        args["dryRun"] = json!(true);
        let answer = rig.call(tool, args).await;
        assert_eq!(
            answer.json["wouldSendTo"]["to"],
            json!(["owner+tag@example.com"]),
            "{tool}: {}",
            answer.text
        );
    }
}

#[tokio::test]
async fn send_email_to_a_stranger_is_refused_when_restricted() {
    let rig = restricted().await;
    let answer = rig
        .call(
            "send_email",
            json!({ "to": "stranger@example.com", "subject": "hi", "body": "hi", "dryRun": true }),
        )
        .await;
    assert!(answer.error);
    assert!(
        answer
            .text
            .contains("RESTRICT_OUTBOUND_TO_SELF is enabled. Cannot send to: stranger@example.com"),
        "{}",
        answer.text
    );
}

async fn tag_draft(rig: &SendRig) -> Value {
    let created = rig
        .call(
            "create_draft",
            json!({ "to": "owner+tag@example.com", "subject": "hi", "body": "hi", "syncToRemote": false }),
        )
        .await;
    assert!(!created.error, "{}", created.text);
    created.json["id"].clone()
}

#[tokio::test]
async fn send_draft_allows_a_draft_to_a_tag_alias_of_self() {
    let rig = restricted().await;
    let id = tag_draft(&rig).await;
    let answer = rig
        .call("send_draft", json!({ "draftId": id, "dryRun": true }))
        .await;
    assert_eq!(answer.json["dryRun"], true, "{}", answer.text);
    assert_eq!(
        answer.json["wouldSendTo"]["to"],
        json!(["owner+tag@example.com"])
    );
}

#[tokio::test]
async fn schedule_draft_allows_a_draft_to_a_tag_alias_of_self() {
    let rig = restricted().await;
    let id = tag_draft(&rig).await;
    let send_at = pmb_core::js::iso_string(chrono::Utc::now() + chrono::Duration::seconds(60));
    let answer = rig
        .call(
            "schedule_draft",
            json!({ "draftId": id, "sendAt": send_at }),
        )
        .await;
    assert_eq!(answer.json["queued"], true, "{}", answer.text);
}

// ---- read-only-local-writes.test.mjs (this module's tools) and the send switch ----

fn local_write_cases() -> Vec<(&'static str, Value)> {
    vec![
        (
            "create_draft",
            json!({ "subject": "hi", "body": "hi", "syncToRemote": false }),
        ),
        (
            "create_reply_draft",
            json!({ "emailId": inbox_id(), "body": "thanks", "syncToRemote": false }),
        ),
        (
            "create_forward_draft",
            json!({ "emailId": inbox_id(), "to": "bob@example.com", "syncToRemote": false }),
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
        (
            "create_thread_reply_draft",
            json!({ "threadId": "thread-1", "body": "thanks", "syncToRemote": false }),
        ),
    ]
}

#[tokio::test]
async fn local_writes_are_refused_in_read_only_mode() {
    let rig = rig_from("ann@example.com", |r| r.read_only = true).await;
    for (tool, args) in local_write_cases() {
        let answer = rig.call(tool, args).await;
        assert!(answer.error, "{tool}");
        assert!(
            answer.text.to_lowercase().contains("read-only mode"),
            "{tool}: {}",
            answer.text
        );
    }
}

#[tokio::test]
async fn local_writes_pass_the_read_only_gate_when_it_is_off() {
    let rig = rig_from("ann@example.com", |_| {}).await;
    // create_thread_reply_draft resolves its thread past the gate; the reference leaves that half out too.
    for (tool, args) in local_write_cases()
        .into_iter()
        .filter(|(tool, _)| *tool != "create_thread_reply_draft")
    {
        let answer = rig.call(tool, args).await;
        assert!(
            !answer.text.to_lowercase().contains("read-only mode"),
            "{tool}: {}",
            answer.text
        );
    }
}

#[tokio::test]
async fn every_send_tool_is_refused_when_sending_is_off_or_read_only() {
    for change in [
        (|r: &mut ProtonRuntimeConfig| r.allow_send = false) as fn(&mut ProtonRuntimeConfig),
        |r: &mut ProtonRuntimeConfig| r.read_only = true,
    ] {
        let rig = rig_from("ann@example.com", change).await;
        for (tool, args) in [
            (
                "send_email",
                json!({ "to": "bob@example.com", "subject": "s", "body": "b" }),
            ),
            (
                "reply_to_email",
                json!({ "emailId": inbox_id(), "body": "b" }),
            ),
            (
                "reply_all_email",
                json!({ "emailId": inbox_id(), "body": "b" }),
            ),
            (
                "forward_email",
                json!({ "emailId": inbox_id(), "to": "bob@example.com" }),
            ),
            ("send_test_email", json!({ "to": OWNER })),
            ("send_draft", json!({ "draftId": "x" })),
            (
                "schedule_draft",
                json!({ "draftId": "x", "sendAt": "2099-01-01T00:00:00Z" }),
            ),
        ] {
            let answer = rig.call(tool, args).await;
            assert!(answer.error, "{tool}");
            assert!(
                answer.text.contains("Send operations are disabled"),
                "{tool}: {}",
                answer.text
            );
        }
        assert!(rig.sent(0).is_empty());
    }
}

#[tokio::test]
async fn a_rejected_recipient_is_reported_not_hidden() {
    let mut spec = Spec::new(OWNER, mailbox(Vec::new()));
    spec.smtp = FakeSmtpOptions {
        reject_rcpt: vec!["gone@example.com".into()],
        ..FakeSmtpOptions::default()
    };
    let rig = SendRig::build(vec![spec], runtime()).await;
    let answer = rig
        .call(
            "send_email",
            json!({ "to": ["bob@example.com", "gone@example.com"], "subject": "s", "body": "b" }),
        )
        .await;
    assert!(!answer.error, "{}", answer.text);
    assert_eq!(answer.json["accepted"], json!(["bob@example.com"]));
    assert_eq!(answer.json["rejected"], json!(["gone@example.com"]));
}
