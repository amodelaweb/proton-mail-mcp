//! Building outgoing messages without a server (reference smtp.test.mjs, sanitizer-data-uri-whitespace,
//! sanitizer-link-schemes, data-uri-text, respond-to-invite, autoresponder-integration, send-draft-unknown-outcome).
#![allow(clippy::unwrap_used)]

mod smtp_common;

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use base64::Engine;
use mail_parser::MessageParser;
use pmb_core::types::{EmailAttachmentInput, IcalEvent, SendEmailInput};
use pmb_mail::MailError;
use pmb_mail::error::ErrorKind;
use pmb_mail::smtp::{
    SmtpService, apply_signature, inject_bcc_header, plain_text_to_html, sanitize_header,
    send_outcome_is_unknown,
};
use smtp_common::{bodies, config, header_block, input, visible};

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn service() -> SmtpService {
    SmtpService::with_env(config(), HashMap::new())
}

fn service_env(pairs: &[(&str, &str)]) -> SmtpService {
    SmtpService::with_env(
        config(),
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect(),
    )
}

fn html_input(body: &str, html_body: Option<&str>) -> SendEmailInput {
    SendEmailInput {
        is_html: Some(true),
        html_body: html_body.map(str::to_owned),
        ..input("victim@example.com", "HTML test", body)
    }
}

async fn raw(service: &SmtpService, input: &SendEmailInput) -> Vec<u8> {
    service.build_raw_message(input, false).await.unwrap()
}

#[test]
fn sanitize_header_replaces_cr_and_lf_with_spaces() {
    assert_eq!(sanitize_header("hello\r\nBcc: evil"), "hello  Bcc: evil");
    assert_eq!(sanitize_header("normal subject"), "normal subject");
}

#[tokio::test]
async fn crlf_header_injection_from_subject_and_from_name_is_neutralized() {
    let message = raw(
        &service(),
        &SendEmailInput {
            from_name: Some("Attacker\r\nX-Injected: true".into()),
            ..input(
                "victim@example.com",
                "Hello\r\nBcc: attacker@evil.com",
                "plain text body",
            )
        },
    )
    .await;
    let lines: Vec<String> = header_block(&message)
        .split("\r\n")
        .map(|l| l.trim().to_lowercase())
        .collect();
    assert!(!lines.iter().any(|l| l.starts_with("bcc:")));
    assert!(!lines.iter().any(|l| l.starts_with("x-injected:")));
    let parsed = MessageParser::new().parse(&message).unwrap();
    assert!(parsed.subject().unwrap().starts_with("Hello"));
}

#[tokio::test]
async fn from_is_the_callers_address_or_the_bridge_login() {
    let from_of = |message: &[u8]| {
        let parsed = MessageParser::new().parse(message).unwrap();
        parsed
            .from()
            .unwrap()
            .first()
            .unwrap()
            .address()
            .unwrap()
            .to_owned()
    };
    let alias = raw(
        &service(),
        &SendEmailInput {
            from: Some("owner@pm.me".into()),
            ..input("victim@example.com", "Hi", "b")
        },
    )
    .await;
    assert_eq!(from_of(&alias), "owner@pm.me");
    assert!(
        !header_block(&alias)
            .to_lowercase()
            .contains("owner@example.com")
    );
    let default = raw(&service(), &input("victim@example.com", "Hi", "b")).await;
    assert_eq!(from_of(&default), "owner@example.com");
    let invalid = raw(
        &service(),
        &SendEmailInput {
            from: Some("not-an-email".into()),
            ..input("victim@example.com", "Hi", "b")
        },
    )
    .await;
    assert_eq!(from_of(&invalid), "owner@example.com");
}

#[tokio::test]
async fn inline_cid_image_survives_but_http_image_is_stripped() {
    let message = raw(
        &service(),
        &SendEmailInput {
            attachments: Some(vec![EmailAttachmentInput {
                filename: "logo.png".into(),
                content: b64(b"fake-png-bytes"),
                content_type: Some("image/png".into()),
                cid: Some("logo123".into()),
                content_disposition: Some("inline".into()),
            }]),
            ..html_input("fallback text", Some(r#"<p>Best,</p><img src="cid:logo123" alt="Logo"><img src="http://evil.example.com/track.png">"#))
        },
    )
    .await;
    let seen = visible(&message);
    assert!(seen.contains(r#"src="cid:logo123""#));
    assert!(!seen.contains("evil.example.com"));
}

#[tokio::test]
async fn protocol_relative_image_is_stripped() {
    let message = raw(
        &service(),
        &html_input(
            "fallback",
            Some(r#"<p>Best,</p><img src="//tracking.example/pixel?token=fixture">"#),
        ),
    )
    .await;
    assert!(!visible(&message).contains("tracking.example"));
}

#[tokio::test]
async fn script_tags_are_sanitized_out_by_default() {
    let message = raw(
        &service(),
        &html_input(
            "fallback text",
            Some(r#"<p>hello</p><script>alert("xss")</script>"#),
        ),
    )
    .await;
    let seen = visible(&message);
    assert!(!seen.contains("<script>"));
    assert!(seen.contains("hello"));
}

#[tokio::test]
async fn raw_pre_sanitization_html_does_not_leak_into_the_text_part() {
    let message = raw(
        &service(),
        &html_input(
            r#"<p>Hi</p><script>alert(1)</script><a href="javascript:evil()">x</a>"#,
            None,
        ),
    )
    .await;
    let seen = visible(&message);
    assert!(!seen.contains("<script>"));
    assert!(!seen.contains("javascript:"));
    let text = bodies(&message, false);
    assert!(
        !text.contains("<p>"),
        "the text part is converted, not the HTML source: {text}"
    );
    assert!(text.contains("Hi"));
    assert!(bodies(&message, true).contains("<p>Hi</p>"));
}

#[tokio::test]
async fn a_separate_html_body_keeps_the_callers_plain_text() {
    let message = raw(
        &service(),
        &html_input(
            "Plain text fallback, unrelated to the HTML below.",
            Some("<p>Hello</p>"),
        ),
    )
    .await;
    assert!(bodies(&message, false).contains("Plain text fallback, unrelated to the HTML below."));
}

#[tokio::test]
async fn html_that_sanitizes_to_nothing_is_refused() {
    for input in [
        html_input("<script>alert(1)</script>", None),
        html_input("fallback text", Some("<script>alert(1)</script>")),
    ] {
        let error = service()
            .build_raw_message(&input, false)
            .await
            .unwrap_err();
        assert!(
            error
                .message
                .contains("empty after removing disallowed HTML content"),
            "{error}"
        );
    }
    let fine = raw(
        &service(),
        &html_input(
            "fallback text",
            Some("<p>hello</p><script>alert(1)</script>"),
        ),
    )
    .await;
    assert!(!visible(&fine).contains("<script>"));
    assert!(visible(&fine).contains("hello"));
    // Plain text never goes through the sanitizer.
    let plain = raw(
        &service(),
        &SendEmailInput {
            is_html: Some(false),
            ..input("victim@example.com", "Plain", "<script>alert(1)</script>")
        },
    )
    .await;
    assert!(bodies(&plain, false).contains("alert(1)"));
}

#[tokio::test]
async fn unsafe_html_needs_both_the_variable_and_sanitize_html_false() {
    let unsafe_input = SendEmailInput {
        sanitize_html: Some(false),
        ..html_input(
            "fallback text",
            Some("<p>hello</p><b>bold</b><script>x()</script>"),
        )
    };
    let allowed = raw(
        &service_env(&[("PROTONMAIL_ALLOW_UNSAFE_HTML", "true")]),
        &unsafe_input,
    )
    .await;
    assert!(bodies(&allowed, true).contains("<script>x()</script>"));
    let refused = raw(&service(), &unsafe_input).await;
    assert!(bodies(&refused, true).contains("<b>bold</b>"));
    assert!(!bodies(&refused, true).contains("<script>"));
}

#[tokio::test]
async fn a_base64_attachment_round_trips() {
    let message = raw(
        &service(),
        &SendEmailInput {
            attachments: Some(vec![EmailAttachmentInput {
                filename: "note.txt".into(),
                content: b64(b"attachment body"),
                content_type: Some("text/plain".into()),
                cid: None,
                content_disposition: None,
            }]),
            ..input("victim@example.com", "Attachment test", "see attached")
        },
    )
    .await;
    let parsed = MessageParser::new().parse(&message).unwrap();
    let attachment = parsed.attachments().next().unwrap();
    assert_eq!(attachment.attachment_name(), Some("note.txt"));
    assert_eq!(
        attachment.content_type().unwrap().attribute("name"),
        Some("note.txt")
    );
    assert_eq!(&*attachment.decoded(), b"attachment body");
}

#[tokio::test]
async fn read_receipt_header_only_when_asked() {
    let with = raw(
        &service(),
        &SendEmailInput {
            request_read_receipt: Some(true),
            ..input("victim@example.com", "Receipt", "b")
        },
    )
    .await;
    assert!(
        header_block(&with)
            .to_lowercase()
            .contains("disposition-notification-to: owner@example.com")
    );
    let without = raw(&service(), &input("victim@example.com", "No receipt", "b")).await;
    assert!(
        !header_block(&without)
            .to_lowercase()
            .contains("disposition-notification-to")
    );
}

#[tokio::test]
async fn signature_is_appended_to_text_and_html_by_default() {
    let signed = service_env(&[("PROTONMAIL_SIGNATURE", "Best,\nOwner")]);
    let message = raw(
        &signed,
        &SendEmailInput {
            html_body: Some("<p>hello there</p>".into()),
            ..input("victim@example.com", "Sig", "hello there")
        },
    )
    .await;
    assert!(
        bodies(&message, false).contains("Best,\nOwner")
            || bodies(&message, false).contains("Best,\r\nOwner")
    );
    assert!(bodies(&message, true).contains("Best,<br>Owner"));

    // A plain-text send still gets an HTML part, signature included.
    let plain = raw(
        &signed,
        &SendEmailInput {
            is_html: Some(false),
            ..input("victim@example.com", "Sig", "hello there")
        },
    )
    .await;
    assert!(
        header_block(&plain).contains("multipart/alternative")
            || visible(&plain).contains("multipart/alternative")
    );
    assert!(bodies(&plain, true).contains("hello there<br><br>Best,<br>Owner"));

    let off = raw(
        &signed,
        &SendEmailInput {
            append_signature: Some(false),
            ..input("victim@example.com", "No sig", "hello there")
        },
    )
    .await;
    assert!(!visible(&off).contains("Best,"));

    let unset = raw(
        &service(),
        &input("victim@example.com", "Unset", "hello there"),
    )
    .await;
    assert!(visible(&unset).contains("hello there"));
    assert!(!visible(&unset).contains("Best,"));
}

#[test]
fn apply_signature_without_a_configured_signature_is_a_no_op() {
    // PROTONMAIL_SIGNATURE is not set for the test run; the variants with one are unit tests in smtp.rs.
    if std::env::var("PROTONMAIL_SIGNATURE").is_ok() {
        return;
    }
    let result = apply_signature("hi", None, Some(true), false);
    assert_eq!(result.body, "hi");
    assert_eq!(result.html_body, None);
}

#[test]
fn inject_bcc_header_lands_in_the_header_block() {
    let text = String::from_utf8(inject_bcc_header(
        b"From: a@example.com\r\nTo: b@example.com\r\nSubject: Test\r\n\r\nBody text.",
        &["hidden@example.com".into(), "hidden2@example.com".into()],
    ))
    .unwrap();
    assert!(text.contains("Bcc: hidden@example.com, hidden2@example.com"));
    assert!(text.ends_with("Body text."));
    assert!(text.find("Bcc:") < text.find("\r\n\r\n"));

    let injected = String::from_utf8(inject_bcc_header(
        b"From: a@example.com\r\nTo: b@example.com\r\n\r\nBody.",
        &["evil@example.com\r\nBcc: extra@attacker.example".into()],
    ))
    .unwrap();
    assert!(!injected.contains("\r\nBcc: extra@attacker.example"));

    assert_eq!(
        inject_bcc_header(b"not a real mime message", &["h@example.com".into()]),
        b"not a real mime message"
    );
}

#[tokio::test]
async fn bcc_is_kept_only_when_preserve_bcc_is_asked() {
    let svc = service();
    let input = SendEmailInput {
        bcc: Some(vec!["hidden@example.com".into()]),
        ..input("visible@example.com", "Bcc test", "Body")
    };
    let without = svc.build_raw_message(&input, false).await.unwrap();
    assert!(!String::from_utf8_lossy(&without).contains("hidden@example.com"));
    let with = svc.build_raw_message(&input, true).await.unwrap();
    assert!(String::from_utf8_lossy(&with).contains("Bcc: hidden@example.com"));
}

#[tokio::test]
async fn safe_inline_styles_and_data_image_logos_survive() {
    let logo = "data:image/png;base64,iVBORw0KGgo=";
    let html = bodies(
        &raw(&service(), &html_input("fallback", Some(&format!(r#"<p style="color:#c00;font-family:Arial, 'Helvetica'">Best</p><hr style="border-top:2px solid #cc0000"><img src="{logo}" width="80">"#)))).await,
        true,
    );
    assert!(html.contains("color:#c00"), "{html}");
    assert!(html.contains("border-top:2px solid #cc0000"), "{html}");
    assert!(html.contains(logo));
}

#[tokio::test]
async fn css_url_remote_images_and_non_raster_data_are_stripped() {
    let html = bodies(
        &raw(&service(), &html_input("fallback", Some(r#"<p style="background-color:red;background-image:url(http://evil.example/b.png);color:red">x</p><div style="width:expression(alert(1))">y</div><img src="data:image/svg+xml;base64,PHN2Zz4="><img src="data:text/html;base64,PHA+"><img src="https://evil.example/t.png">"#))).await,
        true,
    );
    assert!(!html.contains("evil.example"));
    assert!(!html.to_lowercase().contains("url(") && !html.contains("expression"));
    assert!(!html.contains("svg+xml") && !html.contains("text/html;base64"));
    assert!(html.contains("color:red"));
}

#[tokio::test]
async fn newlines_cannot_defeat_the_url_check_and_plain_borders_survive() {
    for style in [
        "border:1px solid\nurl(evil)",
        "border:1px solid\r\nurl(evil)",
    ] {
        let html = bodies(
            &raw(
                &service(),
                &html_input(
                    "fallback",
                    Some(&format!(r#"<div style="{style}">x</div>"#)),
                ),
            )
            .await,
            true,
        );
        assert!(!html.contains("url(evil)"), "{html}");
    }
    let html = bodies(
        &raw(
            &service(),
            &html_input(
                "fallback",
                Some(r#"<div style="border:1px solid #cc0000">x</div>"#),
            ),
        )
        .await,
        true,
    );
    assert!(html.contains("border:1px solid #cc0000"));
}

#[tokio::test]
async fn oversized_inline_data_image_is_stripped_small_one_kept() {
    let oversized = format!("data:image/png;base64,{}", b64(&vec![0u8; 513 * 1024]));
    let small = "data:image/png;base64,iVBORw0KGgo=";
    let html = bodies(
        &raw(
            &service(),
            &html_input(
                "fallback",
                Some(&format!(
                    r#"<img src="{oversized}" alt="big"><img src="{small}" alt="small">"#
                )),
            ),
        )
        .await,
        true,
    );
    assert!(!html.contains(&oversized));
    assert!(html.contains(small));
}

// sanitizer-data-uri-whitespace.test.mjs: browsers ignore surrounding controls and inner tabs/newlines in a URL.
fn render_img(src: &str) -> String {
    service()
        .build_mail_options(&html_input(
            "b",
            Some(&format!(r#"<p>hi</p><img src="{src}">"#)),
        ))
        .unwrap()
        .html
        .unwrap_or_default()
}

#[test]
fn data_uri_whitespace_cannot_smuggle_images() {
    let tiny = "data:image/png;base64,iVBORw0KGgo=";
    assert!(render_img(tiny).contains(&format!(r#"src="{tiny}""#)));
    let big = format!("data:image/png;base64,{}", "A".repeat(3 * 1024 * 1024));
    assert!(!render_img(&big).contains("AAAA"));
    for prefix in [" ", "\t", "\n", "\r\n ", "\u{1}", "\u{0} "] {
        assert!(
            !render_img(&format!("{prefix}{big}")).contains("AAAA"),
            "{prefix:?}"
        );
    }
    let svg = "data:image/svg+xml;utf8,<svg onload=alert(1)>";
    for src in [
        svg.to_owned(),
        format!(" {svg}"),
        format!("\t{svg}"),
        format!("\n{svg}"),
        format!("{svg} "),
        "da\tta:image/svg+xml;utf8,<svg>".into(),
        "da\nta:text/html,<script>1</script>".into(),
        " data:text/html,<p>x".into(),
    ] {
        let html = render_img(&src);
        assert!(
            !pmb_core::regex!(r"(?i)svg|text/html|<script").is_match(&html),
            "{src:?} -> {html}"
        );
    }
    assert!(render_img(&format!(" {tiny} ")).contains(&format!(r#"src="{tiny}""#)));
    assert!(render_img("cid:logo").contains(r#"src="cid:logo""#));
    assert!(!render_img("https://tracker.example/p.png").contains("tracker.example"));
}

#[test]
fn a_display_name_cannot_break_out_of_the_quoted_from() {
    let pattern = regex::Regex::new(r#"^"[^"\\]*" <owner@example\.com>$"#).unwrap();
    for name in ["Bob\\", "Bob\\\" evil@x.com", "Mallory\" <evil@x.com>"] {
        let from = service()
            .build_mail_options(&SendEmailInput {
                from_name: Some(name.into()),
                ..input("a@example.com", "s", "b")
            })
            .unwrap()
            .from;
        assert!(pattern.is_match(&from), "{name:?} -> {from}");
    }
}

fn render_link(href: &str) -> String {
    service()
        .build_mail_options(&html_input(
            "b",
            Some(&format!(r#"<p><a href="{href}">link text</a></p>"#)),
        ))
        .unwrap()
        .html
        .unwrap_or_default()
}

// sanitizer-data-uri-whitespace and sanitizer-link-schemes: only absolute http, https and mailto links survive.
#[test]
fn relative_fragment_and_other_scheme_links_lose_their_href() {
    for href in [
        "/relative/path",
        "page.html",
        "#top",
        "?q=1",
        "../up",
        "  /padded",
        "/x",
        "x.html",
        "//evil.example/x",
        "javascript:alert(1)",
        " javascript:alert(1)",
        "java\tscript:alert(1)",
        "java\nscript:alert(1)",
        "data:text/html,<p>x",
        "tel:+491739048003",
        "ftp://example.com/f",
        "ftp://h/f",
    ] {
        let html = render_link(href);
        assert!(!html.contains("href="), "{href:?} -> {html}");
        assert!(html.contains("link text"));
    }
}

#[test]
fn http_https_and_mailto_links_are_kept_and_trimmed() {
    assert!(
        render_link("https://example.com/a?b=1").contains(r#"href="https://example.com/a?b=1""#)
    );
    assert!(render_link("HTTP://EXAMPLE.COM").contains(r#"href="HTTP://EXAMPLE.COM""#));
    assert!(render_link("mailto:a@example.com").contains(r#"href="mailto:a@example.com""#));
    assert!(render_link("  https://example.com/x ").contains(r#"href="https://example.com/x""#));
    for href in [
        "https://ok.example/a",
        "http://ok.example/",
        "mailto:a@b.c",
        "  https://ok.example/pad",
    ] {
        assert!(
            pmb_core::regex!(r#"href="(https?|mailto):"#).is_match(&render_link(href)),
            "{href}"
        );
    }
}

// data-uri-text.test.mjs: the text part made from HTML carries no data: URI.
#[tokio::test]
async fn text_part_of_an_html_send_has_no_data_uri() {
    let uri = format!("data:image/png;base64,{}", "iVBORw0KGgo".repeat(40));
    let message = raw(
        &service(),
        &html_input(&format!(r#"<p>Hi</p><img src="{uri}">"#), None),
    )
    .await;
    assert!(visible(&message).contains("text/plain"));
    assert!(!bodies(&message, false).contains("data:"));
}

// respond-to-invite.test.mjs: the calendar reply is a text/calendar; method=REPLY alternative plus an .ics attachment.
#[tokio::test]
async fn calendar_reply_layout() {
    let ics = "BEGIN:VCALENDAR\r\nMETHOD:REPLY\r\nEND:VCALENDAR\r\n";
    let message = raw(
        &service(),
        &SendEmailInput {
            append_signature: Some(false),
            ical_event: Some(IcalEvent {
                method: "REPLY".into(),
                content: ics.into(),
            }),
            ..input(
                "anna@corp.example",
                "Accepted: Quarterly planning",
                "Anna accepted.",
            )
        },
    )
    .await;
    let parsed = MessageParser::new().parse(&message).unwrap();
    assert_eq!(parsed.subject(), Some("Accepted: Quarterly planning"));
    let mut saw_alternative = false;
    let mut calendar = None;
    let mut ics_attachment = None;
    for part in parsed.parts() {
        let Some(ct) = part.content_type() else {
            continue;
        };
        match (ct.ctype(), ct.subtype()) {
            ("multipart", Some("alternative")) => saw_alternative = true,
            ("text", Some("calendar")) => {
                assert_eq!(ct.attribute("method"), Some("REPLY"));
                assert_eq!(ct.attribute("charset"), Some("utf-8"));
                calendar = part.text().map(|t| t.into_owned());
            }
            ("application", Some("ics")) => {
                assert_eq!(ct.attribute("name"), Some("invite.ics"));
                ics_attachment = Some(String::from_utf8_lossy(&part.decoded()).into_owned());
            }
            _ => {}
        }
    }
    assert!(saw_alternative);
    assert!(calendar.unwrap().contains("METHOD:REPLY"));
    assert!(ics_attachment.unwrap().contains("METHOD:REPLY"));
}

// autoresponder-integration.test.mjs: the outgoing note rides along unless the signature is off.
#[tokio::test]
async fn outgoing_note_is_added_unless_append_signature_is_false() {
    let svc = service();
    svc.set_outgoing_note_provider(Some(Arc::new(|| {
        Some("I am away until 4 January.".to_owned())
    })));
    let with = raw(&svc, &input("a@example.com", "Hi", "Hello")).await;
    assert!(visible(&with).contains("I am away until 4 January."));
    let without = raw(
        &svc,
        &SendEmailInput {
            append_signature: Some(false),
            ..input("a@example.com", "Hi", "Hello")
        },
    )
    .await;
    assert!(!visible(&without).contains("away until"));
    svc.set_outgoing_note_provider(None);
    assert!(
        !visible(&raw(&svc, &input("a@example.com", "Hi", "Hello")).await).contains("away until")
    );
}

#[test]
fn plain_text_to_html_escapes_and_breaks_lines() {
    assert_eq!(
        plain_text_to_html("a & <b>\n'c'"),
        "a &amp; &lt;b&gt;<br>&#39;c&#39;"
    );
}

#[tokio::test]
async fn message_id_keeps_one_pair_of_brackets_and_headers_pass_through() {
    let svc = service();
    let mut headers = BTreeMap::new();
    headers.insert("Auto-Submitted".to_owned(), "auto-replied".to_owned());
    let message = raw(
        &svc,
        &SendEmailInput {
            message_id: Some("<fixed@protonmail.local>".into()),
            in_reply_to: Some("<orig@example.com>".into()),
            references: Some(vec![
                "<root@example.com>".into(),
                "<orig@example.com>".into(),
            ]),
            headers: Some(headers),
            ..input("a@example.com", "Hi", "Hello")
        },
    )
    .await;
    let block = header_block(&message);
    assert!(
        block.contains("Message-ID: <fixed@protonmail.local>"),
        "{block}"
    );
    assert!(!block.contains("<<"));
    assert!(block.contains("Auto-Submitted: auto-replied"));
    let parsed = MessageParser::new().parse(&message).unwrap();
    assert_eq!(parsed.message_id(), Some("fixed@protonmail.local"));
    assert_eq!(
        parsed.references().unwrap().iter().collect::<Vec<_>>(),
        vec!["root@example.com", "orig@example.com"]
    );
}

// send-draft-unknown-outcome.test.mjs
#[test]
fn which_send_failures_leave_the_outcome_unknown() {
    let failure = |message: &str,
                   code: Option<&str>,
                   command: Option<&str>,
                   response_code: Option<u16>| MailError {
        code: code.map(str::to_owned),
        command: command.map(str::to_owned),
        response_code,
        ..MailError::new(ErrorKind::Smtp, message)
    };
    assert!(send_outcome_is_unknown(&failure(
        "Connection closed unexpectedly",
        Some("ECONNECTION"),
        Some("DATA"),
        None
    )));
    assert!(send_outcome_is_unknown(&failure(
        "read ECONNRESET",
        Some("ECONNRESET"),
        None,
        None
    )));
    assert!(send_outcome_is_unknown(&failure(
        "Timed out after 30000ms sending",
        None,
        None,
        None
    )));
    assert!(send_outcome_is_unknown(&failure(
        "Socket closed",
        Some("ESOCKET"),
        None,
        None
    )));
    assert!(!send_outcome_is_unknown(&failure(
        "550 No such user",
        Some("EENVELOPE"),
        None,
        Some(550)
    )));
    assert!(!send_outcome_is_unknown(&failure(
        "Invalid login",
        Some("EAUTH"),
        None,
        None
    )));
    assert!(
        !send_outcome_is_unknown(&failure("Message rejected", None, Some("DATA"), Some(554))),
        "the server answered no"
    );
    assert!(!send_outcome_is_unknown(&failure(
        "SMTP send failed",
        None,
        None,
        None
    )));
}
