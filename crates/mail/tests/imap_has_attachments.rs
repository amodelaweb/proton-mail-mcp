//! `hasAttachments` from the listing (BODYSTRUCTURE) agrees with the full message (its parsed MIME tree), for the
//! MIME shapes a mailbox holds.
#![allow(clippy::unwrap_used)]

mod attach_common;
mod imap_common;

use attach_common::*;
use pmb_core::types::GetEmailsInput;

const HEAD: &str = "From: Alice <alice@example.com>\r\nTo: owner@example.com\r\nDate: Tue, 24 Mar 2026 10:00:00 +0000\r\nMIME-Version: 1.0\r\n";

fn raw(uid: u32, content_type: &str, body: &str) -> Vec<u8> {
    format!(
        "{HEAD}Subject: case {uid}\r\nMessage-ID: <case{uid}@example.com>\r\nContent-Type: {content_type}\r\n\r\n{body}"
    )
    .into_bytes()
}

/// (uid, what it is, source, whether it has attachments).
fn cases() -> Vec<(u32, &'static str, Vec<u8>, bool)> {
    vec![
        (
            1,
            "multipart/mixed with a named attachment",
            mime(
                "case 1",
                "<case1@example.com>",
                &[part("report.pdf", "application/pdf", "pdf-bytes")],
            ),
            true,
        ),
        (
            2,
            "attachment nested in multipart/alternative > multipart/related",
            raw(
                2,
                "multipart/alternative; boundary=\"alt\"",
                "--alt\r\nContent-Type: text/plain\r\n\r\nplain\r\n\
                 --alt\r\nContent-Type: multipart/related; boundary=\"rel\"\r\n\r\n\
                 --rel\r\nContent-Type: text/html\r\n\r\n<p>html</p>\r\n\
                 --rel\r\nContent-Type: application/pdf; name=\"deep.pdf\"\r\nContent-Disposition: attachment; filename=\"deep.pdf\"\r\nContent-Transfer-Encoding: base64\r\n\r\ncGRm\r\n\
                 --rel--\r\n--alt--\r\n",
            ),
            true,
        ),
        (
            3,
            "inline cid image only, no name and no disposition",
            raw(
                3,
                "multipart/related; boundary=\"rel\"",
                "--rel\r\nContent-Type: text/html\r\n\r\n<img src=\"cid:logo@x\">\r\n\
                 --rel\r\nContent-Type: image/png\r\nContent-ID: <logo@x>\r\nContent-Transfer-Encoding: base64\r\n\r\niVBORw0KGgo=\r\n\
                 --rel--\r\n",
            ),
            true,
        ),
        (
            4,
            "Content-Disposition: attachment without a filename",
            mime(
                "case 4",
                "<case4@example.com>",
                &[Part {
                    content_type: "application/octet-stream".into(),
                    content: b"blob".to_vec(),
                    ..Part::default()
                }],
            ),
            true,
        ),
        (
            5,
            "plain text message",
            raw(5, "text/plain; charset=utf-8", "just text\r\n"),
            false,
        ),
        (
            6,
            "multipart/alternative text and html only",
            raw(
                6,
                "multipart/alternative; boundary=\"alt\"",
                "--alt\r\nContent-Type: text/plain\r\n\r\nplain\r\n--alt\r\nContent-Type: text/html\r\n\r\n<p>html</p>\r\n--alt--\r\n",
            ),
            false,
        ),
    ]
}

#[tokio::test]
async fn the_listing_and_the_full_message_agree_on_has_attachments() {
    let cases = cases();
    let bridge = bridge_with_messages(
        "INBOX",
        cases
            .iter()
            .map(|(uid, _, source, _)| fake(*uid, source))
            .collect(),
    )
    .await;
    let service = imap_common::service(&bridge);
    // The listing first: nothing is cached from a full fetch yet.
    let page = service
        .get_emails(&GetEmailsInput {
            folder: Some("INBOX".into()),
            limit: Some(50),
            ..GetEmailsInput::default()
        })
        .await
        .unwrap();
    for (uid, what, _, expected) in &cases {
        let listed = page.emails.iter().find(|e| e.uid == *uid).unwrap();
        assert_eq!(listed.has_attachments, *expected, "listing: {what}");
        assert_eq!(
            !listed.attachments.is_empty(),
            *expected,
            "listing attachments: {what}"
        );
        let detail = service.get_email_by_id(&inbox_id(*uid)).await.unwrap();
        assert_eq!(
            detail.summary.has_attachments, *expected,
            "full message: {what}"
        );
    }
}
