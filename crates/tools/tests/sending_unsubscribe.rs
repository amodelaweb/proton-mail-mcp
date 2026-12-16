//! unsubscribe_sender and the List-Unsubscribe reading behind it (reference unsubscribe.test.mjs,
//! unsubscribe-mailto.test.mjs).
#![allow(clippy::unwrap_used)]

#[path = "sending_rig.rs"]
mod rig;

use pmb_core::helpers::create_email_id;
use pmb_core::types::{EmailDetail, EmailSummary};
use pmb_mail::testing::fake_bridge::{MessageOptions, create_message};
use pmb_tools::compose::extract_unsubscribe_info;
use rig::{SendRig, Spec, data_text, mailbox, runtime};
use serde_json::{Value, json};

fn with_headers(headers: Value) -> EmailDetail {
    EmailDetail {
        summary: EmailSummary {
            id: "INBOX::1".into(),
            subject: "Newsletter".into(),
            ..EmailSummary::default()
        },
        text: None,
        html: None,
        headers: headers.as_object().unwrap().clone(),
        labels_complete: None,
    }
}

fn unsubscribe(mail: Option<&str>, url: Option<&str>) -> EmailDetail {
    let mut entry = serde_json::Map::new();
    if let Some(mail) = mail {
        entry.insert("mail".into(), json!(mail));
    }
    if let Some(url) = url {
        entry.insert("url".into(), json!(url));
    }
    with_headers(json!({ "list": { "unsubscribe": entry } }))
}

#[test]
fn reads_both_mailto_and_url() {
    let info = extract_unsubscribe_info(&unsubscribe(
        Some("unsub@example.com"),
        Some("https://example.com/unsub"),
    ));
    assert_eq!(info.mailto.as_deref(), Some("unsub@example.com"));
    assert_eq!(info.url.as_deref(), Some("https://example.com/unsub"));
}

#[test]
fn only_the_url_when_there_is_no_mailto() {
    let info = extract_unsubscribe_info(&unsubscribe(None, Some("https://example.com/unsub")));
    assert_eq!(info.mailto, None);
    assert_eq!(info.url.as_deref(), Some("https://example.com/unsub"));
}

#[test]
fn nothing_without_the_header() {
    let info = extract_unsubscribe_info(&with_headers(json!({})));
    assert_eq!((info.mailto, info.url), (None, None));
}

#[test]
fn a_malformed_mail_value_is_refused() {
    assert_eq!(
        extract_unsubscribe_info(&unsubscribe(Some("not-an-email"), None)).mailto,
        None
    );
}

#[test]
fn a_mailto_with_subject_and_body_yields_them() {
    let info = extract_unsubscribe_info(&unsubscribe(
        Some("unsub@list.example?subject=Remove%20me&body=Please%20remove%20me"),
        None,
    ));
    assert_eq!(info.mailto.as_deref(), Some("unsub@list.example"));
    assert_eq!(info.mailto_subject.as_deref(), Some("Remove me"));
    assert_eq!(info.mailto_body.as_deref(), Some("Please remove me"));
}

#[test]
fn the_https_link_is_reported_next_to_a_mailto_with_parameters() {
    let info = extract_unsubscribe_info(&unsubscribe(
        Some("unsub@list.example?subject=unsubscribe"),
        Some("https://list.example/u/123"),
    ));
    assert_eq!(info.mailto.as_deref(), Some("unsub@list.example"));
    assert_eq!(info.url.as_deref(), Some("https://list.example/u/123"));
}

#[test]
fn several_recipients_or_a_non_address_are_refused() {
    for bad in [
        "a@x.example,b@y.example",
        "a@x.example;b@y.example",
        "%0d%0aBcc:evil@z.example",
        "not an address",
        "a@x.example b@y.example",
        "?subject=x",
    ] {
        assert_eq!(
            extract_unsubscribe_info(&unsubscribe(Some(bad), None)).mailto,
            None,
            "{bad}"
        );
    }
}

#[test]
fn header_injection_cannot_add_a_line() {
    let info = extract_unsubscribe_info(&unsubscribe(
        Some(
            "unsub@list.example?subject=hi%0d%0aBcc:%20evil@z.example&body=a%0d%0aBcc:%20evil@z.example",
        ),
        None,
    ));
    let subject = info.mailto_subject.unwrap_or_default();
    assert!(!subject.contains('\r') && !subject.contains('\n'));
    assert!(subject.starts_with("hi"));
    assert!(!info.mailto_body.unwrap_or_default().contains('\r'));
}

#[test]
fn an_absurdly_long_subject_or_body_is_cut() {
    let value = format!(
        "u@x.example?subject={}&body={}",
        "a".repeat(5000),
        "b".repeat(50_000)
    );
    let info = extract_unsubscribe_info(&unsubscribe(Some(&value), None));
    assert!(info.mailto_subject.unwrap().len() <= 200);
    assert!(info.mailto_body.unwrap().len() <= 2000);
}

async fn newsletter(header: &str) -> SendRig {
    let message = create_message(
        1,
        MessageOptions {
            subject: Some("Newsletter".into()),
            from: Some("news@list.example".into()),
            headers: vec![("List-Unsubscribe".into(), header.into())],
            ..MessageOptions::default()
        },
    );
    SendRig::build(
        vec![Spec::new("owner@example.com", mailbox(vec![message]))],
        runtime(),
    )
    .await
}

#[tokio::test]
async fn unsubscribe_sender_sends_the_subject_and_body_the_sender_asked_for() {
    let rig = newsletter("<mailto:unsub@list.example?subject=Remove%20me&body=Please>").await;
    let answer = rig
        .call(
            "unsubscribe_sender",
            json!({ "emailId": create_email_id("INBOX", 1, Some("1")) }),
        )
        .await;
    assert!(!answer.error, "{}", answer.text);
    assert_eq!(answer.json["unsubscribedVia"], "unsub@list.example");
    let sent = rig.sent(0);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].rcpt, ["unsub@list.example"]);
    let data = data_text(&sent[0]);
    assert!(data.contains("Subject: Remove me"), "{data}");
    assert!(data.contains("Please"), "{data}");
}

#[tokio::test]
async fn an_https_only_header_is_never_fetched() {
    let rig = newsletter("<https://list.example/u/1>").await;
    let answer = rig
        .call(
            "unsubscribe_sender",
            json!({ "emailId": create_email_id("INBOX", 1, Some("1")) }),
        )
        .await;
    assert!(answer.error);
    assert!(
        answer.text.contains("never auto-fetches"),
        "{}",
        answer.text
    );
    assert!(
        answer.text.contains("https://list.example/u/1"),
        "{}",
        answer.text
    );
    assert!(rig.sent(0).is_empty());
}

#[tokio::test]
async fn the_unsubscribe_address_is_subject_to_the_outbound_restriction() {
    let message = create_message(
        1,
        MessageOptions {
            headers: vec![(
                "List-Unsubscribe".into(),
                "<mailto:unsub@list.example>".into(),
            )],
            ..MessageOptions::default()
        },
    );
    let mut runtime = runtime();
    runtime.restrict_outbound_to_self = true;
    let rig = SendRig::build(
        vec![Spec::new("owner@example.com", mailbox(vec![message]))],
        runtime,
    )
    .await;
    let answer = rig
        .call(
            "unsubscribe_sender",
            json!({ "emailId": create_email_id("INBOX", 1, Some("1")) }),
        )
        .await;
    assert!(
        answer.text.contains("RESTRICT_OUTBOUND_TO_SELF"),
        "{}",
        answer.text
    );
    assert!(rig.sent(0).is_empty());
}
