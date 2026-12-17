//! Ported from the reference's helpers.test.mjs, trim-slashes, search-key, non-ascii-search, mime-header-string,
//! data-uri-text, html-body-cleanup, hostile-html-timing, redos-guards, listing-compaction, newest-email,
//! calendar-invite-summary, attachment-text-decoding, message-id-case, dedupe-same-message-id, argument-coercion,
//! outgoing-detection, attachment-metadata-trimming and render-markdown-escape (the parts on helpers itself).
#![allow(clippy::unwrap_used)]

use std::time::Duration;

use pmb_core::helpers::*;
use pmb_core::types::{AttachmentKind, EmailAddress, EmailSummary, SearchEmailsInput};
use serde_json::{Value, json};

const LIMIT: Duration = Duration::from_secs(5);

/// This thread's CPU time for `f`: wall-clock time on a busy machine measures the load, not the code.
fn timed<T>(f: impl FnOnce() -> T) -> (Duration, T) {
    let start = cpu_time::ThreadTime::now();
    let result = f();
    (start.elapsed(), result)
}

fn addr(name: Option<&str>, address: &str) -> EmailAddress {
    EmailAddress {
        name: name.map(str::to_owned),
        address: Some(address.to_owned()),
    }
}

// ---- helpers.test.mjs ----

#[test]
fn html_to_markdown_keeps_links_emphasis_and_lists() {
    let markdown = html_to_markdown(Some(
        "<h1>Hello</h1><p>This is <b>bold</b> and a <a href=\"https://example.com\">link</a>.</p><ul><li>one</li><li>two</li></ul>",
    ))
    .unwrap();
    assert!(markdown.contains("# Hello"));
    assert!(markdown.contains("**bold**"));
    assert!(markdown.contains("[link](https://example.com)"));
    assert!(markdown.contains("one") && markdown.contains("two"));
}

#[test]
fn html_to_markdown_replaces_images_with_an_alt_marker() {
    let markdown =
        html_to_markdown(Some("<img src=\"https://tracker.example.com/pixel.gif?very=long&tracking=id\" alt=\"Company logo\">")).unwrap();
    assert!(markdown.contains("[image: Company logo]"));
    assert!(!markdown.contains("tracker.example.com"));
    assert_eq!(html_to_markdown(None), None);
    assert_eq!(html_to_markdown(Some("")), None);
}

#[test]
fn email_ids_round_trip_in_every_format() {
    let id = create_email_id("INBOX", 42, None);
    assert!(
        regex::Regex::new("^INBOX::42::[0-9a-f]{8}$")
            .unwrap()
            .is_match(&id)
    );
    assert_eq!(
        parse_email_id(&id).unwrap(),
        ParsedEmailId {
            folder: "INBOX".into(),
            uid: 42,
            uid_validity: None
        }
    );
    let id = create_email_id("Folders/MCP-Snoozed", 7, None);
    assert_eq!(parse_email_id(&id).unwrap().folder, "Folders/MCP-Snoozed");

    let id = create_email_id("INBOX", 42, Some("1000000001"));
    assert!(
        regex::Regex::new("^INBOX::1000000001::42::[0-9a-f]{8}$")
            .unwrap()
            .is_match(&id)
    );
    assert_eq!(
        parse_email_id(&id).unwrap(),
        ParsedEmailId {
            folder: "INBOX".into(),
            uid: 42,
            uid_validity: Some("1000000001".into())
        }
    );
    let id = create_email_id("Folders/MCP-Snoozed", 7, Some("999"));
    assert_eq!(
        parse_email_id(&id).unwrap().uid_validity.as_deref(),
        Some("999")
    );

    // Legacy pre-checksum ids keep resolving.
    assert_eq!(
        parse_email_id("INBOX::42").unwrap(),
        ParsedEmailId {
            folder: "INBOX".into(),
            uid: 42,
            uid_validity: None
        }
    );
    assert_eq!(
        parse_email_id("Folders%2FMCP-Snoozed::7").unwrap().folder,
        "Folders/MCP-Snoozed"
    );
}

#[test]
fn tampered_or_garbage_email_ids_are_refused() {
    for id in [
        create_email_id("INBOX", 42, None),
        create_email_id("INBOX", 42, Some("1000000001")),
    ] {
        let last = if id.ends_with('0') { "1" } else { "0" };
        let tampered = format!("{}{last}", &id[..id.len() - 1]);
        assert!(
            parse_email_id(&tampered)
                .unwrap_err()
                .to_string()
                .contains("Invalid emailId")
        );
    }
    let id = create_email_id("INBOX", 42, Some("1000000001"));
    let parts: Vec<&str> = id.split("::").collect();
    let tampered = [parts[0], "2000000002", parts[2], parts[3]].join("::");
    assert!(parse_email_id(&tampered).is_err());
    for garbage in ["not-an-email-id", "INBOX::not-a-number", ""] {
        assert!(parse_email_id(garbage).is_err(), "{garbage}");
    }
}

#[test]
fn quoted_history_is_folded_only_at_a_trailing_boundary() {
    let text = "Sure, sounds good to me!\n\nOn Mon, Sep 1, 2026 at 10:00 AM, Alice <alice@example.com> wrote:\n> Are we still on for the meeting tomorrow?\n> I also wanted to ask about the budget.";
    let folded = fold_quoted_history(text);
    assert!(folded.starts_with("Sure, sounds good to me!"));
    assert!(folded.contains("lines of quoted earlier message(s) folded]"));
    assert!(!folded.contains("Are we still on"));

    let folded = fold_quoted_history(
        "My reply text.\n\n-----Original Message-----\nFrom: bob@example.com\nThe original content.",
    );
    assert!(folded.starts_with("My reply text.") && !folded.contains("original content"));

    let folded = fold_quoted_history(
        "New content here.\n\n> line one\n> line two\n> line three\n> line four",
    );
    assert!(folded.starts_with("New content here.") && !folded.contains("line one"));

    let short = "Responding here.\n\n> just one quoted line\n\nMore text after.";
    assert_eq!(fold_quoted_history(short), short);
    assert_eq!(
        fold_quoted_history("Just a normal message with no quoting."),
        "Just a normal message with no quoting."
    );
}

#[test]
fn project_fields_keeps_id_and_requested_fields() {
    let items =
        vec![json!({"id": "1", "subject": "Hello", "from": [{"address": "a@example.com"}]})];
    assert_eq!(project_fields(items.clone(), None), items);
    assert_eq!(project_fields(items.clone(), Some(&[])), items);
    let items = vec![
        json!({"id": "1", "subject": "Hello", "from": [{"address": "a@example.com"}], "preview": "long body text..."}),
        json!({"id": "2", "subject": "World", "from": [{"address": "b@example.com"}], "preview": "another long body..."}),
    ];
    let fields = ["subject".to_owned(), "nonexistentField".to_owned()];
    assert_eq!(
        project_fields(items, Some(&fields)),
        vec![
            json!({"id": "1", "subject": "Hello"}),
            json!({"id": "2", "subject": "World"})
        ]
    );
}

#[test]
fn render_markdown_escapes_link_urls_and_refuses_unsafe_schemes() {
    let html = render_markdown("[click me](http://example.com/\" onmouseover=\"alert(1))").html;
    assert!(!html.contains("onmouseover=\"alert"), "{html}");
    assert!(
        html.contains("href=\"http://example.com/&quot; onmouseover=&quot;alert(1\""),
        "{html}"
    );
    assert_eq!(
        render_markdown("[Anthropic](https://anthropic.com)").html,
        "<p><a href=\"https://anthropic.com\">Anthropic</a></p>"
    );
    assert!(
        render_markdown("[click](javascript:alert(1))")
            .html
            .contains("href=\"#\"")
    );
}

#[test]
fn render_markdown_handles_blocks_and_code() {
    let rendered = render_markdown(
        "# Title\n- a\n- b\n1. one\n> quote\n---\n**bold** *it* ~~x~~ `<b>`\n```js\nlet a = 1 < 2;\n```",
    );
    assert_eq!(
        rendered.html,
        "<h1>Title</h1>\n<ul>\n<li>a</li>\n<li>b</li>\n</ul>\n<ol>\n<li>one</li>\n</ol>\n<blockquote>quote</blockquote>\n<hr>\n<p><strong>bold</strong> <em>it</em> <del>x</del> <code>&lt;b&gt;</code></p>\n<p><pre><code>let a = 1 &lt; 2;</code></pre></p>"
    );
}

#[test]
fn normalize_mailbox_label_keeps_a_bare_percent() {
    assert_eq!(
        normalize_mailbox_label(Some("50% off")).as_deref(),
        Some("50% off")
    );
    assert_eq!(
        normalize_mailbox_label(Some("Labels/50% off")).as_deref(),
        Some("50% off")
    );
    assert_eq!(
        normalize_mailbox_label(Some("100%")).as_deref(),
        Some("100%")
    );
    assert_eq!(
        normalize_mailbox_label(Some("Labels/Caf%C3%A9")).as_deref(),
        Some("Café")
    );
    assert_eq!(
        normalize_mailbox_label(Some(" junk ")).as_deref(),
        Some("Spam")
    );
    assert_eq!(normalize_mailbox_label(Some("  ")), None);
}

// ---- trim-slashes.test.mjs ----

#[test]
fn trim_slashes_matches_the_regex_it_replaced() {
    let old = regex::Regex::new(r"^/+|/+$").unwrap();
    let old_trailing = regex::Regex::new(r"/+$").unwrap();
    for input in [
        "", "/", "///", "a", "/a", "a/", "//a//", "a/b", "/a/b/", "//a//b//", "a//b", "INBOX",
        "/ a /", "a/ /",
    ] {
        assert_eq!(
            trim_slashes(input, true),
            old.replace_all(input, ""),
            "{input:?}"
        );
        assert_eq!(
            trim_slashes(input, false),
            old_trailing.replace(input, ""),
            "{input:?}"
        );
    }
    assert_eq!(trim_slashes("//a//b//", true), "a//b");
    let long = format!("a{}x", "/".repeat(50_000));
    let (elapsed, _) = timed(|| trim_slashes(&long, true));
    assert!(elapsed < LIMIT);
}

// ---- search-key.test.mjs and non-ascii-search.test.mjs ----

#[test]
fn umlauts_are_found_by_folded_and_spelled_out_forms() {
    assert_eq!(search_key("Müller"), "muller\nmueller");
    for needle in ["Müller", "MÜLLER", "muller", "mueller", "Mueller"] {
        assert!(search_includes("Herr Müller aus Köln", needle), "{needle}");
    }
    assert!(
        search_includes("Herr Müller aus Köln", "koln")
            && search_includes("Herr Müller aus Köln", "koeln")
    );
    assert!(search_includes("Mueller GmbH", "Müller") && search_includes("Muller GmbH", "Müller"));
    assert_eq!(search_key("Dueck"), "dueck");
    assert!(
        !search_includes("Dueck", "duck")
            && !search_includes("Samuel", "samul")
            && search_includes("Samuel", "samuel")
    );
    for needle in ["soeren", "soren", "aaberg", "aberg"] {
        assert!(search_includes("Søren Åberg", needle), "{needle}");
    }
    assert!(search_includes("Łódź Michał", "lodz") && search_includes("Łódź Michał", "michal"));
    assert!(search_includes("Straße", "strasse") && search_includes("Straße", "straße"));
    assert!(
        search_includes("Mu\u{0308}ller", "mueller"),
        "NFD-encoded umlaut"
    );
}

#[test]
fn search_needles_and_multi_word_terms() {
    assert_eq!(search_needles("invoice"), ["invoice"]);
    assert_eq!(search_needles("Müller"), ["muller", "mueller"]);
    assert_eq!(search_needles("Łódź"), [fold_search_text("Łódź")]);
    assert!(
        search_includes("Jana Müller", "jana mueller")
            && search_includes("Jana Müller", "jana muller")
    );
    assert!(!search_includes("Jana Müller", "muller jana"));
    assert!(search_needles("\u{0301}").is_empty());
    assert!(!search_includes("abc", "\u{0301}") && !search_includes("", "\u{0301}"));
    assert_eq!(search_needles("e\u{0301}"), ["e"]);
    for letter in ["é", "ß", "ł", "ç", "ñ", "ć", "æ", "œ", "ā"] {
        assert!(!search_key(letter).contains('\n'), "{letter}");
        assert_eq!(search_needles(letter).len(), 1, "{letter}");
    }
    for letter in ["ä", "ö", "ü", "ø", "å"] {
        assert_eq!(search_needles(letter).len(), 2, "{letter}");
    }
    for sample in [
        "",
        "Hello World",
        "INVOICE-2026_03",
        "Tab\tand\nnewline",
        "MiXeD 123 !@#$%^&*()",
    ] {
        assert_eq!(fold_search_text(sample), sample.to_lowercase());
    }
    assert_eq!(fold_search_text("INVOICE Łódź"), "invoice lodz");
    assert!(search_equals("Labels/Café", "labels/cafe"));
}

fn mail(folder: &str, uid: u32, message_id: Option<&str>) -> EmailSummary {
    EmailSummary {
        id: format!("{folder}::{uid}"),
        folder: folder.into(),
        uid,
        seq: uid,
        message_id: message_id.map(str::to_owned),
        ..EmailSummary::default()
    }
}

#[test]
fn non_ascii_criteria_are_narrowed_and_checked_locally() {
    assert!(!has_non_ascii(Some("Pelcova")) && has_non_ascii(Some("Pelcová")));
    assert_eq!(fold_search_text("Pelcová"), "pelcova");
    assert_eq!(
        fold_search_text("Książki Łódź Straße Prägung"),
        "ksiazki lodz strasse pragung"
    );
    assert_eq!(ascii_narrowing("Pelcová"), "Pelcov");
    assert_eq!(ascii_narrowing("Rücksendung"), "cksendung");
    assert_eq!(ascii_narrowing("żż"), "");
    assert_eq!(ascii_narrowing("ża"), "");

    let input = SearchEmailsInput {
        from: Some("alice".into()),
        subject: Some("invoice".into()),
        limit: Some(5),
        ..Default::default()
    };
    let (imap, criteria) = split_non_ascii_criteria(&input);
    assert_eq!(imap, input);
    assert_eq!(criteria, None);

    let input = SearchEmailsInput {
        from: Some("Pelcová".into()),
        subject: Some("żż".into()),
        query: Some("Prägung".into()),
        to: Some("bob".into()),
        ..Default::default()
    };
    let (imap, criteria) = split_non_ascii_criteria(&input);
    assert_eq!(
        imap,
        SearchEmailsInput {
            from: Some("Pelcov".into()),
            query: Some("gung".into()),
            to: Some("bob".into()),
            ..Default::default()
        }
    );
    assert_eq!(
        criteria,
        Some(NonAsciiCriteria {
            from: Some("Pelcová".into()),
            subject: Some("żż".into()),
            query: Some("Prägung".into()),
            ..Default::default()
        })
    );

    let m = EmailSummary {
        from: vec![addr(Some("Pelcová Dita"), "dita@example.cz")],
        subject: "Wycena książki".into(),
        to: vec![addr(None, "me@example.com")],
        ..mail("INBOX", 1, None)
    };
    let only = |field: &str, value: &str| {
        let mut c = NonAsciiCriteria::default();
        let v = Some(value.to_owned());
        match field {
            "from" => c.from = v,
            "to" => c.to = v,
            "subject" => c.subject = v,
            _ => c.query = v,
        }
        c
    };
    assert!(matches_non_ascii_criteria(
        &m,
        &only("from", "Pelcová"),
        None
    ));
    assert!(matches_non_ascii_criteria(
        &m,
        &only("from", "PELCOVA"),
        None
    ));
    assert!(matches_non_ascii_criteria(
        &m,
        &only("subject", "KSIĄŻKI"),
        None
    ));
    assert!(!matches_non_ascii_criteria(
        &m,
        &only("from", "Novák"),
        None
    ));
    assert!(!matches_non_ascii_criteria(
        &m,
        &only("to", "Pelcová"),
        None
    ));
    assert!(matches_non_ascii_criteria(
        &m,
        &only("query", "Prägung"),
        Some("Die Prägung ist teuer.")
    ));
    assert!(!matches_non_ascii_criteria(
        &m,
        &only("query", "Prägung"),
        Some("nothing relevant")
    ));
}

#[test]
fn local_search_filters_match_label_folders_roles_and_domains() {
    let email = EmailSummary {
        folder: "Labels/Newsletters".into(),
        from: vec![addr(None, "news@Shop.Example")],
        has_attachments: true,
        attachments: vec![pmb_core::types::EmailAttachmentSummary {
            filename: Some("Invoice.PDF".into()),
            ..Default::default()
        }],
        ..mail("x", 1, None)
    };
    let filters = |f: SearchEmailsInput| matches_local_search_filters(&email, &f);
    assert!(filters(SearchEmailsInput {
        label: Some("newsletters".into()),
        ..Default::default()
    }));
    assert!(!filters(SearchEmailsInput {
        label: Some("other".into()),
        ..Default::default()
    }));
    assert!(filters(SearchEmailsInput {
        attachment_name: Some("invoice".into()),
        ..Default::default()
    }));
    assert!(filters(SearchEmailsInput {
        sender_domain: Some("shop.example".into()),
        ..Default::default()
    }));
    assert!(filters(SearchEmailsInput {
        mailbox_role: Some("newsletters".into()),
        ..Default::default()
    }));
    assert!(!filters(SearchEmailsInput {
        has_attachment: Some(false),
        ..Default::default()
    }));
    assert!(label_matches_folder("Folders/Work", "work") && label_matches_folder("INBOX", "inbox"));
}

// ---- mime-header-string.test.mjs ----

#[test]
fn mime_header_string_reduces_structured_values() {
    assert_eq!(mime_header_string(&json!("Text/Calendar")), "Text/Calendar");
    assert_eq!(
        mime_header_string(&json!({"value": "application/pdf", "params": {"name": "a.pdf"}})),
        "application/pdf"
    );
    assert_eq!(mime_header_string(&json!(["image/png"])), "image/png");
    assert_eq!(
        mime_header_string(&json!([{"value": "text/plain"}, "ignored"])),
        "text/plain"
    );
    assert_eq!(
        mime_header_string(&json!([null, "", "message/rfc822"])),
        "message/rfc822"
    );
    for empty in [
        Value::Null,
        json!(42),
        json!(true),
        json!({}),
        json!([]),
        json!([{}]),
        json!({"value": 7}),
    ] {
        assert_eq!(mime_header_string(&empty), "", "{empty}");
    }
    let class = |content_type: &str, filename: &str| {
        classify_attachment(&AttachmentClassInput {
            content_type: Some(content_type),
            filename: Some(filename),
            ..Default::default()
        })
    };
    let calendar = class(&mime_header_string(&json!({"value": "text/calendar"})), "");
    assert_eq!(
        calendar,
        AttachmentClass {
            kind: AttachmentKind::Calendar,
            is_calendar_invite: true,
            is_signature: false
        }
    );
    assert_eq!(
        class(
            &mime_header_string(&json!(["application/pkcs7-signature"])),
            ""
        )
        .kind,
        AttachmentKind::Signature
    );
    assert_eq!(
        class("", &mime_header_string(&json!({"value": "photo.JPG"}))).kind,
        AttachmentKind::Image
    );
    assert_eq!(
        classify_attachment(&AttachmentClassInput::default()).kind,
        AttachmentKind::Other
    );
    assert_eq!(class("TEXT/CALENDAR", "").kind, AttachmentKind::Calendar);
    assert_eq!(class("", "smime.p7s").kind, AttachmentKind::Signature);
    assert_eq!(class("message/rfc822", "").kind, AttachmentKind::Message);
    assert_eq!(class("", "a.tgz").kind, AttachmentKind::Archive);
    assert_eq!(class("", "notes.md").kind, AttachmentKind::Text);
    assert_eq!(class("", "report.docx").kind, AttachmentKind::Document);
    assert!(is_text_like_mime_type(Some(&mime_header_string(
        &json!({"value": "application/json"})
    ))));
    assert!(is_text_like_mime_type(Some(&mime_header_string(&json!([
        "text/csv"
    ])))));
    assert!(!is_text_like_mime_type(Some(&mime_header_string(&json!(
        42
    )))));
    assert!(!is_text_like_mime_type(None) && !is_text_like_mime_type(Some("image/png")));
}

#[test]
fn extract_attachments_walks_the_structure() {
    let structure = MessageStructure {
        content_type: Some("multipart/mixed".into()),
        child_nodes: vec![
            MessageStructure {
                part: Some("1".into()),
                content_type: Some("text/plain".into()),
                ..Default::default()
            },
            MessageStructure {
                part: Some("2".into()),
                content_type: Some("application/pdf".into()),
                disposition: Some("attachment".into()),
                disposition_parameters: [("filename".to_owned(), "a.pdf".to_owned())].into(),
                size: Some(10),
                ..Default::default()
            },
            MessageStructure {
                part: Some("3".into()),
                content_type: Some("image/png".into()),
                disposition: Some("INLINE".into()),
                parameters: [("name".to_owned(), "logo.png".to_owned())].into(),
                id: Some("<logo>".into()),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let found = extract_attachments(Some(&structure));
    assert_eq!(found.len(), 2);
    assert_eq!(
        (found[0].id.as_deref(), found[0].kind, found[0].is_inline),
        (Some("2"), Some(AttachmentKind::Document), Some(false))
    );
    assert_eq!(
        (
            found[1].filename.as_deref(),
            found[1].kind,
            found[1].is_inline
        ),
        (Some("logo.png"), Some(AttachmentKind::Image), Some(true))
    );
    assert!(extract_attachments(None).is_empty());
}

#[test]
fn extract_attachments_counts_nameless_non_text_parts_as_the_parsed_message_does() {
    let related = MessageStructure {
        content_type: Some("multipart/related".into()),
        child_nodes: vec![
            MessageStructure {
                part: Some("1".into()),
                content_type: Some("text/html".into()),
                ..Default::default()
            },
            MessageStructure {
                part: Some("2".into()),
                content_type: Some("image/png".into()),
                id: Some("<logo@x>".into()),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let found = extract_attachments(Some(&related));
    assert_eq!(found.len(), 1);
    assert_eq!(
        (found[0].id.as_deref(), found[0].filename.as_deref()),
        (Some("2"), None)
    );
    let plain = MessageStructure {
        content_type: Some("text/plain".into()),
        ..Default::default()
    };
    assert!(extract_attachments(Some(&plain)).is_empty());
    assert!(extract_attachments(Some(&MessageStructure::default())).is_empty());
}

// ---- data-uri-text.test.mjs ----

#[test]
fn data_uris_are_redacted_and_long_links_kept() {
    let uri = format!("data:image/png;base64,{}", "iVBORw0KGgo".repeat(40));
    assert_eq!(
        redact_inline_data(&format!("Hi\n\n[{uri}]\n")),
        "Hi\n\n[image]\n"
    );
    assert!(!redact_inline_data(&format!("see {uri} end")).contains("base64"));
    assert_eq!(redact_inline_data("plain text"), "plain text");
    let link = format!("[https://x.test/reset?token={}]", "a".repeat(400));
    assert_eq!(
        redact_inline_data(&format!("Click here\n{link}")),
        format!("Click here\n{link}")
    );
    for chunk in ["[", "[data:", "(data:x", "data:", "[[[[a"] {
        let input = chunk.repeat(1_000_000 / chunk.len());
        let (elapsed, _) = timed(|| redact_inline_data(&input));
        assert!(elapsed < LIMIT, "{chunk}");
    }
    for img in [
        format!("<img src=\"{uri}\">"),
        format!("<img src=\"{uri}\" alt=\"Logo\">"),
        format!("<a href=\"{uri}\">x</a>"),
    ] {
        assert!(
            !html_to_markdown(Some(&format!("<p>a</p>{img}")))
                .unwrap()
                .contains("data:image"),
            "{img}"
        );
    }
}

// ---- html-body-cleanup.test.mjs and hostile-html-timing.test.mjs ----

#[test]
fn markdown_body_has_no_stylesheet_or_script_text() {
    let styled = "<html><head><style>body{margin:0} .btn{color:#fff;background:#0666eb}</style></head><body><style>@media(max-width:600px){.col{width:100%!important}}</style><script>window.track(\"open\")</script><p>Your international transfer fees are changing.</p></body></html>";
    assert_eq!(
        html_to_markdown(Some(styled)).unwrap().trim(),
        "Your international transfer fees are changing."
    );
    let markdown = html_to_markdown(Some(
        "<style>x{}</style><h1>Title</h1><ul><li>one</li><li>two</li></ul><p><a href=\"https://example.com/a\">site</a></p>",
    ))
    .unwrap();
    assert!(
        regex::Regex::new(r"(?m)^# Title")
            .unwrap()
            .is_match(&markdown)
    );
    assert!(
        regex::Regex::new(r"(?m)^[*-]\s+one")
            .unwrap()
            .is_match(&markdown)
    );
    assert!(markdown.contains("[site](https://example.com/a)"));
    assert_eq!(
        html_to_markdown(Some(
            "<h1>Title</h1><p>Hello <b>big</b> <a href=\"https://x.example\">link</a></p>"
        ))
        .as_deref(),
        Some("# Title\n\nHello **big** [link](https://x.example)")
    );
    assert!(
        html_to_markdown(Some("<table><tr><td>one</td><td>two</td></tr></table>"))
            .unwrap_or_default()
            .contains("one")
    );
}

#[test]
fn preview_drops_comments_and_decodes_entities_once() {
    let strip = |html: &str| strip_html_to_text(Some(html)).unwrap_or_default();
    assert_eq!(
        strip("<!-- 96 <!-- Our international bank transfer fees are changing --><p>Hello</p>"),
        "Hello"
    );
    assert_eq!(
        strip("<!--[if mso]><table><tr><td>Outlook only</td></tr></table><![endif]--><p>Hello</p>"),
        "Hello"
    );
    assert_eq!(
        strip("<p>Hello</p><!-- never closed <p>hidden</p>"),
        "Hello"
    );
    assert_eq!(strip("a<!---->b").replace(' ', ""), "ab");
    assert_eq!(
        strip("<p>We&#39;ve made &quot;changes&quot; &#x2014; read &amp; reply</p>"),
        "We've made \"changes\" — read & reply"
    );
    assert_eq!(strip("<p>&amp;lt;b&amp;gt;</p>"), "&lt;b&gt;");
    assert_eq!(
        strip("<p>&notanentity; &#0; &#xD800;</p>"),
        "&notanentity; &#0; &#xD800;"
    );
    assert_eq!(strip("<p>Hello <b>big</b> world</p>"), "Hello big world");
    assert_eq!(
        strip("a<style>p{color:red}</style>b<SCRIPT>alert(1)</SCRIPT>c"),
        "a b c"
    );
    assert_eq!(
        strip("Tom &amp; Jerry &lt;3 &gt; &nbsp;x"),
        "Tom & Jerry <3 > x"
    );
    assert_eq!(strip("a<style>never closed"), "a never closed");
}

#[test]
fn hostile_html_stays_linear() {
    let hostile = format!("{}x", "<!--".repeat(200_000));
    let (elapsed, _) = timed(|| {
        (
            strip_html_to_text(Some(&hostile)),
            html_to_markdown(Some(&hostile)),
        )
    });
    assert!(elapsed < LIMIT, "{elapsed:?}");
    for hostile in [
        "<a ".repeat(350_000),
        "<style ".repeat(150_000),
        "<script>".repeat(130_000),
        "<".repeat(1_000_000),
    ] {
        let (elapsed, _) = timed(|| strip_html_to_text(Some(&hostile)));
        assert!(elapsed < LIMIT, "{} took {elapsed:?}", &hostile[..12]);
    }
    let (elapsed, _) = timed(|| html_to_markdown(Some(&format!("{}x", "<div>".repeat(200_000)))));
    assert!(elapsed < LIMIT, "{elapsed:?}");
    let (elapsed, _) = timed(|| html_to_markdown(Some(&format!("<{}", "a".repeat(300_000)))));
    assert!(elapsed < LIMIT, "{elapsed:?}");
    let long = "<p>Paragraph of ordinary text.</p>".repeat(30_000);
    let (elapsed, result) = timed(|| html_to_markdown(Some(&long)).unwrap_or_default());
    assert!(elapsed < LIMIT, "{elapsed:?}");
    assert!(result.starts_with("Paragraph of ordinary text."));
    assert!(result.len() <= 10_003);
}

#[test]
fn long_links_are_shortened_unless_a_reader_needs_them() {
    let tracking = format!("https://click.example.com/f/a/{}", "x".repeat(200));
    let unsubscribe = format!("https://click.example.com/unsubscribe/{}", "y".repeat(200));
    let s = |text: &str| shorten_long_links(text, 100);
    assert_eq!(
        s(&format!("[facebook]({tracking})")),
        "[facebook](https://click.example.com/…)"
    );
    assert_eq!(
        s("[short](https://example.com/a)"),
        "[short](https://example.com/a)"
    );
    assert_eq!(
        s(&format!("[leave]({unsubscribe})")),
        format!("[leave]({unsubscribe})")
    );
    assert_eq!(
        s(&format!("[Confirm your email]({tracking})")),
        format!("[Confirm your email]({tracking})")
    );
    assert_eq!(
        s(&format!("[x]({tracking} \"title\")")),
        "[x](https://click.example.com/…)"
    );
    assert_eq!(
        s(&format!("Read more [{tracking}] now")),
        "Read more [https://click.example.com/…] now"
    );
    assert_eq!(
        s(&format!("see {tracking}\nnext")),
        "see https://click.example.com/…\nnext"
    );
    assert_eq!(
        s(&format!("leave [{unsubscribe}]")),
        format!("leave [{unsubscribe}]")
    );
}

// ---- redos-guards.test.mjs (helpers parts) ----

#[test]
fn depth_ids_and_calendars_stay_linear_and_correct() {
    let (elapsed, _) = timed(|| extract_message_id_list(&"<a ".repeat(100_000)));
    assert!(elapsed < LIMIT);
    let calendar = format!("{}{}", "BEGIN:A\n".repeat(50_000), "X:y\n".repeat(50_000));
    let (elapsed, _) = timed(|| summarize_calendar_text(&calendar));
    assert!(elapsed < LIMIT);
    assert!(exceeds_html_depth("<div><div><div></div></div></div>", 2));
    assert!(!exceeds_html_depth("<div><div><div></div></div></div>", 3));
    assert!(!exceeds_html_depth("<div><br><img src=x><div/><p>", 2));
    assert!(!exceeds_html_depth("<div><p>text</p></div><div></div>", 2));
    assert!(exceeds_html_depth("<div <div <div><p><p><p>", 2));
    assert!(!exceeds_html_depth("a < b > c <3 <- x", 0));
    assert_eq!(
        extract_message_id_list("<a@b.c> <D@e.f>"),
        ["<a@b.c>", "<d@e.f>"]
    );
    assert_eq!(extract_message_id_list("<broken <a@b.c>"), ["<a@b.c>"]);
    assert_eq!(
        extract_message_id_list(&["<x@y>", "<z@y>"].join(" ")),
        ["<x@y>", "<z@y>"]
    );
    assert!(extract_message_id_list("").is_empty());
    let text = "BEGIN:VCALENDAR\nMETHOD:REQUEST\nBEGIN:VTIMEZONE\nDTSTART:19700329T020000\nEND:VTIMEZONE\nBEGIN:VEVENT\nSUMMARY:Review\nDTSTART:20260102T100000Z\nBEGIN:VALARM\nSUMMARY:alarm\nEND:VALARM\nEND:VEVENT\nEND:VCALENDAR\n";
    let summary = summarize_calendar_text(text).unwrap();
    assert!(summary.contains("Review") && summary.contains("20260102T100000Z"));
    assert!(
        !summary.contains("19700329") && !summary.contains("alarm"),
        "{summary}"
    );
}

// ---- message-id-case.test.mjs ----

#[test]
fn message_ids_keep_their_case_and_compare_lowercased() {
    let header = "<Earlier@Example.com>\r\n <AbCdEfGh_IjKlMn-OpQrSt==@protonmail.internalid> <Earlier@Example.com>";
    assert_eq!(
        parse_message_ids(header),
        [
            "<Earlier@Example.com>",
            "<AbCdEfGh_IjKlMn-OpQrSt==@protonmail.internalid>"
        ]
    );
    assert_eq!(
        extract_message_id_list(header),
        [
            "<earlier@example.com>",
            "<abcdefgh_ijklmn-opqrst==@protonmail.internalid>"
        ]
    );
}

// ---- calendar-invite-summary.test.mjs and local-dates.test.mjs (F4) ----

fn wrap(events: &[String]) -> String {
    let mut lines = vec!["BEGIN:VCALENDAR".to_owned(), "VERSION:2.0".to_owned()];
    lines.extend(events.iter().cloned());
    lines.push("END:VCALENDAR".into());
    lines.join("\r\n")
}

fn vevent(props: &[&str]) -> String {
    let mut lines = vec!["BEGIN:VEVENT"];
    lines.extend(props);
    lines.push("END:VEVENT");
    lines.join("\r\n")
}

#[test]
fn calendar_summary_reads_the_event_not_the_timezone_rules() {
    let invite = [
        "BEGIN:VCALENDAR",
        "VERSION:2.0",
        "PRODID:-//Proton AG//ProtonCalendar//EN",
        "METHOD:REQUEST",
        "BEGIN:VTIMEZONE",
        "TZID:Europe/Berlin",
        "BEGIN:DAYLIGHT",
        "TZOFFSETFROM:+0100",
        "TZOFFSETTO:+0200",
        "TZNAME:CEST",
        "DTSTART:19700329T020000",
        "RRULE:FREQ=YEARLY;BYMONTH=3;BYDAY=-1SU",
        "END:DAYLIGHT",
        "BEGIN:STANDARD",
        "TZOFFSETFROM:+0200",
        "TZOFFSETTO:+0100",
        "TZNAME:CET",
        "DTSTART:19701025T030000",
        "RRULE:FREQ=YEARLY;BYMONTH=10;BYDAY=-1SU",
        "END:STANDARD",
        "END:VTIMEZONE",
        "BEGIN:VEVENT",
        "UID:abc-123@proton.me",
        "SUMMARY:Project sync",
        "ORGANIZER;CN=Alice:mailto:alice@example.com",
        "DTSTART;TZID=Europe/Berlin:20261012T170000",
        "DTEND;TZID=Europe/Berlin:20261012T180000",
        "LOCATION:Room 4",
        "END:VEVENT",
        "END:VCALENDAR",
    ]
    .join("\r\n");
    assert_eq!(
        summarize_calendar_text(&invite).as_deref(),
        Some(
            "Project sync | mailto:alice@example.com | Starts 20261012T170000 (Europe/Berlin) | Ends 20261012T180000 (Europe/Berlin) | Location Room 4"
        )
    );
    assert_eq!(
        summarize_calendar_text("SUMMARY:Standup\nDTSTART:20261013T090000Z\n").as_deref(),
        Some("Standup | Starts 20261013T090000Z")
    );
    let two = [
        "BEGIN:VCALENDAR",
        "BEGIN:VEVENT",
        "SUMMARY:First",
        "DTSTART:20261012T170000Z",
        "END:VEVENT",
        "BEGIN:VEVENT",
        "SUMMARY:Second",
        "DTSTART:20261013T090000Z",
        "DTEND:20261013T100000Z",
        "LOCATION:Elsewhere",
        "END:VEVENT",
        "END:VCALENDAR",
    ]
    .join("\r\n");
    assert_eq!(
        summarize_calendar_text(&two).as_deref(),
        Some("First | Starts 20261012T170000Z | +1 more event")
    );
}

#[test]
fn calendar_summary_unfolds_unescapes_and_marks_cancellations() {
    let s = |ics: String| summarize_calendar_text(&ics).unwrap_or_default();
    assert_eq!(
        s(wrap(&[vevent(&[
            "SUMMARY:Quarterly planning meeting for the whole",
            "  product organisation",
            "DTSTART:20261012T170000Z"
        ])])),
        "Quarterly planning meeting for the whole product organisation | Starts 20261012T170000Z"
    );
    assert_eq!(
        s(wrap(&[vevent(&[
            "ORGANIZER;CN=\"Doe: John\":mailto:j@x.com",
            "SUMMARY:Sync",
            "DTSTART:20261012T170000Z"
        ])])),
        "Sync | mailto:j@x.com | Starts 20261012T170000Z"
    );
    assert_eq!(
        s(wrap(&[vevent(&[
            "SUMMARY:Lunch\\, then review; notes",
            "LOCATION:Room 4\\nFloor 2",
            "DTSTART:20261012T170000Z"
        ])])),
        "Lunch, then review; notes | Starts 20261012T170000Z | Location Room 4 Floor 2"
    );
    let by_method = [
        "BEGIN:VCALENDAR".to_owned(),
        "METHOD:CANCEL".to_owned(),
        vevent(&["SUMMARY:Standup", "DTSTART:20260101T100000Z"]),
        "END:VCALENDAR".to_owned(),
    ]
    .join("\r\n");
    assert_eq!(
        s(by_method),
        "[Cancelled] Standup | Starts 20260101T100000Z"
    );
    assert_eq!(
        s(wrap(&[vevent(&[
            "SUMMARY:Standup",
            "STATUS:CANCELLED",
            "DTSTART:20260101T100000Z"
        ])])),
        "[Cancelled] Standup | Starts 20260101T100000Z"
    );
    assert_eq!(
        s(wrap(&[vevent(&[
            "SUMMARY:Standup",
            "STATUS:CONFIRMED",
            "DTSTART:20260101T100000Z"
        ])])),
        "Standup | Starts 20260101T100000Z"
    );
    let three = wrap(&[
        vevent(&["SUMMARY:First", "DTSTART:20261012T170000Z"]),
        vevent(&["SUMMARY:Second", "DTSTART:20261013T090000Z"]),
        vevent(&["SUMMARY:Third", "DTSTART:20261014T090000Z"]),
    ]);
    assert_eq!(s(three), "First | Starts 20261012T170000Z | +2 more events");
    let no_event = wrap(&[
        "BEGIN:VTIMEZONE".into(),
        "TZID:Europe/Berlin".into(),
        "BEGIN:DAYLIGHT".into(),
        "DTSTART:19700329T020000".into(),
        "END:DAYLIGHT".into(),
        "END:VTIMEZONE".into(),
    ]);
    assert!(!s(no_event).contains("Starts 19700329"));
}

#[test]
fn calendar_summary_keeps_the_zone_and_the_last_all_day() {
    let event = |lines: &[&str]| {
        let mut all = vec!["BEGIN:VCALENDAR", "BEGIN:VEVENT", "SUMMARY:Call"];
        all.extend(lines);
        all.extend(["END:VEVENT", "END:VCALENDAR"]);
        summarize_calendar_text(&all.join("\r\n")).unwrap_or_default()
    };
    assert_eq!(
        event(&[
            "DTSTART;TZID=America/New_York:20261215T090000",
            "DTEND;TZID=\"America/New_York\":20261215T100000"
        ]),
        "Call | Starts 20261215T090000 (America/New_York) | Ends 20261215T100000 (America/New_York)"
    );
    assert_eq!(
        event(&["DTSTART;VALUE=DATE:20261215", "DTEND;VALUE=DATE:20261216"]),
        "Call | Starts 20261215 | Ends 20261215"
    );
    assert_eq!(
        event(&["DTSTART;VALUE=DATE:20261231", "DTEND;VALUE=DATE:20270103"]),
        "Call | Starts 20261231 | Ends 20270102"
    );
    assert_eq!(
        event(&["DTSTART;VALUE=DATE:20261215", "DTEND;VALUE=DATE:20261215"]),
        "Call | Starts 20261215 | Ends 20261215"
    );
}

// ---- attachment-text-decoding.test.mjs ----

#[test]
fn attachment_text_honours_charsets_and_refuses_binary() {
    assert_eq!(
        decode_attachment_text("Łódź ß ü".as_bytes(), None).as_deref(),
        Some("Łódź ß ü")
    );
    assert_eq!(
        decode_attachment_text(&[0xef, 0xbb, 0xbf, b'h', b'i'], None).as_deref(),
        Some("hi")
    );
    let cp1250 = [
        0x50, 0x6f, 0x6c, 0x73, 0x6b, 0x61, 0x3b, 0xa3, 0xf3, 0x64, 0x9f,
    ];
    assert_eq!(
        decode_attachment_text(&cp1250, Some("windows-1250")).as_deref(),
        Some("Polska;Łódź")
    );
    assert_eq!(
        decode_attachment_text(&[0xa3, 0xf3, 0x64, 0xbc], Some("iso-8859-2")).as_deref(),
        Some("Łódź")
    );
    let muller = [0x4d, 0xfc, 0x6c, 0x6c, 0x65, 0x72];
    assert_eq!(
        decode_attachment_text(&muller, Some("windows-1252")).as_deref(),
        Some("Müller")
    );
    assert_eq!(
        decode_attachment_text(&muller, Some("ISO-8859-1")).as_deref(),
        Some("Müller")
    );
    let mut le = vec![0xff, 0xfe];
    le.extend("Łódź".encode_utf16().flat_map(u16::to_le_bytes));
    assert_eq!(decode_attachment_text(&le, None).as_deref(), Some("Łódź"));
    assert_eq!(
        decode_attachment_text(&[0xfe, 0xff, 0x00, 0x41, 0x01, 0x41], None).as_deref(),
        Some("AŁ")
    );
    assert_eq!(
        decode_attachment_text(b"plain text", Some("x-no-such-charset")).as_deref(),
        Some("plain text")
    );
    let binary: Vec<u8> = (0..100_000u32)
        .map(|i| ((i * 31 + 7) % 256) as u8)
        .collect();
    assert_eq!(decode_attachment_text(&binary, None), None);
    assert_eq!(decode_attachment_text(&[0, 1, 2, 3, 0x41], None), None);
    let mut text = "A normal sentence of reasonable length. "
        .repeat(20)
        .into_bytes();
    text.push(0xff);
    text.extend(b" and more text.");
    assert!(
        decode_attachment_text(&text, None)
            .unwrap()
            .starts_with("A normal sentence")
    );
    assert_eq!(decode_attachment_text(&[], None), None);
}

// ---- listing-compaction.test.mjs and attachment-metadata-trimming.test.mjs ----

fn listing_base() -> Value {
    json!({
        "id": "INBOX::1::14::abcd", "folder": "INBOX", "uid": 14, "seq": 12, "subject": "Hi",
        "from": [{"name": "Ann", "address": "ann@example.com"}],
        "to": [{"name": "", "address": "me@example.com"}],
        "cc": [], "bcc": [],
        "replyTo": [{"name": "Ann", "address": "ANN@example.com"}],
        "date": "2026-09-08T12:55:35.000Z", "internalDate": "2026-09-08T12:55:37.000Z",
        "isRead": true, "isStarred": false, "flags": ["\\Seen"], "labels": [], "attachments": []
    })
}

#[test]
fn listing_compaction_drops_only_derivable_fields() {
    let out = compact_listing_fields(listing_base());
    for key in [
        "seq",
        "cc",
        "bcc",
        "labels",
        "attachments",
        "flags",
        "replyTo",
        "internalDate",
    ] {
        assert!(out.get(key).is_none(), "{key}");
    }
    assert_eq!(out["uid"], 14);
    assert_eq!(out["to"], json!([{"address": "me@example.com"}]));
    assert_eq!(out["from"][0]["name"], "Ann");
    let mut different = listing_base();
    different["replyTo"] = json!([{"address": "other@example.com"}]);
    assert_eq!(
        compact_listing_fields(different)["replyTo"][0]["address"],
        "other@example.com"
    );
    let mut far = listing_base();
    far["internalDate"] = json!("2026-09-09T12:55:37.000Z");
    assert!(compact_listing_fields(far).get("internalDate").is_some());
    let mut answered = listing_base();
    answered["flags"] = json!(["\\Answered", "\\Seen"]);
    assert_eq!(
        compact_listing_fields(answered)["flags"],
        json!(["\\Answered"])
    );
    assert_eq!(compact_listing_fields(Value::Null), Value::Null);
    let projected = project_fields(vec![listing_base()], None);
    assert!(projected[0].get("seq").is_none() && projected[0]["subject"] == "Hi");
}

#[test]
fn listing_trims_attachment_metadata_text_and_references() {
    let attachment = json!({
        "id": "att-1", "filename": "invoice.pdf", "contentType": "application/pdf", "size": 199942,
        "disposition": "attachment", "part": "2", "cid": "39D4751A@example.com",
        "checksum": "bfa47b067753908a26d62113abd8c231", "isInline": false, "kind": "document",
        "isCalendarInvite": false, "isSignature": false
    });
    let result = trim_attachments_for_listing(
        json!({"id": "e1", "subject": "Invoice", "attachments": [attachment]}),
    );
    assert_eq!(
        result["attachments"][0],
        json!({"id": "att-1", "filename": "invoice.pdf", "contentType": "application/pdf", "size": 199942})
    );
    let plain = json!({"id": "e1", "subject": "No attachments"});
    assert_eq!(trim_attachments_for_listing(plain.clone()), plain);
    let result = trim_attachments_for_listing(
        json!({"id": "e1", "subject": "Meeting invite", "attachmentText": "BEGIN:VCALENDAR\n"}),
    );
    assert!(result.get("attachmentText").is_none());
    assert_eq!(result["subject"], "Meeting invite");
    let result = trim_attachments_for_listing(json!({"id": "e1", "references": ["<a@x>"]}));
    assert!(result.get("references").is_none());
}

#[test]
fn listing_leaves_out_inline_images_counts_them_and_keeps_only_resolvable_ids() {
    let logo = json!({"id": "3", "contentType": "image/png", "size": 4000, "disposition": "inline",
        "part": "3", "cid": "logo@x", "isInline": true, "kind": "image"});
    let pixel =
        json!({"id": "4", "contentType": "image/gif", "size": 43, "part": "4", "cid": "px@x"});
    let nameless =
        json!({"id": "5", "contentType": "application/octet-stream", "disposition": "inline"});
    let inline_pdf = json!({"id": "6", "filename": "invoice.pdf", "contentType": "application/pdf",
        "size": 9000, "disposition": "inline", "part": "6"});
    let attached_photo = json!({"id": "c0ffee", "checksum": "c0ffee", "filename": "photo.jpg",
        "contentType": "image/jpeg", "size": 120000, "disposition": "attachment", "cid": "p@x"});
    let result = trim_attachments_for_listing(json!({"id": "e1", "hasAttachments": true,
        "attachments": [logo, pixel, nameless, inline_pdf, attached_photo]}));
    assert_eq!(
        result["attachments"],
        json!([
            {"filename": "invoice.pdf", "contentType": "application/pdf", "size": 9000},
            {"id": "c0ffee", "filename": "photo.jpg", "contentType": "image/jpeg", "size": 120000}
        ])
    );
    assert_eq!(result["inlineParts"], 3);
    assert_eq!(result["hasAttachments"], true);

    // Only inline images: no attachments listed (the empty list is compacted away), the count says why.
    let only_inline = project_fields(
        vec![json!({"id": "e2", "hasAttachments": true, "attachments": [
            {"id": "2", "contentType": "image/png", "disposition": "inline", "cid": "a@x"}]})],
        None,
    );
    assert!(
        only_inline[0].get("attachments").is_none(),
        "{}",
        only_inline[0]
    );
    assert_eq!(only_inline[0]["inlineParts"], 1);
}

// ---- newest-email.test.mjs ----

fn timed_mail(uid: u32, internal: Option<&str>, date: Option<&str>) -> EmailSummary {
    EmailSummary {
        internal_date: internal.map(str::to_owned),
        date: date.map(str::to_owned),
        ..mail("INBOX", uid, None)
    }
}

#[test]
fn newest_email_agrees_with_the_sort() {
    let cases = vec![
        vec![
            timed_mail(1, Some("2026-01-01T00:00:00Z"), None),
            timed_mail(2, Some("2026-03-01T00:00:00Z"), None),
            timed_mail(3, Some("2026-02-01T00:00:00Z"), None),
        ],
        vec![
            timed_mail(1, None, Some("2026-05-01T00:00:00Z")),
            timed_mail(
                2,
                Some("2026-04-01T00:00:00Z"),
                Some("2026-09-01T00:00:00Z"),
            ),
        ],
        vec![
            timed_mail(4, Some("2026-01-01T00:00:00Z"), None),
            timed_mail(9, Some("2026-01-01T00:00:00Z"), None),
            timed_mail(7, Some("2026-01-01T00:00:00Z"), None),
        ],
        vec![timed_mail(5, None, None), timed_mail(6, None, None)],
        vec![timed_mail(3, Some("2026-01-01T00:00:00Z"), None)],
    ];
    for emails in cases {
        let newest = newest_email(&emails).map(|e| e.uid);
        assert_eq!(newest, sort_emails_by_newest(emails).first().map(|e| e.uid));
    }
    assert!(newest_email::<EmailSummary>(&[]).is_none());
    let sorted = sort_emails_by_newest(vec![
        timed_mail(1, Some("2026-01-01T00:00:00Z"), None),
        timed_mail(2, Some("2026-03-01T00:00:00Z"), None),
        timed_mail(3, Some("2026-03-01T00:00:00Z"), None),
    ]);
    assert_eq!(sorted.iter().map(|e| e.uid).collect::<Vec<_>>(), [3, 2, 1]);
}

// ---- dedupe-same-message-id.test.mjs ----

#[test]
fn dedupe_keeps_same_folder_duplicates_and_collapses_cross_folder_copies() {
    let ids = |emails: Vec<EmailSummary>| {
        dedupe_emails(emails)
            .into_iter()
            .map(|e| e.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        ids(vec![
            mail("INBOX", 1, Some("<dup@x>")),
            mail("INBOX", 2, Some("<dup@x>"))
        ]),
        ["INBOX::1", "INBOX::2"]
    );
    assert_eq!(
        ids(vec![
            mail("INBOX", 1, Some("<a@x>")),
            mail("Labels/news", 7, Some("<a@x>")),
            mail("INBOX", 2, Some("<b@x>"))
        ]),
        ["INBOX::1", "INBOX::2"]
    );
    assert_eq!(
        ids(vec![
            mail("INBOX", 1, None),
            mail("INBOX", 1, None),
            mail("INBOX", 2, None)
        ]),
        ["INBOX::1", "INBOX::2"]
    );
}

// ---- argument-coercion.test.mjs ----

#[test]
fn booleans_and_limits_are_read_strictly() {
    for value in [
        json!(true),
        json!("true"),
        json!("TRUE"),
        json!(" True "),
        json!("yes"),
        json!("1"),
        json!(1),
        json!("on"),
    ] {
        assert_eq!(normalize_boolean(Some(&value), false), Ok(true), "{value}");
    }
    for value in [
        json!(false),
        json!("false"),
        json!("FALSE"),
        json!(" no "),
        json!("0"),
        json!(0),
        json!("off"),
    ] {
        assert_eq!(normalize_boolean(Some(&value), true), Ok(false), "{value}");
    }
    for value in [None, Some(Value::Null), Some(json!(""))] {
        assert_eq!(normalize_boolean(value.as_ref(), true), Ok(true));
        assert_eq!(normalize_boolean(value.as_ref(), false), Ok(false));
    }
    for value in [
        json!("maybe"),
        json!("tru"),
        json!(2),
        json!(-1),
        json!({}),
        json!([]),
        json!("dry"),
    ] {
        assert!(normalize_boolean(Some(&value), false).is_err(), "{value}");
    }
    assert_eq!(
        normalize_boolean(Some(&json!("maybe")), false)
            .unwrap_err()
            .to_string(),
        "Expected true or false but got \"maybe\"."
    );
    let limit = |value: Option<Value>| normalize_limit(value.as_ref(), 10, 1, 250);
    assert_eq!(limit(Some(json!("5"))), Ok(5));
    assert_eq!(limit(Some(json!(" 7 "))), Ok(7));
    assert_eq!(limit(None), Ok(10));
    assert_eq!(limit(Some(Value::Null)), Ok(10));
    assert_eq!(limit(Some(json!(-3))), Ok(1));
    assert_eq!(limit(Some(json!(1e9))), Ok(250));
    assert_eq!(limit(Some(json!(2.9))), Ok(2));
    for value in [json!("abc"), json!("5x"), json!(true), json!({}), json!([])] {
        assert!(limit(Some(value.clone())).is_err(), "{value}");
    }
    assert_eq!(
        limit(Some(json!("abc"))).unwrap_err().to_string(),
        "Expected a number but got \"abc\"."
    );
    assert_eq!(optional_integer(None, 1, 5), Ok(None));
    assert_eq!(optional_integer(Some(&json!("9")), 1, 5), Ok(Some(5)));
    assert_eq!(
        optional_number(Some(&json!("1.5")), 0.0, 10.0),
        Ok(Some(1.5))
    );
    assert_eq!(optional_boolean(Some(&json!(""))), Ok(None));
    assert_eq!(optional_boolean(Some(&json!("yes"))), Ok(Some(true)));
}

// ---- outgoing-detection.test.mjs (helper parts) ----

#[test]
fn outgoing_messages_are_from_the_owner_or_in_sent() {
    let owner = Some("owner@example.com");
    for address in [
        "owner@example.com",
        "Owner@Example.com",
        "owner+work@example.com",
    ] {
        assert!(
            is_outgoing_message(&[addr(None, address)], Some("INBOX"), owner),
            "{address}"
        );
    }
    assert!(!is_outgoing_message(
        &[addr(None, "someone@example.com")],
        Some("INBOX"),
        owner
    ));
    assert!(!is_outgoing_message(
        &[addr(None, "owner@example.org")],
        Some("INBOX"),
        owner
    ));
    assert!(is_outgoing_message(
        &[addr(None, "alias@pm.me")],
        Some("Sent"),
        owner
    ));
    assert!(!is_outgoing_message(
        &[addr(None, "alias@pm.me")],
        Some("INBOX"),
        owner
    ));
}

// ---- addresses, file names and the rest ----

#[test]
fn addresses_accounts_and_subjects() {
    assert_eq!(
        parse_emails(Some("a@x.com; b@y.com ,, ")),
        ["a@x.com", "b@y.com"]
    );
    assert!(
        is_valid_email("a.b+c@sub.example.com")
            && !is_valid_email("a@b@c")
            && !is_valid_email("a@-b.com")
    );
    let error =
        ensure_valid_emails(&["ok@x.com".into(), "bad\u{202E}\nname".into()], "to").unwrap_err();
    assert_eq!(error.to_string(), "Invalid to email address(es): bad name");
    assert_eq!(
        slugify_account_address(" Work.Me+tag@Example.COM "),
        "work-me-tag-example-com"
    );
    let id = with_account_prefix(Some("work-example-com"), "INBOX::1::abc");
    assert_eq!(
        split_account_prefix(&id, &["work-example-com".into()]),
        (Some("work-example-com".into()), "INBOX::1::abc")
    );
    assert_eq!(with_account_prefix(None, "x"), "x");
    assert_eq!(
        normalize_subject_for_thread("  Re: FWD:re:  Hello   there "),
        "Hello there"
    );
    assert_eq!(normalize_subject_for_thread("Re:"), "(no subject)");
    assert_eq!(
        extract_domain("A@Example.COM").as_deref(),
        Some("example.com")
    );
    assert_eq!(extract_domain("a@b@c"), None);
    assert_eq!(
        normalize_message_id(Some(" <A b@X> ")).as_deref(),
        Some("<ab@x>")
    );
    assert!(is_self_address(
        Some("Owner+x@Example.com"),
        Some("owner@example.com")
    ));
    assert!(!is_self_address(Some(""), Some("")));
    assert_eq!(
        preview_text(Some("  a \n\t b  "), 220).as_deref(),
        Some("a b")
    );
    assert_eq!(preview_text(Some("abcdef"), 4).as_deref(), Some("abc..."));
    assert_eq!(preview_text(Some("a😀bc"), 3).as_deref(), Some("a..."));
    assert_eq!(preview_text(Some("   "), 10), None);
}

#[test]
fn file_names_from_mail_are_made_safe() {
    assert_eq!(
        sanitize_file_name(Some("../../etc/passwd"), "attachment"),
        "____etc_passwd"
    );
    assert_eq!(sanitize_file_name(Some(".."), "attachment"), "attachment");
    assert_eq!(sanitize_file_name(Some("report. "), "attachment"), "report");
    assert_eq!(
        sanitize_file_name(Some("CON.txt"), "attachment"),
        "_CON.txt"
    );
    assert_eq!(sanitize_file_name(Some("a\u{0}b:c"), "attachment"), "ab_c");
    assert_eq!(sanitize_file_name(None, ""), "attachment");
    let long = format!("{}.pdf", "é".repeat(300));
    let safe = sanitize_file_name(Some(&long), "attachment");
    assert!(safe.len() <= 200 && safe.ends_with(".pdf"), "{safe}");
    assert!(
        is_path_inside("/a", "/a/b", '/')
            && is_path_inside("/", "/x", '/')
            && !is_path_inside("/a", "/ab", '/')
    );
    assert!(is_path_inside("/a", "/a", '/'));
}

#[test]
fn stringify_for_json_uses_two_space_indent() {
    assert_eq!(
        stringify_for_json(&json!({"a": [1]})),
        "{\n  \"a\": [\n    1\n  ]\n}"
    );
}
