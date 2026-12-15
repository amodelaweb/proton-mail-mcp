//! respond_to_invite against the fake servers (reference respond-to-invite.test.mjs; the MIME of the reply is checked
//! in pmb-mail's smtp tests).
#![allow(clippy::unwrap_used)]

#[path = "sending_rig.rs"]
mod rig;

use base64::Engine;
use pmb_core::helpers::create_email_id;
use pmb_core::types::ProtonRuntimeConfig;
use pmb_mail::testing::fake_bridge::message_from_source;
use rig::{SendRig, Spec, data_text, mailbox, runtime};
use serde_json::{Value, json};

fn ics(attendee: &str, method: &str, organizer: &str) -> String {
    [
        "BEGIN:VCALENDAR".to_owned(),
        "VERSION:2.0".into(),
        format!("METHOD:{method}"),
        "BEGIN:VEVENT".into(),
        "UID:evt-1@example.com".into(),
        "SEQUENCE:1".into(),
        "DTSTART:20261015T090000Z".into(),
        "DTEND:20261015T100000Z".into(),
        "SUMMARY:Quarterly planning".into(),
        format!("ORGANIZER;CN=Anna:mailto:{organizer}"),
        format!("ATTENDEE;PARTSTAT=NEEDS-ACTION;CN=Me:mailto:{attendee}"),
        "END:VEVENT".into(),
        "END:VCALENDAR".into(),
        String::new(),
    ]
    .join("\r\n")
}

fn default_ics() -> String {
    ics("owner@example.com", "REQUEST", "anna@corp.example")
}

/// The invitation mail: a text part and the calendar file (or another attachment).
fn invitation(to: &str, filename: &str, content_type: &str, attachment: &str) -> Vec<u8> {
    let encoded = base64::engine::general_purpose::STANDARD.encode(attachment);
    [
        "From: anna@corp.example".to_owned(),
        format!("To: {to}"),
        "Subject: Invitation: Quarterly planning".into(),
        "Date: Thu, 08 Oct 2026 10:00:00 +0000".into(),
        "Message-ID: <invite@corp.example>".into(),
        "MIME-Version: 1.0".into(),
        "Content-Type: multipart/mixed; boundary=\"b1\"".into(),
        String::new(),
        "--b1".into(),
        "Content-Type: text/plain; charset=utf-8".into(),
        String::new(),
        "You are invited.".into(),
        "--b1".into(),
        format!("Content-Type: {content_type}; name=\"{filename}\""),
        format!("Content-Disposition: attachment; filename=\"{filename}\""),
        "Content-Transfer-Encoding: base64".into(),
        String::new(),
        encoded,
        "--b1--".into(),
        String::new(),
    ]
    .join("\r\n")
    .into_bytes()
}

fn invite_id() -> String {
    create_email_id("INBOX", 1, Some("1"))
}

async fn rig_with(
    addresses: &[&str],
    change: impl FnOnce(&mut ProtonRuntimeConfig),
    source: Vec<u8>,
) -> SendRig {
    let mut runtime = runtime();
    change(&mut runtime);
    let specs = addresses
        .iter()
        .map(|address| {
            let message = message_from_source(1, &source, Vec::new(), chrono::Utc::now());
            Spec::new(address, mailbox(vec![message]))
        })
        .collect();
    SendRig::build(specs, runtime).await
}

async fn standard(change: impl FnOnce(&mut ProtonRuntimeConfig)) -> SendRig {
    rig_with(
        &["owner@example.com"],
        change,
        invitation(
            "owner@example.com",
            "invite.ics",
            "text/calendar",
            &default_ics(),
        ),
    )
    .await
}

async fn respond(rig: &SendRig, args: Value) -> rig::Answer {
    let mut full = json!({ "emailId": invite_id() });
    for (key, value) in args.as_object().unwrap() {
        full[key] = value.clone();
    }
    rig.call("respond_to_invite", full).await
}

#[tokio::test]
async fn accepting_sends_the_organizer_a_reply_from_the_invited_address_threaded_to_the_invitation()
{
    let rig = standard(|_| {}).await;
    let result = respond(
        &rig,
        json!({ "response": "accept", "comment": "Looking forward" }),
    )
    .await;
    assert!(!result.error, "{}", result.text);
    let sent = rig.sent(0);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].rcpt, ["anna@corp.example"]);
    let data = data_text(&sent[0]);
    assert!(
        data.contains("Subject: Accepted: Quarterly planning"),
        "{data}"
    );
    assert!(
        data.contains("text/calendar") && data.contains("METHOD:REPLY"),
        "{data}"
    );
    assert!(
        data.contains("In-Reply-To: <invite@corp.example>"),
        "{data}"
    );
    assert_eq!(result.json["response"], "accept");
    assert_eq!(result.json["previousStatus"], "NEEDS-ACTION");
    assert_eq!(result.json["answeringAs"], "owner@example.com");
    // The reply itself, as the dry run shows it (the sent part is encoded).
    let dry = respond(
        &rig,
        json!({ "response": "accept", "comment": "Looking forward", "dryRun": true }),
    )
    .await;
    let content = dry.json["message"]["icalEvent"]["content"]
        .as_str()
        .unwrap();
    assert!(
        content.contains("ATTENDEE;PARTSTAT=ACCEPTED;CN=\"Me\":mailto:owner@example.com"),
        "{content}"
    );
    assert!(content.contains("COMMENT:Looking forward"), "{content}");
    assert_eq!(dry.json["message"]["appendSignature"], false);
}

#[tokio::test]
async fn decline_and_tentative_map_to_their_own_status() {
    let rig = standard(|_| {}).await;
    let decline = respond(&rig, json!({ "response": "decline", "dryRun": true })).await;
    let tentative = respond(&rig, json!({ "response": "tentative", "dryRun": true })).await;
    assert!(
        decline.json["message"]["icalEvent"]["content"]
            .as_str()
            .unwrap()
            .contains("PARTSTAT=DECLINED")
    );
    assert!(
        tentative.json["message"]["icalEvent"]["content"]
            .as_str()
            .unwrap()
            .contains("PARTSTAT=TENTATIVE")
    );
    assert_eq!(
        decline.json["message"]["subject"],
        "Declined: Quarterly planning"
    );
    respond(&rig, json!({ "response": "decline" })).await;
    assert!(data_text(&rig.sent(0)[0]).contains("Subject: Declined: Quarterly planning"));
}

#[tokio::test]
async fn dry_run_shows_who_would_be_answered_and_sends_nothing() {
    let rig = standard(|_| {}).await;
    let result = respond(&rig, json!({ "response": "accept", "dryRun": true })).await;
    assert!(!result.error, "{}", result.text);
    assert!(rig.sent(0).is_empty());
    assert_eq!(result.json["dryRun"], true);
    assert_eq!(
        result.json["wouldSendTo"],
        json!({ "to": ["anna@corp.example"], "cc": [], "bcc": [] })
    );
    assert!(
        result.json["message"]["icalEvent"]["content"]
            .as_str()
            .unwrap()
            .contains("METHOD:REPLY")
    );
}

#[tokio::test]
async fn what_cannot_be_answered_is_refused_with_the_reason() {
    let cancelled = rig_with(
        &["owner@example.com"],
        |_| {},
        invitation(
            "owner@example.com",
            "invite.ics",
            "text/calendar",
            &ics("owner@example.com", "CANCEL", "anna@corp.example"),
        ),
    )
    .await;
    let result = respond(&cancelled, json!({ "response": "accept" })).await;
    assert!(result.error);
    assert!(result.text.contains("cancelled"), "{}", result.text);

    let no_invite = rig_with(
        &["owner@example.com"],
        |_| {},
        invitation(
            "owner@example.com",
            "report.pdf",
            "application/pdf",
            "%PDF-1.4",
        ),
    )
    .await;
    let result = respond(&no_invite, json!({ "response": "accept" })).await;
    assert!(
        result.text.contains("no calendar invitation attachment"),
        "{}",
        result.text
    );

    let result = respond(&cancelled, json!({ "response": "maybe" })).await;
    assert!(
        result
            .text
            .contains("response must be accept, decline or tentative"),
        "{}",
        result.text
    );
    assert!(cancelled.sent(0).is_empty() && no_invite.sent(0).is_empty());
}

#[tokio::test]
async fn sending_off_is_refused() {
    let rig = standard(|r| r.allow_send = false).await;
    let result = respond(&rig, json!({ "response": "accept" })).await;
    assert!(result.error);
    assert!(
        result.text.contains("Send operations are disabled"),
        "{}",
        result.text
    );
    assert!(rig.sent(0).is_empty());
}

#[tokio::test]
async fn outbound_limited_to_yourself_is_refused() {
    let rig = standard(|r| r.restrict_outbound_to_self = true).await;
    let result = respond(&rig, json!({ "response": "accept" })).await;
    assert!(result.error);
    assert!(
        result.text.contains("RESTRICT_OUTBOUND_TO_SELF"),
        "{}",
        result.text
    );
    assert!(rig.sent(0).is_empty());
}

#[tokio::test]
async fn confirmation_is_required_when_configured() {
    let rig = standard(|r| r.confirm_destructive = true).await;
    assert!(respond(&rig, json!({ "response": "accept" })).await.error);
    assert!(rig.sent(0).is_empty());
    let confirmed = respond(&rig, json!({ "response": "accept", "confirmed": true })).await;
    assert!(!confirmed.error, "{}", confirmed.text);
    assert_eq!(rig.sent(0).len(), 1);
}

#[tokio::test]
async fn an_invitation_naming_another_account_is_answered_from_the_account_that_holds_it() {
    let rig = rig_with(
        &["owner@example.com", "work@example.com"],
        |_| {},
        invitation(
            "owner@example.com",
            "invite.ics",
            "text/calendar",
            &ics("work@example.com", "REQUEST", "anna@corp.example"),
        ),
    )
    .await;
    let result = respond(&rig, json!({ "response": "accept" })).await;
    assert!(!result.error, "{}", result.text);
    assert_eq!(
        rig.sent(0).len(),
        1,
        "sent through the account holding the message"
    );
    assert!(
        rig.sent(1).is_empty(),
        "never through a mailbox the invitation merely names"
    );
    let dry = respond(&rig, json!({ "response": "accept", "dryRun": true })).await;
    assert!(
        !dry.json["message"]["icalEvent"]["content"]
            .as_str()
            .unwrap()
            .contains("work@example.com")
    );
}

#[tokio::test]
async fn the_send_delay_queues_the_answer() {
    let rig = standard(|_| {}).await;
    let result = respond(
        &rig,
        json!({ "response": "accept", "undoWindowSeconds": 30 }),
    )
    .await;
    assert!(!result.error, "{}", result.text);
    assert!(
        rig.sent(0).is_empty(),
        "nothing goes out before the window ends"
    );
    assert_eq!(result.json["queued"], true);
    assert_eq!(result.json["to"], json!(["anna@corp.example"]));
}

#[tokio::test]
async fn the_organizer_warning_is_raised_for_a_stranger_not_for_apples_relay() {
    let stranger = rig_with(
        &["owner@example.com"],
        |_| {},
        invitation(
            "owner@example.com",
            "invite.ics",
            "text/calendar",
            &ics("owner@example.com", "REQUEST", "boss@elsewhere.example"),
        ),
    )
    .await;
    let result = respond(&stranger, json!({ "response": "accept", "dryRun": true })).await;
    assert!(
        result.json["warning"]
            .as_str()
            .unwrap_or("")
            .contains("not the sender"),
        "{}",
        result.text
    );

    let apple = rig_with(
        &["owner@example.com"],
        |_| {},
        invitation(
            "owner@example.com",
            "invite.ics",
            "text/calendar",
            &ics("owner@example.com", "REQUEST", "2_TOKEN@imip.me.com"),
        ),
    )
    .await;
    let result = respond(&apple, json!({ "response": "accept", "dryRun": true })).await;
    assert!(result.json.get("warning").is_none(), "{}", result.text);
    assert_eq!(result.json["wouldSendTo"]["to"][0], "2_TOKEN@imip.me.com");
}
