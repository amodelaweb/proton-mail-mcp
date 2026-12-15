//! Shared by the IMAP test files: a config pointing at a fake Bridge, the reference tests' mailbox.
#![allow(dead_code, clippy::unwrap_used)]

use std::sync::LazyLock;

use pmb_core::types::{ProtonConnectionConfig, ProtonMailConfig, ProtonRuntimeConfig};
use pmb_mail::SimpleImapService;
use pmb_mail::testing::fake_bridge::{
    FakeBridge, FakeBridgeOptions, FakeFolder, MessageOptions, Mode, create_message,
};
use pmb_mail::testing::{TestCertificate, make_certificate};

pub static CERTIFICATE: LazyLock<TestCertificate> = LazyLock::new(make_certificate);

pub fn runtime() -> ProtonRuntimeConfig {
    ProtonRuntimeConfig {
        allow_send: true,
        allow_remote_draft_sync: true,
        auto_sync_folder: Some("INBOX,Sent".into()),
        auto_sync_limit_per_folder: 50,
        idle_max_seconds: 30,
        max_inline_bytes: 40960,
        ..ProtonRuntimeConfig::default()
    }
}

pub fn connection(
    host: &str,
    port: u16,
    secure: bool,
    user: &str,
    password: &str,
) -> ProtonConnectionConfig {
    ProtonConnectionConfig {
        host: host.into(),
        port,
        secure,
        secure_explicit: None,
        username: user.into(),
        password: password.into(),
    }
}

pub fn config_for(port: u16, runtime: ProtonRuntimeConfig, data_dir: &str) -> ProtonMailConfig {
    let imap = connection("127.0.0.1", port, false, "owner@example.com", "secret");
    ProtonMailConfig {
        smtp: ProtonConnectionConfig {
            port: 9,
            ..imap.clone()
        },
        imap,
        data_dir: data_dir.into(),
        debug: false,
        cache_enabled: true,
        analytics_enabled: true,
        auto_sync: false,
        sync_interval: 5,
        runtime,
        accounts: Vec::new(),
    }
}

pub fn message(uid: u32) -> pmb_mail::testing::fake_bridge::FakeMessage {
    create_message(uid, MessageOptions::default())
}

pub fn with(uid: u32, options: MessageOptions) -> pmb_mail::testing::fake_bridge::FakeMessage {
    create_message(uid, options)
}

pub fn seen() -> Vec<String> {
    vec!["\\Seen".into()]
}

/// The reference's `mailbox()`: INBOX (uid 2 read), Sent, Folders/Geek.
pub fn mailbox() -> Vec<(String, FakeFolder)> {
    vec![
        (
            "INBOX".into(),
            FakeFolder::new(
                7,
                vec![
                    message(1),
                    with(
                        2,
                        MessageOptions {
                            flags: seen(),
                            ..Default::default()
                        },
                    ),
                    message(3),
                ],
            ),
        ),
        (
            "Sent".into(),
            FakeFolder::new(
                8,
                vec![with(
                    1,
                    MessageOptions {
                        from: Some("owner@example.com".into()),
                        to: Some("alice@example.com".into()),
                        flags: seen(),
                        ..Default::default()
                    },
                )],
            )
            .special("\\Sent"),
        ),
        (
            "Folders/Geek".into(),
            FakeFolder::new(9, vec![message(1), message(2)]),
        ),
    ]
}

pub async fn bridge_with(folders: Vec<(String, FakeFolder)>) -> FakeBridge {
    FakeBridge::start(FakeBridgeOptions {
        folders,
        mode: Mode::StartTls,
        certificate: Some(CERTIFICATE.clone()),
        ..FakeBridgeOptions::default()
    })
    .await
}

pub async fn bridge() -> FakeBridge {
    bridge_with(mailbox()).await
}

/// A data dir of its own: the label cache kept there must not carry over between tests.
pub fn fresh_data_dir() -> String {
    format!("/tmp/pmb-mail-imap-test/{}", uuid::Uuid::new_v4())
}

pub fn service(bridge: &FakeBridge) -> SimpleImapService {
    SimpleImapService::new(config_for(bridge.port, runtime(), &fresh_data_dir()))
}

pub fn service_with(
    bridge: &FakeBridge,
    runtime: ProtonRuntimeConfig,
    data_dir: &str,
) -> SimpleImapService {
    SimpleImapService::new(config_for(bridge.port, runtime, data_dir))
}
