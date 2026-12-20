//! The service parts of reference tests index-body-chars, index-freshness-sync-shaping, multi-account-sync-config,
//! flag-sweep and local-dates (IMAP date ranges): collectEmailsForIndex, the flag sweep and bulk date matching
//! against a fake Bridge.
#![allow(clippy::unwrap_used)]

mod imap_common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Local, TimeZone, Utc};
use imap_common::*;
use pmb_core::js::utf16_len;
use pmb_core::types::{MailboxSyncCheckpoint, ProtonRuntimeConfig, SearchEmailsInput};
use pmb_mail::simple_imap::{FolderBatch, SyncEmailsInput};
use pmb_mail::testing::fake_bridge::{FakeFolder, MessageOptions};
use serde_json::json;

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

fn folders_of(stats: &[MailboxSyncCheckpoint]) -> Vec<String> {
    stats.iter().map(|s| s.folder.clone()).collect()
}

// ---- index-body-chars: how much text collectEmailsForIndex keeps for the index -----------------------------------

const NEEDLE: &str = "zephyrquokka";

async fn collect_with_body_chars(
    index_body_chars: Option<u32>,
) -> Vec<pmb_core::types::EmailSummary> {
    let body = format!(
        "{}{NEEDLE} is only mentioned here.\r\n",
        "Quarterly planning notes and other filler words. ".repeat(30)
    );
    let bridge = bridge_with(vec![(
        "INBOX".into(),
        FakeFolder::new(
            7,
            vec![
                with(
                    1,
                    MessageOptions {
                        subject: Some("Planning".into()),
                        body: Some(body),
                        ..Default::default()
                    },
                ),
                with(
                    2,
                    MessageOptions {
                        subject: Some("Other".into()),
                        ..Default::default()
                    },
                ),
            ],
        ),
    )])
    .await;
    let runtime = ProtonRuntimeConfig {
        index_body_chars,
        ..runtime()
    };
    let service = service_with(&bridge, runtime, "/tmp/pmb-index-body-chars");
    let input = SyncEmailsInput {
        folder: Some("INBOX".into()),
        limit_per_folder: Some(50),
        ..SyncEmailsInput::default()
    };
    service
        .collect_emails_for_index(input)
        .await
        .unwrap()
        .emails
}

#[tokio::test]
async fn the_default_220_indexes_nothing_beyond_the_preview() {
    let emails = collect_with_body_chars(None).await;
    assert_eq!(emails.len(), 2);
    assert!(
        emails.iter().all(|e| e.index_text.is_none()),
        "no extra text is collected at the default"
    );
    let planning = emails.iter().find(|e| e.uid == 1).unwrap();
    assert!(!planning.preview.as_deref().unwrap().contains(NEEDLE));
    assert!(planning.preview.as_deref().unwrap().contains("Quarterly"));
}

#[tokio::test]
async fn a_raised_limit_finds_a_word_past_the_first_220_characters_and_the_answer_keeps_the_short_preview()
 {
    let emails = collect_with_body_chars(Some(5000)).await;
    let planning = emails.iter().find(|e| e.uid == 1).unwrap();
    let preview = planning.preview.as_deref().unwrap();
    assert!(
        utf16_len(preview) <= 222,
        "preview stays short, was {}",
        utf16_len(preview)
    );
    let text = planning.index_text.as_deref().unwrap();
    assert!(text.contains(NEEDLE));
    assert!(utf16_len(text) <= 5000);
}

#[tokio::test]
async fn the_limit_cuts_the_stored_text() {
    let emails = collect_with_body_chars(Some(1000)).await;
    let planning = emails.iter().find(|e| e.uid == 1).unwrap();
    let text = planning.index_text.as_deref().unwrap();
    assert!(
        !text.contains(NEEDLE),
        "the word lies beyond 1000 characters"
    );
    assert!(text.contains("Quarterly"));
    // previewText's cut: 999 characters and "...".
    assert!(utf16_len(text) <= 1002, "{}", utf16_len(text));
}

// ---- index-freshness-sync-shaping: sync_emails progress ----------------------------------------------------------

/// Folders A, B, C, D (or fewer), one message each.
async fn lettered(names: &[&str]) -> pmb_mail::testing::fake_bridge::FakeBridge {
    bridge_with(
        names
            .iter()
            .enumerate()
            .map(|(i, name)| {
                (
                    (*name).to_owned(),
                    FakeFolder::new(10 + i as u32, vec![message(1)]),
                )
            })
            .collect(),
    )
    .await
}

fn all_folders(checkpoints: HashMap<String, MailboxSyncCheckpoint>) -> SyncEmailsInput {
    SyncEmailsInput {
        checkpoints: Some(checkpoints),
        ..SyncEmailsInput::default()
    }
}

#[tokio::test]
async fn collect_emails_for_index_stops_starting_folders_at_the_deadline_reports_remaining_and_commits_per_folder()
 {
    let bridge = lettered(&["A", "B", "C", "D"]).await;
    let committed: Arc<Mutex<Vec<(String, usize)>>> = Arc::default();
    let sink = committed.clone();
    let input = SyncEmailsInput {
        full: true,
        deadline_at: Some(now_ms()),
        on_folder_collected: Some(Box::new(move |batch: FolderBatch| {
            sink.lock()
                .unwrap()
                .push((batch.folder.clone(), batch.emails.len()));
            Box::pin(async { Ok(()) })
        })),
        ..all_folders(HashMap::new())
    };
    let result = service(&bridge)
        .collect_emails_for_index(input)
        .await
        .unwrap();
    let visited = folders_of(&result.folder_stats);
    assert!(!result.complete);
    assert!(!result.remaining_folders.is_empty());
    assert_eq!(
        [visited.clone(), result.remaining_folders.clone()].concat(),
        ["A", "B", "C", "D"]
    );
    let committed = committed.lock().unwrap().clone();
    assert_eq!(
        committed.iter().map(|(f, _)| f.clone()).collect::<Vec<_>>(),
        visited,
        "every fetched folder was committed"
    );
    assert!(
        committed.iter().all(|(_, n)| *n == 1),
        "each batch carries its folder's mail"
    );
    assert!(
        result.emails.is_empty(),
        "emails go to the callback, not the return value"
    );
}

#[tokio::test]
async fn collect_emails_for_index_always_makes_progress_on_at_least_one_folder_even_with_an_expired_deadline()
 {
    let bridge = lettered(&["A", "B"]).await;
    let input = SyncEmailsInput {
        deadline_at: Some(now_ms() - 1000),
        ..all_folders(HashMap::new())
    };
    let result = service(&bridge)
        .collect_emails_for_index(input)
        .await
        .unwrap();
    assert_eq!(folders_of(&result.folder_stats), ["A"]);
    assert_eq!(result.remaining_folders, ["B"]);
    assert!(!result.complete);
}

#[tokio::test]
async fn a_follow_up_all_folders_sync_visits_least_recently_synced_folders_first_continues_does_not_restart()
 {
    let bridge = lettered(&["A", "B", "C"]).await;
    let checkpoint = MailboxSyncCheckpoint {
        folder: "A".into(),
        last_sync_at: Some("2026-01-02T00:00:00.000Z".into()),
        ..MailboxSyncCheckpoint::default()
    };
    let result = service(&bridge)
        .collect_emails_for_index(all_folders(HashMap::from([("A".to_owned(), checkpoint)])))
        .await
        .unwrap();
    assert_eq!(folders_of(&result.folder_stats), ["B", "C", "A"]);
    assert!(result.complete);
    assert!(result.remaining_folders.is_empty());
}

#[tokio::test]
async fn without_a_deadline_collect_emails_for_index_is_unchanged_returns_all_emails_and_complete_true()
 {
    let bridge = lettered(&["A", "B"]).await;
    let input = SyncEmailsInput {
        folder: Some("A,B".into()),
        ..SyncEmailsInput::default()
    };
    let result = service(&bridge)
        .collect_emails_for_index(input)
        .await
        .unwrap();
    assert_eq!(result.emails.len(), 2);
    assert!(result.complete);
}

#[tokio::test]
async fn an_all_folders_sync_survives_one_unreadable_folder_and_reports_it() {
    let bridge = lettered(&["A", "B", "C"]).await;
    bridge.fail_next("EXAMINE \"B\"", "NO Mailbox does not exist");
    let result = service(&bridge)
        .collect_emails_for_index(all_folders(HashMap::new()))
        .await
        .unwrap();
    assert_eq!(folders_of(&result.folder_stats), ["A", "C"]);
    assert_eq!(result.failed_folders.len(), 1);
    assert_eq!(result.failed_folders[0].folder, "B");
    // imapflow's message for a NO, as here; the server's words are in the error's response text.
    assert_eq!(result.failed_folders[0].error, "Command failed");
    assert!(
        !result.complete,
        "a run that skipped a folder must not report complete"
    );
}

#[tokio::test]
async fn an_explicitly_requested_single_folder_that_fails_still_throws_and_so_does_a_dead_connection()
 {
    let single = lettered(&["A"]).await;
    single.fail_next("EXAMINE \"A\"", "NO Mailbox does not exist");
    let input = SyncEmailsInput {
        folder: Some("A".into()),
        ..SyncEmailsInput::default()
    };
    let error = service(&single)
        .collect_emails_for_index(input)
        .await
        .unwrap_err();
    assert!(
        error
            .response_text
            .as_deref()
            .is_some_and(|t| t.contains("does not exist")),
        "{error:?}"
    );

    // Bridge goes away after the first folder: the rest are not reported as merely unreadable.
    let dead = Arc::new(lettered(&["A", "B"]).await);
    let service = service(&dead);
    let closer = dead.clone();
    let input = SyncEmailsInput {
        on_folder_collected: Some(Box::new(move |_batch: FolderBatch| {
            closer.close();
            Box::pin(async { Ok(()) })
        })),
        ..all_folders(HashMap::new())
    };
    assert!(service.collect_emails_for_index(input).await.is_err());
}

// ---- multi-account-sync-config ---------------------------------------------------------------------------------

#[tokio::test]
async fn a_missing_folder_in_an_explicit_list_is_skipped_and_reported() {
    let bridge = lettered(&["INBOX", "Sent"]).await;
    let input = SyncEmailsInput {
        folder: Some("INBOX,Sent,Gesendet".into()),
        ..SyncEmailsInput::default()
    };
    let snapshot = service(&bridge)
        .collect_emails_for_index(input)
        .await
        .unwrap();
    assert_eq!(snapshot.skipped_folders, ["Gesendet"]);
    assert_eq!(snapshot.folder_stats.len(), 2);
    assert!(snapshot.complete);
}

#[tokio::test]
async fn a_list_where_no_folder_exists_is_an_error() {
    let bridge = lettered(&["INBOX"]).await;
    let input = SyncEmailsInput {
        folder: Some("A,B".into()),
        ..SyncEmailsInput::default()
    };
    let error = service(&bridge)
        .collect_emails_for_index(input)
        .await
        .unwrap_err();
    assert!(
        error.message.contains("None of the folders exist"),
        "{}",
        error.message
    );
}

// ---- flag-sweep ------------------------------------------------------------------------------------------------

#[tokio::test]
async fn the_imap_sweep_collects_present_unseen_and_flagged_uids_at_most_every_few_minutes() {
    let bridge = bridge_with(vec![
        (
            "INBOX".into(),
            FakeFolder::new(
                7,
                vec![
                    with(
                        1,
                        MessageOptions {
                            flags: seen(),
                            ..Default::default()
                        },
                    ),
                    with(
                        2,
                        MessageOptions {
                            flags: vec!["\\Flagged".into()],
                            ..Default::default()
                        },
                    ),
                ],
            ),
        ),
        ("Other".into(), FakeFolder::new(8, Vec::new())),
    ])
    .await;
    let service = service(&bridge);
    let sync = |folder: &str| SyncEmailsInput {
        folder: Some(folder.into()),
        ..SyncEmailsInput::default()
    };
    let first = service
        .collect_emails_for_index(sync("INBOX"))
        .await
        .unwrap();
    let sweep = first.folder_stats[0].flag_sweep.clone().unwrap();
    assert_eq!(
        (sweep.present, sweep.unseen, sweep.flagged),
        (vec![1, 2], vec![2], vec![2])
    );
    let fetches = |b: &pmb_mail::testing::fake_bridge::FakeBridge| {
        b.commands()
            .iter()
            .filter(|c| c.contains("FETCH 1:* (UID FLAGS)"))
            .count()
    };
    let swept = fetches(&bridge);
    let second = service
        .collect_emails_for_index(sync("INBOX"))
        .await
        .unwrap();
    assert_eq!(second.folder_stats[0].flag_sweep, None, "throttled");
    assert_eq!(fetches(&bridge), swept);
    let empty = service
        .collect_emails_for_index(sync("Other"))
        .await
        .unwrap();
    assert_eq!(
        empty.folder_stats[0].flag_sweep, None,
        "an empty folder is not swept"
    );
}

// ---- local-dates: IMAP date ranges -----------------------------------------------------------------------------
// The reference pins the process to five zones and three server offsets; here the zone is this computer's own (no
// environment variable is set) and the fake Bridge compares whole UTC days.

const HOUR: i64 = 3_600_000;

fn utc(y: i32, m: u32, d: u32, h: u32) -> i64 {
    Utc.with_ymd_and_hms(y, m, d, h, 0, 0)
        .unwrap()
        .timestamp_millis()
}

fn local(y: i32, m: u32, d: u32, h: u32) -> i64 {
    Local
        .with_ymd_and_hms(y, m, d, h, 0, 0)
        .earliest()
        .unwrap()
        .timestamp_millis()
}

/// Every hour of ten days from 1 March, and the seconds next to the bounds the cases use.
fn store() -> Vec<(u32, i64)> {
    let mut at: Vec<i64> = (0..240).map(|i| utc(2026, 3, 1, 0) + i * HOUR).collect();
    for bound in [utc(2026, 3, 5, 12), utc(2026, 3, 6, 6)] {
        at.extend([bound - 1000, bound + 1000]);
    }
    at.into_iter()
        .enumerate()
        .map(|(i, at)| (i as u32 + 1, at))
        .collect()
}

fn between(from: i64, until: i64) -> Vec<u32> {
    store()
        .into_iter()
        .filter(|(_, at)| *at >= from && *at < until)
        .map(|(uid, _)| uid)
        .collect()
}

async fn dated_bridge() -> pmb_mail::testing::fake_bridge::FakeBridge {
    let messages = store()
        .into_iter()
        .map(|(uid, at)| {
            let date: DateTime<Utc> = DateTime::from_timestamp_millis(at).unwrap();
            with(
                uid,
                MessageOptions {
                    date: Some(date),
                    ..Default::default()
                },
            )
        })
        .collect();
    bridge_with(vec![("INBOX".into(), FakeFolder::new(1, messages))]).await
}

#[tokio::test]
async fn a_bulk_action_matches_exactly_the_requested_range_whatever_day_the_server_thinks_it_is() {
    let bridge = dated_bridge().await;
    let service = service(&bridge);
    let cases = [
        (
            json!({ "before": "2026-03-05" }),
            between(0, local(2026, 3, 6, 0)),
        ),
        (
            json!({ "since": "2026-03-05" }),
            between(local(2026, 3, 5, 0), i64::MAX),
        ),
        (
            json!({ "since": "2026-03-05", "before": "2026-03-05" }),
            between(local(2026, 3, 5, 0), local(2026, 3, 6, 0)),
        ),
        (
            json!({ "before": "2026-03-05T12:00:00Z" }),
            between(0, utc(2026, 3, 5, 12) + 1),
        ),
        (
            json!({ "before": "2026-03-05T23:00:00-07:00" }),
            between(0, utc(2026, 3, 6, 6) + 1),
        ),
        (
            json!({ "since": "2026-03-05T00:00:00+14:00" }),
            between(utc(2026, 3, 4, 10), i64::MAX),
        ),
        (
            json!({ "since": "2026-03-05T06:00:00", "before": "2026-03-05T18:00:00" }),
            between(local(2026, 3, 5, 6), local(2026, 3, 5, 18) + 1),
        ),
    ];
    for (matcher, expected) in cases {
        let mut uids = service
            .resolve_uids_for_bulk_op("INBOX", None, Some(&matcher), None)
            .await
            .unwrap();
        uids.sort_unstable();
        assert_eq!(uids, expected, "{matcher}");
    }
}

#[tokio::test]
async fn imapflow_sends_the_days_asked_for_without_adding_one_and_search_and_count_agree_with_bulk()
{
    let bridge = dated_bridge().await;
    let service = service(&bridge);
    let mut ranged = service
        .resolve_uids_for_bulk_op(
            "INBOX",
            None,
            Some(&json!({ "since": "2026-03-05T00:00:00Z", "before": "2026-03-05T12:00:00Z" })),
            None,
        )
        .await
        .unwrap();
    ranged.sort_unstable();
    assert_eq!(ranged, between(utc(2026, 3, 5, 0), utc(2026, 3, 5, 12) + 1));
    let expected = between(0, utc(2026, 3, 5, 12) + 1);
    let input = SearchEmailsInput {
        folder: Some("INBOX".into()),
        date_to: Some("2026-03-05T12:00:00Z".into()),
        ..SearchEmailsInput::default()
    };
    assert_eq!(
        service.count_messages(&input).await.unwrap().count,
        expected.len() as u64
    );
    let found = service
        .search_emails(&SearchEmailsInput {
            limit: Some(250),
            ..input
        })
        .await
        .unwrap();
    let mut uids: Vec<u32> = found.emails.iter().map(|e| e.uid).collect();
    uids.sort_unstable();
    assert_eq!(uids, expected);
}

// ---- PROTONMAIL_AUTO_SYNC_FOLDER=*: every real folder, resolved at each sync ----------------------------------------

#[tokio::test]
async fn star_syncs_every_real_folder_not_the_views_and_picks_up_a_folder_created_since() {
    let bridge = bridge_with(vec![
        (
            "INBOX".into(),
            FakeFolder::new(1, vec![message(1)]).special("\\Inbox"),
        ),
        (
            "Sent".into(),
            FakeFolder::new(2, Vec::new()).special("\\Sent"),
        ),
        ("All Mail".into(), FakeFolder::new(3, vec![message(1)])),
        ("Labels/x".into(), FakeFolder::new(4, Vec::new())),
        (
            "Folders/Travel".into(),
            FakeFolder::new(5, vec![message(2)]),
        ),
    ])
    .await;
    let service = service_with(
        &bridge,
        ProtonRuntimeConfig {
            auto_sync_folder: Some("*".into()),
            ..runtime()
        },
        &fresh_data_dir(),
    );
    let star = || SyncEmailsInput {
        folder: Some("*".into()),
        ..SyncEmailsInput::default()
    };
    let mut synced = folders_of(
        &service
            .collect_emails_for_index(star())
            .await
            .unwrap()
            .folder_stats,
    );
    synced.sort();
    assert_eq!(synced, ["Folders/Travel", "INBOX", "Sent"]);
    let mut listed = service.get_sync_folder_list().await;
    listed.sort();
    assert_eq!(listed, synced);

    service.create_folder("Folders/New").await.unwrap();
    let synced = folders_of(
        &service
            .collect_emails_for_index(star())
            .await
            .unwrap()
            .folder_stats,
    );
    assert!(synced.contains(&"Folders/New".to_owned()), "{synced:?}");
    assert!(
        service
            .get_sync_folder_list()
            .await
            .contains(&"Folders/New".to_owned())
    );
}

/// A view (All Mail, Starred, Labels/*) holds messages a real folder indexes: its sync reads which message each UID
/// is (the envelope), never a body (ADR-038).
#[tokio::test]
async fn a_view_is_synced_without_its_bodies() {
    let mut folders = mailbox();
    folders.push((
        "All Mail".into(),
        FakeFolder::new(30, vec![message(1), message(2)]).special("\\All"),
    ));
    folders.push(("Labels/Work".into(), FakeFolder::new(31, vec![message(1)])));
    let bridge = bridge_with(folders).await;
    let service = service(&bridge);
    for folder in ["All Mail", "Labels/Work"] {
        let collected = service
            .collect_emails_for_index(SyncEmailsInput {
                folder: Some(folder.into()),
                full: true,
                ..SyncEmailsInput::default()
            })
            .await
            .unwrap();
        assert!(
            collected
                .emails
                .iter()
                .all(|e| e.folder == folder && e.message_id.is_some()),
            "{folder}: {:?}",
            collected.emails
        );
    }
    let fetches: Vec<String> = bridge
        .commands()
        .into_iter()
        .filter(|c| c.contains("FETCH"))
        .collect();
    assert!(fetches.iter().all(|c| !c.contains("BODY")), "{fetches:?}");
    assert!(
        fetches.iter().any(|c| c.contains("ENVELOPE")),
        "{fetches:?}"
    );
}
