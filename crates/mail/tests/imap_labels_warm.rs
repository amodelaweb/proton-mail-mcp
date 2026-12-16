//! ADR-015: label lookups on warm, long-lived connections, answered from a per-folder cache that only a change of
//! the folder (UIDVALIDITY, UIDNEXT, MESSAGES) refreshes, and never cut off mid-command by a timeout.
#![allow(clippy::unwrap_used)]

mod imap_common;

use std::sync::Arc;
use std::time::Duration;

use imap_common::*;
use pmb_mail::SimpleImapService;
use pmb_mail::simple_imap::pure::LABEL_RESOLVE_PER_FOLDER_TIMEOUT_MS;
use pmb_mail::simple_imap::{LabelSource, MessageLabels};
use pmb_mail::testing::fake_bridge::{FakeBridge, FakeFolder};

async fn labelled() -> FakeBridge {
    bridge_with(vec![
        (
            "INBOX".into(),
            FakeFolder::new(7, vec![message(1), message(2), message(3)]),
        ),
        ("Labels/A".into(), FakeFolder::new(20, vec![message(1)])),
        (
            "Labels/B".into(),
            FakeFolder::new(21, vec![message(1), message(2)]),
        ),
        ("Labels/C".into(), FakeFolder::new(22, vec![])),
    ])
    .await
}

fn count(bridge: &FakeBridge, command: &str) -> usize {
    bridge
        .commands()
        .iter()
        .filter(|c| c.as_str() == command)
        .count()
}

/// Reads of label folders' Message-IDs (a batch of UIDs each), all folders together.
fn refreshes(bridge: &FakeBridge) -> usize {
    bridge
        .commands()
        .iter()
        .filter(|c| c.starts_with("UID FETCH ") && c.ends_with(" (UID ENVELOPE)"))
        .count()
}

/// The UID FETCH sets of those reads.
fn refreshed_sets(bridge: &FakeBridge) -> Vec<String> {
    bridge
        .commands()
        .iter()
        .filter_map(|c| {
            c.strip_prefix("UID FETCH ")?
                .strip_suffix(" (UID ENVELOPE)")
                .map(str::to_owned)
        })
        .collect()
}

/// Reads of a label folder's UID list (`UID SEARCH ALL`): it changed, or was never seen.
fn uid_lists(bridge: &FakeBridge) -> usize {
    count(bridge, "UID SEARCH ALL")
}

fn examines(bridge: &FakeBridge, folder: &str) -> usize {
    count(bridge, &format!("EXAMINE \"{folder}\""))
}

async fn labels(service: &SimpleImapService, id: &str) -> Vec<String> {
    service.get_email_by_id(id).await.unwrap().summary.labels
}

#[tokio::test]
async fn reading_many_messages_opens_each_unchanged_label_folder_once_on_the_same_connections() {
    let bridge = labelled().await;
    let service = service(&bridge);
    assert_eq!(labels(&service, "INBOX::1").await, ["Labels/A", "Labels/B"]);
    assert_eq!(labels(&service, "INBOX::2").await, ["Labels/B"]);
    assert_eq!(labels(&service, "INBOX::3").await, Vec::<String>::new());
    assert_eq!(labels(&service, "INBOX::1").await, ["Labels/A", "Labels/B"]);
    // Each read opens each label folder once (EXAMINE, the cheap check); each folder's UIDs and Message-IDs are read
    // once in all (the empty one has none to read).
    for folder in ["Labels/A", "Labels/B", "Labels/C"] {
        assert_eq!(examines(&bridge, folder), 4, "{folder}");
    }
    assert_eq!(uid_lists(&bridge), 2);
    assert_eq!(refreshes(&bridge), 2);
    // The main connection and one per label folder (three lanes), opened once for all four reads.
    assert_eq!(bridge.logins(), 4);
}

#[tokio::test]
async fn a_change_in_one_label_folder_refreshes_exactly_that_folder() {
    let bridge = labelled().await;
    let service = service(&bridge);
    assert_eq!(labels(&service, "INBOX::3").await, Vec::<String>::new());
    assert_eq!(refreshes(&bridge), 2, "A and B read once (C is empty)");

    bridge.add_message("Labels/A", message(3));
    assert_eq!(labels(&service, "INBOX::3").await, ["Labels/A"]);
    assert_eq!(refreshes(&bridge), 3, "only A read again");
    assert_eq!(
        refreshed_sets(&bridge).last().unwrap(),
        "3",
        "only the new message"
    );

    bridge
        .state()
        .folder_mut("Labels/B")
        .unwrap()
        .messages
        .retain(|m| m.uid != 2);
    assert_eq!(labels(&service, "INBOX::2").await, Vec::<String>::new());
    assert_eq!(
        refreshes(&bridge),
        3,
        "a removal needs B's UID list, no message read"
    );
    assert_eq!(labels(&service, "INBOX::1").await, ["Labels/A", "Labels/B"]);
    assert_eq!(refreshes(&bridge), 3, "nothing changed since");
    // The UID lists were read again only for the folder that changed, each time: A, B, then A, then B.
    assert_eq!(uid_lists(&bridge), 4);
    assert_eq!(bridge.logins(), 4);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_label_folder_past_the_read_budget_is_marked_incomplete_and_used_next_time() {
    let bridge = labelled().await;
    let service = service(&bridge);
    // Labels/A answers long after the read stopped waiting for it: the read says its labels are incomplete, and the
    // next read finds the command finished on the same connection and goes on from there.
    let late = LABEL_RESOLVE_PER_FOLDER_TIMEOUT_MS + 1000;
    bridge.delay_next("EXAMINE \"LABELS/A\"", late);
    let started = std::time::Instant::now();
    let first = service.get_email_by_id("INBOX::1").await.unwrap();
    assert!(started.elapsed() < Duration::from_millis(2000));
    assert_eq!(first.summary.labels, ["Labels/B"]);
    assert_eq!(first.labels_complete, Some(false));
    tokio::time::sleep(Duration::from_millis(late + 500).saturating_sub(started.elapsed())).await;
    let second = service.get_email_by_id("INBOX::1").await.unwrap();
    assert_eq!(second.summary.labels, ["Labels/A", "Labels/B"]);
    assert_eq!(second.labels_complete, None);
    assert_eq!(
        bridge.logins(),
        4,
        "no connection was dropped and opened again"
    );
    assert_eq!(count(&bridge, "LOGOUT"), 0);
}

/// Only the first 20 label folders are looked at (the reference's bound): past it, the labels say they may be partial.
#[tokio::test]
async fn labels_past_the_folder_bound_are_marked_incomplete() {
    let mut folders = vec![("INBOX".to_string(), FakeFolder::new(7, vec![message(1)]))];
    folders.extend((0..21).map(|i| {
        (
            format!("Labels/L{i:02}"),
            FakeFolder::new(200 + i, vec![message(1)]),
        )
    }));
    let bridge = bridge_with(folders).await;
    let service = service(&bridge);
    let detail = service.get_email_by_id("INBOX::1").await.unwrap();
    assert_eq!(detail.summary.labels.len(), 20);
    assert_eq!(detail.labels_complete, Some(false));
}

#[tokio::test]
async fn an_idle_connection_is_kept_alive_with_a_noop() {
    let bridge = labelled().await;
    let mut service = service(&bridge);
    service.set_keepalive(Duration::from_millis(200));
    service.connect().await.unwrap();
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(count(&bridge, "NOOP") >= 1);
    assert_eq!(bridge.logins(), 1);
}

struct Index;

impl LabelSource for Index {
    fn labels_for(&self, folder: &str, message_id: &str) -> Option<Vec<String>> {
        (folder == "INBOX" && message_id == "<m1@fake.bridge>").then(|| vec!["Labels/A".into()])
    }
}

#[tokio::test]
async fn labels_the_index_knows_ask_bridge_nothing() {
    let bridge = labelled().await;
    let service = service(&bridge);
    service.set_label_source(Some(Arc::new(Index)));
    assert_eq!(labels(&service, "INBOX::1").await, ["Labels/A"]);
    assert!(!bridge.commands().iter().any(|c| c.contains("Labels/")));
    // Not known to the index: Bridge is asked.
    assert_eq!(labels(&service, "INBOX::2").await, ["Labels/B"]);
}

#[tokio::test]
async fn a_new_service_on_the_same_data_dir_starts_warm() {
    let bridge = labelled().await;
    let dir = fresh_data_dir();
    let config = || config_for(bridge.port, runtime(), &dir);
    let first = SimpleImapService::new(config());
    assert_eq!(labels(&first, "INBOX::1").await, ["Labels/A", "Labels/B"]);
    let filled = refreshes(&bridge);
    first.disconnect().await.unwrap();

    let second = SimpleImapService::new(config());
    assert_eq!(labels(&second, "INBOX::2").await, ["Labels/B"]);
    assert_eq!(
        refreshes(&bridge),
        filled,
        "unchanged folders are not read again"
    );
    assert_eq!(
        uid_lists(&bridge),
        2,
        "only the first service read the UID lists"
    );

    // A folder that changed while no server ran is read again, only what is new.
    bridge.add_message("Labels/A", message(3));
    let third = SimpleImapService::new(config());
    assert_eq!(labels(&third, "INBOX::3").await, ["Labels/A"]);
    assert_eq!(refreshes(&bridge), filled + 1);
}

#[tokio::test]
async fn an_unreadable_label_cache_file_is_ignored_and_rebuilt() {
    let bridge = labelled().await;
    let dir = fresh_data_dir();
    std::fs::create_dir_all(&dir).unwrap();
    let path = std::path::Path::new(&dir).join("label-cache.json");
    std::fs::write(&path, "{not json").unwrap();
    let service = SimpleImapService::new(config_for(bridge.port, runtime(), &dir));
    assert_eq!(labels(&service, "INBOX::1").await, ["Labels/A", "Labels/B"]);
    let stored: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(stored["version"], 1);

    // Another version: ignored, read from Bridge again.
    std::fs::write(
        &path,
        stored
            .to_string()
            .replace("\"version\":1", "\"version\":99"),
    )
    .unwrap();
    let before = refreshes(&bridge);
    let again = SimpleImapService::new(config_for(bridge.port, runtime(), &dir));
    assert_eq!(labels(&again, "INBOX::1").await, ["Labels/A", "Labels/B"]);
    assert_eq!(refreshes(&bridge), before + 2);
}

#[tokio::test]
async fn labels_of_many_messages_check_each_label_folder_once() {
    let inbox: Vec<_> = (1..=50).map(message).collect();
    let bridge = bridge_with(vec![
        ("INBOX".into(), FakeFolder::new(7, inbox)),
        (
            "Labels/Even".into(),
            FakeFolder::new(20, (2..=50).step_by(2).map(message).collect()),
        ),
        (
            "Labels/Ten".into(),
            FakeFolder::new(21, (10..=50).step_by(10).map(message).collect()),
        ),
        ("Labels/None".into(), FakeFolder::new(22, vec![message(99)])),
    ])
    .await;
    let service = service(&bridge);
    let messages: Vec<(Option<String>, String)> = (1..=50)
        .map(|uid| (Some(format!("<m{uid}@fake.bridge>")), "INBOX".to_owned()))
        .collect();
    let answers = service.resolve_labels_for(&messages).await;
    assert!(answers.iter().all(|a| a.complete));
    let labels: Vec<Vec<String>> = answers.into_iter().map(|a| a.labels).collect();
    assert_eq!(labels.len(), 50);
    assert_eq!(labels[0], Vec::<String>::new());
    assert_eq!(labels[1], ["Labels/Even"]);
    assert_eq!(labels[9], ["Labels/Even", "Labels/Ten"]);
    let statuses = bridge
        .commands()
        .iter()
        .filter(|c| c.starts_with("EXAMINE \"Labels/"))
        .count();
    assert_eq!(
        statuses, 3,
        "one EXAMINE per label folder for all 50 messages"
    );
    assert_eq!(refreshes(&bridge), 3, "each folder read once");

    // A message without a Message-ID has no labels; the rest are answered alongside it.
    let mixed = service
        .resolve_labels_for(&[
            (None, "INBOX".into()),
            (Some("<m2@fake.bridge>".into()), "INBOX".into()),
        ])
        .await;
    assert_eq!(
        mixed,
        [
            MessageLabels {
                labels: Vec::new(),
                complete: true
            },
            MessageLabels {
                labels: vec!["Labels/Even".to_owned()],
                complete: true
            }
        ]
    );
}

fn searches(bridge: &FakeBridge) -> usize {
    bridge
        .commands()
        .iter()
        .filter(|c| c.starts_with("UID SEARCH") && c.contains("MESSAGE-ID"))
        .count()
}

/// INBOX with messages 1 and 1200, Labels/Big holding 1..=1200 (too many to read on a read), Labels/Small holding 1.
async fn big_label() -> FakeBridge {
    bridge_with(vec![
        (
            "INBOX".into(),
            FakeFolder::new(7, vec![message(1), message(1200)]),
        ),
        (
            "Labels/Big".into(),
            FakeFolder::new(20, (1..=1200).map(message).collect()),
        ),
        ("Labels/Small".into(), FakeFolder::new(21, vec![message(1)])),
    ])
    .await
}

#[tokio::test]
async fn a_folder_not_read_whole_is_asked_by_search_and_never_read_on_the_read_path() {
    let bridge = big_label().await;
    let service = service(&bridge);
    assert_eq!(labels(&service, "INBOX::1200").await, ["Labels/Big"]);
    assert_eq!(
        labels(&service, "INBOX::1").await,
        ["Labels/Big", "Labels/Small"]
    );
    assert_eq!(
        searches(&bridge),
        2,
        "one SEARCH in Big per read; Small (one message) is read instead"
    );
    assert_eq!(
        refreshes(&bridge),
        1,
        "only Small's one message, never Big's 1200"
    );
    // What a SEARCH found is kept: asking again needs nothing more.
    assert_eq!(
        labels(&service, "INBOX::1").await,
        ["Labels/Big", "Labels/Small"]
    );
    assert_eq!(searches(&bridge), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_background_warm_up_reads_label_folders_whole_and_reads_then_need_no_search() {
    let bridge = big_label().await;
    let service = Arc::new(service(&bridge));
    service.start_label_warmup();
    let started = std::time::Instant::now();
    while refreshes(&bridge) < 7 {
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "{:?}",
            refreshed_sets(&bridge)
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    // Big in six batches of 200 (newest first), Small in one.
    assert_eq!(refreshes(&bridge), 7);
    assert_eq!(
        labels(&service, "INBOX::1").await,
        ["Labels/Big", "Labels/Small"]
    );
    assert_eq!(searches(&bridge), 0);
    // Main, the warm-up's connection, and the label connections the read used.
    assert!(bridge.logins() <= 5, "{}", bridge.logins());
}
