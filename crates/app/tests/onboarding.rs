//! The first full index setup starts (ADR-017), against a fake Bridge with several folders that each need several
//! windows: progress only moves forward and reaches 100%, an interrupted run resumes without fetching finished
//! folders again, and the plain (non-terminal) progress output.
#![allow(clippy::unwrap_used)]

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pmb_core::config::build_config;
use pmb_core::types::ProtonMailConfig;
use pmb_index::LocalIndexService;
use pmb_mail::SimpleImapService;
use pmb_mail::testing::fake_bridge::{
    FakeBridge, FakeBridgeOptions, FakeFolder, MessageOptions, create_message,
};
use pmb_mail::testing::make_certificate;
use pmb_services::background_sync::{
    FirstIndexOptions, FirstIndexProgress, first_index_estimate, run_first_index,
};
use proton_mail_mcp::onboarding::{self, ProgressPrinter};
use proton_mail_mcp::setup::{WizardAnswers, build_wizard_env};
use tempfile::TempDir;

const WINDOW: u32 = 10;

fn folder(uid_validity: u32, count: u32, prefix: &str) -> FakeFolder {
    FakeFolder::new(
        uid_validity,
        (1..=count)
            .map(|uid| {
                create_message(
                    uid,
                    MessageOptions {
                        subject: Some(format!("{prefix} {uid}")),
                        from: Some(format!("{prefix}{uid}@example.com").to_lowercase()),
                        ..MessageOptions::default()
                    },
                )
            })
            .collect(),
    )
}

/// 7 folders; the big ones need 3–5 windows of 10.
async fn bridge() -> FakeBridge {
    FakeBridge::start(FakeBridgeOptions {
        accounts: vec![("owner@example.com".into(), "bridge-secret".into())],
        folders: vec![
            ("INBOX".into(), folder(1, 45, "Inbox")),
            ("Sent".into(), folder(2, 23, "Sent").special("\\Sent")),
            (
                "Archive".into(),
                folder(3, 31, "Archive").special("\\Archive"),
            ),
            (
                "Trash".into(),
                FakeFolder::new(4, Vec::new()).special("\\Trash"),
            ),
            ("Folders/Projects".into(), folder(5, 12, "Projects")),
            ("Folders/Receipts".into(), folder(6, 8, "Receipts")),
            ("Labels/Travel".into(), folder(7, 17, "Travel")),
        ],
        certificate: Some(make_certificate()),
        ..FakeBridgeOptions::default()
    })
    .await
}

const SERVER_TOTAL: u64 = 45 + 23 + 31 + 12 + 8 + 17;
/// The messages of the real folders: Labels/Travel's 17 are INBOX's first 17 (the fake's Message-IDs follow the UID),
/// kept as which message each label UID is, not as rows (ADR-038).
const STORED_TOTAL: u64 = SERVER_TOTAL - 17;

fn config(port: u16, dir: &TempDir) -> ProtonMailConfig {
    let env: HashMap<String, String> = build_wizard_env(
        &WizardAnswers {
            username: "owner@example.com".into(),
            password: "bridge-secret".into(),
            imap_port: Some(port),
            smtp_port: Some(9),
            data_dir: Some(dir.path().display().to_string()),
            ..WizardAnswers::default()
        },
        None,
    )
    .into_iter()
    .collect();
    build_config(&env).unwrap()
}

fn services(config: &ProtonMailConfig) -> (Arc<SimpleImapService>, Arc<LocalIndexService>) {
    (
        Arc::new(SimpleImapService::new(config.clone())),
        Arc::new(LocalIndexService::new(config.clone())),
    )
}

fn options() -> FirstIndexOptions {
    FirstIndexOptions {
        window: WINDOW,
        deadline: None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn progress_only_moves_forward_and_reaches_every_message() {
    let bridge = bridge().await;
    let dir = tempfile::tempdir().unwrap();
    let (imap, index) = services(&config(bridge.port, &dir));

    let seen: Arc<Mutex<Vec<FirstIndexProgress>>> = Arc::default();
    let log = Arc::clone(&seen);
    let last = run_first_index(&imap, &index, options(), move |p| {
        log.lock().unwrap().push(p.clone());
    })
    .await
    .unwrap();

    let seen = seen.lock().unwrap().clone();
    assert!(seen.len() > 10, "several windows: {}", seen.len());
    assert_eq!(seen[0].indexed(), 0);
    for pair in seen.windows(2) {
        let (before, after) = (&pair[0], &pair[1]);
        assert!(after.indexed() >= before.indexed());
        assert!(after.percent() >= before.percent());
        for (b, a) in before.folders.iter().zip(&after.folders) {
            assert_eq!(a.folder, b.folder);
            assert!(a.indexed >= b.indexed, "{} went back", a.folder);
            assert!(a.complete || !b.complete, "{} un-completed", a.folder);
        }
    }
    assert!(last.complete());
    assert_eq!(last.percent(), 100.0);
    assert_eq!(last.total(), SERVER_TOTAL);
    assert_eq!(last.indexed(), SERVER_TOTAL);
    assert_eq!(last.folders.len(), 7);
    assert_eq!(last.folders[0].folder, "INBOX", "INBOX goes first");
    // 45 messages in windows of 10: 5 windows for INBOX alone.
    assert!(last.windows >= 5 + 3 + 4 + 2 + 1 + 2);

    // Everything is in the index, and the cheap estimate the tools use agrees it is done.
    let status = index.get_status().unwrap();
    assert_eq!(status.stored_message_count, STORED_TOTAL);
    assert!(status.history.iter().all(|h| h.history_complete));
    let folders = imap.get_folders(true).await.unwrap();
    let checkpoints = index.get_sync_checkpoint_map().unwrap();
    assert_eq!(first_index_estimate(&folders, &checkpoints), None);
}

/// The folders opened, and the UID ranges whose messages were fetched in each.
fn fetches_by_folder(commands: &[String]) -> HashMap<String, Vec<String>> {
    let mut current = String::new();
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    for command in commands {
        let upper = command.to_uppercase();
        if upper.starts_with("SELECT ") || upper.starts_with("EXAMINE ") {
            current = command
                .split_once(' ')
                .unwrap()
                .1
                .trim_matches('"')
                .to_owned();
            out.entry(current.clone()).or_default();
        } else if upper.starts_with("UID FETCH ") && upper.contains("BODY") {
            // Content fetches only: the flag sweep (`UID FETCH 1:* (UID FLAGS)`) re-reads flags, not messages.
            let range = command.split_whitespace().nth(2).unwrap().to_owned();
            out.entry(current.clone()).or_default().push(range);
        }
    }
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_interrupted_index_resumes_without_fetching_finished_folders_again() {
    let bridge = bridge().await;
    let dir = tempfile::tempdir().unwrap();
    let config = config(bridge.port, &dir);

    // First run: stopped (as by Ctrl-C) after a few windows.
    let (imap, index) = services(&config);
    let (stop, mut stopped) = tokio::sync::watch::channel(false);
    let first = tokio::spawn(async move {
        run_first_index(&imap, &index, options(), move |p| {
            if p.windows >= 9 {
                let _ = stop.send(true);
            }
        })
        .await
    });
    stopped.wait_for(|s| *s).await.unwrap();
    first.abort();
    let _ = first.await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    // What the first run left: finished folders, and where INBOX's history walk stopped.
    let (imap, index) = services(&config);
    let checkpoints = index.get_sync_checkpoint_map().unwrap();
    let finished: HashSet<String> = checkpoints
        .values()
        .filter(|c| {
            c.backfilled_to_uid.is_some_and(|u| u <= 1)
                || c.strategy == Some(pmb_core::types::SyncStrategy::Empty)
        })
        .map(|c| c.folder.clone())
        .collect();
    assert!(
        !finished.is_empty(),
        "some folders finished in the first run"
    );
    let inbox_floor = checkpoints["INBOX"].backfilled_to_uid.unwrap();
    assert!(inbox_floor > 1, "INBOX is still incomplete");
    let partial: u64 = index
        .get_status()
        .unwrap()
        .history
        .iter()
        .map(|h| h.indexed_messages)
        .sum();
    assert!(partial > 0 && partial < SERVER_TOTAL);
    let folders = imap.get_folders(true).await.unwrap();
    let estimate = first_index_estimate(&folders, &checkpoints).unwrap();
    assert!(estimate > 0.0 && estimate < 100.0, "{estimate}");

    // The restart: it starts where the first stopped.
    let before = bridge.commands().len();
    let mut first_event = None;
    let last = run_first_index(&imap, &index, options(), |p| {
        first_event.get_or_insert_with(|| p.clone());
    })
    .await
    .unwrap();
    assert!(last.complete());
    assert_eq!(last.indexed(), SERVER_TOTAL);
    let first_event = first_event.unwrap();
    assert_eq!(
        first_event.indexed(),
        partial,
        "the restart counts what is already indexed"
    );
    for done in &finished {
        assert!(
            first_event
                .folders
                .iter()
                .any(|f| &f.folder == done && f.complete),
            "{done} starts complete"
        );
    }

    let commands = bridge.commands()[before..].to_vec();
    let fetched = fetches_by_folder(&commands);
    for done in &finished {
        assert!(
            !fetched.contains_key(done),
            "{done} was opened again: {commands:#?}"
        );
    }
    // INBOX goes on below where it stopped; nothing it already had is fetched again.
    for range in &fetched["INBOX"] {
        let end: u32 = range.rsplit(':').next().unwrap().parse().unwrap();
        assert!(
            end < inbox_floor,
            "INBOX refetched {range} (floor {inbox_floor})"
        );
    }
    assert_eq!(
        index.get_status().unwrap().stored_message_count,
        STORED_TOTAL
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_terminal_progress_is_plain_lines_then_a_summary() {
    let bridge = bridge().await;
    let dir = tempfile::tempdir().unwrap();
    let (imap, index) = services(&config(bridge.port, &dir));

    let run = onboarding::spawn_first_index(imap, Arc::clone(&index), options());
    let mut printer = ProgressPrinter::new(Vec::new(), false, Duration::ZERO);
    let outcome = onboarding::follow(run, &mut printer).await.unwrap();
    let elapsed = printer.elapsed();
    let text = String::from_utf8(printer.into_inner()).unwrap();

    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert!(!text.contains('\r') && !text.contains('\x1b'), "{text}");
    assert!(text.lines().all(|l| l.starts_with("[index] ")), "{text}");
    assert!(text.contains("[index] Indexing 0.0% | 0/136 messages | 0/7 folders | ETA measuring"));
    assert!(
        text.contains("[index] Sent complete: 23 messages"),
        "{text}"
    );
    assert!(text.contains("[index] Labels/Travel complete: 17 messages"));
    // Every message gets its metadata in the same run.
    let (enriched, total) = outcome.state.metadata.unwrap();
    assert_eq!((enriched, total), (STORED_TOTAL, STORED_TOTAL));
    assert!(
        text.contains("[index] Index complete | metadata 119/119 messages"),
        "{text}"
    );

    let summary = onboarding::summary(&outcome, elapsed);
    assert!(summary.contains("- Folders: 7 (7 complete)"), "{summary}");
    assert!(summary.contains("- Messages indexed: 136 of 136 (100.0%)"));
    assert!(summary.contains("- Metadata: 119/119 messages enriched"));
    assert!(summary.contains("- Your whole mailbox is indexed."));
    assert!(!summary.contains("Failed"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_holding_the_sync_lease_finishes_the_first_index_on_its_own() {
    use pmb_services::background_sync::{BackgroundSyncService, first_index_after_sync_task};
    use pmb_services::sync_leader::SyncLeader;

    let bridge = bridge().await;
    let dir = tempfile::tempdir().unwrap();
    let config = config(bridge.port, &dir);
    let (imap, index) = services(&config);
    let server = BackgroundSyncService::new(&config, Arc::clone(&imap), Arc::clone(&index));
    server.set_after_sync(first_index_after_sync_task(
        Arc::clone(&imap),
        Arc::clone(&index),
    ));
    // The folder list once: polling Bridge would be an interactive call every 100 ms, which holds background work
    // off (ADR-029).
    let folders = imap.get_folders(true).await.unwrap();
    let done = || async {
        first_index_estimate(&folders, &index.get_sync_checkpoint_map().unwrap()).is_none()
    };

    // Another process (setup, a second server) holds the lease: this one does not index.
    let other = SyncLeader::new(&config.data_dir);
    assert!(other.try_acquire());
    server.run_now("startup").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!done().await);
    assert_eq!(index.get_status().unwrap().stored_message_count, 0);

    // Once it is free, the next scheduled sync takes the lease and the first index runs to the end.
    other.release();
    server.run_now("startup").await;
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !done().await {
        assert!(
            std::time::Instant::now() < deadline,
            "the server never finished the first index"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        index.get_status().unwrap().stored_message_count,
        STORED_TOTAL
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_watch_view_follows_another_process_indexing_until_complete() {
    let bridge = bridge().await;
    let dir = tempfile::tempdir().unwrap();
    let config = config(bridge.port, &dir);
    // The indexer and the watcher have their own connections and index handles, as two processes would.
    let (imap, index) = services(&config);
    let indexer = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        run_first_index(&imap, &index, options(), |_| {}).await
    });
    let (imap, index) = services(&config);
    let mut printer = ProgressPrinter::new(Vec::new(), false, Duration::ZERO);
    let last = onboarding::watch(&imap, &index, &mut printer, Duration::from_millis(20))
        .await
        .unwrap();
    indexer.await.unwrap().unwrap();
    assert!(last.complete());
    assert_eq!(last.indexed(), SERVER_TOTAL);
    let text = String::from_utf8(printer.into_inner()).unwrap();
    let lines: Vec<&str> = text.lines().filter(|l| l.contains("Indexing")).collect();
    assert!(lines.len() >= 2, "{text}");
    assert!(
        lines[0].contains("[index] Indexing 0.0% | 0/136 messages"),
        "{text}"
    );
    assert!(
        lines
            .last()
            .unwrap()
            .contains("Indexing 100.0% | 136/136 messages | 7/7 folders"),
        "{text}"
    );
}

fn cli(port: u16, dir: &TempDir, args: &[&str]) -> std::process::Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_proton-mail-mcp"))
        .env_clear()
        .args(args)
        .stdin(std::process::Stdio::null())
        .envs([
            ("PATH", "/usr/bin:/bin".to_owned()),
            ("HOME", dir.path().display().to_string()),
            ("PROTONMAIL_USERNAME", "owner@example.com".into()),
            ("PROTONMAIL_PASSWORD", "bridge-secret".into()),
            ("PROTONMAIL_IMAP_PORT", port.to_string()),
            ("PROTONMAIL_SMTP_PORT", "9".into()),
            (
                "PROTONMAIL_DATA_DIR",
                dir.path().join("data").display().to_string(),
            ),
            ("PROTONMAIL_IDLE_WATCH", "false".into()),
            ("PROTONMAIL_AUTO_SYNC", "false".into()),
        ])
        .output()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sync_full_until_complete_finishes_the_first_index_and_index_status_watch_shows_it() {
    let bridge = bridge().await;
    let dir = Arc::new(tempfile::tempdir().unwrap());
    let port = bridge.port;
    let run = |args: &'static [&'static str]| {
        let dir = Arc::clone(&dir);
        tokio::task::spawn_blocking(move || cli(port, &dir, args))
    };

    // Without --until-complete, `sync --full` keeps its one window per folder.
    let one = run(&["sync", "--full", "--limit", "10"]).await.unwrap();
    assert!(
        one.status.success(),
        "{}",
        String::from_utf8_lossy(&one.stderr)
    );
    let result: serde_json::Value = serde_json::from_slice(&one.stdout).unwrap();
    assert_eq!(result["full"], true);
    // 10 from each of the five folders over 10 messages, all 8 of Receipts, none of empty Trash.
    assert_eq!(result["cachedMessages"], 5 * 10 + 8, "{result}");
    assert!(result.get("complete").is_none());
    assert!(one.stderr.is_empty(), "no progress output");

    let sync = run(&["sync", "--full", "--until-complete"]).await.unwrap();
    let stderr = String::from_utf8_lossy(&sync.stderr).into_owned();
    assert!(sync.status.success(), "{stderr}");
    let result: serde_json::Value = serde_json::from_slice(&sync.stdout).unwrap();
    assert_eq!(result["complete"], true, "{result}");
    assert_eq!(result["indexed"], SERVER_TOTAL);
    assert_eq!(result["total"], SERVER_TOTAL);
    // Not a terminal: plain progress lines on stderr, never on stdout.
    assert!(
        stderr.contains("[index] Indexing 42.6% | 58/136 messages"),
        "{stderr}"
    );
    assert!(
        stderr.contains("[index] INBOX complete: 45 messages"),
        "{stderr}"
    );
    assert!(!stderr.contains('\r'));

    let watch = run(&["index-status", "--watch"]).await.unwrap();
    let stdout = String::from_utf8_lossy(&watch.stdout).into_owned();
    assert!(
        watch.status.success(),
        "{}",
        String::from_utf8_lossy(&watch.stderr)
    );
    assert_eq!(
        stdout.trim(),
        "[index] Indexing 100.0% | 136/136 messages | 7/7 folders"
    );
}

// ---- the high-water mark after the first index ----------------------------------------------------------------------

fn sparse(uids: impl Iterator<Item = u32>) -> Vec<pmb_mail::testing::fake_bridge::FakeMessage> {
    uids.map(|uid| {
        create_message(
            uid,
            MessageOptions {
                subject: Some(format!("Promo {uid}")),
                ..MessageOptions::default()
            },
        )
    })
    .collect()
}

async fn promo_bridge(messages: Vec<pmb_mail::testing::fake_bridge::FakeMessage>) -> FakeBridge {
    FakeBridge::start(FakeBridgeOptions {
        accounts: vec![("owner@example.com".into(), "bridge-secret".into())],
        folders: vec![
            ("INBOX".into(), folder(1, 5, "Inbox")),
            ("Folders/Promo".into(), FakeFolder::new(9, messages)),
        ],
        certificate: Some(make_certificate()),
        ..FakeBridgeOptions::default()
    })
    .await
}

fn promo_checkpoint(index: &LocalIndexService) -> pmb_core::types::MailboxSyncCheckpoint {
    index
        .get_sync_checkpoint_map()
        .unwrap()
        .get("Folders/Promo")
        .cloned()
        .unwrap()
}

fn promo_rows(index: &LocalIndexService) -> usize {
    index
        .search(&pmb_core::types::SearchEmailsInput {
            folder: Some("Folders/Promo".into()),
            limit: Some(1000),
            ..pmb_core::types::SearchEmailsInput::default()
        })
        .unwrap()
        .total
}

/// 1,000 messages with Bridge-like sparse UIDs, windows of 100, then the background sync as production runs it
/// (every real folder, full): the mark ends at the top and no catch-up is left.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn after_the_first_index_of_a_big_sparse_folder_the_mark_is_at_the_top() {
    let bridge = promo_bridge(sparse((1..=1000).map(|i| i * 3 + (i % 7)))).await;
    let dir = tempfile::tempdir().unwrap();
    let (imap, index) = services(&config(bridge.port, &dir));
    let options = FirstIndexOptions {
        window: 100,
        deadline: None,
    };
    assert!(
        run_first_index(&imap, &index, options, |_| {})
            .await
            .unwrap()
            .complete()
    );
    let checkpoints = index
        .get_sync_checkpoint_map()
        .unwrap()
        .into_iter()
        .collect();
    let snapshot = imap
        .collect_emails_for_index(pmb_mail::simple_imap::SyncEmailsInput {
            folder: Some("*".into()),
            full: true,
            limit_per_folder: Some(100),
            checkpoints: Some(checkpoints),
            ..Default::default()
        })
        .await
        .unwrap();
    index
        .record_snapshot(&pmb_index::SnapshotInput {
            folders: snapshot.folders,
            folder_list_complete: true,
            emails: snapshot.emails,
            synced_at: snapshot.synced_at,
            folder_stats: snapshot.folder_stats,
        })
        .unwrap();
    let checkpoint = promo_checkpoint(&index);
    assert_eq!(
        checkpoint.highest_uid,
        Some(checkpoint.uid_next.unwrap() - 1),
        "{checkpoint:?}"
    );
    assert_eq!(checkpoint.incremental_resume_uid, None, "{checkpoint:?}");
    assert_eq!(promo_rows(&index), 1000);
}

/// Bridge still importing: the folder held 48 messages when its first index finished, then 1,000 more arrived. The
/// first index is not complete until they are in the index too, and it walks them without waiting for later syncs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mail_that_arrives_after_a_folder_was_first_indexed_is_indexed_before_the_first_index_counts_as_done()
 {
    let bridge = promo_bridge(sparse(1..=48)).await;
    let dir = tempfile::tempdir().unwrap();
    let (imap, index) = services(&config(bridge.port, &dir));
    let options = || FirstIndexOptions {
        window: 100,
        deadline: None,
    };
    assert!(
        run_first_index(&imap, &index, options(), |_| {})
            .await
            .unwrap()
            .complete()
    );
    assert_eq!(promo_checkpoint(&index).highest_uid, Some(48));
    for message in sparse(49..=1048) {
        bridge.add_message("Folders/Promo", message);
    }
    // One background sync, as production ran it: a 100-UID catch-up window, its cursor left pending.
    let checkpoints = index
        .get_sync_checkpoint_map()
        .unwrap()
        .into_iter()
        .collect();
    let snapshot = imap
        .collect_emails_for_index(pmb_mail::simple_imap::SyncEmailsInput {
            folder: Some("*".into()),
            full: true,
            limit_per_folder: Some(100),
            checkpoints: Some(checkpoints),
            ..Default::default()
        })
        .await
        .unwrap();
    index
        .record_snapshot(&pmb_index::SnapshotInput {
            folders: snapshot.folders,
            folder_list_complete: true,
            emails: snapshot.emails,
            synced_at: snapshot.synced_at,
            folder_stats: snapshot.folder_stats,
        })
        .unwrap();
    let pending = promo_checkpoint(&index);
    assert_eq!(
        (pending.highest_uid, pending.incremental_resume_uid),
        (Some(48), Some(148))
    );
    // Not reported done (nor every message counted as indexed) while the catch-up is pending.
    let stopped = FirstIndexOptions {
        window: 100,
        deadline: Some(std::time::Instant::now()),
    };
    let before = run_first_index(&imap, &index, stopped, |_| {})
        .await
        .unwrap();
    let promo = before
        .folders
        .iter()
        .find(|f| f.folder == "Folders/Promo")
        .unwrap();
    assert!(!promo.complete && !before.complete());
    assert!(promo.indexed < promo.total, "{promo:?}");

    let progress = run_first_index(&imap, &index, options(), |_| {})
        .await
        .unwrap();
    assert!(progress.complete());
    let checkpoint = promo_checkpoint(&index);
    assert_eq!(checkpoint.highest_uid, Some(1048), "{checkpoint:?}");
    assert_eq!(checkpoint.incremental_resume_uid, None, "{checkpoint:?}");
    assert_eq!(promo_rows(&index), 1048);
}

// ---- a reconcile pass keeps a folder covered (ADR-031) ---------------------------------------------------------------

/// One full sync of every folder, as the background sync runs it, recorded; `aged` makes the last history pass a day
/// and more old first.
async fn full_sync(imap: &SimpleImapService, index: &LocalIndexService, aged: bool) {
    let mut checkpoints: HashMap<String, pmb_core::types::MailboxSyncCheckpoint> = index
        .get_sync_checkpoint_map()
        .unwrap()
        .into_iter()
        .collect();
    if aged {
        for checkpoint in checkpoints.values_mut() {
            checkpoint.last_full_sync_at = Some("2020-01-01T00:00:00.000Z".into());
        }
    }
    let snapshot = imap
        .collect_emails_for_index(pmb_mail::simple_imap::SyncEmailsInput {
            folder: Some("*".into()),
            full: true,
            limit_per_folder: Some(100),
            checkpoints: Some(checkpoints),
            ..Default::default()
        })
        .await
        .unwrap();
    index
        .record_snapshot(&pmb_index::SnapshotInput {
            folders: snapshot.folders,
            folder_list_complete: true,
            emails: snapshot.emails,
            synced_at: snapshot.synced_at,
            folder_stats: snapshot.folder_stats,
        })
        .unwrap();
}

async fn covered_promo(
    messages: u32,
) -> (
    FakeBridge,
    TempDir,
    Arc<SimpleImapService>,
    Arc<LocalIndexService>,
) {
    let bridge = promo_bridge(sparse(1..=messages)).await;
    let dir = tempfile::tempdir().unwrap();
    let (imap, index) = services(&config(bridge.port, &dir));
    let options = FirstIndexOptions {
        window: 100,
        deadline: None,
    };
    assert!(
        run_first_index(&imap, &index, options, |_| {})
            .await
            .unwrap()
            .complete()
    );
    assert!(promo_checkpoint(&index).history_complete());
    (bridge, dir, imap, index)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_count_change_reconciles_without_reopening_the_folders_history() {
    let (bridge, _dir, imap, index) = covered_promo(1000).await;
    // Deleted by another client: the count changes, the top does not.
    bridge
        .state()
        .folder_mut("Folders/Promo")
        .unwrap()
        .messages
        .retain(|m| m.uid != 500);
    full_sync(&imap, &index, false).await;
    let checkpoint = promo_checkpoint(&index);
    assert!(checkpoint.history_complete(), "{checkpoint:?}");
    assert_eq!(checkpoint.backfilled_to_uid, Some(1));
    // The reconcile walks history on its own cursor, and finds the deletion when it reaches it.
    for _ in 0..10 {
        full_sync(&imap, &index, false).await;
        assert!(promo_checkpoint(&index).history_complete());
    }
    assert_eq!(promo_rows(&index), 999);
    assert_eq!(promo_checkpoint(&index).reconcile_resume_uid, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_day_old_history_pass_reconciles_without_reopening_the_folders_history() {
    let (bridge, _dir, imap, index) = covered_promo(1000).await;
    // Read elsewhere: only a reconcile (or a flag sweep) can notice.
    bridge.state().folder_mut("Folders/Promo").unwrap().messages[0].add_flag("\\Seen");
    full_sync(&imap, &index, true).await;
    let checkpoint = promo_checkpoint(&index);
    assert!(checkpoint.history_complete(), "{checkpoint:?}");
    assert_eq!(checkpoint.backfilled_to_uid, Some(1));
}
