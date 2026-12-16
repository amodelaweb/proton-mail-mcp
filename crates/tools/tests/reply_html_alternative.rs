//! A reply or forward written in plain text goes out as multipart/alternative: the text part with the "> " quote as
//! before, and an HTML part that quotes the original with its own HTML in a blockquote, as mail clients do.
#![allow(clippy::unwrap_used)]

#[path = "sending_rig.rs"]
mod rig;

use mail_parser::MessageParser;
use pmb_core::helpers::create_email_id;
use pmb_core::untrusted::{BEGIN, DATAMARK};
use pmb_mail::testing::fake_bridge::message_from_source;
use rig::{SendRig, Spec, data_text, runtime};
use serde_json::{Value, json};

const OWNER: &str = "owner@example.com";
const ORIGINAL_LINK: &str = "<a href=\"https://example.com/plan\">the plan</a>";

async fn html_original_rig() -> SendRig {
    let raw = [
        "From: Alice <alice@example.com>",
        &format!("To: {OWNER}"),
        "Subject: Plan",
        "Date: Wed, 16 Dec 2026 17:21:00 +0000",
        "Message-ID: <orig@example.com>",
        "References: <root@example.com>",
        "MIME-Version: 1.0",
        "Content-Type: multipart/alternative; boundary=b1",
        "",
        "--b1",
        "Content-Type: text/plain; charset=utf-8",
        "",
        "Read the plan: https://example.com/plan",
        "--b1",
        "Content-Type: text/html; charset=utf-8",
        "",
        &format!("<p>Read {ORIGINAL_LINK}</p>"),
        "--b1--",
        "",
    ]
    .join("\r\n");
    let mut folders = rig::mailbox(Vec::new());
    for (name, folder) in folders.iter_mut() {
        if name == "INBOX" {
            folder.messages.push(message_from_source(
                1,
                raw.as_bytes(),
                Vec::new(),
                chrono::Utc::now(),
            ));
        }
    }
    SendRig::build(vec![Spec::new(OWNER, folders)], runtime()).await
}

fn email_id() -> String {
    create_email_id("INBOX", 1, Some("1"))
}

async fn call_ok(rig: &SendRig, tool: &str, args: Value) -> Value {
    let answer = rig.call(tool, args).await;
    assert!(!answer.error, "{tool}: {}", answer.text);
    answer.json
}

struct Sent {
    raw: String,
    content_type: String,
    text: String,
    html: String,
}

fn last_sent(rig: &SendRig) -> Sent {
    let received = rig.sent(0).pop().unwrap();
    let raw = data_text(&received);
    let message = MessageParser::default().parse(&received.data).unwrap();
    let content_type = message
        .content_type()
        .map(|c| format!("{}/{}", c.ctype(), c.subtype().unwrap_or("")))
        .unwrap_or_default();
    Sent {
        content_type,
        text: message.body_text(0).unwrap().replace("\r\n", "\n"),
        html: message.body_html(0).unwrap().replace("\r\n", "\n"),
        raw,
    }
}

fn assert_plain_reply(sent: &Sent, own_text: &str) {
    assert_eq!(sent.content_type, "multipart/alternative", "{}", sent.raw);
    // The text part keeps the "> " quote.
    assert!(sent.text.starts_with(own_text), "{}", sent.text);
    assert!(
        sent.text.contains("wrote:\n> Read the plan"),
        "{}",
        sent.text
    );
    assert!(!sent.text.contains("<blockquote>"), "{}", sent.text);
    // The HTML part quotes the original's own HTML, links intact.
    assert!(sent.html.contains(own_text), "{}", sent.html);
    assert!(sent.html.contains("wrote:</p>"), "{}", sent.html);
    let quote = &sent.html[sent.html.find("<blockquote>").unwrap()..];
    assert!(quote.contains(ORIGINAL_LINK), "{}", sent.html);
    assert!(!sent.html.contains("&gt; Read"), "{}", sent.html);
    assert_threaded(&sent.raw);
    assert_unmarked(&sent.raw);
}

fn assert_threaded(raw: &str) {
    assert!(raw.contains("In-Reply-To: <orig@example.com>"), "{raw}");
    assert!(
        raw.contains("References: <root@example.com> <orig@example.com>"),
        "{raw}"
    );
}

fn assert_unmarked(raw: &str) {
    assert!(!raw.contains(BEGIN), "{raw}");
    assert!(!raw.contains(DATAMARK), "{raw}");
}

#[tokio::test]
async fn plain_reply_and_reply_all_carry_an_html_quote_of_the_original() {
    for tool in ["reply_to_email", "reply_all_email"] {
        let rig = html_original_rig().await;
        call_ok(
            &rig,
            tool,
            json!({ "emailId": email_id(), "body": "Sounds good", "appendSignature": false, "confirmed": true }),
        )
        .await;
        let sent = last_sent(&rig);
        assert_plain_reply(&sent, "Sounds good");
        assert!(
            sent.text.starts_with("Sounds good\n\nOn "),
            "{tool}: {}",
            sent.text
        );
    }
}

#[tokio::test]
async fn plain_forward_carries_the_original_html() {
    let rig = html_original_rig().await;
    call_ok(
        &rig,
        "forward_email",
        json!({ "emailId": email_id(), "to": "bob@example.com", "body": "FYI", "appendSignature": false, "confirmed": true }),
    )
    .await;
    let sent = last_sent(&rig);
    assert_eq!(sent.content_type, "multipart/alternative", "{}", sent.raw);
    assert!(
        sent.text.starts_with("FYI\n\n---------- Forwarded message"),
        "{}",
        sent.text
    );
    assert!(
        sent.text
            .contains("Read the plan: https://example.com/plan")
    );
    assert!(sent.html.starts_with("FYI"), "{}", sent.html);
    assert!(sent.html.contains(ORIGINAL_LINK), "{}", sent.html);
    assert_unmarked(&sent.raw);
}

async fn send_draft(rig: &SendRig, draft: &Value) {
    call_ok(
        rig,
        "send_draft",
        json!({ "draftId": draft["id"], "confirmed": true }),
    )
    .await;
}

#[tokio::test]
async fn a_plain_reply_draft_sends_the_html_quote_and_its_text_unchanged() {
    let rig = html_original_rig().await;
    let draft = call_ok(
        &rig,
        "create_reply_draft",
        json!({ "emailId": email_id(), "body": "Sounds good", "syncToRemote": false }),
    )
    .await;
    assert!(
        draft.get("quote").is_none(),
        "the stored quote is not shown"
    );
    let stored = call_ok(&rig, "get_draft", json!({ "draftId": draft["id"] })).await;
    send_draft(&rig, &draft).await;
    let sent = last_sent(&rig);
    assert_plain_reply(&sent, "Sounds good");
    assert_eq!(
        sent.text.trim_end(),
        stored["body"].as_str().unwrap().trim_end()
    );
}

#[tokio::test]
async fn a_plain_forward_draft_sends_the_original_html() {
    let rig = html_original_rig().await;
    let draft = call_ok(
        &rig,
        "create_forward_draft",
        json!({ "emailId": email_id(), "to": "bob@example.com", "body": "FYI", "syncToRemote": false }),
    )
    .await;
    send_draft(&rig, &draft).await;
    let sent = last_sent(&rig);
    assert_eq!(sent.content_type, "multipart/alternative", "{}", sent.raw);
    assert!(sent.text.starts_with("FYI\n\n---------- Forwarded message"));
    assert!(sent.html.starts_with("FYI"), "{}", sent.html);
    assert!(
        sent.html.contains("<p>---------- Forwarded"),
        "{}",
        sent.html
    );
    assert!(sent.html.contains(ORIGINAL_LINK), "{}", sent.html);
}

#[tokio::test]
async fn editing_a_reply_draft_keeps_the_html_quote_until_the_quote_itself_changes() {
    let rig = html_original_rig().await;
    let draft = call_ok(
        &rig,
        "create_reply_draft",
        json!({ "emailId": email_id(), "body": "Sounds good", "syncToRemote": false }),
    )
    .await;
    call_ok(
        &rig,
        "update_draft",
        json!({ "draftId": draft["id"], "bodyEdits": [{ "find": "Sounds good", "replace": "Sounds great" }], "syncToRemote": false }),
    )
    .await;
    send_draft(&rig, &draft).await;
    let sent = last_sent(&rig);
    assert_plain_reply(&sent, "Sounds great");

    // A body that no longer ends with the quote is sent as written: its HTML is derived from that text alone.
    let draft = call_ok(
        &rig,
        "create_reply_draft",
        json!({ "emailId": email_id(), "body": "Second", "syncToRemote": false }),
    )
    .await;
    call_ok(
        &rig,
        "update_draft",
        json!({ "draftId": draft["id"], "body": "Rewritten without a quote", "syncToRemote": false }),
    )
    .await;
    send_draft(&rig, &draft).await;
    let sent = last_sent(&rig);
    assert_eq!(sent.text.trim_end(), "Rewritten without a quote");
    assert!(!sent.html.contains("<blockquote>"), "{}", sent.html);
}
