//! Shared by the pmb-tools tests: a server's configuration over one or more fake Bridges (one per account), a
//! dispatcher over it, and a `call` that answers like the reference tests' helper (error flag, text, JSON).
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used)]

use std::sync::LazyLock;

use pmb_core::helpers::slugify_account_address;
use pmb_core::types::{
    AccountConfig, EmailAction, ProtonConnectionConfig, ProtonMailConfig, ProtonRuntimeConfig,
};
use pmb_mail::testing::fake_bridge::{
    FakeBridge, FakeBridgeOptions, FakeFolder, FakeMessage, MessageOptions, create_message,
};
use pmb_mail::testing::{TestCertificate, make_certificate};
use pmb_tools::{Args, Dispatcher};
use serde_json::Value;
use tempfile::TempDir;

pub static CERTIFICATE: LazyLock<TestCertificate> = LazyLock::new(make_certificate);

/// A port nothing listens on.
pub const CLOSED_PORT: u16 = 9;

pub fn runtime() -> ProtonRuntimeConfig {
    use EmailAction::*;
    ProtonRuntimeConfig {
        allow_send: true,
        allow_remote_draft_sync: true,
        allowed_actions: vec![
            MarkRead, MarkUnread, Star, Unstar, Archive, Trash, Restore, Move, Delete,
        ],
        auto_sync_folder: Some("INBOX".into()),
        auto_sync_limit_per_folder: 25,
        idle_max_seconds: 30,
        max_inline_bytes: 40960,
        ..ProtonRuntimeConfig::default()
    }
}

pub fn connection(port: u16, user: &str) -> ProtonConnectionConfig {
    ProtonConnectionConfig {
        host: "127.0.0.1".into(),
        port,
        secure: false,
        secure_explicit: None,
        username: user.into(),
        password: "secret".into(),
    }
}

pub fn account(address: &str, imap_port: u16, data_dir: &str) -> AccountConfig {
    AccountConfig {
        address: address.into(),
        slug: slugify_account_address(address),
        imap: connection(imap_port, address),
        smtp: connection(CLOSED_PORT, address),
        data_dir: data_dir.into(),
        auto_sync_folder: None,
    }
}

/// The server's configuration: `accounts[0]` is the primary.
pub fn config(accounts: Vec<AccountConfig>, runtime: ProtonRuntimeConfig) -> ProtonMailConfig {
    let primary = accounts[0].clone();
    ProtonMailConfig {
        smtp: primary.smtp,
        imap: primary.imap,
        data_dir: primary.data_dir,
        debug: false,
        cache_enabled: true,
        analytics_enabled: true,
        auto_sync: false,
        sync_interval: 5,
        runtime,
        accounts,
    }
}

pub async fn bridge(address: &str, folders: Vec<(String, FakeFolder)>) -> FakeBridge {
    FakeBridge::start(FakeBridgeOptions {
        accounts: vec![(address.into(), "secret".into())],
        folders,
        certificate: Some(CERTIFICATE.clone()),
        ..FakeBridgeOptions::default()
    })
    .await
}

pub fn message(uid: u32, subject: &str, from: &str) -> FakeMessage {
    create_message(
        uid,
        MessageOptions {
            subject: Some(subject.into()),
            from: Some(from.into()),
            ..MessageOptions::default()
        },
    )
}

pub fn inbox(messages: Vec<FakeMessage>) -> Vec<(String, FakeFolder)> {
    vec![
        ("INBOX".into(), FakeFolder::new(1, messages)),
        (
            "Sent".into(),
            FakeFolder::new(2, Vec::new()).special("\\Sent"),
        ),
        (
            "Trash".into(),
            FakeFolder::new(3, Vec::new()).special("\\Trash"),
        ),
    ]
}

/// One account per entry, each on its own fake Bridge with its own data directory.
pub struct Rig {
    pub dispatcher: Dispatcher,
    pub bridges: Vec<FakeBridge>,
    pub dirs: Vec<TempDir>,
    pub addresses: Vec<String>,
}

impl Rig {
    pub async fn start(accounts: Vec<(&str, Vec<(String, FakeFolder)>)>) -> Self {
        Self::start_with(accounts, runtime()).await
    }

    pub async fn start_with(
        accounts: Vec<(&str, Vec<(String, FakeFolder)>)>,
        runtime: ProtonRuntimeConfig,
    ) -> Self {
        let mut bridges = Vec::new();
        let mut dirs = Vec::new();
        let mut configs = Vec::new();
        let mut addresses = Vec::new();
        for (address, folders) in accounts {
            let bridge = bridge(address, folders).await;
            let dir = tempfile::tempdir().unwrap();
            configs.push(account(
                address,
                bridge.port,
                &dir.path().display().to_string(),
            ));
            addresses.push(address.to_owned());
            bridges.push(bridge);
            dirs.push(dir);
        }
        let dispatcher = Dispatcher::new(config(configs, runtime)).unwrap();
        Self {
            dispatcher,
            bridges,
            dirs,
            addresses,
        }
    }

    pub fn slug(&self, index: usize) -> String {
        slugify_account_address(&self.addresses[index])
    }

    pub async fn call(&self, name: &str, args: Value) -> Answer {
        call(&self.dispatcher, name, args).await
    }

    /// The commands account `index`'s Bridge received that start with one of `verbs` (CREATE, RENAME, ...), tag removed.
    pub fn commands(&self, index: usize, verbs: &[&str]) -> Vec<String> {
        self.bridges[index]
            .commands()
            .into_iter()
            .filter_map(|line| {
                let starts = |text: &str| {
                    verbs
                        .iter()
                        .any(|verb| text.to_uppercase().starts_with(verb))
                };
                if starts(&line) {
                    return Some(line);
                }
                line.split_once(' ')
                    .map(|(_, rest)| rest.to_owned())
                    .filter(|rest| starts(rest))
            })
            .collect()
    }
}

/// What a tool call answered, read the way the reference tests read it.
#[derive(Debug, Clone)]
pub struct Answer {
    pub error: bool,
    pub text: String,
    pub json: Option<Value>,
    pub raw: Value,
}

pub async fn call(dispatcher: &Dispatcher, name: &str, args: Value) -> Answer {
    let args: Args = match args {
        Value::Object(map) => map,
        _ => Args::new(),
    };
    match dispatcher.call(name, args).await {
        Ok(result) => {
            let texts: Vec<&str> = result["content"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|part| part["type"] == "text")
                .filter_map(|part| part["text"].as_str())
                .collect();
            let json = texts
                .iter()
                .find(|text| !text.starts_with("Note:"))
                .and_then(|text| serde_json::from_str(text).ok());
            Answer {
                error: result["isError"] == true,
                text: texts.join("\n"),
                json,
                raw: result,
            }
        }
        Err(error) => Answer {
            error: true,
            text: error.message,
            json: None,
            raw: Value::Null,
        },
    }
}
