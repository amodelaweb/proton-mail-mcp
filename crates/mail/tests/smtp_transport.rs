//! Sending over real sockets to the fake SMTP server (reference smtp-real-transport.test.mjs,
//! smtp-tls-fallback.test.mjs and the SMTP half of tls-wire.test.mjs). Nothing here talks to Proton.
#![allow(clippy::unwrap_used)]

mod smtp_common;

use base64::Engine;
use mail_parser::MessageParser;
use pmb_core::types::{EmailAttachmentInput, ProtonRuntimeConfig, SendEmailInput};
use pmb_mail::smtp::SmtpService;
use pmb_mail::testing::fake_smtp::{Credentials, FakeSmtpOptions, start_fake_smtp};
use pmb_mail::testing::{TestCertificate, make_certificate};
use smtp_common::{config_with, connection, input};

fn service(port: u16, secure: bool) -> SmtpService {
    SmtpService::new(config_with(
        connection("127.0.0.1", port, secure, "me@example.com", "s3cret"),
        ProtonRuntimeConfig::default(),
    ))
}

fn quiet(input: SendEmailInput) -> SendEmailInput {
    SendEmailInput {
        append_signature: Some(false),
        is_html: Some(false),
        ..input
    }
}

fn me() -> Option<Credentials> {
    Some(Credentials {
        user: "me@example.com".into(),
        pass: "s3cret".into(),
    })
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

#[tokio::test]
async fn a_real_send_envelope_headers_structure_inline_image_and_result() {
    let fake = start_fake_smtp(FakeSmtpOptions::default()).await;
    let result = service(fake.port, false)
        .send_email(&SendEmailInput {
            cc: Some(vec!["cc@example.com".into()]),
            bcc: Some(vec!["hidden@example.com".into()]),
            is_html: Some(true),
            html_body: Some(r#"<p>Hello <b>Anna</b></p><img src="cid:logo123">"#.into()),
            in_reply_to: Some("<orig@example.com>".into()),
            references: Some(vec![
                "<root@example.com>".into(),
                "<orig@example.com>".into(),
            ]),
            attachments: Some(vec![
                EmailAttachmentInput {
                    filename: "logo.png".into(),
                    content: b64(b"PNGDATA"),
                    content_type: Some("image/png".into()),
                    cid: Some("logo123".into()),
                    content_disposition: Some("inline".into()),
                },
                EmailAttachmentInput {
                    filename: "spec.pdf".into(),
                    content: b64(b"PDFDATA"),
                    content_type: Some("application/pdf".into()),
                    cid: None,
                    content_disposition: None,
                },
            ]),
            append_signature: Some(false),
            ..input(
                "anna@example.com",
                "Zażółć gęślą jaźń — quotation",
                "Plain text body",
            )
        })
        .await
        .unwrap();

    let received = fake.received();
    assert_eq!(received.len(), 1);
    let mail = &received[0];
    assert_eq!(mail.auth, me(), "authenticated with the configured login");
    assert_eq!(mail.from.as_deref(), Some("me@example.com"));
    let mut rcpt = mail.rcpt.clone();
    rcpt.sort();
    assert_eq!(
        rcpt,
        ["anna@example.com", "cc@example.com", "hidden@example.com"],
        "Bcc is in the envelope"
    );

    let parsed = MessageParser::new().parse(&mail.data).unwrap();
    assert_eq!(parsed.subject(), Some("Zażółć gęślą jaźń — quotation"));
    assert!(
        parsed.headers().get("Bcc").is_none(),
        "Bcc must never appear in the delivered headers"
    );
    assert!(!String::from_utf8_lossy(&mail.data).contains("hidden@example.com"));
    assert_eq!(
        parsed.in_reply_to().unwrap().get(0),
        Some("orig@example.com")
    );
    let references = parsed.references().unwrap();
    assert_eq!(
        (references.get(0), references.get(1)),
        (Some("root@example.com"), Some("orig@example.com"))
    );
    let html: String = parsed
        .html_body()
        .filter_map(|p| p.text().map(|t| t.into_owned()))
        .collect();
    assert!(html.contains("Hello <b>Anna</b>"), "{html}");
    let text: String = parsed
        .text_body()
        .filter_map(|p| p.text().map(|t| t.into_owned()))
        .collect();
    assert_eq!(text.trim(), "Plain text body");
    let logo = parsed
        .attachments()
        .find(|a| a.attachment_name() == Some("logo.png"))
        .unwrap();
    assert_eq!(logo.content_id(), Some("logo123"));
    let parent = logo.parent().unwrap().content_type().unwrap();
    assert_eq!(
        (parent.ctype(), parent.subtype()),
        ("multipart", Some("related")),
        "the cid image is a related part of the HTML"
    );
    assert_eq!(&*logo.decoded(), b"PNGDATA");
    let pdf = parsed
        .attachments()
        .find(|a| a.attachment_name() == Some("spec.pdf"))
        .unwrap();
    assert_eq!(&*pdf.decoded(), b"PDFDATA");

    let mut accepted = result.accepted.clone();
    accepted.sort();
    assert_eq!(
        accepted,
        ["anna@example.com", "cc@example.com", "hidden@example.com"]
    );
    assert!(result.rejected.is_empty());
    assert!(result.response.starts_with("250"), "{}", result.response);
    assert!(result.message_id.starts_with('<') && result.message_id.ends_with('>'));
}

#[tokio::test]
async fn a_rejected_recipient_is_reported_while_the_others_still_get_it() {
    let fake = start_fake_smtp(FakeSmtpOptions {
        reject_rcpt: vec!["nobody@example.com".into()],
        ..FakeSmtpOptions::default()
    })
    .await;
    let result = service(fake.port, false)
        .send_email(&quiet(SendEmailInput {
            to: vec!["anna@example.com".into(), "nobody@example.com".into()],
            ..input("", "s", "b")
        }))
        .await
        .unwrap();
    assert_eq!(result.accepted, ["anna@example.com"]);
    assert_eq!(result.rejected, ["nobody@example.com"]);
    assert_eq!(fake.received().len(), 1);
    assert_eq!(fake.received()[0].rcpt, ["anna@example.com"]);
}

#[tokio::test]
async fn all_recipients_rejected_is_an_envelope_error() {
    let fake = start_fake_smtp(FakeSmtpOptions {
        reject_rcpt: vec!["nobody@example.com".into()],
        ..FakeSmtpOptions::default()
    })
    .await;
    let error = service(fake.port, false)
        .send_email(&quiet(input("nobody@example.com", "s", "b")))
        .await
        .unwrap_err();
    assert_eq!(error.code.as_deref(), Some("EENVELOPE"));
    assert_eq!(error.response_code, Some(550));
    assert!(fake.received().is_empty());
}

#[tokio::test]
async fn implicit_tls_with_a_self_signed_certificate_on_loopback() {
    let fake = start_fake_smtp(FakeSmtpOptions {
        tls_credentials: Some(make_certificate()),
        ..FakeSmtpOptions::default()
    })
    .await;
    let result = service(fake.port, true)
        .send_email(&quiet(input("anna@example.com", "over TLS", "hello")))
        .await
        .unwrap();
    assert_eq!(fake.received().len(), 1);
    assert_eq!(fake.received()[0].auth, me());
    assert_eq!(result.accepted, ["anna@example.com"]);
    let received = fake.received();
    let parsed = MessageParser::new().parse(&received[0].data).unwrap();
    assert_eq!(parsed.subject(), Some("over TLS"));
}

#[tokio::test]
async fn a_certificate_not_on_loopback_is_still_verified() {
    let fake = start_fake_smtp(FakeSmtpOptions {
        tls_credentials: Some(make_certificate()),
        ..FakeSmtpOptions::default()
    })
    .await;
    // 0.0.0.0 reaches the local server but is not in the loopback list, so the self-signed certificate is refused.
    let remote = SmtpService::new(config_with(
        connection("0.0.0.0", fake.port, true, "me@example.com", "s3cret"),
        ProtonRuntimeConfig::default(),
    ));
    let error = remote
        .send_email(&quiet(input("a@example.com", "s", "b")))
        .await
        .unwrap_err();
    assert!(
        error.message.to_lowercase().contains("certificate"),
        "{error}"
    );
    assert!(fake.auth_attempts().is_empty());
}

#[tokio::test]
async fn a_server_without_starttls_never_receives_the_password() {
    let fake = start_fake_smtp(FakeSmtpOptions {
        start_tls: false,
        ..FakeSmtpOptions::default()
    })
    .await;
    let smtp = service(fake.port, false);
    let error = smtp
        .send_email(&quiet(input("anna@example.com", "s", "b")))
        .await
        .unwrap_err();
    assert!(error.message.contains("STARTTLS"), "{error}");
    assert!(!fake.commands().contains(&"AUTH".to_owned()));
    assert!(fake.received().is_empty());
    smtp.close().await;
}

// smtp-tls-fallback.test.mjs: with PROTONMAIL_SMTP_SECURE unset, a port that answers in plaintext is switched to
// STARTTLS once; a value set on purpose is never second-guessed; only a TLS-mode mismatch triggers the switch.
#[tokio::test]
async fn default_implicit_tls_then_starttls_and_the_switch_is_remembered() {
    let fake = start_fake_smtp(FakeSmtpOptions::default()).await;
    let smtp = service(fake.port, true);
    smtp.verify_connection().await.unwrap();
    assert!(!smtp.effective_secure());
    let result = smtp
        .send_email(&quiet(input("a@b.test", "s", "b")))
        .await
        .unwrap();
    assert_eq!(result.accepted, ["a@b.test"]);
    assert_eq!(fake.received().len(), 1);
}

#[tokio::test]
async fn a_value_set_on_purpose_is_never_second_guessed() {
    let fake = start_fake_smtp(FakeSmtpOptions::default()).await;
    let mut config = config_with(
        connection("127.0.0.1", fake.port, true, "me@example.com", "s3cret"),
        ProtonRuntimeConfig::default(),
    );
    config.smtp.secure_explicit = Some(true);
    let smtp = SmtpService::new(config);
    let error = smtp.verify_connection().await.unwrap_err();
    assert!(error.message.contains("wrong version number"), "{error}");
    assert!(smtp.effective_secure(), "one attempt, no switch");
    assert!(fake.auth_attempts().is_empty());
}

#[tokio::test]
async fn a_port_configured_for_starttls_is_not_retried() {
    let fake = start_fake_smtp(FakeSmtpOptions::default()).await;
    let smtp = service(fake.port, false);
    smtp.verify_connection().await.unwrap();
    assert!(!smtp.effective_secure());
}

#[tokio::test]
async fn a_wrong_password_or_an_unreachable_port_does_not_switch() {
    let fake = start_fake_smtp(FakeSmtpOptions {
        tls_credentials: Some(make_certificate()),
        reject_auth: true,
        ..FakeSmtpOptions::default()
    })
    .await;
    let smtp = service(fake.port, true);
    let error = smtp.verify_connection().await.unwrap_err();
    assert_eq!(error.code.as_deref(), Some("EAUTH"), "{error}");
    assert!(smtp.effective_secure());

    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let smtp = service(port, true);
    let error = smtp.verify_connection().await.unwrap_err();
    assert_eq!(error.code.as_deref(), Some("ECONNREFUSED"), "{error}");
    assert!(smtp.effective_secure());
}

// tls-wire.test.mjs: every connection mode against every pin setting, on loopback. Did the password reach whatever
// listens on Bridge's port?
#[derive(Clone, Copy, PartialEq)]
enum Server {
    Implicit,
    StartTls,
    Plain,
}

#[derive(Clone, Copy, PartialEq)]
enum Client {
    Implicit,
    StartTls,
    Auto,
}

#[tokio::test]
async fn tls_wire_password_only_reaches_a_trusted_encrypted_server() {
    let served = make_certificate();
    let other = make_certificate();
    let rows = [
        (Server::Implicit, Client::Implicit, true),
        (Server::StartTls, Client::StartTls, true),
        (Server::Plain, Client::StartTls, false),
        (Server::StartTls, Client::Auto, true),
        (Server::Plain, Client::Auto, false),
    ];
    let pins: [(&str, Option<&TestCertificate>, bool); 3] = [
        ("none", None, true),
        ("matching", Some(&served), true),
        ("wrong", Some(&other), false),
    ];
    for (server, client, encrypted) in rows {
        for (pin, certificate, trusted) in pins {
            let delivered = encrypted && trusted;
            let fake = start_fake_smtp(FakeSmtpOptions {
                tls_credentials: (server == Server::Implicit).then(|| served.clone()),
                start_tls_credentials: (server == Server::StartTls).then(|| served.clone()),
                start_tls: server != Server::Plain,
                plain_auth: server == Server::Plain,
                ..FakeSmtpOptions::default()
            })
            .await;
            let dir = tempfile::tempdir().unwrap();
            let mut runtime = ProtonRuntimeConfig {
                idle_max_seconds: 30,
                ..ProtonRuntimeConfig::default()
            };
            if let Some(certificate) = certificate {
                let path = dir.path().join("pin.pem");
                std::fs::write(&path, &certificate.cert_pem).unwrap();
                runtime.tls_ca_file = Some(path.to_string_lossy().into_owned());
            }
            let mut config = config_with(
                connection(
                    "127.0.0.1",
                    fake.port,
                    client != Client::StartTls,
                    "owner@example.com",
                    "secret",
                ),
                runtime,
            );
            config.smtp.secure_explicit = Some(client != Client::Auto);
            let smtp = SmtpService::new(config);
            let label = format!(
                "server {:?} client {:?} pin {pin}",
                server as u8, client as u8
            );
            let outcome = smtp.verify_connection().await;
            if delivered {
                outcome.unwrap_or_else(|error| panic!("{label}: {error}"));
            } else {
                let error = outcome.expect_err(&label);
                let wanted = if encrypted { "certificate" } else { "STARTTLS" };
                assert!(
                    error
                        .message
                        .to_lowercase()
                        .contains(&wanted.to_lowercase()),
                    "{label}: {error}"
                );
            }
            assert_eq!(!fake.auth_attempts().is_empty(), delivered, "{label}");
            if client == Client::Auto {
                assert!(
                    !smtp.effective_secure(),
                    "{label}: the fallback to STARTTLS happened"
                );
            }
            fake.close();
        }
    }
}
