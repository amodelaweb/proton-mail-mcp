//! Content metadata (ADR-011, ADR-012) over a corpus of realistic messages. Each `tests/content_corpus/<name>` has
//! its exact expected output in `tests/content_corpus/expected/<name>.json`.
#![allow(clippy::unwrap_used)]

use chrono::{DateTime, Utc};
use pmb_core::content::*;

fn message_date() -> DateTime<Utc> {
    // A Sunday.
    DateTime::parse_from_rfc3339("2026-12-13T10:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

fn analyze_file(name: &str, source: &str) -> MessageContent {
    let date = Some(message_date());
    // ".eml": a header block, a blank line, then an HTML or plain-text body.
    if name.ends_with(".eml") {
        let (headers, body) = source.split_once("\n\n").unwrap();
        let html = body.trim_start().starts_with('<');
        return analyze(&ContentInput {
            raw_headers: Some(headers),
            html: html.then_some(body),
            text: (!html).then_some(body),
            date,
        });
    }
    let input = if name.ends_with(".html") {
        ContentInput {
            html: Some(source),
            date,
            ..Default::default()
        }
    } else if name == "headers.txt" {
        ContentInput {
            raw_headers: Some(source),
            ..Default::default()
        }
    } else {
        ContentInput {
            text: Some(source),
            date,
            ..Default::default()
        }
    };
    analyze(&input)
}

#[test]
fn corpus_matches_expected_output_exactly() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/content_corpus");
    let mut checked = 0;
    let mut names: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_file())
        .collect();
    names.sort();
    for path in names {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let source = std::fs::read_to_string(&path).unwrap();
        let actual = serde_json::to_value(analyze_file(&name, &source)).unwrap();
        let expected_path = dir.join("expected").join(format!("{name}.json"));
        if std::env::var_os("CONTENT_BLESS").is_some() {
            std::fs::write(
                &expected_path,
                serde_json::to_string_pretty(&actual).unwrap() + "\n",
            )
            .unwrap();
        }
        let expected: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&expected_path).unwrap()).unwrap();
        assert_eq!(actual, expected, "{name}");
        // Offsets point at the snippet in the cleaned text.
        let parsed: MessageContent = serde_json::from_value(actual).unwrap();
        for entity in &parsed.entities {
            assert_eq!(
                &parsed.clean_body.text[entity.start..entity.end],
                entity.text,
                "{name}"
            );
        }
        checked += 1;
    }
    assert_eq!(checked, 20);
}

fn entities(text: &str) -> Vec<(EntityKind, String)> {
    extract_entities(
        text,
        &EntityContext {
            date: Some(message_date()),
            ..Default::default()
        },
    )
    .into_iter()
    .map(|e| (e.kind, e.value))
    .collect()
}

#[test]
fn numbers_without_a_cue_or_shape_are_not_entities() {
    for text in [
        "Version 2.10.3 shipped; 24/7 support; 10/10 tests; room 101; in case 2026.",
        "Order 2 items. The ticket price for 2025. Office hours 9-5. Code 123-456.",
        "Call me maybe. Today we celebrate. You may 5 times.",
        "Serial 555-123-4567 is printed on the box.",
        "Totals: 42.50 and 3,000 points.",
    ] {
        assert_eq!(entities(text), vec![], "{text}");
    }
}

#[test]
fn dates_relative_to_the_message_date() {
    assert_eq!(
        entities("Reply by Friday. See you tomorrow. Starts next Sunday. Due today."),
        vec![
            (EntityKind::Date, "2026-12-18".into()),
            (EntityKind::Date, "2026-12-14".into()),
            (EntityKind::Date, "2026-12-20".into()),
            (EntityKind::Date, "2026-12-13".into()),
        ]
    );
    // Year-less "Jan 5" written on Dec 13 is next January.
    assert_eq!(
        entities("Renews Jan 5."),
        vec![(EntityKind::Date, "2027-01-05".into())]
    );
    // Without a message date, relative and year-less dates are skipped; full dates stay.
    let found = extract_entities(
        "by Friday, Jan 5, or due 2027-01-09",
        &EntityContext::default(),
    );
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].value, "2027-01-09");
    assert!(found[0].deadline);
    // Invalid calendar dates are not dates.
    assert_eq!(entities("Due 2026-02-30 or February 30, 2026."), vec![]);
}

#[test]
fn deadline_flag_needs_a_cue() {
    let found = extract_entities(
        "Shipped on Dec 10, 2026. Pay before Dec 20, 2026.",
        &EntityContext::default(),
    );
    assert_eq!(
        found.iter().map(|e| e.deadline).collect::<Vec<_>>(),
        vec![false, true]
    );
}

#[test]
fn amounts_normalize_separators_and_currency() {
    assert_eq!(
        entities("Paid €1.234,56, then £20 and 1 500,00 EUR, CHF 99.9 and US$5."),
        vec![
            (EntityKind::Amount, "1234.56".into()),
            (EntityKind::Amount, "20".into()),
            (EntityKind::Amount, "1500.00".into()),
            (EntityKind::Amount, "99.90".into()),
            (EntityKind::Amount, "5".into()),
        ]
    );
    let currencies: Vec<_> = extract_entities("€3 and R$ 10,00", &EntityContext::default())
        .into_iter()
        .map(|e| e.currency.unwrap())
        .collect();
    assert_eq!(currencies, vec!["EUR", "BRL"]);
}

#[test]
fn tracking_numbers_by_shape_or_cue() {
    let found = extract_entities(
        "UPS 1Z999AA10123456784. Tracking number: 7489 is short.\n\nTracking #: AB1234567890 via DHL.\n\nItem RR123456789US. Tracking: 123456789012 (FedEx or UPS)",
        &EntityContext::default(),
    );
    let got: Vec<_> = found
        .iter()
        .map(|e| (e.value.as_str(), e.carrier.as_deref()))
        .collect();
    assert_eq!(
        got,
        vec![
            ("1Z999AA10123456784", Some("ups")),
            ("AB1234567890", Some("dhl")),
            ("RR123456789US", Some("usps")),
            ("123456789012", None)
        ]
    );
}

#[test]
fn phones_need_a_cue_or_international_form() {
    assert_eq!(
        entities("Phone: 415.555.0101. Whatsapp +44 20 7946 0958. Fax (212) 555-0188."),
        vec![
            (EntityKind::Phone, "4155550101".into()),
            (EntityKind::Phone, "+442079460958".into()),
            (EntityKind::Phone, "2125550188".into()),
        ]
    );
}

#[test]
fn links_roles_and_redirects() {
    assert_eq!(
        classify_link("Unsubscribe", "mailto:leave@example.com"),
        LinkRole::Unsubscribe
    );
    assert_eq!(
        classify_link("Write to us", "mailto:help@example.com"),
        LinkRole::Other
    );
    assert_eq!(
        classify_link("View order confirmation", "https://shop.example.com/o/1"),
        LinkRole::Other
    );
    assert_eq!(
        classify_link("Confirm unsubscribe", "https://x.example.com/c"),
        LinkRole::Unsubscribe
    );
    assert_eq!(
        classify_link("Accept", "https://cookies.example.com/ok"),
        LinkRole::Other
    );
    assert_eq!(
        classify_link("Here", "https://x.example.com/account/reset-password?t=1"),
        LinkRole::ResetPassword
    );
    assert_eq!(
        classify_link(
            "Here",
            "https://tools.usps.com/go/TrackConfirmAction?tLabels=9400"
        ),
        LinkRole::TrackPackage
    );
    assert_eq!(
        unwrap_redirect(
            "https://eur01.safelinks.protection.outlook.com/?url=https%3A%2F%2Fexample.com%2Fa&data=1"
        ),
        Some("https://example.com/a".into())
    );
    assert_eq!(
        unwrap_redirect("https://l.facebook.com/l.php?u=http%3A%2F%2Fexample.org%2F&h=x"),
        Some("http://example.org/".into())
    );
    // Unknown wrapper, or a target that is not an absolute http(s) URL: left alone.
    assert_eq!(
        unwrap_redirect(
            "https://app.example.com/login?redirect=https%3A%2F%2Fapp.example.com%2Fhome"
        ),
        None
    );
    assert_eq!(
        unwrap_redirect("https://www.google.com/url?q=javascript%3Aalert(1)"),
        None
    );
}

#[test]
fn shown_host_mismatch_ignores_subdomains_of_the_same_site() {
    let (_, links) = body_and_links(
        None,
        Some(
            r#"<a href="https://click.example.com/x">example.com</a> <a href="https://example.com/">https://www.example.com</a> <a href="https://evil.test/">mailto:a@example.com</a> <a href="https://example.com.evil.test/">example.com</a>"#,
        ),
    );
    let mismatches: Vec<_> = links
        .iter()
        .map(|l| l.mismatch.as_ref().map(|m| m.actual_host.as_str()))
        .collect();
    assert_eq!(
        mismatches,
        vec![None, None, None, Some("example.com.evil.test")]
    );
}

#[test]
fn plain_text_quotes_signatures_and_mobile_footers() {
    let text = "Yes, Thursday works.\r\n\r\nSent from my iPhone\r\n\r\n> On Mon you wrote:\r\n> hello\r\nAfter quote\r\n";
    assert_eq!(clean_text_body(text), "Yes, Thursday works.\n\nAfter quote");
    let wrapped = "Sure.\n\nOn Mon, Dec 8, 2026 at 10:00 AM Very Long Name\n<someone@example.com> wrote:\n> old";
    assert_eq!(clean_text_body(wrapped), "Sure.");
    assert_eq!(
        clean_text_body("Le lun. 8 déc. 2026, Paul <p@example.fr> a écrit :\n> vieux"),
        ""
    );
    assert_eq!(clean_text_body("Body\n-- \nJane Doe\nCEO"), "Body");
    // A lone notice about unsubscribing is the content, not a footer.
    assert_eq!(
        clean_text_body("You have been unsubscribed."),
        "You have been unsubscribed."
    );
}

#[test]
fn hidden_html_never_reaches_text_or_links() {
    let html = r#"<p>Visible</p><span style="font-size:0px">tiny</span><div hidden><a href="https://h.example.com">h</a></div>
<div style="opacity: 0 !important">ghost</div><span class="sr-only">screen reader</span><p style="max-height:0;overflow:hidden">pre</p>
<script>var a = "<a href='https://s.example.com'>s</a>";</script><img src="https://t.example.com/p.gif" width="1" height="1">"#;
    let (body, links) = body_and_links(None, Some(html));
    assert_eq!(body.text, "Visible");
    assert_eq!(links, vec![]);
}

#[test]
fn input_caps_and_depth_gate() {
    let big = format!("<p>{}</p>", "word ".repeat(HTML_INPUT_LIMIT / 5 + 10));
    let (body, _) = body_and_links(None, Some(&big));
    assert!(body.truncated);
    assert!(body.text.len() < HTML_INPUT_LIMIT);
    // Too deep HTML with a text part: the text part is used.
    let deep = format!(
        "{}x{}",
        "<div>".repeat(HTML_DEPTH_LIMIT + 1),
        "</div>".repeat(HTML_DEPTH_LIMIT + 1)
    );
    let (body, _) = body_and_links(Some("plain version"), Some(&deep));
    assert_eq!(
        (body.text.as_str(), body.source, body.truncated),
        ("plain version", BodySource::Text, true)
    );
    let (body, links) = body_and_links(None, Some("  "));
    assert_eq!((body, links), (CleanBody::default(), vec![]));
}

#[test]
fn headers_unfold_decode_and_stop_at_the_body() {
    let headers = normalize_headers(
        "From mbox-line Mon Dec  8\r\nSubject: =?UTF-8?Q?Caf=C3=A9?= =?UTF-8?Q?_ol=C3=A9?= plain =?utf-8?B?w6k=?=\r\nX-Long: a\r\n\tb\r\n\r\nNot: header\r\n",
    );
    assert_eq!(
        headers,
        vec![
            HeaderField {
                name: "Subject".into(),
                value: "Café olé plain é".into()
            },
            HeaderField {
                name: "X-Long".into(),
                value: "a b".into()
            },
        ]
    );
    let summary = summarize_headers(&normalize_headers(
        "Received-SPF: SoftFail (domain does not designate)\nList-Id: plain-list.example.com\nUser-Agent: Thunderbird 140\nAuto-Submitted: no\n",
    ));
    assert_eq!(summary.authentication.spf.as_deref(), Some("softfail"));
    assert_eq!(summary.authentication.dkim, None);
    assert_eq!(summary.list_id.as_deref(), Some("plain-list.example.com"));
    assert_eq!(summary.mailer.as_deref(), Some("Thunderbird 140"));
    assert_eq!(summary.auto_submitted.as_deref(), Some("no"));
    assert!(!summary.one_click_unsubscribe);
}

#[test]
fn json_shape_is_camel_case_and_omits_empty_optionals() {
    let link = Link {
        href: "https://x.example.com/".into(),
        text: "Go".into(),
        role: LinkRole::ResetPassword,
        button: false,
        target: None,
        mismatch: Some(LinkMismatch {
            shown_host: "a.com".into(),
            actual_host: "b.com".into(),
        }),
    };
    assert_eq!(
        serde_json::to_string(&link).unwrap(),
        r#"{"href":"https://x.example.com/","text":"Go","role":"resetPassword","mismatch":{"shownHost":"a.com","actualHost":"b.com"}}"#
    );
    assert_eq!(
        serde_json::to_string(&EntityKind::TrackingNumber).unwrap(),
        r#""trackingNumber""#
    );
}

fn amounts_with(text: &str, context: &EntityContext<'_>) -> Vec<(String, Option<String>)> {
    extract_entities(text, context)
        .into_iter()
        .filter(|e| e.kind == EntityKind::Amount)
        .map(|e| (e.value, e.currency))
        .collect()
}

#[test]
fn a_bare_dollar_is_never_silently_usd() {
    let none = EntityContext::default();
    assert_eq!(
        amounts_with("Total: $24.99", &none),
        vec![("24.99".into(), None)]
    );
    // "US$" on one price means the bare "$" prices are another dollar.
    assert_eq!(
        amounts_with("Cuota $ 50.000, compra US$ 10", &none),
        vec![("50000".into(), None), ("10".into(), Some("USD".into()))]
    );
    // One non-US dollar named anywhere, or the sender's country domain, fixes it.
    assert_eq!(
        amounts_with("Saldo $ 80.000. Valores en COP.", &none),
        vec![("80000".into(), Some("COP".into()))]
    );
    let colombia = EntityContext {
        sender_domain: Some("mail.empresa.com.co"),
        ..Default::default()
    };
    assert_eq!(
        amounts_with("Pago $ 80.000", &colombia),
        vec![("80000".into(), Some("COP".into()))]
    );
    // ".co" alone is not Colombia; two pesos named is not one.
    let startup = EntityContext {
        sender_domain: Some("app.co"),
        ..Default::default()
    };
    assert_eq!(amounts_with("Pay $80", &startup), vec![("80".into(), None)]);
    assert_eq!(
        amounts_with("$ 80.000 (MXN o CLP)", &none),
        vec![("80000".into(), None)]
    );
    // An adjacent marker wins over the message ("$50 USD" in a Colombian mail).
    assert_eq!(
        amounts_with("Envío $50 USD", &colombia),
        vec![("50".into(), Some("USD".into()))]
    );
}

#[test]
fn amount_formats_of_both_conventions() {
    let none = EntityContext::default();
    assert_eq!(
        amounts_with(
            "€1.234.567,89 and €1,234,567.89 and €1 234 567,89 and €120.000 and €1,500",
            &none
        )
        .into_iter()
        .map(|(v, _)| v)
        .collect::<Vec<_>>(),
        vec!["1234567.89", "1234567.89", "1234567.89", "120000", "1500"]
    );
    // Mixed group separators, or a decimal separator equal to the group one, are not amounts.
    assert_eq!(amounts_with("€1.234,567 and €1.234.56", &none), vec![]);
}

fn dates_with(text: &str, context: &EntityContext<'_>) -> Vec<String> {
    extract_entities(text, context)
        .into_iter()
        .filter(|e| e.kind == EntityKind::Date)
        .map(|e| e.value)
        .collect()
}

#[test]
fn numeric_date_order_follows_the_locale() {
    let date = Some(message_date());
    let english = EntityContext {
        date,
        ..Default::default()
    };
    let us = EntityContext {
        date,
        content_language: Some("en-US"),
        ..Default::default()
    };
    let spanish_header = EntityContext {
        date,
        content_language: Some("es-CO"),
        ..Default::default()
    };
    // Ambiguous order with no locale: skipped.
    assert_eq!(
        dates_with("Payment due 05/01/2027.", &english),
        Vec::<String>::new()
    );
    assert_eq!(
        dates_with("Payment due 05/01/2027.", &us),
        vec!["2027-05-01"]
    );
    assert_eq!(
        dates_with("Payment due 05/01/2027.", &spanish_header),
        vec!["2027-01-05"]
    );
    // Spanish text alone is enough; dashes too.
    let text = "Hola, te recordamos que la cuota de tu crédito vence el 05-01-2027 y que el pago es por la app.";
    assert_eq!(dates_with(text, &english), vec!["2027-01-05"]);
    // Unambiguous dates need no locale; ranges are not dates.
    assert_eq!(
        dates_with("Due 12/20. Open 9-5, ships in 3-4 days.", &english),
        vec!["2026-12-20"]
    );
}

#[test]
fn spanish_relative_dates() {
    let context = EntityContext {
        date: Some(message_date()),
        ..Default::default()
    };
    let found = extract_entities(
        "Paga antes del viernes. Nos vemos el lunes pasado no, el martes. Esta mañana llegó; llega mañana. Vence hoy. Hoy te contamos. Pasado mañana cerramos.",
        &context,
    );
    let got: Vec<_> = found
        .iter()
        .map(|e| (e.text.as_str(), e.value.as_str(), e.deadline))
        .collect();
    assert_eq!(
        got,
        vec![
            ("viernes", "2026-12-18", true),
            ("martes", "2026-12-15", false),
            ("mañana", "2026-12-14", false),
            ("hoy", "2026-12-13", true),
            ("Pasado mañana", "2026-12-15", false),
        ]
    );
}

#[test]
fn nothing_is_taken_from_inside_urls_or_addresses() {
    let text = "Track: https://x.example.com/track?tracking_number=1Z999AA10123456784&total=$5 or write to order-12345@example.com";
    assert_eq!(extract_entities(text, &EntityContext::default()), vec![]);
}
