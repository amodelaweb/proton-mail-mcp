//! A forward reads its original once, attachments included; its audit entry covers the whole call; and a send whose
//! original took too long to read is given up before SMTP.
#![allow(clippy::unwrap_used)]

#[path = "sending_rig.rs"]
mod rig;

use base64::Engine;
use pmb_core::helpers::create_email_id;
use pmb_mail::testing::fake_bridge::{FakeFolder, message_from_source};
use rig::{SendRig, Spec, data_text, mailbox, runtime};
use serde_json::{Value, json};

const ADDRESS: &str = "owner@example.com";

/// "Numbers" from Ann with three attachments.
fn original() -> Vec<u8> {
    let mut lines: Vec<String> = vec![
        "From: Ann <ann@example.com>".into(),
        format!("To: {ADDRESS}"),
        "Subject: Numbers".into(),
        "Date: Fri, 20 Nov 2026 10:00:00 +0000".into(),
        "Message-ID: <numbers@example.com>".into(),
        "MIME-Version: 1.0".into(),
        "Content-Type: multipart/mixed; boundary=\"b1\"".into(),
        String::new(),
        "--b1".into(),
        "Content-Type: text/plain; charset=utf-8".into(),
        String::new(),
        "See attached.".into(),
    ];
    for name in ["one.pdf", "two.pdf", "three.pdf"] {
        lines.extend([
            "--b1".into(),
            format!("Content-Type: application/pdf; name=\"{name}\""),
            format!("Content-Disposition: attachment; filename=\"{name}\""),
            "Content-Transfer-Encoding: base64".into(),
            String::new(),
            base64::engine::general_purpose::STANDARD.encode(format!("%PDF {name}")),
        ]);
    }
    lines.extend(["--b1--".into(), String::new()]);
    lines.join("\r\n").into_bytes()
}

/// INBOX and All Mail each hold the message as UID 1.
async fn rig() -> SendRig {
    let mut folders = mailbox(vec![message_from_source(
        1,
        &original(),
        Vec::new(),
        chrono::Utc::now(),
    )]);
    folders.push((
        "All Mail".into(),
        FakeFolder::new(
            9,
            vec![message_from_source(
                1,
                &original(),
                Vec::new(),
                chrono::Utc::now(),
            )],
        )
        .special("\\All"),
    ));
    let mut runtime = runtime();
    runtime.allow_remote_draft_sync = false;
    SendRig::build(vec![Spec::new(ADDRESS, folders)], runtime).await
}

fn full_reads(rig: &SendRig) -> usize {
    rig.bridges[0]
        .commands()
        .iter()
        .filter(|command| command.contains("BODY.PEEK[]"))
        .count()
}

async fn last_audit(rig: &SendRig, tool: &str) -> Value {
    let logs = rig.call("get_audit_logs", json!({})).await;
    logs.json
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|entry| entry["tool"] == tool)
        .cloned()
        .unwrap_or_else(|| panic!("no {tool} entry: {}", logs.text))
}

#[tokio::test]
async fn a_forward_with_three_attachments_reads_the_original_once() {
    let rig = rig().await;
    let answer = rig
        .call(
            "forward_email",
            json!({ "emailId": create_email_id("INBOX", 1, Some("1")), "to": "bob@example.com", "body": "FYI" }),
        )
        .await;
    assert!(!answer.error, "{}", answer.text);
    let data = data_text(&rig.sent(0)[0]);
    for name in ["one.pdf", "two.pdf", "three.pdf"] {
        assert!(data.contains(name), "{name} missing: {data}");
    }
    assert_eq!(full_reads(&rig), 1, "{:?}", rig.bridges[0].commands());

    let draft = rig
        .call(
            "create_forward_draft",
            json!({ "emailId": create_email_id("INBOX", 1, Some("1")), "to": "bob@example.com" }),
        )
        .await;
    assert!(!draft.error, "{}", draft.text);
    assert_eq!(
        draft.json["attachments"].as_array().map(Vec::len),
        Some(3),
        "{}",
        draft.text
    );
    assert_eq!(full_reads(&rig), 2, "the draft read it once more, once");
}

#[tokio::test]
async fn a_forward_whose_original_took_too_long_sends_nothing_and_its_audit_covers_the_read() {
    let rig = rig().await;
    // All Mail's opening, as slow as a very large view's: the read answers, past the budget before SMTP.
    let delay = pmb_tools::sending::PRE_SEND_BUDGET_MS + 1_000;
    rig.bridges[0].delay_next("EXAMINE \"ALL MAIL\"", delay);
    let answer = rig
        .call(
            "forward_email",
            json!({ "emailId": create_email_id("All Mail", 1, Some("9")), "to": "bob@example.com", "body": "FYI" }),
        )
        .await;
    assert!(answer.error, "{}", answer.text);
    assert!(
        answer
            .text
            .contains("Nothing was sent: reading the original took too long"),
        "{}",
        answer.text
    );
    assert!(rig.sent(0).is_empty(), "nothing reached SMTP");
    let entry = last_audit(&rig, "forward_email").await;
    assert_eq!(entry["status"], "error", "{entry}");
    assert!(
        entry["durationMs"].as_u64().unwrap() >= delay,
        "the audit entry covers the read: {entry}"
    );
}
