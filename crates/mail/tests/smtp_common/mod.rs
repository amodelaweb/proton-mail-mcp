//! Shared by the SMTP test files.
#![allow(dead_code, clippy::unwrap_used)]

use mail_parser::{MessageParser, PartKind};
use pmb_core::types::{
    ProtonConnectionConfig, ProtonMailConfig, ProtonRuntimeConfig, SendEmailInput,
};

pub fn connection(
    host: &str,
    port: u16,
    secure: bool,
    user: &str,
    password: &str,
) -> ProtonConnectionConfig {
    ProtonConnectionConfig {
        host: host.to_owned(),
        port,
        secure,
        secure_explicit: None,
        username: user.to_owned(),
        password: password.to_owned(),
    }
}

pub fn config_with(smtp: ProtonConnectionConfig, runtime: ProtonRuntimeConfig) -> ProtonMailConfig {
    ProtonMailConfig {
        imap: connection("127.0.0.1", 1143, false, &smtp.username, &smtp.password),
        smtp,
        data_dir: "/tmp/pmb-mail-smtp-test".to_owned(),
        debug: false,
        cache_enabled: true,
        analytics_enabled: true,
        auto_sync: false,
        sync_interval: 5,
        runtime,
        accounts: Vec::new(),
    }
}

/// The reference tests' config: owner@example.com on 127.0.0.1:1025, STARTTLS.
pub fn config() -> ProtonMailConfig {
    config_with(
        connection("127.0.0.1", 1025, false, "owner@example.com", "secret"),
        ProtonRuntimeConfig::default(),
    )
}

pub fn input(to: &str, subject: &str, body: &str) -> SendEmailInput {
    SendEmailInput {
        to: vec![to.to_owned()],
        subject: subject.to_owned(),
        body: body.to_owned(),
        ..SendEmailInput::default()
    }
}

/// The raw header block of a message.
pub fn header_block(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    text.split("\r\n\r\n").next().unwrap_or("").to_owned()
}

/// Everything a reader of the message can see: every header and the decoded content of every part. Raw bytes are
/// no basis for a check: mail-builder may base64-encode a text part.
pub fn visible(raw: &[u8]) -> String {
    let message = MessageParser::new().parse(raw).unwrap();
    let mut out = String::from_utf8_lossy(message.raw()).into_owned();
    for part in message.parts() {
        out.push_str(&String::from_utf8_lossy(part.raw_headers()));
        match part.kind() {
            PartKind::Text | PartKind::Html => out.push_str(&part.text().unwrap_or_default()),
            _ => out.push_str(&String::from_utf8_lossy(&part.decoded())),
        }
        out.push('\n');
    }
    out
}

/// The text of every part of one kind, joined.
pub fn bodies(raw: &[u8], html: bool) -> String {
    let message = MessageParser::new().parse(raw).unwrap();
    message
        .parts()
        .filter(|part| {
            matches!(
                (part.kind(), html),
                (PartKind::Html, true) | (PartKind::Text, false)
            ) && !part.is_attachment()
        })
        .map(|part| part.text().unwrap_or_default().into_owned())
        .collect::<Vec<_>>()
        .join("\n")
}
