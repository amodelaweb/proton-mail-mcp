//! Who a reply goes to and how the quoted original is written (reference reply-recipients, reply-to-own-sent-draft,
//! markdown-reply-forward-html-quote, reply-html-quote-escape, message-id-case).
#![allow(clippy::unwrap_used)]

#[path = "sending_rig.rs"]
mod rig;

use pmb_core::helpers::{create_email_id, parse_message_ids};
use pmb_core::types::{EmailAddress, EmailDetail, EmailSummary, HtmlBody};
use pmb_mail::testing::fake_bridge::message_from_source;
use pmb_tools::compose::{
    build_forward_html, build_reply_html, get_reply_recipients, reply_references,
};
use rig::{SendRig, Spec, data_text, runtime};
use serde_json::json;

fn addresses(values: &[&str]) -> Vec<EmailAddress> {
    values
        .iter()
        .map(|address| EmailAddress {
            name: None,
            address: Some((*address).into()),
        })
        .collect()
}

fn detail(from: &[&str], to: &[&str], cc: &[&str], reply_to: &[&str]) -> EmailDetail {
    EmailDetail {
        summary: EmailSummary {
            id: "INBOX::1".into(),
            subject: "Test".into(),
            from: addresses(from),
            to: addresses(to),
            cc: addresses(cc),
            reply_to: addresses(reply_to),
            ..EmailSummary::default()
        },
        text: None,
        html: None,
        headers: serde_json::Map::new(),
        labels_complete: None,
    }
}

fn owned(values: &[&str]) -> Vec<String> {
    values.iter().map(|v| (*v).to_owned()).collect()
}

const OWNER: &str = "owner@example.com";

// ---- reply-recipients.test.mjs ----

#[test]
fn replies_to_the_sender_when_it_is_not_the_owner() {
    let (to, _) = get_reply_recipients(
        &detail(&["someone@example.com"], &[], &[], &[]),
        OWNER,
        false,
        &[],
    );
    assert_eq!(to, owned(&["someone@example.com"]));
}

#[test]
fn a_note_to_self_is_answered_to_the_owner() {
    let (to, _) = get_reply_recipients(&detail(&[OWNER], &[], &[], &[]), OWNER, false, &[]);
    assert_eq!(to, owned(&[OWNER]));
}

#[test]
fn reply_all_to_a_note_to_self_keeps_the_owner_out_of_cc() {
    let mail = detail(&[OWNER], &[OWNER], &["third@example.com"], &[]);
    assert_eq!(
        get_reply_recipients(&mail, OWNER, true, &[]),
        (owned(&[OWNER]), owned(&["third@example.com"]))
    );
}

#[test]
fn a_message_the_owner_sent_is_answered_to_its_recipients() {
    let mail = detail(&[OWNER], &["alice@example.com"], &["bob@example.com"], &[]);
    assert_eq!(
        get_reply_recipients(&mail, OWNER, false, &[]),
        (owned(&["alice@example.com"]), vec![])
    );
    assert_eq!(
        get_reply_recipients(&mail, OWNER, true, &[]),
        (owned(&["alice@example.com"]), owned(&["bob@example.com"]))
    );
}

#[test]
fn a_tag_alias_of_the_owner_is_self_on_a_sent_message() {
    let mail = detail(
        &["owner+news@example.com"],
        &["alice@example.com", OWNER],
        &[],
        &[],
    );
    assert_eq!(
        get_reply_recipients(&mail, OWNER, true, &[]),
        (owned(&["alice@example.com"]), vec![])
    );
}

#[test]
fn other_configured_accounts_are_self() {
    let mail = detail(
        &["work@example.com"],
        &["alice@example.com", OWNER],
        &[],
        &[],
    );
    let others = owned(&["work@example.com", OWNER]);
    assert_eq!(
        get_reply_recipients(&mail, OWNER, true, &others),
        (owned(&["alice@example.com"]), vec![])
    );
}

#[test]
fn a_note_to_self_stays_with_self_when_other_accounts_exist() {
    let mail = detail(&[OWNER], &[OWNER], &[], &[]);
    let (to, _) = get_reply_recipients(&mail, OWNER, false, &owned(&["work@example.com"]));
    assert_eq!(to, owned(&[OWNER]));
}

#[test]
fn our_own_reply_to_is_ignored_on_a_message_we_sent() {
    let mail = detail(
        &["me@example.com"],
        &["bob@example.org"],
        &["alice@example.org"],
        &["alias@elsewhere.test"],
    );
    assert_eq!(
        get_reply_recipients(&mail, "me@example.com", false, &[]),
        (owned(&["bob@example.org"]), vec![])
    );
    assert_eq!(
        get_reply_recipients(&mail, "me@example.com", true, &[]),
        (owned(&["bob@example.org"]), owned(&["alice@example.org"]))
    );
}

#[test]
fn someone_elses_reply_to_is_honoured() {
    let mail = detail(
        &["list@example.org"],
        &["me@example.com"],
        &[],
        &["owner@example.org"],
    );
    assert_eq!(
        get_reply_recipients(&mail, "me@example.com", false, &[]),
        (owned(&["owner@example.org"]), vec![])
    );
}

#[test]
fn reply_all_keeps_the_sender_in_cc_when_reply_to_redirects() {
    let mail = detail(
        &["alice@example.com"],
        &[OWNER, "bob@example.com"],
        &[],
        &["list@example.com"],
    );
    let (to, mut cc) = get_reply_recipients(&mail, OWNER, true, &[]);
    cc.sort();
    assert_eq!(to, owned(&["list@example.com"]));
    assert_eq!(cc, owned(&["alice@example.com", "bob@example.com"]));
    assert!(get_reply_recipients(&mail, OWNER, false, &[]).1.is_empty());
}

#[test]
fn reply_all_without_reply_to_does_not_duplicate_the_sender() {
    let mail = detail(
        &["alice@example.com"],
        &[OWNER, "bob@example.com"],
        &[],
        &[],
    );
    assert_eq!(
        get_reply_recipients(&mail, OWNER, true, &[]),
        (owned(&["alice@example.com"]), owned(&["bob@example.com"]))
    );
}

// ---- message-id-case.test.mjs ----

#[test]
fn a_replys_references_carry_the_parsed_ids_unchanged() {
    let header = "<Earlier@Example.com>\r\n <AbCdEfGh_IjKlMn-OpQrSt==@protonmail.internalid> <Earlier@Example.com>";
    let mut mail = detail(&[], &[], &[], &[]);
    mail.summary.message_id = Some("<Original@Example.com>".into());
    mail.summary.references = Some(parse_message_ids(header));
    let mut expected = parse_message_ids(header);
    expected.push("<Original@Example.com>".into());
    assert_eq!(reply_references(&mail), Some(expected));
}

// ---- markdown-reply-forward-html-quote.test.mjs ----

fn original(html: Option<&str>, text: &str) -> EmailDetail {
    let mut mail = detail(&["sender@example.com"], &["me@example.com"], &[], &[]);
    mail.summary.subject = "Original subject".into();
    mail.summary.date = Some("2026-01-01T00:00:00.000Z".into());
    mail.text = Some(text.into());
    mail.html = html.map(|h| HtmlBody::Html(h.into()));
    mail
}

#[test]
fn build_reply_html_merges_the_originals_html() {
    let result = build_reply_html(
        &original(
            Some("<p>Original <b>rich</b> body.</p>"),
            "Original plain text body.",
        ),
        "<p>My new reply.</p>",
    );
    assert!(result.contains("<p>My new reply.</p>"));
    assert!(result.contains("<p>Original <b>rich</b> body.</p>"));
    assert!(result.contains("wrote:"));
}

#[test]
fn build_reply_html_escapes_the_text_of_an_original_without_html() {
    let result = build_reply_html(
        &original(None, "Plain original with <angle> brackets."),
        "<p>My reply.</p>",
    );
    assert!(result.contains("Plain original with &lt;angle&gt; brackets."));
    assert!(!result.contains("<angle>"));
}

#[test]
fn build_forward_html_merges_the_originals_html() {
    let mut mail = original(Some("<p>Forwarded original content.</p>"), "x");
    mail.summary.subject = "Quarterly numbers".into();
    let result = build_forward_html(&mail, Some("<p>FYI, see below.</p>"));
    assert!(result.contains("<p>FYI, see below.</p>"));
    assert!(result.contains("<p>Forwarded original content.</p>"));
    assert!(result.contains("Forwarded message"));
    assert!(result.contains("Quarterly numbers"));
}

#[test]
fn build_forward_html_works_without_a_note() {
    let result = build_forward_html(&original(Some("<p>Just the original.</p>"), "x"), None);
    assert!(result.contains("<p>Just the original.</p>"));
}

// ---- the tools, against the fake servers ----

fn source(from: &str, to: &str, cc: &str, subject: &str, references: &str, body: &str) -> Vec<u8> {
    let mut lines = vec![format!("From: {from}"), format!("To: {to}")];
    if !cc.is_empty() {
        lines.push(format!("Cc: {cc}"));
    }
    lines.push(format!("Subject: {subject}"));
    lines.push("Date: Wed, 30 Sep 2026 11:08:56 +0000".into());
    lines.push("Message-ID: <orig@example.com>".into());
    if !references.is_empty() {
        lines.push(format!("References: {references}"));
    }
    lines.extend([
        "MIME-Version: 1.0".to_owned(),
        "Content-Type: text/plain; charset=utf-8".to_owned(),
        String::new(),
        body.to_owned(),
    ]);
    lines.join("\r\n").into_bytes()
}

async fn rig_with(folder: &str, raw: Vec<u8>) -> SendRig {
    let mut folders = rig::mailbox(Vec::new());
    for (name, f) in folders.iter_mut() {
        if name == folder {
            f.messages
                .push(message_from_source(1, &raw, Vec::new(), chrono::Utc::now()));
        }
    }
    SendRig::build(vec![Spec::new(OWNER, folders)], runtime()).await
}

// reply-to-own-sent-draft.test.mjs
#[tokio::test]
async fn create_reply_draft_on_an_own_sent_message_addresses_the_original_recipients() {
    let raw = source(
        OWNER,
        "alice@example.com",
        "bob@example.com",
        "Proposal",
        "",
        "hi",
    );
    let rig = rig_with("Sent", raw).await;
    let answer = rig
        .call(
            "create_reply_draft",
            json!({ "emailId": create_email_id("Sent", 1, Some("2")), "body": "following up", "replyAll": true, "syncToRemote": false }),
        )
        .await;
    assert!(!answer.error, "{}", answer.text);
    assert_eq!(answer.json["to"], json!(["alice@example.com"]));
    assert_eq!(answer.json["cc"], json!(["bob@example.com"]));
}

// reply-html-quote-escape.test.mjs: with isHtml the untrusted original is HTML-escaped into the quote.
const HOSTILE_TEXT: &str =
    "a<b and c>d\r\n<a href=\"https://evil.example/x\">click</a>\r\nsecond line";

async fn hostile_rig(references: &str) -> SendRig {
    let raw = source(
        "\"Bob <b>\" <bob@example.com>",
        OWNER,
        "",
        "Quote <i>please</i>",
        references,
        HOSTILE_TEXT,
    );
    rig_with("INBOX", raw).await
}

fn hostile_id() -> String {
    create_email_id("INBOX", 1, Some("1"))
}

/// The payload a send would carry, read from its dry run (the dry-run-payload tests pin that the two are the same).
async fn previewed_body(
    rig: &SendRig,
    tool: &str,
    extra: serde_json::Value,
) -> (String, serde_json::Value) {
    let mut args = json!({ "emailId": hostile_id(), "appendSignature": false, "dryRun": true });
    for (key, value) in extra.as_object().unwrap() {
        args[key] = value.clone();
    }
    let answer = rig.call(tool, args).await;
    assert!(!answer.error, "{}", answer.text);
    let message = answer.json["message"].clone();
    (message["body"].as_str().unwrap().to_owned(), message)
}

fn assert_quote_is_escaped(html: &str) {
    assert!(
        !html.contains("<a href=\"https://evil.example"),
        "a link from the original must not become live: {html}"
    );
    assert!(
        !html.contains("<b>"),
        "a tag in the sender name must not become markup: {html}"
    );
    assert!(
        !html.contains("<i>please"),
        "a tag in the subject must not become markup: {html}"
    );
    assert!(html.contains("a&lt;b and c&gt;d"), "{html}");
    assert!(html.contains("evil.example"), "{html}");
}

#[tokio::test]
async fn reply_to_email_with_is_html_escapes_the_quoted_original() {
    let rig = hostile_rig("").await;
    let (body, message) = previewed_body(
        &rig,
        "reply_to_email",
        json!({ "body": "<p>Thanks</p>", "isHtml": true }),
    )
    .await;
    assert_eq!(message["isHtml"], true);
    assert!(body.contains("<p>Thanks</p>"));
    assert!(body.contains("<blockquote>"));
    assert_quote_is_escaped(&body);
}

#[tokio::test]
async fn reply_all_email_with_is_html_escapes_the_quoted_original() {
    let rig = hostile_rig("").await;
    let (body, _) = previewed_body(
        &rig,
        "reply_all_email",
        json!({ "body": "<p>Thanks</p>", "isHtml": true }),
    )
    .await;
    assert!(body.contains("<blockquote>"));
    assert_quote_is_escaped(&body);
}

#[tokio::test]
async fn forward_email_with_is_html_escapes_the_forwarded_header_and_original() {
    let rig = hostile_rig("").await;
    let (body, _) = previewed_body(
        &rig,
        "forward_email",
        json!({ "to": "friend@example.com", "body": "<p>FYI</p>", "isHtml": true }),
    )
    .await;
    assert!(body.contains("<p>FYI</p>"));
    assert!(body.contains("bob@example.com"), "{body}");
    assert_quote_is_escaped(&body);
}

#[tokio::test]
async fn plain_text_replies_keep_the_quote_as_text() {
    let rig = hostile_rig("").await;
    let (body, message) = previewed_body(&rig, "reply_to_email", json!({ "body": "Thanks" })).await;
    assert_eq!(message["isHtml"], false);
    assert!(body.contains("Bob <b>"), "{body}");
    assert!(body.contains("a<b and c>d"), "{body}");
}

#[tokio::test]
async fn a_reply_carries_the_whole_references_chain() {
    let rig = hostile_rig("").await;
    let (_, message) = previewed_body(&rig, "reply_to_email", json!({ "body": "Thanks" })).await;
    assert_eq!(
        message["references"],
        json!(["<orig@example.com>"]),
        "no earlier chain: just the parent"
    );

    let rig = hostile_rig("<root@example.com> <mid@example.com>").await;
    let answer = rig
        .call(
            "reply_to_email",
            json!({ "emailId": hostile_id(), "body": "Thanks", "appendSignature": false }),
        )
        .await;
    assert!(!answer.error, "{}", answer.text);
    let data = data_text(&rig.sent(0)[0]);
    assert!(
        data.contains("<root@example.com>")
            && data.contains("<mid@example.com>")
            && data.contains("<orig@example.com>"),
        "{data}"
    );
    assert!(data.contains("In-Reply-To: <orig@example.com>"), "{data}");
}
