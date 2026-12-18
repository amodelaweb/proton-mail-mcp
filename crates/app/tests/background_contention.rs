//! Background index work never holds the connections tool calls use (ADR-028): with 160 folders whose STATUS Bridge
//! answers slowly, a write, a label change and a read issued during a sync and a first-index pass each answer within a
//! few seconds, instead of waiting for a STATUS sweep of every folder on the main and label connections.
#![allow(clippy::unwrap_used)]

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use pmb_core::config::build_config;
use pmb_index::LocalIndexService;
use pmb_mail::SimpleImapService;
use pmb_mail::simple_imap::SyncEmailsInput;
use pmb_mail::testing::fake_bridge::{
    FakeBridge, FakeBridgeOptions, FakeFolder, MessageOptions, create_message,
};
use pmb_mail::testing::make_certificate;
use pmb_services::background_sync::{FirstIndexOptions, run_first_index};
use proton_mail_mcp::setup::{WizardAnswers, build_wizard_env};

const FOLDERS: u32 = 160;
const STATUS_DELAY_MS: u64 = 300;

fn message(uid: u32) -> pmb_mail::testing::fake_bridge::FakeMessage {
    create_message(
        uid,
        MessageOptions {
            subject: Some(format!("Message {uid}")),
            ..MessageOptions::default()
        },
    )
}

async fn bridge() -> FakeBridge {
    let mut folders = vec![
        (
            "INBOX".to_owned(),
            FakeFolder::new(1, (1..=5).map(message).collect()),
        ),
        (
            "Archive".to_owned(),
            FakeFolder::new(2, Vec::new()).special("\\Archive"),
        ),
        ("Labels/Work".to_owned(), FakeFolder::new(3, Vec::new())),
    ];
    folders.extend((folders.len() as u32..FOLDERS).map(|i| {
        (
            format!("Folders/F{i:03}"),
            FakeFolder::new(10 + i, vec![message(1)]),
        )
    }));
    FakeBridge::start(FakeBridgeOptions {
        accounts: vec![("owner@example.com".into(), "bridge-secret".into())],
        folders,
        certificate: Some(make_certificate()),
        ..FakeBridgeOptions::default()
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tool_calls_during_background_index_work_do_not_wait_for_a_folder_status_sweep() {
    let bridge = bridge().await;
    let dir = tempfile::tempdir().unwrap();
    let env: HashMap<String, String> = build_wizard_env(
        &WizardAnswers {
            username: "owner@example.com".into(),
            password: "bridge-secret".into(),
            imap_port: Some(bridge.port),
            smtp_port: Some(9),
            data_dir: Some(dir.path().display().to_string()),
            ..WizardAnswers::default()
        },
        None,
    )
    .into_iter()
    .collect();
    let config = build_config(&env).unwrap();
    let imap = Arc::new(SimpleImapService::new(config.clone()));
    let index = Arc::new(LocalIndexService::new(config));
    imap.get_folders(false).await.unwrap();
    imap.connect_label_pool().await;
    // The cached counts have expired: the next background pass reads them afresh, from a slow Bridge.
    imap.advance_clock(6 * 60_000);
    for _ in 0..FOLDERS * 2 {
        bridge.delay_next("STATUS", STATUS_DELAY_MS);
    }

    let sync = {
        let imap = imap.clone();
        tokio::spawn(async move {
            imap.collect_emails_for_index(SyncEmailsInput {
                folder: Some("INBOX".into()),
                limit_per_folder: Some(100),
                ..SyncEmailsInput::default()
            })
            .await
        })
    };
    let first_index = {
        let (imap, index) = (imap.clone(), index.clone());
        tokio::spawn(async move {
            let options = FirstIndexOptions {
                window: 100,
                deadline: None,
            };
            run_first_index(&imap, &index, options, |_| {}).await
        })
    };
    tokio::time::sleep(Duration::from_millis(500)).await;

    let within = Duration::from_secs(4);
    let timed = |what: &'static str, started: Instant| {
        let took = started.elapsed();
        assert!(took < within, "{what} took {took:?}");
        took
    };
    let started = Instant::now();
    imap.get_email_by_id("INBOX::5").await.unwrap();
    let read = timed("get_email_by_id", started);
    let started = Instant::now();
    imap.update_message_labels("INBOX::4", &["Work".to_owned()], &[], None)
        .await
        .unwrap();
    let labels = timed("update_message_labels", started);
    let started = Instant::now();
    imap.move_email("INBOX::3", "Archive", None).await.unwrap();
    let moved = timed("move_email", started);
    eprintln!("read {read:?}, labels {labels:?}, move {moved:?}");
    assert!(
        bridge
            .folder("Archive")
            .unwrap()
            .messages
            .iter()
            .any(|m| m.subject == "Message 3")
    );

    sync.abort();
    first_index.abort();
}
