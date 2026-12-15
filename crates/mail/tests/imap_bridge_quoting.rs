//! Bridge (Gluon) writes ENVELOPE quoted strings with backslashes before any character and raw UTF-8 bytes in them.
//! imap-proto rejected the whole FETCH, so one such message broke every search and listing that touched it; the
//! service reads them as imapflow does (a backslash keeps the next character), and literals stay byte for byte.
#![allow(clippy::unwrap_used)]

mod imap_common;

use imap_common::*;
use pmb_core::types::{GetEmailsInput, SearchEmailsInput};
use pmb_mail::testing::fake_bridge::{FakeFolder, MessageOptions};

/// On the wire, as Bridge sent it: `\u` escapes, an escaped quote and backslash, and a raw `®` (C2 AE).
const WIRE_NAME: &str = r#""\u00c9mile \u00ae Caf\u00e9 \"Q\" \\ ®""#;
/// imapflow's value for it: each backslash dropped, the character after it kept.
const NAME: &str = r#"u00c9mile u00ae Cafu00e9 "Q" \ ®"#;
/// Non-ASCII, so the fake Bridge sends it as a literal: its backslashes and quotes must come through untouched.
const SUBJECT: &str = r#"Ré \u00e9 "a" \\ \q"#;
/// The body is a literal too; an unbalanced quote and a backslash in it must not be read as a quoted string.
const BODY: &str = "He said \"\\q and left\r\n";

async fn quoting_bridge() -> pmb_mail::testing::fake_bridge::FakeBridge {
    let mut odd = with(
        2,
        MessageOptions {
            subject: Some(SUBJECT.into()),
            body: Some(BODY.into()),
            ..MessageOptions::default()
        },
    );
    odd.envelope_from_name = Some(WIRE_NAME.into());
    bridge_with(vec![(
        "INBOX".into(),
        FakeFolder::new(7, vec![message(1), odd, message(3)]),
    )])
    .await
}

#[tokio::test]
async fn get_emails_reads_bridges_escapes_as_imapflow_and_keeps_literals_verbatim() {
    let bridge = quoting_bridge().await;
    let page = service(&bridge)
        .get_emails(&GetEmailsInput {
            folder: Some("INBOX".into()),
            ..GetEmailsInput::default()
        })
        .await
        .unwrap();
    assert_eq!(page.emails.len(), 3, "no message is lost to the odd one");
    let odd = page.emails.iter().find(|e| e.uid == 2).unwrap();
    assert_eq!(odd.from[0].name.as_deref(), Some(NAME));
    assert_eq!(odd.from[0].address.as_deref(), Some("alice@example.com"));
    assert_eq!(odd.subject, SUBJECT);
    let plain = page.emails.iter().find(|e| e.uid == 1).unwrap();
    assert_eq!(plain.from[0].name.as_deref(), Some("Alice"));
}

#[tokio::test]
async fn search_emails_works_across_a_message_with_bridges_escapes() {
    let bridge = quoting_bridge().await;
    let result = service(&bridge)
        .search_emails(&SearchEmailsInput {
            query: Some("a".into()),
            folder: Some("INBOX".into()),
            ..SearchEmailsInput::default()
        })
        .await
        .unwrap();
    let odd = result.emails.iter().find(|e| e.uid == 2).unwrap();
    assert_eq!(odd.from[0].name.as_deref(), Some(NAME));
    assert_eq!(odd.subject, SUBJECT);
}

#[tokio::test]
async fn get_email_by_id_reads_the_message_and_its_literal_body_untouched() {
    let bridge = quoting_bridge().await;
    let detail = service(&bridge).get_email_by_id("INBOX::2").await.unwrap();
    assert_eq!(detail.summary.subject, SUBJECT);
    assert_eq!(
        detail.text.as_deref().map(str::trim_end),
        Some(BODY.trim_end())
    );
}
