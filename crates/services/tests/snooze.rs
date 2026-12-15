//! Reference tests snooze, snooze-resilience (the service parts), json-store-read-errors (snoozes), events (the snooze
//! part), plus a snooze and wake against the fake Bridge through SimpleImapService and the reference-written fixture.
#![allow(clippy::unwrap_used)]

mod workers_common;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pmb_core::helpers::create_email_id;
use pmb_core::types::{SnoozeRecord, SnoozeStatus};
use pmb_mail::simple_imap::MoveResult;
use pmb_mail::{MailError, SimpleImapService};
use pmb_services::event_log::NewEvent;
use pmb_services::snooze::{SNOOZE_FOLDER, SnoozeMailbox, SnoozeService};
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use workers_common::*;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Ok,
    Down,
    Timeout,
    Gone,
}

/// The reference's fake IMAP: every move gets a new uid in the target folder, like a real MOVE.
struct FakeImap {
    moves: Mutex<Vec<(String, String)>>,
    next_uid: AtomicU32,
    mode: Mutex<Mode>,
    barrier: Option<Arc<Semaphore>>,
    // Runs inside a move: (call number, this fake).
    on_move: Option<Box<dyn Fn(usize) + Send + Sync>>,
}

impl FakeImap {
    fn new() -> Self {
        Self {
            moves: Mutex::default(),
            next_uid: AtomicU32::new(100),
            mode: Mutex::new(Mode::Ok),
            barrier: None,
            on_move: None,
        }
    }
    fn moves(&self) -> Vec<(String, String)> {
        self.moves.lock().unwrap().clone()
    }
    fn set(&self, mode: Mode) {
        *self.mode.lock().unwrap() = mode;
    }
}

impl SnoozeMailbox for FakeImap {
    async fn create_folder(&self, _path: &str) -> pmb_mail::Result<()> {
        Ok(())
    }

    async fn move_email(
        &self,
        email_id: &str,
        target_folder: &str,
    ) -> pmb_mail::Result<MoveResult> {
        let call = {
            let mut moves = self.moves.lock().unwrap();
            moves.push((email_id.to_owned(), target_folder.to_owned()));
            moves.len()
        };
        if let Some(hook) = &self.on_move {
            hook(call);
        }
        if let Some(barrier) = &self.barrier {
            barrier.acquire().await.unwrap().forget();
        }
        let mode = *self.mode.lock().unwrap();
        match mode {
            Mode::Down => {
                let mut error =
                    MailError::imap("connect ECONNREFUSED 127.0.0.1:1143", Some("ECONNREFUSED"));
                error.message = "connect ECONNREFUSED 127.0.0.1:1143".into();
                return Err(error);
            }
            Mode::Timeout => {
                return Err(MailError::failed("Timed out after 30000ms waking snooze x"));
            }
            Mode::Gone => {
                return Err(MailError::failed(format!(
                    "Email not found for id {email_id}"
                )));
            }
            Mode::Ok => {}
        }
        let uid = self.next_uid.fetch_add(1, Ordering::SeqCst);
        Ok(MoveResult {
            email_id: email_id.to_owned(),
            source_email_id: email_id.to_owned(),
            from_folder: email_id.split("::").next().unwrap().to_owned(),
            target_folder: target_folder.to_owned(),
            uid,
            target_uid: Some(uid),
            target_email_id: Some(format!("{target_folder}::{uid}")),
        })
    }
}

fn service(dir: &Path, imap: FakeImap) -> (SnoozeService<FakeImap>, Arc<FakeImap>) {
    let imap = Arc::new(imap);
    (SnoozeService::new(&config(dir), Arc::clone(&imap)), imap)
}

fn record(id: &str, status: &str, current: &str) -> Value {
    json!({
        "id": id, "createdAt": in_ms(-60_000), "wakeAt": in_ms(-1_000), "status": status,
        "originalFolder": "INBOX", "currentEmailId": current,
    })
}

fn store_with(dir: &Path, records: &[Value]) {
    let items: serde_json::Map<String, Value> = records
        .iter()
        .map(|r| (r["id"].as_str().unwrap().to_owned(), r.clone()))
        .collect();
    write(
        dir,
        "snoozed.json",
        &json!({ "version": 1, "items": items }),
    );
}

/// Snoozes INBOX uid 5 for later, then rewinds its wake time through the file so the next pass finds it due.
async fn make_due(service: &SnoozeService<FakeImap>, dir: &Path) -> String {
    let record = service
        .snooze(&create_email_id("INBOX", 5, Some("100")), &in_ms(60_000))
        .await
        .unwrap();
    let mut store = read_json(dir, "snoozed.json");
    store["items"][&record.id]["wakeAt"] = json!(in_ms(-1_000));
    write(dir, "snoozed.json", &store);
    record.id
}

// ---- snooze.test.mjs ----------------------------------------------------------------------------------------------

#[tokio::test]
async fn snooze_moves_the_email_into_the_snooze_folder_and_persists_a_pending_record() {
    let dir = tempfile::tempdir().unwrap();
    let (service, imap) = service(dir.path(), FakeImap::new());
    let record = service.snooze("INBOX::42", &in_ms(60_000)).await.unwrap();
    assert_eq!(record.status, SnoozeStatus::Pending);
    assert_eq!(record.original_folder, "INBOX");
    assert!(record.current_email_id.starts_with("Folders/MCP-Snoozed::"));
    assert_eq!(
        imap.moves(),
        [("INBOX::42".to_owned(), SNOOZE_FOLDER.to_owned())]
    );
}

#[tokio::test]
async fn check_due_wakes_a_due_snooze_by_moving_it_back_only_once() {
    let dir = tempfile::tempdir().unwrap();
    let (service, imap) = service(dir.path(), FakeImap::new());
    let record = service.snooze("INBOX::42", &in_ms(-1_000)).await.unwrap();
    assert_eq!(service.check_due().await.unwrap().woken, 1);
    let after = service.get(&record.id).await.unwrap();
    assert_eq!(after.status, SnoozeStatus::Woken);
    assert!(after.current_email_id.starts_with("INBOX::"));
    assert!(after.woken_at.is_some());
    assert_eq!(imap.moves().len(), 2, "one move out, one move back");
    service.check_due().await.unwrap();
    assert_eq!(imap.moves().len(), 2);
}

#[tokio::test]
async fn check_due_leaves_future_snoozes_alone() {
    let dir = tempfile::tempdir().unwrap();
    let (service, imap) = service(dir.path(), FakeImap::new());
    service
        .snooze("INBOX::42", &in_ms(3_600_000))
        .await
        .unwrap();
    assert_eq!(service.check_due().await.unwrap().woken, 0);
    assert_eq!(imap.moves().len(), 1);
}

#[tokio::test]
async fn cancel_wakes_a_snooze_immediately_and_check_due_then_skips_it() {
    let dir = tempfile::tempdir().unwrap();
    let (service, imap) = service(dir.path(), FakeImap::new());
    let record = service
        .snooze("INBOX::42", &in_ms(3_600_000))
        .await
        .unwrap();
    let canceled = service.cancel(&record.id).await.unwrap();
    assert_eq!(canceled.status, SnoozeStatus::Canceled);
    assert!(canceled.current_email_id.starts_with("INBOX::"));
    service.check_due().await.unwrap();
    assert_eq!(imap.moves().len(), 2);
    assert_eq!(
        service.cancel("nope").await.unwrap_err().to_string(),
        "Snoozed email not found for id nope"
    );
}

#[tokio::test]
async fn a_snooze_service_reopened_against_the_same_data_dir_sees_items_persisted_by_a_prior_instance()
 {
    let dir = tempfile::tempdir().unwrap();
    let (first, _) = service(dir.path(), FakeImap::new());
    let record = first.snooze("INBOX::42", &in_ms(-1_000)).await.unwrap();
    let (second, _) = service(dir.path(), FakeImap::new());
    assert_eq!(second.check_due().await.unwrap().woken, 1);
    assert_eq!(
        second.get(&record.id).await.unwrap().status,
        SnoozeStatus::Woken
    );
}

#[tokio::test]
async fn check_due_prunes_woken_canceled_and_failed_records_past_30_days_but_keeps_recent_ones() {
    let dir = tempfile::tempdir().unwrap();
    let old = in_ms(-31 * 24 * 60 * 60 * 1000);
    let now = in_ms(0);
    let at = |mut r: Value, created: &str| {
        r["createdAt"] = json!(created);
        r["wakeAt"] = json!(created);
        r
    };
    let mut old_woken = at(record("old-woken-1", "woken", "INBOX::1"), &old);
    old_woken["wokenAt"] = json!(old);
    let mut old_failed = at(
        record("old-failed-1", "failed", "Folders/MCP-Snoozed::2"),
        &old,
    );
    old_failed["failureCount"] = json!(5);
    let mut recent = at(record("recent-woken-1", "woken", "INBOX::3"), &now);
    recent["wokenAt"] = json!(now);
    store_with(dir.path(), &[old_woken, old_failed, recent]);
    let (service, _) = service(dir.path(), FakeImap::new());
    service.check_due().await.unwrap();
    let ids: Vec<String> = service
        .list()
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.id)
        .collect();
    assert_eq!(ids, ["recent-woken-1"]);
}

#[tokio::test]
async fn the_wake_finalize_skips_writing_when_the_record_is_no_longer_waking() {
    let dir = tempfile::tempdir().unwrap();
    store_with(
        dir.path(),
        &[record("concurrent-1", "pending", "Folders/MCP-Snoozed::42")],
    );
    let path: PathBuf = dir.path().to_owned();
    let mut imap = FakeImap::new();
    // As if another process's recovery reverted the record while the move was in flight.
    imap.on_move = Some(Box::new(move |_| {
        let mut store = read_json(&path, "snoozed.json");
        store["items"]["concurrent-1"]["status"] = json!("pending");
        write(&path, "snoozed.json", &store);
    }));
    let (service, _) = service(dir.path(), imap);
    service.cancel("concurrent-1").await.unwrap();
    assert_eq!(
        service.get("concurrent-1").await.unwrap().status,
        SnoozeStatus::Pending
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_wakes_of_the_same_record_issue_only_one_move() {
    let dir = tempfile::tempdir().unwrap();
    store_with(
        dir.path(),
        &[record("race-1", "pending", "Folders/MCP-Snoozed::42")],
    );
    let barrier = Arc::new(Semaphore::new(0));
    let moved = Arc::new(AtomicUsize::new(0));
    let signal = Arc::clone(&moved);
    let mut imap = FakeImap::new();
    imap.barrier = Some(Arc::clone(&barrier));
    imap.on_move = Some(Box::new(move |call| signal.store(call, Ordering::SeqCst)));
    let (service, imap) = service(dir.path(), imap);
    let service = Arc::new(service);
    let first = tokio::spawn({
        let service = Arc::clone(&service);
        async move { service.cancel("race-1").await.unwrap() }
    });
    while moved.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let second = tokio::spawn({
        let service = Arc::clone(&service);
        async move { service.cancel("race-1").await.unwrap() }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    barrier.add_permits(1);
    let (first, second) = (first.await.unwrap(), second.await.unwrap());
    assert_eq!(imap.moves().len(), 1, "only the claiming caller moves");
    assert_eq!(first.status, SnoozeStatus::Canceled);
    assert_eq!(
        second.status,
        SnoozeStatus::Canceled,
        "the other returns the winner's outcome"
    );
    assert_eq!(first.current_email_id, second.current_email_id);
    assert_eq!(
        service.get("race-1").await.unwrap().status,
        SnoozeStatus::Canceled
    );
}

#[tokio::test]
async fn check_due_stops_retrying_a_permanently_failing_wake_and_marks_it_terminally_failed() {
    let dir = tempfile::tempdir().unwrap();
    store_with(
        dir.path(),
        &[record(
            "retry-test-1",
            "pending",
            "Folders/MCP-Snoozed::999",
        )],
    );
    let (service, imap) = service(dir.path(), FakeImap::new());
    imap.set(Mode::Gone);
    for _ in 0..5 {
        service.check_due().await.unwrap();
    }
    let after = service.get("retry-test-1").await.unwrap();
    assert_eq!(after.status, SnoozeStatus::Failed);
    assert_eq!(after.failure_count, Some(5));
    let result = service.check_due().await.unwrap();
    assert_eq!((result.woken, result.failed), (0, 0));
}

fn waking(id: &str, owner_pid: Option<u32>) -> Value {
    let mut r = record(id, "waking", "Folders/MCP-Snoozed::7");
    r["createdAt"] = json!(in_ms(-5_000));
    if let Some(pid) = owner_pid {
        r["ownerPid"] = json!(pid);
        r["claimedAt"] = json!(in_ms(-5_000));
    }
    r
}

#[tokio::test]
async fn startup_recovery_leaves_a_waking_record_alone_when_its_owner_pid_is_still_alive() {
    let dir = tempfile::tempdir().unwrap();
    store_with(
        dir.path(),
        &[waking("live-owner-snooze-1", Some(std::process::id()))],
    );
    let (service, imap) = service(dir.path(), FakeImap::new());
    service.start();
    service.stop();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(imap.moves().is_empty());
    assert_eq!(
        service.get("live-owner-snooze-1").await.unwrap().status,
        SnoozeStatus::Waking
    );
}

#[tokio::test]
async fn startup_recovery_still_reverts_a_waking_record_when_its_owner_pid_is_dead_or_absent() {
    let dir = tempfile::tempdir().unwrap();
    store_with(
        dir.path(),
        &[
            waking("dead-owner-snooze-1", Some(DEAD_PID)),
            waking("no-owner-snooze-1", None),
        ],
    );
    let (service, _) = service(dir.path(), FakeImap::new());
    service.recover_interrupted_wakes().await.unwrap();
    for id in ["dead-owner-snooze-1", "no-owner-snooze-1"] {
        assert_eq!(
            service.get(id).await.unwrap().status,
            SnoozeStatus::Pending,
            "{id}"
        );
    }
}

#[tokio::test]
async fn a_failed_snooze_record_save_moves_the_message_back_and_reports_the_failure() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_owned();
    let mut imap = FakeImap::new();
    // The first move (into the snooze folder) leaves a disk that cannot be written; the move back restores it.
    imap.on_move = Some(Box::new(move |call| {
        if call == 1 {
            make_read_only(&path);
        } else {
            make_writable(&path);
        }
    }));
    let (service, imap) = service(dir.path(), imap);
    service.list().await.unwrap(); // the account marker is written while the disk still can be
    if !make_read_only(dir.path()) {
        return; // root
    }
    make_writable(dir.path());
    let error = service
        .snooze("INBOX::42", &in_ms(60_000))
        .await
        .unwrap_err();
    make_writable(dir.path());
    assert!(error.to_string().contains("ermission denied"), "{error}");
    let moves = imap.moves();
    assert_eq!(moves.len(), 2, "moved into the snooze folder, then back");
    assert_eq!(moves[1].1, "INBOX");
    assert!(moves[1].0.starts_with("Folders/MCP-Snoozed::"));
    assert!(service.list().await.unwrap().is_empty());
}

// ---- snooze-resilience.test.mjs (service parts) --------------------------------------------------------------------

#[tokio::test]
async fn a_bridge_outage_does_not_use_up_the_wake_attempts() {
    let dir = tempfile::tempdir().unwrap();
    let (service, imap) = service(dir.path(), FakeImap::new());
    let id = make_due(&service, dir.path()).await;
    imap.set(Mode::Down);
    for _ in 0..12 {
        service.check_due().await.unwrap();
    }
    let record = service.get(&id).await.unwrap();
    assert_eq!(
        record.status,
        SnoozeStatus::Pending,
        "still waiting, not failed"
    );
    assert_eq!(record.failure_count.unwrap_or(0), 0);
    imap.set(Mode::Ok);
    assert_eq!(service.check_due().await.unwrap().woken, 1);
    assert_eq!(service.get(&id).await.unwrap().status, SnoozeStatus::Woken);
}

#[tokio::test]
async fn a_timeout_does_not_use_up_the_wake_attempts_either() {
    let dir = tempfile::tempdir().unwrap();
    let (service, imap) = service(dir.path(), FakeImap::new());
    let id = make_due(&service, dir.path()).await;
    imap.set(Mode::Timeout);
    for _ in 0..8 {
        service.check_due().await.unwrap();
    }
    assert_eq!(
        service.get(&id).await.unwrap().status,
        SnoozeStatus::Pending
    );
}

#[tokio::test]
async fn running_read_only_does_not_fail_a_due_snooze_and_it_wakes_once_writes_are_allowed_again() {
    let dir = tempfile::tempdir().unwrap();
    let imap = Arc::new(FakeImap::new());
    let writable = SnoozeService::new(&config(dir.path()), Arc::clone(&imap));
    let id = make_due(&writable, dir.path()).await;
    // The server restarted into read-only mode before the wake time.
    let mut read_only_config = config(dir.path());
    read_only_config.runtime.read_only = true;
    let read_only = SnoozeService::new(&read_only_config, Arc::clone(&imap));
    for _ in 0..8 {
        read_only.check_due().await.unwrap();
    }
    assert_eq!(
        read_only.get(&id).await.unwrap().status,
        SnoozeStatus::Pending
    );
    assert_eq!(
        imap.moves().len(),
        1,
        "nothing was attempted while read-only"
    );
    writable.check_due().await.unwrap();
    assert_eq!(writable.get(&id).await.unwrap().status, SnoozeStatus::Woken);
}

async fn failed_snooze() -> (
    tempfile::TempDir,
    SnoozeService<FakeImap>,
    Arc<FakeImap>,
    String,
) {
    let dir = tempfile::tempdir().unwrap();
    let (service, imap) = service(dir.path(), FakeImap::new());
    let id = make_due(&service, dir.path()).await;
    imap.set(Mode::Gone);
    for _ in 0..6 {
        service.check_due().await.unwrap();
    }
    (dir, service, imap, id)
}

#[tokio::test]
async fn a_failure_retrying_cannot_fix_still_ends_as_failed_after_the_retry_cap() {
    let (_dir, service, _, id) = failed_snooze().await;
    let record = service.get(&id).await.unwrap();
    assert_eq!(record.status, SnoozeStatus::Failed);
    assert!(
        record
            .failure_reason
            .unwrap()
            .to_lowercase()
            .contains("not found")
    );
}

#[tokio::test]
async fn cancel_on_a_failed_snooze_tries_to_put_the_message_back() {
    let (_dir, service, imap, id) = failed_snooze().await;
    imap.set(Mode::Ok);
    let before = imap.moves().len();
    let restored = service.cancel(&id).await.unwrap();
    let moves = imap.moves();
    assert_eq!(moves.len(), before + 1, "a move back was attempted");
    assert_eq!(moves.last().unwrap().1, "INBOX");
    assert_eq!(restored.status, SnoozeStatus::Canceled);
}

#[tokio::test]
async fn if_the_message_still_cannot_be_moved_back_a_failed_snooze_stays_failed_with_the_reason() {
    let (_dir, service, _, id) = failed_snooze().await;
    assert!(service.cancel(&id).await.is_err());
    let record = service.get(&id).await.unwrap();
    assert_eq!(record.status, SnoozeStatus::Failed);
    assert!(
        record
            .failure_reason
            .unwrap()
            .starts_with("Email not found")
    );
}

#[tokio::test]
async fn a_message_that_is_already_in_the_snooze_folder_cannot_be_snoozed_again() {
    let dir = tempfile::tempdir().unwrap();
    let (service, imap) = service(dir.path(), FakeImap::new());
    let error = service
        .snooze(
            &create_email_id(SNOOZE_FOLDER, 7, Some("100")),
            &in_ms(60_000),
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("already snoozed"), "{error}");
    assert!(imap.moves().is_empty());
}

// ---- json-store-read-errors, events ---------------------------------------------------------------------------

#[cfg(unix)]
#[tokio::test]
async fn a_snooze_file_that_cannot_be_read_is_an_error_and_invalid_json_is_set_aside() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("snoozed.json");
    let valid = r#"{"version":1,"items":{}}"#;
    std::fs::write(&path, valid).unwrap();
    std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o000)).unwrap();
    let (service, _) = service(dir.path(), FakeImap::new());
    if std::fs::read(&path).is_err() {
        let error = service.list().await.unwrap_err();
        assert!(error.to_string().contains("ermission denied"), "{error}");
    }
    std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), valid);
    std::fs::write(&path, "{ not json").unwrap();
    assert!(service.list().await.unwrap().is_empty());
    assert!(std::fs::read_dir(dir.path()).unwrap().any(|e| {
        e.unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("snoozed.json.corrupt")
    }));
}

#[tokio::test]
async fn snoozes_report_a_wake_and_a_give_up_once_to_the_event_sink() {
    let dir = tempfile::tempdir().unwrap();
    let (service, imap) = service(dir.path(), FakeImap::new());
    let events: Arc<Mutex<Vec<NewEvent>>> = Arc::default();
    let sink = Arc::clone(&events);
    service.set_event_sink(Arc::new(move |event| sink.lock().unwrap().push(event)));
    let summary = |events: &[NewEvent]| -> Vec<(String, String)> {
        events
            .iter()
            .map(|e| (e.event_type.as_str().to_owned(), e.ref_id.clone().unwrap()))
            .collect()
    };
    let woke = service.snooze("INBOX::5", &in_ms(-1_000)).await.unwrap();
    service.check_due().await.unwrap();
    assert_eq!(
        summary(&events.lock().unwrap()),
        [("snooze.woke".to_owned(), woke.id.clone())]
    );
    let doomed = service.snooze("INBOX::6", &in_ms(-1_000)).await.unwrap();
    imap.set(Mode::Gone);
    for _ in 0..5 {
        service.check_due().await.unwrap();
    }
    let events = events.lock().unwrap();
    assert_eq!(
        summary(&events[1..]),
        [("snooze.failed".to_owned(), doomed.id.clone())],
        "reported once"
    );
    assert!(
        events[1]
            .detail
            .as_deref()
            .unwrap()
            .starts_with("Email not found")
    );
    assert_eq!(
        events[1].key.as_deref(),
        Some(format!("snooze.failed:{}", doomed.id).as_str())
    );
}

// ---- the real SimpleImapService and the reference's file --------------------------------------------------------

#[tokio::test]
async fn a_snooze_and_its_wake_move_the_message_on_the_fake_bridge() {
    use pmb_mail::testing::fake_bridge::{
        FakeBridge, FakeBridgeOptions, FakeFolder, MessageOptions, create_message,
    };
    use pmb_mail::testing::make_certificate;
    let bridge = FakeBridge::start(FakeBridgeOptions {
        folders: vec![(
            "INBOX".into(),
            FakeFolder::new(
                7,
                vec![create_message(
                    5,
                    MessageOptions {
                        subject: Some("Later".into()),
                        ..Default::default()
                    },
                )],
            ),
        )],
        certificate: Some(make_certificate()),
        ..FakeBridgeOptions::default()
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    let config = config_for(dir.path(), "owner@example.com", bridge.port, 9);
    let service = SnoozeService::new(&config, Arc::new(SimpleImapService::new(config.clone())));
    let record = service
        .snooze(&create_email_id("INBOX", 5, Some("7")), &in_ms(-1_000))
        .await
        .unwrap();
    assert!(bridge.folder("INBOX").unwrap().messages.is_empty());
    assert_eq!(
        bridge.folder(SNOOZE_FOLDER).unwrap().messages.len(),
        1,
        "the folder was created and the message moved"
    );
    assert_eq!(service.check_due().await.unwrap().woken, 1);
    assert_eq!(
        bridge.folder("INBOX").unwrap().messages.len(),
        1,
        "back in its folder"
    );
    assert!(bridge.folder(SNOOZE_FOLDER).unwrap().messages.is_empty());
    let after: SnoozeRecord = service.get(&record.id).await.unwrap();
    assert_eq!(after.status, SnoozeStatus::Woken);
    assert!(after.current_email_id.starts_with("INBOX::"));
}

// tests/fixtures/snoozed/gen.mjs: a pending, a woken, a canceled and a failed snooze, unknown keys added.
#[tokio::test]
async fn snoozes_written_by_the_reference_load_and_survive_a_rust_write() {
    let dir = tempfile::tempdir().unwrap();
    let text = fixture("snoozed", "snoozed.json");
    std::fs::write(dir.path().join("snoozed.json"), &text).unwrap();
    let original: Value = serde_json::from_str(&text).unwrap();
    let (service, _) = service(dir.path(), FakeImap::new());
    let records = service.list().await.unwrap();
    assert_eq!(records.len(), 4, "every record parses");
    let pending = records
        .iter()
        .find(|r| r.status == SnoozeStatus::Pending)
        .unwrap();
    assert_eq!(pending.original_folder, "Folders/Zażółć 😀");
    let failed = records
        .iter()
        .find(|r| r.status == SnoozeStatus::Failed)
        .unwrap();
    assert_eq!(failed.failure_count, Some(5));

    let added = service.snooze("INBOX::9", &in_ms(60_000)).await.unwrap();
    let written = read_json(dir.path(), "snoozed.json");
    let mut expected = original.clone();
    expected["items"][&added.id] = written["items"][&added.id].clone();
    assert_eq!(written, expected, "the reference's records are untouched");
    let keys: Vec<&String> = written.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["version", "items", "futureTopLevel"]);
}
