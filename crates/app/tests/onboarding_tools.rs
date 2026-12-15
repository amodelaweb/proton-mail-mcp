//! Tools during the first full index (ADR-017), against a fake Bridge: they answer while it runs, the index-backed
//! search and thread tools say how complete it is, and the note is gone once it has finished.
#![allow(clippy::unwrap_used)]

use std::collections::HashMap;
use std::sync::Arc;

use pmb_core::config::build_config;
use pmb_mail::testing::fake_bridge::{
    FakeBridge, FakeBridgeOptions, FakeFolder, MessageOptions, create_message,
};
use pmb_mail::testing::make_certificate;
use pmb_services::background_sync::{FirstIndexOptions, run_first_index};
use pmb_tools::{Args, Dispatcher};
use proton_mail_mcp::setup::{WizardAnswers, build_wizard_env};
use serde_json::{Value, json};

fn folder(uid_validity: u32, count: u32, prefix: &str) -> FakeFolder {
    FakeFolder::new(
        uid_validity,
        (1..=count)
            .map(|uid| {
                create_message(
                    uid,
                    MessageOptions {
                        subject: Some(format!("{prefix} {uid}")),
                        ..MessageOptions::default()
                    },
                )
            })
            .collect(),
    )
}

async fn rig() -> (FakeBridge, tempfile::TempDir, Dispatcher) {
    let bridge = FakeBridge::start(FakeBridgeOptions {
        accounts: vec![("owner@example.com".into(), "bridge-secret".into())],
        folders: vec![
            ("INBOX".into(), folder(1, 40, "Inbox")),
            ("Sent".into(), folder(4, 12, "Sent").special("\\Sent")),
            (
                "Archive".into(),
                folder(2, 30, "Archive").special("\\Archive"),
            ),
            ("Folders/Old".into(), folder(3, 25, "Old")),
        ],
        certificate: Some(make_certificate()),
        ..FakeBridgeOptions::default()
    })
    .await;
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
    let dispatcher = Dispatcher::new(build_config(&env).unwrap()).unwrap();
    (bridge, dir, dispatcher)
}

/// The result's text blocks.
async fn call(dispatcher: &Dispatcher, name: &str, args: Value) -> Vec<String> {
    let Value::Object(args) = args else {
        unreachable!()
    };
    let result = dispatcher.call(name, args as Args).await.unwrap();
    assert!(result.get("isError").is_none(), "{name}: {result}");
    result["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["text"].as_str().map(str::to_owned))
        .collect()
}

fn note(texts: &[String]) -> Option<&String> {
    texts
        .iter()
        .find(|t| t.starts_with("Note: the first full index"))
}

fn options() -> FirstIndexOptions {
    FirstIndexOptions {
        window: 10,
        deadline: None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tools_answer_during_the_first_index_with_a_note_and_without_it_once_complete() {
    let (_bridge, _dir, dispatcher) = rig().await;
    let bundle = Arc::clone(dispatcher.context().accounts.primary());

    // Before anything is indexed: the search answers, and says the index is just starting.
    let texts = call(
        &dispatcher,
        "search_indexed_emails",
        json!({ "query": "Inbox" }),
    )
    .await;
    let first = note(&texts).expect("a note while the first index has not run");
    assert!(first.contains("% complete"), "{first}");

    // While it runs: searches and thread tools keep answering, with the note.
    let (imap, index) = (Arc::clone(&bundle.imap), Arc::clone(&bundle.index));
    let running =
        tokio::spawn(async move { run_first_index(&imap, &index, options(), |_| {}).await });
    let mut noted = 0;
    for tool in ["search_indexed_emails", "get_threads", "search_mail"] {
        let texts = call(&dispatcher, tool, json!({ "query": "Archive" })).await;
        noted += usize::from(note(&texts).is_some());
    }
    let last = running.await.unwrap().unwrap();
    assert!(last.complete());
    assert!(
        noted >= 1,
        "at least the calls made before the end carry the note"
    );

    // Complete: the same tools answer without it, and find mail from every folder.
    for tool in ["search_indexed_emails", "get_threads", "search_mail"] {
        let texts = call(&dispatcher, tool, json!({ "query": "Old" })).await;
        assert!(note(&texts).is_none(), "{tool}: {texts:?}");
    }
    let texts = call(
        &dispatcher,
        "search_indexed_emails",
        json!({ "query": "Old 1" }),
    )
    .await;
    assert!(texts[0].contains("Old 1"), "{}", texts[0]);
    // A tool that does not read the index never carries it.
    let texts = call(&dispatcher, "get_folders", json!({})).await;
    assert!(note(&texts).is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_note_reports_partial_progress_after_an_interrupted_run() {
    let (_bridge, _dir, dispatcher) = rig().await;
    let bundle = Arc::clone(dispatcher.context().accounts.primary());
    let (imap, index) = (Arc::clone(&bundle.imap), Arc::clone(&bundle.index));
    let (stop, mut stopped) = tokio::sync::watch::channel(false);
    let run = tokio::spawn(async move {
        run_first_index(&imap, &index, options(), move |p| {
            if p.windows >= 4 {
                let _ = stop.send(true);
            }
        })
        .await
    });
    stopped.wait_for(|s| *s).await.unwrap();
    run.abort();
    let _ = run.await;

    let texts = call(&dispatcher, "get_threads", json!({})).await;
    let text = note(&texts).expect("unfinished");
    let percent: f64 = text
        .split("about ")
        .nth(1)
        .unwrap()
        .split('%')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    assert!(percent > 0.0 && percent < 100.0, "{text}");
}
