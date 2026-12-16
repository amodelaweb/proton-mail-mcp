//! Quoting a reply or a forward: the compose builders (reference markdown-reply-forward-html-quote, body-edges,
//! html-draft-quote, the builder half of reply-html-quote-escape, the stripUnshippableImages part of redos-guards)
//! and the draft tools that use them.
#![allow(clippy::unwrap_used)]

#[path = "sending_rig.rs"]
mod rig;

use pmb_core::helpers::create_email_id;
use pmb_core::types::{EmailAddress, EmailDetail, EmailSummary, HtmlBody};
use pmb_mail::testing::fake_bridge::{MessageOptions, create_message};
use pmb_tools::compose::{
    build_forward_html, build_forward_text, build_reply_html, build_reply_text, format_quote_date,
    strip_unshippable_images,
};
use rig::{SendRig, Spec, mailbox, runtime};
use serde_json::json;

fn address(name: Option<&str>, value: &str) -> EmailAddress {
    EmailAddress {
        name: name.map(str::to_owned),
        address: Some(value.into()),
    }
}

fn detail(text: &str, html: Option<&str>) -> EmailDetail {
    EmailDetail {
        summary: EmailSummary {
            id: "INBOX::1".into(),
            subject: "Original subject".into(),
            from: vec![address(Some("Sender"), "sender@example.com")],
            to: vec![address(Some("Me"), "me@example.com")],
            date: Some("2026-01-01T00:00:00.000Z".into()),
            ..EmailSummary::default()
        },
        text: Some(text.into()),
        html: html.map(|h| HtmlBody::Html(h.into())),
        headers: serde_json::Map::new(),
        labels_complete: None,
    }
}

// markdown-reply-forward-html-quote.test.mjs
#[test]
fn build_reply_html_merges_the_original_html() {
    let result = build_reply_html(
        &detail(
            "Original plain text body.",
            Some("<p>Original <b>rich</b> body.</p>"),
        ),
        "<p>My new reply.</p>",
    );
    assert!(result.contains("<p>My new reply.</p>"));
    assert!(result.contains("<p>Original <b>rich</b> body.</p>"));
    assert!(result.contains("wrote:"));
}

#[test]
fn build_reply_html_escapes_the_text_when_the_original_has_no_html() {
    let result = build_reply_html(
        &detail("Plain original with <angle> brackets.", None),
        "<p>My reply.</p>",
    );
    assert!(result.contains("Plain original with &lt;angle&gt; brackets."));
    assert!(!result.contains("<angle>"));
}

#[test]
fn build_forward_html_merges_the_original_html() {
    let mut original = detail("x", Some("<p>Forwarded original content.</p>"));
    original.summary.subject = "Quarterly numbers".into();
    let result = build_forward_html(&original, Some("<p>FYI, see below.</p>"));
    assert!(result.contains("<p>FYI, see below.</p>"));
    assert!(result.contains("<p>Forwarded original content.</p>"));
    assert!(result.contains("Forwarded message"));
    assert!(result.contains("Quarterly numbers"));
}

#[test]
fn build_forward_html_works_without_a_note() {
    let result = build_forward_html(&detail("x", Some("<p>Just the original.</p>")), None);
    assert!(result.contains("<p>Just the original.</p>"));
}

// body-edges.test.mjs
fn edges_detail() -> EmailDetail {
    let mut original = detail("orig", None);
    original.summary.from = vec![address(None, "a@example.com")];
    original.summary.date = Some("2026-01-02T03:04:05Z".into());
    original
}

#[test]
fn reply_keeps_the_first_line_indentation_and_drops_blank_lines_around() {
    let out = build_reply_text(&edges_detail(), "\n\n    indented()\nnext\n\n");
    assert!(out.starts_with("    indented()\nnext\n\nOn "), "{out:?}");
}

#[test]
fn forward_keeps_indentation_and_a_blank_line_before_the_block() {
    let out = build_forward_text(&edges_detail(), Some("  hi\n"));
    assert!(
        out.starts_with("  hi\n\n---------- Forwarded message"),
        "{out:?}"
    );
    assert!(build_forward_text(&edges_detail(), None).starts_with("---------- Forwarded message"));
}

// html-draft-quote.test.mjs (builder half)
#[test]
fn strip_unshippable_images_keeps_real_images_and_alt_text() {
    let html = r#"<p>x</p><img src="data:image/png;base64,AAAA" alt="Logo"><img src='cid:abc'><img src="https://e.x/a.png" alt="Remote">"#;
    let out = strip_unshippable_images(html);
    assert!(
        !out.contains("data:image") && !out.contains("cid:"),
        "{out}"
    );
    assert!(out.contains("[Logo]"));
    assert!(
        out.contains("https://e.x/a.png"),
        "ordinary images are left for the sanitizer"
    );
}

#[test]
fn a_reply_quoting_an_inline_logo_carries_no_base64_and_a_readable_date() {
    let big = "A".repeat(50_000);
    let mut original = detail(
        "Line one",
        Some(&format!(
            r#"<p>Hi</p><img src="data:image/png;base64,{big}" alt="Logo" width="10">"#
        )),
    );
    original.summary.date = Some("2026-09-30T11:08:56.000Z".into());
    let html = build_reply_html(&original, "<p>Thanks</p>");
    assert!(!html.contains("base64"));
    assert!(html.len() < 1000);
    assert!(
        !regex::Regex::new(r"T\d\d:\d\d:\d\d")
            .unwrap()
            .is_match(&html),
        "{html}"
    );
    assert!(
        regex::Regex::new(r"\w{3} \d{1,2} Sep\w* 2026, \d\d:\d\d")
            .unwrap()
            .is_match(&html),
        "{html}"
    );
    assert!(!build_forward_html(&original, Some("<p>FYI</p>")).contains("base64"));
}

#[test]
fn format_quote_date_formats_a_date_and_passes_anything_else_through() {
    // Noon UTC is the 30th in every zone within ±11h.
    let formatted = format_quote_date("2026-09-30T12:00:00.000Z");
    assert!(
        regex::Regex::new(r"^Wed 30 Sep\w* 2026, \d\d:\d\d$")
            .unwrap()
            .is_match(&formatted),
        "{formatted}"
    );
    assert_eq!(format_quote_date("an unknown date"), "an unknown date");
}

// redos-guards.test.mjs
#[test]
fn stripping_images_stays_linear_on_unclosed_tags_and_quotes() {
    for input in [
        format!("<img {}", "a".repeat(300_000)),
        format!("<img {}", "\"".repeat(200_000)),
        "<img \"".repeat(60_000),
        "<img '".repeat(60_000),
        "<img a=\"x".repeat(40_000),
    ] {
        // This thread's CPU time: wall-clock time on a busy machine measures the load, not the code.
        let started = cpu_time::ThreadTime::now();
        strip_unshippable_images(&input);
        assert!(
            started.elapsed().as_millis() < 2_000,
            "took {:?}",
            started.elapsed()
        );
    }
}

// reply-html-quote-escape.test.mjs (builder half; the send half is the sending tools')
fn hostile() -> EmailDetail {
    let mut original = detail(
        "a<b and c>d\n<a href=\"https://evil.example/x\">click</a>\nsecond line",
        None,
    );
    original.summary.subject = "Quote <i>please</i>".into();
    original.summary.from = vec![address(Some("Bob <b>"), "bob@example.com")];
    original
}

fn assert_quote_is_escaped(html: &str) {
    assert!(!html.contains("<a href=\"https://evil.example"), "{html}");
    assert!(!html.contains("<b>"), "{html}");
    assert!(!html.contains("<i>please"), "{html}");
    assert!(html.contains("a&lt;b and c&gt;d"), "{html}");
    assert!(html.contains("evil.example"), "{html}");
}

#[test]
fn html_reply_and_forward_escape_the_quoted_original() {
    let reply = build_reply_html(&hostile(), "<p>Thanks</p>");
    assert!(reply.contains("<p>Thanks</p>") && reply.contains("<blockquote>"));
    assert_quote_is_escaped(&reply);
    let forward = build_forward_html(&hostile(), Some("<p>FYI</p>"));
    assert!(forward.contains("<p>FYI</p>") && forward.contains("bob@example.com"));
    assert_quote_is_escaped(&forward);
}

#[test]
fn plain_text_reply_quotes_the_original_unescaped() {
    let reply = build_reply_text(&hostile(), "Thanks");
    assert!(reply.contains("Bob <b>"));
    assert!(reply.contains("a<b and c>d"));
}

// html-draft-quote.test.mjs (tool half): the draft tools pick the quote that matches the body.
async fn draft_rig() -> SendRig {
    let original = create_message(
        5,
        MessageOptions {
            subject: Some("Offer".into()),
            from: Some("dita@example.com".into()),
            body: Some("Line one\r\n\r\nLine two".into()),
            ..MessageOptions::default()
        },
    );
    SendRig::build(
        vec![Spec::new("owner@example.com", mailbox(vec![original]))],
        runtime(),
    )
    .await
}

async fn draft_body(rig: &SendRig, tool: &str, mut args: serde_json::Value) -> String {
    args["emailId"] = json!(create_email_id("INBOX", 5, Some("1")));
    args["syncToRemote"] = json!(false);
    let answer = rig.call(tool, args).await;
    assert!(!answer.error, "{}", answer.text);
    answer.json["body"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn create_reply_draft_with_is_html_quotes_in_a_blockquote() {
    let rig = draft_rig().await;
    let html = draft_body(
        &rig,
        "create_reply_draft",
        json!({ "body": "<p>Thanks</p>", "isHtml": true }),
    )
    .await;
    assert!(html.contains("<blockquote>"), "{html}");
    assert!(
        !regex::Regex::new(r"(^|\n)(&gt;|>) ")
            .unwrap()
            .is_match(&html),
        "{html}"
    );
    assert!(html.contains("Line one"));
}

#[tokio::test]
async fn create_reply_draft_without_is_html_keeps_the_text_quote() {
    let rig = draft_rig().await;
    let text = draft_body(&rig, "create_reply_draft", json!({ "body": "Thanks" })).await;
    assert!(text.contains("\n> Line one"), "{text}");
    assert!(!text.contains("<blockquote>"));
}

#[tokio::test]
async fn create_forward_draft_with_is_html_forwards_as_html() {
    let rig = draft_rig().await;
    let html = draft_body(
        &rig,
        "create_forward_draft",
        json!({ "to": "x@example.com", "body": "<p>FYI</p>", "isHtml": true }),
    )
    .await;
    assert!(
        html.contains("<p>---------- Forwarded message ---------</p>"),
        "{html}"
    );
}
