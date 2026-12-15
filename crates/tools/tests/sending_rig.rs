//! Shared by the sending and drafts tests (included with `#[path = "sending_rig.rs"] mod rig;`): one fake Bridge and
//! one fake SMTP server per account, Bridge-like copies of every sent message in Sent (so sent-copy checks find them),
//! and a proxy that cuts a send in the middle of its DATA (an unknown outcome). Self-contained: built as its own test
//! target too, where it has no tests.
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used)]

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use pmb_core::helpers::slugify_account_address;
use pmb_core::types::{
    AccountConfig, EmailAction, ProtonConnectionConfig, ProtonMailConfig, ProtonRuntimeConfig,
};
use pmb_mail::testing::fake_bridge::{
    FakeBridge, FakeBridgeOptions, FakeFolder, FakeMessage, MessageOptions, create_message,
    message_from_source,
};
use pmb_mail::testing::fake_smtp::{FakeSmtp, FakeSmtpOptions, Received, start_fake_smtp};
use pmb_mail::testing::{TestCertificate, make_certificate};
use pmb_services::approval::{ElicitAction, ElicitError, ElicitingServer};
use pmb_tools::{Args, Dispatcher};
use serde_json::Value;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::AbortHandle;

pub static CERTIFICATE: LazyLock<TestCertificate> = LazyLock::new(make_certificate);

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

fn connection(port: u16, user: &str) -> ProtonConnectionConfig {
    ProtonConnectionConfig {
        host: "127.0.0.1".into(),
        port,
        secure: false,
        secure_explicit: None,
        username: user.into(),
        password: "secret".into(),
    }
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

/// INBOX with `messages`, and empty Sent, Drafts and Trash (special-use flagged, as Bridge has them).
pub fn mailbox(messages: Vec<FakeMessage>) -> Vec<(String, FakeFolder)> {
    vec![
        ("INBOX".into(), FakeFolder::new(1, messages)),
        (
            "Sent".into(),
            FakeFolder::new(2, Vec::new()).special("\\Sent"),
        ),
        (
            "Drafts".into(),
            FakeFolder::new(3, Vec::new()).special("\\Drafts"),
        ),
        (
            "Trash".into(),
            FakeFolder::new(4, Vec::new()).special("\\Trash"),
        ),
    ]
}

/// One account of a rig.
pub struct Spec {
    pub address: String,
    pub folders: Vec<(String, FakeFolder)>,
    pub smtp: FakeSmtpOptions,
    /// Cut the SMTP connection once the client has sent this many bytes (an unknown outcome in the middle of DATA).
    pub cut_after: Option<usize>,
    /// Copy what the account sends into its Sent folder, as Bridge does.
    pub mirror_sent: bool,
}

impl Spec {
    pub fn new(address: &str, folders: Vec<(String, FakeFolder)>) -> Self {
        Self {
            address: address.into(),
            folders,
            smtp: FakeSmtpOptions::default(),
            cut_after: None,
            mirror_sent: true,
        }
    }
}

pub struct SendRig {
    pub dispatcher: Dispatcher,
    pub bridges: Vec<Arc<FakeBridge>>,
    pub smtps: Vec<Arc<FakeSmtp>>,
    pub dirs: Vec<TempDir>,
    pub addresses: Vec<String>,
    tasks: Vec<AbortHandle>,
}

impl Drop for SendRig {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

impl SendRig {
    /// One account per address, each with the default mailbox.
    pub async fn start(addresses: &[&str], runtime: ProtonRuntimeConfig) -> Self {
        Self::build(
            addresses
                .iter()
                .map(|address| Spec::new(address, mailbox(Vec::new())))
                .collect(),
            runtime,
        )
        .await
    }

    pub async fn build(specs: Vec<Spec>, runtime: ProtonRuntimeConfig) -> Self {
        let mut bridges = Vec::new();
        let mut smtps = Vec::new();
        let mut dirs = Vec::new();
        let mut accounts = Vec::new();
        let mut addresses = Vec::new();
        let mut tasks = Vec::new();
        for spec in specs {
            let bridge = Arc::new(
                FakeBridge::start(FakeBridgeOptions {
                    accounts: vec![(spec.address.clone(), "secret".into())],
                    folders: spec.folders,
                    certificate: Some(CERTIFICATE.clone()),
                    ..FakeBridgeOptions::default()
                })
                .await,
            );
            let smtp = Arc::new(start_fake_smtp(spec.smtp).await);
            let smtp_port = match spec.cut_after {
                Some(limit) => {
                    let (port, task) = cutting_proxy(smtp.port, limit).await;
                    tasks.push(task);
                    port
                }
                None => smtp.port,
            };
            if spec.mirror_sent {
                tasks.push(mirror_sent(bridge.clone(), smtp.clone()));
            }
            let dir = tempfile::tempdir().unwrap();
            accounts.push(AccountConfig {
                address: spec.address.clone(),
                slug: slugify_account_address(&spec.address),
                imap: connection(bridge.port, &spec.address),
                smtp: connection(smtp_port, &spec.address),
                data_dir: dir.path().display().to_string(),
                auto_sync_folder: None,
            });
            addresses.push(spec.address);
            bridges.push(bridge);
            smtps.push(smtp);
            dirs.push(dir);
        }
        let primary = accounts[0].clone();
        let config = ProtonMailConfig {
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
        };
        Self {
            dispatcher: Dispatcher::new(config).unwrap(),
            bridges,
            smtps,
            dirs,
            addresses,
            tasks,
        }
    }

    pub fn slug(&self, index: usize) -> String {
        slugify_account_address(&self.addresses[index])
    }

    pub async fn call(&self, name: &str, args: Value) -> Answer {
        answer(self.dispatcher.call(name, to_args(args)).await)
    }

    pub async fn call_with(
        &self,
        name: &str,
        args: Value,
        client: &impl ElicitingServer,
    ) -> Answer {
        answer(self.dispatcher.call_with(name, to_args(args), client).await)
    }

    /// What account `index`'s SMTP server received.
    pub fn sent(&self, index: usize) -> Vec<Received> {
        self.smtps[index].received()
    }

    /// Every message received by every account's SMTP server.
    pub fn all_sent(&self) -> Vec<Received> {
        self.smtps.iter().flat_map(|smtp| smtp.received()).collect()
    }

    /// The data directory of account `index`.
    pub fn dir(&self, index: usize) -> std::path::PathBuf {
        self.dirs[index].path().to_path_buf()
    }
}

/// The DATA of a received message as text.
pub fn data_text(received: &Received) -> String {
    String::from_utf8_lossy(&received.data).into_owned()
}

fn to_args(args: Value) -> Args {
    match args {
        Value::Object(map) => map,
        _ => Args::new(),
    }
}

/// What a tool call answered, read the way the reference tests read it.
#[derive(Debug, Clone)]
pub struct Answer {
    pub error: bool,
    pub text: String,
    pub json: Value,
    pub raw: Value,
}

fn answer(outcome: pmb_tools::ToolOutcome) -> Answer {
    match outcome {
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
                .and_then(|text| serde_json::from_str(text).ok())
                .unwrap_or(Value::Null);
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
            json: Value::Null,
            raw: Value::Null,
        },
    }
}

/// Bridge puts a copy of every sent message in Sent: done here for what the fake SMTP server receives.
fn mirror_sent(bridge: Arc<FakeBridge>, smtp: Arc<FakeSmtp>) -> AbortHandle {
    tokio::spawn(async move {
        let mut seen = 0;
        loop {
            let received = smtp.received();
            for message in &received[seen..] {
                let uid = bridge.folder("Sent").map_or(1, |f| {
                    f.messages.iter().map(|m| m.uid).max().unwrap_or(0) + 1
                });
                bridge.add_message(
                    "Sent",
                    message_from_source(
                        uid,
                        &message.data,
                        vec!["\\Seen".into()],
                        chrono::Utc::now(),
                    ),
                );
            }
            seen = received.len();
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .abort_handle()
}

/// A TCP proxy to `target` that drops both sides once the client has sent `limit` bytes.
async fn cutting_proxy(target: u16, limit: usize) -> (u16, AbortHandle) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        loop {
            let Ok((client, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let Ok(server) = TcpStream::connect(("127.0.0.1", target)).await else {
                    return;
                };
                let (mut client_read, mut client_write) = client.into_split();
                let (mut server_read, mut server_write) = server.into_split();
                let down = tokio::spawn(async move {
                    let _ = tokio::io::copy(&mut server_read, &mut client_write).await;
                });
                let mut sent = 0;
                let mut buffer = vec![0u8; 16 * 1024];
                while let Ok(read) = client_read.read(&mut buffer).await {
                    if read == 0 {
                        break;
                    }
                    sent += read;
                    if sent >= limit {
                        break;
                    }
                    if server_write.write_all(&buffer[..read]).await.is_err() {
                        break;
                    }
                }
                down.abort();
            });
        }
    });
    (port, task.abort_handle())
}

/// A client that answers every approval question the same way, and records what it was asked.
#[derive(Default)]
pub struct Person {
    pub answer: Option<bool>,
    pub asked: std::sync::Mutex<Vec<String>>,
}

impl Person {
    pub fn accepting() -> Self {
        Self {
            answer: Some(true),
            ..Self::default()
        }
    }
    pub fn declining() -> Self {
        Self {
            answer: Some(false),
            ..Self::default()
        }
    }
    pub fn questions(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }
}

impl ElicitingServer for Person {
    fn can_elicit(&self) -> bool {
        true
    }
    async fn elicit(&self, message: &str, _timeout: Duration) -> Result<ElicitAction, ElicitError> {
        self.asked.lock().unwrap().push(message.to_owned());
        Ok(match self.answer {
            Some(true) => ElicitAction::Accept,
            Some(false) => ElicitAction::Decline,
            None => ElicitAction::Cancel,
        })
    }
}
