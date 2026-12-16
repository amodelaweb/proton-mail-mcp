//! The plain-text reply and forward builders of compose.ts (reference body-edges.test.mjs; expected texts taken from
//! the reference's own output).
#![allow(clippy::unwrap_used)]

use pmb_core::types::{EmailAddress, EmailDetail, EmailSummary};
use pmb_tools::compose::{
    build_forward_text, build_reply_text, prefixed_subject, quote_plain_text, reply_references,
    trim_body_edges,
};

fn address(name: Option<&str>, value: &str) -> EmailAddress {
    EmailAddress {
        name: name.map(str::to_owned),
        address: Some(value.into()),
    }
}

fn detail(date: Option<&str>, text: Option<&str>) -> EmailDetail {
    EmailDetail {
        summary: EmailSummary {
            from: vec![address(Some("Ann"), "ann@example.com")],
            to: vec![address(None, "o@example.com")],
            cc: vec![address(Some("Ćma 😀"), "c@example.com")],
            subject: "Zażółć 😀".into(),
            date: date.map(str::to_owned),
            references: Some(vec!["<a@x>".into(), "<b@x>".into()]),
            message_id: Some("<b@x>".into()),
            ..EmailSummary::default()
        },
        text: text.map(str::to_owned),
        html: None,
        headers: serde_json::Map::new(),
        labels_complete: None,
    }
}

// body-edges.test.mjs
#[test]
fn reply_keeps_the_first_lines_indentation_and_drops_surrounding_blank_lines() {
    let out = build_reply_text(
        &detail(Some("2026-01-02T03:04:05Z"), Some("orig")),
        "\n\n    indented()\nnext\n\n",
    );
    assert!(out.starts_with("    indented()\nnext\n\nOn "), "{out:?}");
}

#[test]
fn forward_keeps_indentation_and_a_blank_line_before_the_forwarded_block() {
    let mail = detail(Some("2026-01-02T03:04:05Z"), Some("orig"));
    let out = build_forward_text(&mail, Some("  hi\n"));
    assert!(
        out.starts_with("  hi\n\n---------- Forwarded message"),
        "{out:?}"
    );
    assert!(build_forward_text(&mail, None).starts_with("---------- Forwarded message"));
}

#[test]
fn a_reply_quotes_every_line_under_the_attribution() {
    // A date that does not parse is shown as is (a parsed one is local time: see the HTML builder tests).
    let out = build_reply_text(
        &detail(Some("soon"), Some("line1\r\nline2\n")),
        "Thanks 😀\n",
    );
    assert_eq!(
        out,
        "Thanks 😀\n\nOn soon, Ann <ann@example.com> wrote:\n> line1\n> line2\n> "
    );
    let mut bare = detail(None, Some(""));
    bare.summary.from.clear();
    assert_eq!(
        build_reply_text(&bare, "x"),
        "x\n\nOn an unknown date, the sender wrote:\n> "
    );
}

#[test]
fn a_forward_carries_the_original_headers_and_text() {
    assert_eq!(
        build_forward_text(
            &detail(Some("2026-01-02T03:04:05Z"), Some("line1\r\nline2\n")),
            Some("fyi")
        ),
        "fyi\n\n---------- Forwarded message ---------\nFrom: Ann <ann@example.com>\nDate: 2026-01-02T03:04:05Z\nSubject: Zażółć 😀\nTo: o@example.com\nCc: Ćma 😀 <c@example.com>\n\nline1\r\nline2\n"
    );
    // No Cc line without Cc; the preview stands in for an empty text, the internal date for a missing date.
    let mut mail = detail(None, Some(""));
    mail.summary.cc.clear();
    mail.summary.preview = Some("pre".into());
    mail.summary.internal_date = Some("2026-01-03T00:00:00Z".into());
    assert_eq!(
        build_forward_text(&mail, None),
        "---------- Forwarded message ---------\nFrom: Ann <ann@example.com>\nDate: 2026-01-03T00:00:00Z\nSubject: Zażółć 😀\nTo: o@example.com\n\npre"
    );
}

#[test]
fn references_are_the_chain_then_the_message_id_without_duplicates() {
    let mail = detail(None, None);
    assert_eq!(reply_references(&mail).unwrap(), ["<a@x>", "<b@x>"]);
    let mut empty = detail(None, None);
    empty.summary.references = Some(Vec::new());
    empty.summary.message_id = None;
    assert_eq!(reply_references(&empty), None);
    empty.summary.references = Some(vec!["<a@x>".into()]);
    assert_eq!(reply_references(&empty).unwrap(), ["<a@x>"]);
}

#[test]
fn subject_prefix_is_added_once() {
    assert_eq!(prefixed_subject("  re: hi ", "Re:"), "re: hi");
    assert_eq!(prefixed_subject("RE: x", "Re:"), "RE: x");
    assert_eq!(prefixed_subject("Fwd: Re: x", "Re:"), "Re: Fwd: Re: x");
    assert_eq!(prefixed_subject("hi", "Fwd:"), "Fwd: hi");
}

#[test]
fn quoting_and_trimming() {
    assert_eq!(quote_plain_text("a\r\nb\n\nc"), "> a\n> b\n> \n> c");
    assert_eq!(trim_body_edges(" \t\n\r\n  x\n y \n\n "), "  x\n y");
}
