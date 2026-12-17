//! Reference tests background-sync and sync-leader (the BackgroundSyncService part), then the halves of pmb-mail's
//! and pmb-index's tests that need IMAP and the index together (fake-bridge flag sweep, index-freshness-sync-shaping
//! deadline commits, index-body-chars), run through SimpleImapService, LocalIndexService and BackgroundSyncService.
#![allow(clippy::unwrap_used)]

mod workers_common;

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use indexmap::IndexMap;
use pmb_core::account_identity::ensure_account_identity_matches;
use pmb_core::types::{
    BackgroundSyncStatus, FailureKind, MailboxSyncCheckpoint, ProtonMailConfig, SearchEmailsInput,
};
use pmb_index::{IndexError, LocalIndexService, SnapshotInput};
use pmb_mail::simple_imap::{CollectResult, FolderBatch, IdleResult, SyncEmailsInput};
use pmb_mail::testing::fake_bridge::{
    FakeBridge, FakeBridgeOptions, FakeFolder, MessageOptions, create_message,
};
use pmb_mail::testing::{TestCertificate, make_certificate};
use pmb_mail::{MailError, SimpleImapService};
use pmb_services::background_sync::{BackgroundSyncService, SyncIndex, SyncMailbox};
use pmb_services::sync_leader::SyncLeader;
use workers_common::*;

type Collect = Box<dyn Fn(&SyncEmailsInput) -> pmb_mail::Result<CollectResult> + Send + Sync>;
type Idle = Box<dyn Fn(&str) -> pmb_mail::Result<IdleResult> + Send + Sync>;

struct StubMailbox {
    collect: Collect,
    idle: Idle,
    collect_calls: Mutex<Vec<Option<String>>>,
    idle_calls: Mutex<Vec<String>>,
}

impl StubMailbox {
    fn new(collect: Collect, idle: Idle) -> Arc<Self> {
        Arc::new(Self {
            collect,
            idle,
            collect_calls: Mutex::default(),
            idle_calls: Mutex::default(),
        })
    }
}

impl SyncMailbox for StubMailbox {
    async fn collect_emails_for_index(
        &self,
        input: SyncEmailsInput,
    ) -> pmb_mail::Result<CollectResult> {
        self.collect_calls
            .lock()
            .unwrap()
            .push(input.folder.clone());
        (self.collect)(&input)
    }

    async fn wait_for_mailbox_changes(
        &self,
        folder: &str,
        _timeout_ms: i64,
    ) -> pmb_mail::Result<IdleResult> {
        self.idle_calls.lock().unwrap().push(folder.to_owned());
        (self.idle)(folder)
    }
}

#[derive(Default)]
struct StubIndex {
    snapshots: Mutex<Vec<SnapshotInput>>,
}

impl SyncIndex for StubIndex {
    fn get_sync_checkpoint_map(
        &self,
    ) -> Result<IndexMap<String, MailboxSyncCheckpoint>, IndexError> {
        Ok(IndexMap::new())
    }
    fn record_snapshot(&self, input: &SnapshotInput) -> Result<(), IndexError> {
        self.snapshots.lock().unwrap().push(input.clone());
        Ok(())
    }
}

fn synced(at: &str) -> CollectResult {
    CollectResult {
        synced_at: at.into(),
        full: false,
        folders: vec![],
        folder_stats: vec![MailboxSyncCheckpoint {
            folder: "INBOX".into(),
            fetched: Some(0),
            total: Some(0),
            ..MailboxSyncCheckpoint::default()
        }],
        emails: vec![],
        complete: true,
        remaining_folders: vec![],
        failed_folders: vec![],
        skipped_folders: vec![],
    }
}

fn ok_collect() -> Collect {
    Box::new(|_| Ok(synced("2026-03-24T12:00:00.000Z")))
}

fn quiet_idle() -> Idle {
    Box::new(|folder| {
        Ok(IdleResult {
            folder: folder.into(),
            timeout_ms: 1000,
            checked_at: "2026-03-24T12:00:01.000Z".into(),
            changed: false,
            events: vec![],
        })
    })
}

fn sync_config(dir: &Path) -> ProtonMailConfig {
    let mut config = config(dir);
    config.auto_sync = true;
    config
}

async fn wait_until(mut done: impl FnMut() -> bool) {
    for _ in 0..250 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("condition never met");
}

// ---- background-sync.test.mjs -------------------------------------------------------------------------------------

#[tokio::test]
async fn background_sync_records_success_and_schedules_the_next_run() {
    let dir = tempfile::tempdir().unwrap();
    let mailbox = StubMailbox::new(ok_collect(), quiet_idle());
    let index = Arc::new(StubIndex::default());
    let service =
        BackgroundSyncService::new(&sync_config(dir.path()), mailbox.clone(), index.clone());
    service.start();
    let status = service.run_now("unit-test").await;
    assert_eq!(mailbox.collect_calls.lock().unwrap().len(), 1);
    let snapshots = index.snapshots.lock().unwrap().clone();
    assert_eq!(snapshots.len(), 1);
    assert!(snapshots[0].folder_list_complete);
    assert_eq!(
        status.last_success_at.as_deref(),
        Some("2026-03-24T12:00:00.000Z")
    );
    assert_eq!(status.folder.as_deref(), Some("INBOX"));
    assert_eq!(status.limit_per_folder, 25);
    assert!(!status.idle_enabled);
    assert!(status.next_run_at.is_some());
    assert!(!status.running);
    service.stop();
}

#[tokio::test]
async fn background_sync_passes_the_full_folder_list_to_indexing_but_only_the_first_folder_to_idle()
{
    let dir = tempfile::tempdir().unwrap();
    let mailbox = StubMailbox::new(ok_collect(), quiet_idle());
    let mut config = sync_config(dir.path());
    config.runtime.auto_sync_folder = Some("INBOX,Sent".into());
    config.runtime.idle_watch_enabled = true;
    let service =
        BackgroundSyncService::new(&config, mailbox.clone(), Arc::new(StubIndex::default()));
    service.start();
    service.run_now("unit-test").await;
    assert_eq!(
        *mailbox.collect_calls.lock().unwrap(),
        [Some("INBOX,Sent".to_owned())]
    );
    wait_until(|| !mailbox.idle_calls.lock().unwrap().is_empty()).await;
    assert!(
        mailbox
            .idle_calls
            .lock()
            .unwrap()
            .iter()
            .all(|f| f == "INBOX")
    );
    assert!(service.get_status().idle_watching);
    service.stop();
}

#[tokio::test]
async fn every_real_folder_is_passed_to_indexing_as_star_and_idle_watches_inbox() {
    let dir = tempfile::tempdir().unwrap();
    let mailbox = StubMailbox::new(ok_collect(), quiet_idle());
    let mut config = sync_config(dir.path());
    config.runtime.auto_sync_folder = Some("*".into());
    config.runtime.idle_watch_enabled = true;
    let service =
        BackgroundSyncService::new(&config, mailbox.clone(), Arc::new(StubIndex::default()));
    service.start();
    service.run_now("unit-test").await;
    // Resolved by the mailbox at each sync, so a folder created since is picked up.
    assert_eq!(
        *mailbox.collect_calls.lock().unwrap(),
        [Some("*".to_owned())]
    );
    wait_until(|| !mailbox.idle_calls.lock().unwrap().is_empty()).await;
    assert!(
        mailbox
            .idle_calls
            .lock()
            .unwrap()
            .iter()
            .all(|f| f == "INBOX")
    );
    service.stop();
}

#[tokio::test]
async fn a_later_successful_sync_clears_the_error_fields_left_by_an_earlier_failed_attempt() {
    let dir = tempfile::tempdir().unwrap();
    let fail = Arc::new(Mutex::new(true));
    let flag = Arc::clone(&fail);
    let mailbox = StubMailbox::new(
        Box::new(move |_| {
            if *flag.lock().unwrap() {
                Err(MailError::failed("Temporary network hiccup"))
            } else {
                Ok(synced("2026-03-24T12:00:00.000Z"))
            }
        }),
        quiet_idle(),
    );
    let service = BackgroundSyncService::new(
        &sync_config(dir.path()),
        mailbox,
        Arc::new(StubIndex::default()),
    );
    service.start();
    let failed = service.run_now("unit-test-fail").await;
    assert_eq!(failed.last_failure_kind, Some(FailureKind::Transient));
    assert_eq!(
        failed.last_error.as_deref(),
        Some("Temporary network hiccup")
    );
    *fail.lock().unwrap() = false;
    let ok = service.run_now("unit-test-success").await;
    assert_eq!(
        ok.last_success_at.as_deref(),
        Some("2026-03-24T12:00:00.000Z")
    );
    assert_eq!(
        (ok.last_error, ok.last_failure_kind, ok.last_failure_message),
        (None, None, None)
    );
    service.stop();
}

#[tokio::test]
async fn a_later_successful_sync_clears_a_stale_last_idle_error() {
    let dir = tempfile::tempdir().unwrap();
    let mailbox = StubMailbox::new(
        ok_collect(),
        Box::new(|_| Err(MailError::failed("IDLE connection reset"))),
    );
    let mut config = sync_config(dir.path());
    config.runtime.idle_watch_enabled = true;
    let service = BackgroundSyncService::new(&config, mailbox, Arc::new(StubIndex::default()));
    service.start();
    service.run_now("unit-test-start").await;
    wait_until(|| service.get_status().last_idle_error.is_some()).await;
    assert_eq!(
        service.get_status().last_idle_error.as_deref(),
        Some("IDLE connection reset")
    );
    let status = service.run_now("unit-test-success").await;
    assert_eq!(status.last_idle_error, None);
    service.stop();
}

#[tokio::test]
async fn background_sync_backs_off_cleanly_on_auth_failures() {
    let dir = tempfile::tempdir().unwrap();
    let auth = || MailError::failed("Incorrect login credentials.");
    let mailbox = StubMailbox::new(
        Box::new(move |_| Err(auth())),
        Box::new(move |_| Err(auth())),
    );
    let index = Arc::new(StubIndex::default());
    let service =
        BackgroundSyncService::new(&sync_config(dir.path()), mailbox.clone(), index.clone());
    service.start();
    let status = service.run_now("unit-test-auth").await;
    assert_eq!(mailbox.collect_calls.lock().unwrap().len(), 1);
    assert!(index.snapshots.lock().unwrap().is_empty());
    assert_eq!(status.last_failure_kind, Some(FailureKind::Auth));
    assert_eq!(
        status.last_error.as_deref(),
        Some("Incorrect login credentials.")
    );
    assert!(status.backoff_until.is_some() && status.next_run_at.is_some());
    assert!(!status.idle_watching);
    service.stop();
}

fn backoff_ms(status: &BackgroundSyncStatus) -> i64 {
    pmb_core::dates::parse_js_date(status.backoff_until.as_deref().unwrap())
        .unwrap()
        .timestamp_millis()
        - pmb_core::js::now_millis()
}

#[tokio::test]
async fn an_account_identity_mismatch_is_a_failure_that_needs_the_user_not_a_transient_one() {
    let dir = tempfile::tempdir().unwrap();
    // The data directory belongs to another account: the real index refuses it.
    ensure_account_identity_matches(dir.path(), "someone-else@example.com").unwrap();
    let config = sync_config(dir.path());
    let mailbox = StubMailbox::new(ok_collect(), quiet_idle());
    let service = BackgroundSyncService::new(
        &config,
        mailbox.clone(),
        Arc::new(LocalIndexService::new(config.clone())),
    );
    service.start();
    let status = service.run_now("unit-test").await;
    assert_eq!(
        status.last_failure_kind,
        Some(FailureKind::Auth),
        "slow back-off, like a wrong password"
    );
    assert!(
        backoff_ms(&status) > 60_000,
        "the retry is minutes away, not seconds"
    );
    assert!(mailbox.collect_calls.lock().unwrap().is_empty());
    service.stop();
}

#[tokio::test]
async fn a_successful_sync_clears_the_back_off_left_by_an_earlier_failure() {
    let dir = tempfile::tempdir().unwrap();
    let fail = Arc::new(Mutex::new(true));
    let flag = Arc::clone(&fail);
    let mailbox = StubMailbox::new(
        Box::new(move |_| {
            if *flag.lock().unwrap() {
                Err(MailError::failed("connect ECONNREFUSED"))
            } else {
                Ok(synced("2026-03-24T12:00:00.000Z"))
            }
        }),
        quiet_idle(),
    );
    let service = BackgroundSyncService::new(
        &sync_config(dir.path()),
        mailbox,
        Arc::new(StubIndex::default()),
    );
    service.start();
    let failed = service.run_now("unit-test").await;
    let first = backoff_ms(&failed);
    assert!(
        (10_000..=15_000).contains(&first),
        "transient: 15 s first, {first}"
    );
    let again = service.run_now("unit-test").await;
    assert!(
        (25_000..=30_000).contains(&backoff_ms(&again)),
        "then doubled"
    );
    *fail.lock().unwrap() = false;
    let ok = service.run_now("unit-test").await;
    assert_eq!(ok.backoff_until, None, "recovery clears it");
    assert_eq!(ok.last_error, None);
    service.stop();
}

#[tokio::test]
async fn a_disabled_service_does_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mailbox = StubMailbox::new(ok_collect(), quiet_idle());
    let service = BackgroundSyncService::new(
        &config(dir.path()),
        mailbox.clone(),
        Arc::new(StubIndex::default()),
    );
    service.start();
    let status = service.run_now("manual").await;
    assert!(!status.enabled);
    assert!(mailbox.collect_calls.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_requested_while_one_is_in_progress_waits_for_it_instead_of_starting_another() {
    let dir = tempfile::tempdir().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    let mailbox = StubMailbox::new(
        Box::new(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(100));
            Ok(synced("2026-03-24T12:00:00.000Z"))
        }),
        quiet_idle(),
    );
    let service = Arc::new(BackgroundSyncService::new(
        &sync_config(dir.path()),
        mailbox,
        Arc::new(StubIndex::default()),
    ));
    let (a, b) = tokio::join!(service.run_now("manual"), service.run_now("manual"));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(a.last_success_at, b.last_success_at);
}

#[tokio::test]
async fn startup_sync_runs_once_at_start() {
    let dir = tempfile::tempdir().unwrap();
    let mailbox = StubMailbox::new(ok_collect(), quiet_idle());
    let mut config = sync_config(dir.path());
    config.runtime.startup_sync = true;
    let service =
        BackgroundSyncService::new(&config, mailbox.clone(), Arc::new(StubIndex::default()));
    service.start();
    wait_until(|| service.get_status().last_success_at.is_some()).await;
    assert_eq!(mailbox.collect_calls.lock().unwrap().len(), 1);
    assert_eq!(service.get_status().leader, Some(true));
    assert!(
        service.get_status().next_run_at.is_some(),
        "the interval timer follows"
    );
    service.stop();
    assert_eq!(service.get_status().next_run_at, None);
}

// ---- sync-leader.test.mjs -----------------------------------------------------------------------------------------

#[tokio::test]
async fn an_instance_without_the_lease_skips_scheduled_syncs_but_still_runs_a_manual_one() {
    let dir = tempfile::tempdir().unwrap();
    let mailbox = StubMailbox::new(ok_collect(), quiet_idle());
    let holder = SyncLeader::new(dir.path());
    assert!(holder.try_acquire());
    let service = BackgroundSyncService::new(
        &sync_config(dir.path()),
        mailbox.clone(),
        Arc::new(StubIndex::default()),
    );
    let skipped = service.run_now("interval").await;
    assert!(mailbox.collect_calls.lock().unwrap().is_empty());
    assert_eq!(skipped.leader, Some(false));
    service.run_now("manual").await;
    assert_eq!(mailbox.collect_calls.lock().unwrap().len(), 1);
    holder.release();
    let taken = service.run_now("interval").await;
    assert_eq!(mailbox.collect_calls.lock().unwrap().len(), 2);
    assert_eq!(taken.leader, Some(true));
    service.stop();
}

// ---- IMAP and the index together ------------------------------------------------------------------------------

static CERTIFICATE: std::sync::LazyLock<TestCertificate> =
    std::sync::LazyLock::new(make_certificate);

async fn bridge_with(folders: Vec<(String, FakeFolder)>) -> FakeBridge {
    FakeBridge::start(FakeBridgeOptions {
        folders,
        certificate: Some(CERTIFICATE.clone()),
        ..FakeBridgeOptions::default()
    })
    .await
}

fn message(uid: u32, options: MessageOptions) -> pmb_mail::testing::fake_bridge::FakeMessage {
    create_message(uid, options)
}

fn real_config(bridge: &FakeBridge, dir: &Path) -> ProtonMailConfig {
    let mut config = config_for(dir, "owner@example.com", bridge.port, 9);
    config.auto_sync = true;
    config.runtime.auto_sync_limit_per_folder = 50;
    config
}

fn search(
    index: &LocalIndexService,
    input: SearchEmailsInput,
) -> Vec<pmb_core::types::EmailSummary> {
    index
        .search(&SearchEmailsInput {
            limit: Some(10),
            ..input
        })
        .unwrap()
        .emails
}

fn in_folder(folder: &str) -> SearchEmailsInput {
    SearchEmailsInput {
        folder: Some(folder.into()),
        ..SearchEmailsInput::default()
    }
}

fn unread() -> MessageOptions {
    MessageOptions::default()
}

// fake-bridge.test.mjs
#[tokio::test]
async fn flags_changed_and_mail_removed_on_the_server_reach_the_index_through_the_flag_sweep() {
    let bridge = bridge_with(vec![(
        "INBOX".into(),
        FakeFolder::new(
            7,
            vec![
                message(1, unread()),
                message(
                    2,
                    MessageOptions {
                        flags: vec!["\\Seen".into()],
                        ..Default::default()
                    },
                ),
                message(3, unread()),
            ],
        ),
    )])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let config = real_config(&bridge, dir.path());
    let index = Arc::new(LocalIndexService::new(config.clone()));
    // A new IMAP service per sync: the sweep is throttled per instance.
    let sync = || async {
        let service = BackgroundSyncService::new(
            &config,
            Arc::new(SimpleImapService::new(config.clone())),
            index.clone(),
        );
        let status = service.run_now("manual").await;
        assert_eq!(status.last_error, None);
    };
    sync().await;
    let unread_count = search(
        &index,
        SearchEmailsInput {
            is_read: Some(false),
            ..in_folder("INBOX")
        },
    )
    .len();
    assert_eq!(unread_count, 2);
    {
        let mut state = bridge.state();
        let inbox = state.folder_mut("INBOX").unwrap();
        inbox.message_mut(1).unwrap().add_flag("\\Seen");
        inbox.messages.retain(|m| m.uid != 3);
    }
    sync().await;
    let all = search(&index, in_folder("INBOX"));
    let mut uids: Vec<u32> = all.iter().map(|m| m.uid).collect();
    uids.sort_unstable();
    assert_eq!(uids, [1, 2]);
    assert!(
        all.iter().all(|m| m.is_read),
        "the unread count follows the server"
    );
}

// index-freshness-sync-shaping.test.mjs
#[tokio::test]
async fn collect_emails_for_index_with_a_deadline_commits_each_fetched_folder_to_the_index() {
    let names = ["A", "B", "C", "D"];
    let bridge = bridge_with(
        names
            .iter()
            .enumerate()
            .map(|(i, name)| {
                (
                    (*name).to_owned(),
                    FakeFolder::new(10 + i as u32, vec![message(1, unread())]),
                )
            })
            .collect(),
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let config = real_config(&bridge, dir.path());
    let index = Arc::new(LocalIndexService::new(config.clone()));
    let committed: Arc<Mutex<Vec<String>>> = Arc::default();
    let (sink, target) = (Arc::clone(&committed), Arc::clone(&index));
    let result = SimpleImapService::new(config)
        .collect_emails_for_index(SyncEmailsInput {
            full: true,
            checkpoints: Some(Default::default()),
            deadline_at: Some(pmb_core::js::now_millis()),
            on_folder_collected: Some(Box::new(move |batch: FolderBatch| {
                sink.lock().unwrap().push(batch.folder.clone());
                let input = SnapshotInput {
                    folders: vec![],
                    folder_list_complete: false,
                    synced_at: batch.checkpoint.last_sync_at.clone().unwrap(),
                    folder_stats: vec![batch.checkpoint],
                    emails: batch.emails,
                };
                let result = target
                    .record_snapshot(&input)
                    .map(|_| ())
                    .map_err(|e| MailError::failed(e.to_string()));
                Box::pin(async move { result })
            })),
            ..SyncEmailsInput::default()
        })
        .await
        .unwrap();
    let committed = committed.lock().unwrap().clone();
    assert!(!result.complete);
    assert!(!result.remaining_folders.is_empty());
    assert_eq!(
        [committed.clone(), result.remaining_folders.clone()].concat(),
        names
    );
    assert!(result.emails.is_empty());
    // Progress is durable: the index already holds the committed folders' mail and checkpoints.
    let status = index.get_status().unwrap();
    assert_eq!(status.stored_message_count, committed.len() as u64);
    let mut folders: Vec<String> = status
        .sync_checkpoints
        .into_iter()
        .map(|c| c.folder)
        .collect();
    folders.sort();
    assert_eq!(folders, committed);
}

// index-body-chars.test.mjs
const NEEDLE: &str = "zephyrquokka";

async fn body_chars_bridge() -> FakeBridge {
    let body = format!(
        "{}{NEEDLE} is only mentioned here.\r\n",
        "Quarterly planning notes and other filler words. ".repeat(30)
    );
    bridge_with(vec![(
        "INBOX".into(),
        FakeFolder::new(
            7,
            vec![
                message(
                    1,
                    MessageOptions {
                        subject: Some("Planning".into()),
                        body: Some(body),
                        ..Default::default()
                    },
                ),
                message(
                    2,
                    MessageOptions {
                        subject: Some("Other".into()),
                        ..Default::default()
                    },
                ),
            ],
        ),
    )])
    .await
}

fn open(
    bridge: &FakeBridge,
    dir: &Path,
    chars: Option<u32>,
) -> (ProtonMailConfig, Arc<LocalIndexService>) {
    let mut config = real_config(bridge, dir);
    config.runtime.index_body_chars = chars;
    let index = Arc::new(LocalIndexService::new(config.clone()));
    (config, index)
}

async fn sync_index(config: &ProtonMailConfig, index: &Arc<LocalIndexService>) {
    let service = BackgroundSyncService::new(
        config,
        Arc::new(SimpleImapService::new(config.clone())),
        index.clone(),
    );
    let status = service.run_now("manual").await;
    assert_eq!(status.last_error, None);
}

fn hits(index: &LocalIndexService, query: &str) -> usize {
    search(
        index,
        SearchEmailsInput {
            query: Some(query.into()),
            ..SearchEmailsInput::default()
        },
    )
    .len()
}

#[tokio::test]
async fn the_default_220_indexes_nothing_beyond_the_preview() {
    let bridge = body_chars_bridge().await;
    let dir = tempfile::tempdir().unwrap();
    let (config, index) = open(&bridge, dir.path(), None);
    sync_index(&config, &index).await;
    assert_eq!(
        hits(&index, NEEDLE),
        0,
        "a word past the first 220 characters is not searchable"
    );
    assert_eq!(
        hits(&index, "quarterly"),
        1,
        "a word inside the preview still is"
    );
}

#[tokio::test]
async fn a_raised_limit_finds_a_word_past_the_preview_and_a_flags_only_refresh_keeps_it() {
    let bridge = body_chars_bridge().await;
    let dir = tempfile::tempdir().unwrap();
    let (config, index) = open(&bridge, dir.path(), Some(5000));
    sync_index(&config, &index).await;
    let found = search(
        &index,
        SearchEmailsInput {
            query: Some(NEEDLE.into()),
            ..SearchEmailsInput::default()
        },
    );
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].subject, "Planning");
    assert!(pmb_core::js::utf16_len(found[0].preview.as_deref().unwrap_or_default()) <= 222);
    assert!(
        !serde_json::to_string(&found).unwrap().contains(NEEDLE),
        "the longer text is not returned"
    );
    sync_index(&config, &index).await;
    assert_eq!(
        hits(&index, NEEDLE),
        1,
        "a refresh without bodies keeps the stored text"
    );
}

#[tokio::test]
async fn the_limit_cuts_the_stored_text() {
    let bridge = body_chars_bridge().await;
    let dir = tempfile::tempdir().unwrap();
    let (config, index) = open(&bridge, dir.path(), Some(1000));
    sync_index(&config, &index).await;
    assert_eq!(
        hits(&index, NEEDLE),
        0,
        "the word lies beyond 1000 characters"
    );
    assert_eq!(hits(&index, "quarterly"), 1);
}

#[tokio::test]
async fn changing_the_limit_clears_the_index_so_it_is_built_again_not_mixed() {
    let bridge = body_chars_bridge().await;
    let dir = tempfile::tempdir().unwrap();
    let (config, first) = open(&bridge, dir.path(), None);
    sync_index(&config, &first).await;
    assert_eq!(first.get_freshness().unwrap().stored_message_count, 2);
    first.close();

    let (config, raised) = open(&bridge, dir.path(), Some(5000));
    assert_eq!(
        raised.get_freshness().unwrap().stored_message_count,
        0,
        "old rows are not kept beside new ones"
    );
    assert!(
        raised.get_status().unwrap().sync_checkpoints.is_empty(),
        "the next sync fetches again"
    );
    sync_index(&config, &raised).await;
    assert_eq!(raised.get_freshness().unwrap().stored_message_count, 2);
    assert_eq!(hits(&raised, NEEDLE), 1);
    raised.close();

    let (_, same) = open(&bridge, dir.path(), Some(5000));
    assert_eq!(
        same.get_freshness().unwrap().stored_message_count,
        2,
        "the same value clears nothing"
    );
    same.close();

    let (config, lowered) = open(&bridge, dir.path(), None);
    assert_eq!(lowered.get_freshness().unwrap().stored_message_count, 0);
    sync_index(&config, &lowered).await;
    assert_eq!(hits(&lowered, NEEDLE), 0);
    assert_eq!(lowered.get_freshness().unwrap().stored_message_count, 2);
}

#[tokio::test]
async fn an_index_built_before_the_setting_existed_is_kept_at_the_default() {
    let bridge = body_chars_bridge().await;
    let dir = tempfile::tempdir().unwrap();
    let (config, first) = open(&bridge, dir.path(), None);
    sync_index(&config, &first).await;
    first.close();
    let (_, explicit) = open(&bridge, dir.path(), Some(220));
    assert_eq!(
        explicit.get_freshness().unwrap().stored_message_count,
        2,
        "220 spelled out is the same as unset"
    );
}

// The IDLE watch end to end: new mail on the server is indexed without waiting for the interval.
#[tokio::test(flavor = "multi_thread")]
async fn new_mail_seen_by_the_idle_watch_is_synced_into_the_index() {
    let bridge = bridge_with(vec![(
        "INBOX".into(),
        FakeFolder::new(7, vec![message(1, unread())]),
    )])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mut config = real_config(&bridge, dir.path());
    config.runtime.startup_sync = true;
    config.runtime.idle_watch_enabled = true;
    config.runtime.idle_max_seconds = 5;
    let index = Arc::new(LocalIndexService::new(config.clone()));
    let new_mail: Arc<Mutex<Vec<u32>>> = Arc::default();
    let service = BackgroundSyncService::new(
        &config,
        Arc::new(SimpleImapService::new(config.clone())),
        index.clone(),
    );
    let seen = Arc::clone(&new_mail);
    service.add_new_mail_handler(Arc::new(move |emails| {
        seen.lock().unwrap().extend(emails.iter().map(|e| e.uid));
        Box::pin(async { Ok(()) })
    }));
    service.start();
    wait_until(|| {
        service.get_status().idle_watching && service.get_status().last_success_at.is_some()
    })
    .await;
    assert_eq!(search(&index, in_folder("INBOX")).len(), 1);
    tokio::time::sleep(Duration::from_millis(300)).await; // the IDLE session is open
    bridge.add_message(
        "INBOX",
        message(
            2,
            MessageOptions {
                subject: Some("Fresh".into()),
                ..Default::default()
            },
        ),
    );
    wait_until(|| search(&index, in_folder("INBOX")).len() == 2).await;
    let status = service.get_status();
    assert!(status.last_idle_change_at.is_some());
    assert_eq!(status.leader, Some(true));
    assert!(
        new_mail.lock().unwrap().contains(&2),
        "the handlers see the synced mail"
    );
    service.stop();
}

/// Counts the syncs the service starts on a real mailbox.
struct CountingMailbox {
    inner: SimpleImapService,
    collects: AtomicUsize,
}

impl SyncMailbox for CountingMailbox {
    async fn collect_emails_for_index(
        &self,
        input: SyncEmailsInput,
    ) -> pmb_mail::Result<CollectResult> {
        self.collects.fetch_add(1, Ordering::SeqCst);
        self.inner.collect_emails_for_index(input).await
    }

    async fn wait_for_mailbox_changes(
        &self,
        folder: &str,
        timeout_ms: i64,
    ) -> pmb_mail::Result<IdleResult> {
        self.inner
            .wait_for_mailbox_changes(Some(folder), Some(timeout_ms))
            .await
    }
}

// New mail arrives in bursts (several messages, or a message then Bridge's flag and label updates for it): the IDLE
// watch syncs once for the burst, not once per change.
#[tokio::test(flavor = "multi_thread")]
async fn a_burst_of_changes_seen_by_the_idle_watch_is_synced_once() {
    let bridge = bridge_with(vec![(
        "INBOX".into(),
        FakeFolder::new(7, vec![message(1, unread())]),
    )])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mut config = real_config(&bridge, dir.path());
    config.runtime.startup_sync = true;
    config.runtime.idle_watch_enabled = true;
    config.runtime.idle_max_seconds = 5;
    let index = Arc::new(LocalIndexService::new(config.clone()));
    let mailbox = Arc::new(CountingMailbox {
        inner: SimpleImapService::new(config.clone()),
        collects: AtomicUsize::new(0),
    });
    let service = BackgroundSyncService::new(&config, mailbox.clone(), index.clone());
    service.start();
    wait_until(|| {
        service.get_status().idle_watching && service.get_status().last_success_at.is_some()
    })
    .await;
    let after_startup = mailbox.collects.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(300)).await; // the IDLE session is open
    for uid in 2..=4 {
        bridge.add_message("INBOX", message(uid, MessageOptions::default()));
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    wait_until(|| search(&index, in_folder("INBOX")).len() == 4).await;
    // Long enough for a second sync to have started, were the burst split.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(search(&index, in_folder("INBOX")).len(), 4);
    assert_eq!(
        mailbox.collects.load(Ordering::SeqCst) - after_startup,
        1,
        "one sync for the burst"
    );
    service.stop();
}
