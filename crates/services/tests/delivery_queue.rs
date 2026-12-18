//! Reference tests delivery-queue, draft-send-guards (the queue's checkDue/enqueue parts), crash-and-multiprocess
//! (SIGKILL mid-send), account-identity (the queue), json-store-read-errors (the queue), events (the queue part), plus
//! a send through the real SmtpService to a fake SMTP server and the reference-written fixture.
#![allow(clippy::unwrap_used)]

mod workers_common;

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pmb_core::types::{
    DeliveryQueueKind, DeliveryQueueStatus, DraftRecord, DraftSendResult, DraftStatus,
    SendEmailInput,
};
use pmb_mail::smtp::SendResult;
use pmb_mail::{MailError, SmtpService};
use pmb_services::ServiceError;
use pmb_services::delivery_queue::{DeliveryQueueService, Mailer, SourceDraftStore};
use pmb_services::draft_store::{CreateDraftInput, DraftStoreService};
use pmb_services::event_log::NewEvent;
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use workers_common::*;

use DeliveryQueueKind::{ScheduledSend, UndoSend};

type Hook = Box<dyn Fn() + Send + Sync>;

/// The reference's stub SMTP: records each payload; can fail, wait, block on a barrier or run a hook after sending.
#[derive(Default)]
struct StubSmtp {
    sent: Mutex<Vec<SendEmailInput>>,
    calls: AtomicUsize,
    fail: bool,
    /// Fails the way a dropped connection or a timeout does: the message may have been delivered.
    fail_unknown: bool,
    delay_ms: u64,
    barrier: Option<Arc<Semaphore>>,
    after_send: Option<Hook>,
}

impl StubSmtp {
    fn failing() -> Self {
        Self {
            fail: true,
            ..Self::default()
        }
    }
    fn sent(&self) -> usize {
        self.sent.lock().unwrap().len()
    }
}

impl Mailer for StubSmtp {
    async fn send_email(&self, input: &SendEmailInput) -> pmb_mail::Result<SendResult> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        if let Some(barrier) = &self.barrier {
            barrier.acquire().await.unwrap().forget();
        }
        if self.delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(self.delay_ms)).await;
        }
        if self.fail {
            return Err(MailError::failed("SMTP send failed"));
        }
        if self.fail_unknown {
            self.sent.lock().unwrap().push(input.clone());
            return Err(MailError {
                code: Some("ETIMEDOUT".into()),
                command: Some("DATA".into()),
                ..MailError::failed("Connection timeout")
            });
        }
        self.sent.lock().unwrap().push(input.clone());
        if let Some(hook) = &self.after_send {
            hook();
        }
        Ok(SendResult {
            message_id: format!("<sent-{call}@example.com>"),
            accepted: input.to.clone(),
            rejected: vec![],
            response: "250 OK".into(),
        })
    }
}

/// The real draft store with injectable markSent failures, counting calls.
struct FlakyDrafts {
    store: DraftStoreService,
    mark_sent_failures: AtomicUsize,
    mark_sent_calls: AtomicUsize,
    revert_calls: AtomicUsize,
    before_mark_sent: Option<Hook>,
}

impl FlakyDrafts {
    fn new(store: DraftStoreService, mark_sent_failures: usize) -> Self {
        Self {
            store,
            mark_sent_failures: AtomicUsize::new(mark_sent_failures),
            mark_sent_calls: AtomicUsize::new(0),
            revert_calls: AtomicUsize::new(0),
            before_mark_sent: None,
        }
    }
}

impl SourceDraftStore for FlakyDrafts {
    fn claim_for_sending(&self, id: &str) -> pmb_services::Result<DraftRecord> {
        self.store.claim_for_sending(id)
    }
    fn mark_sent(&self, id: &str, result: DraftSendResult) -> pmb_services::Result<DraftRecord> {
        self.mark_sent_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(hook) = &self.before_mark_sent {
            hook();
        }
        if self
            .mark_sent_failures
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            return Err(ServiceError::message("ENOSPC: no space left on device"));
        }
        self.store.mark_sent(id, result)
    }
    fn revert_sending(&self, id: &str) -> pmb_services::Result<()> {
        self.revert_calls.fetch_add(1, Ordering::SeqCst);
        self.store.revert_sending(id)
    }
}

fn payload() -> SendEmailInput {
    SendEmailInput {
        to: vec!["victim@example.com".into()],
        subject: "Hello".into(),
        body: "test body".into(),
        ..SendEmailInput::default()
    }
}

fn queue(dir: &Path, smtp: StubSmtp) -> (DeliveryQueueService<StubSmtp>, Arc<StubSmtp>) {
    let smtp = Arc::new(smtp);
    (
        DeliveryQueueService::new(&config(dir), Arc::clone(&smtp)),
        smtp,
    )
}

fn draft(store: &DraftStoreService, to: &str, subject: &str) -> DraftRecord {
    store
        .create_draft(CreateDraftInput {
            to: vec![to.into()],
            subject: subject.into(),
            body: "body".into(),
            ..CreateDraftInput::default()
        })
        .unwrap()
}

fn draft_payload(draft: &DraftRecord) -> SendEmailInput {
    SendEmailInput {
        to: draft.to.clone(),
        subject: draft.subject.clone(),
        body: draft.body.clone(),
        ..SendEmailInput::default()
    }
}

/// The send_draft tool's order: refuse a sent draft, claim it, send, revert on failure, mark sent.
async fn send_draft(
    store: &DraftStoreService,
    smtp: &StubSmtp,
    id: &str,
) -> pmb_services::Result<DraftRecord> {
    let draft = store.get_draft(id)?;
    if draft.status == DraftStatus::Sent {
        return Err(ServiceError::message(format!(
            "Draft {} was already sent",
            draft.id
        )));
    }
    store.claim_for_sending(&draft.id)?;
    match smtp.send_email(&draft_payload(&draft)).await {
        Ok(result) => store.mark_sent(
            &draft.id,
            DraftSendResult {
                message_id: Some(result.message_id),
                accepted: result.accepted,
                rejected: result.rejected,
                response: "OK".into(),
            },
        ),
        Err(error) => {
            store.revert_sending(&draft.id)?;
            Err(error.into())
        }
    }
}

fn sending_record(id: &str, owner_pid: Option<u32>) -> Value {
    let mut record = json!({
        "id": id, "kind": "undo_send", "createdAt": in_ms(-5_000), "sendAt": in_ms(-1_000),
        "status": "sending", "payload": payload(),
    });
    if let Some(pid) = owner_pid {
        record["ownerPid"] = json!(pid);
        record["claimedAt"] = json!(in_ms(-5_000));
    }
    record
}

// ---- delivery-queue.test.mjs ------------------------------------------------------------------------------------

#[tokio::test]
async fn enqueue_persists_a_pending_item_and_list_returns_it() {
    let dir = tempfile::tempdir().unwrap();
    let (queue, smtp) = queue(dir.path(), StubSmtp::default());
    let record = queue
        .enqueue(payload(), &in_ms(60_000), ScheduledSend, None, None)
        .await
        .unwrap();
    assert_eq!(record.status, DeliveryQueueStatus::Pending);
    let items = queue.list().await.unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].id, record.id);
    assert_eq!(smtp.sent(), 0, "not due yet, must not have sent");
}

#[tokio::test]
async fn check_due_sends_items_whose_send_at_has_already_passed_and_only_once() {
    let dir = tempfile::tempdir().unwrap();
    let (queue, smtp) = queue(dir.path(), StubSmtp::default());
    let record = queue
        .enqueue(payload(), &in_ms(-1_000), UndoSend, None, None)
        .await
        .unwrap();
    assert_eq!(queue.check_due().await.unwrap().sent, 1);
    assert_eq!(smtp.sent(), 1);
    let after = queue.get(&record.id).await.unwrap();
    assert_eq!(after.status, DeliveryQueueStatus::Sent);
    assert!(after.sent_at.is_some() && after.sent_message_id.is_some());
    queue.check_due().await.unwrap();
    assert_eq!(smtp.sent(), 1, "an already-sent item is not sent again");
}

#[tokio::test]
async fn check_due_leaves_future_items_alone() {
    let dir = tempfile::tempdir().unwrap();
    let (queue, smtp) = queue(dir.path(), StubSmtp::default());
    queue
        .enqueue(payload(), &in_ms(3_600_000), ScheduledSend, None, None)
        .await
        .unwrap();
    assert_eq!(queue.check_due().await.unwrap().sent, 0);
    assert_eq!(smtp.sent(), 0);
}

#[tokio::test]
async fn cancel_marks_a_pending_item_canceled_and_check_due_skips_it() {
    let dir = tempfile::tempdir().unwrap();
    let (queue, smtp) = queue(dir.path(), StubSmtp::default());
    let record = queue
        .enqueue(payload(), &in_ms(-1_000), UndoSend, None, None)
        .await
        .unwrap();
    assert!(queue.cancel(&record.id).await.unwrap().canceled);
    queue.check_due().await.unwrap();
    assert_eq!(smtp.sent(), 0, "a canceled item is never sent");
    assert_eq!(
        queue.get(&record.id).await.unwrap().status,
        DeliveryQueueStatus::Canceled
    );
}

#[tokio::test]
async fn cancel_on_an_already_sent_item_reports_canceled_false_without_changing_status() {
    let dir = tempfile::tempdir().unwrap();
    let (queue, _) = queue(dir.path(), StubSmtp::default());
    let record = queue
        .enqueue(payload(), &in_ms(-1_000), UndoSend, None, None)
        .await
        .unwrap();
    queue.check_due().await.unwrap();
    let result = queue.cancel(&record.id).await.unwrap();
    assert!(!result.canceled);
    assert_eq!(result.status, DeliveryQueueStatus::Sent);
}

#[tokio::test]
async fn cancel_of_an_unknown_id_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let (queue, _) = queue(dir.path(), StubSmtp::default());
    let error = queue.cancel("nope").await.unwrap_err();
    assert_eq!(error.to_string(), "Queued send not found for id nope");
    assert_eq!(
        queue.get("nope").await.unwrap_err().to_string(),
        "Queued send not found for id nope"
    );
}

#[tokio::test]
async fn check_due_marks_an_item_failed_not_stuck_pending_when_the_send_throws() {
    let dir = tempfile::tempdir().unwrap();
    let (queue, _) = queue(dir.path(), StubSmtp::failing());
    let record = queue
        .enqueue(payload(), &in_ms(-1_000), UndoSend, None, None)
        .await
        .unwrap();
    assert_eq!(queue.check_due().await.unwrap().failed, 1);
    let after = queue.get(&record.id).await.unwrap();
    assert_eq!(after.status, DeliveryQueueStatus::Failed);
    assert_eq!(after.failure_reason.as_deref(), Some("SMTP send failed"));
}

#[tokio::test]
async fn a_queue_reopened_against_the_same_data_dir_sees_items_persisted_by_a_prior_instance() {
    let dir = tempfile::tempdir().unwrap();
    let (first, _) = queue(dir.path(), StubSmtp::default());
    let record = first
        .enqueue(payload(), &in_ms(-1_000), ScheduledSend, None, None)
        .await
        .unwrap();
    let (second, smtp) = queue(dir.path(), StubSmtp::default());
    assert_eq!(second.check_due().await.unwrap().sent, 1);
    assert_eq!(smtp.sent(), 1);
    assert_eq!(
        second.get(&record.id).await.unwrap().status,
        DeliveryQueueStatus::Sent
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_while_check_due_is_mid_send_does_not_report_canceled_and_does_not_stop_the_send() {
    let dir = tempfile::tempdir().unwrap();
    let barrier = Arc::new(Semaphore::new(0));
    let (queue, smtp) = queue(
        dir.path(),
        StubSmtp {
            barrier: Some(Arc::clone(&barrier)),
            ..StubSmtp::default()
        },
    );
    let queue = Arc::new(queue);
    let record = queue
        .enqueue(payload(), &in_ms(-1_000), UndoSend, None, None)
        .await
        .unwrap();
    let pass = tokio::spawn({
        let queue = Arc::clone(&queue);
        async move { queue.check_due().await.unwrap() }
    });
    while smtp.calls.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let cancel = queue.cancel(&record.id).await.unwrap();
    assert!(!cancel.canceled, "a send in flight is not canceled");
    assert_eq!(cancel.status, DeliveryQueueStatus::Sending);
    barrier.add_permits(1);
    pass.await.unwrap();
    assert_eq!(smtp.sent(), 1);
    assert_eq!(
        queue.get(&record.id).await.unwrap().status,
        DeliveryQueueStatus::Sent
    );
}

#[tokio::test]
async fn check_due_marks_an_item_failed_instead_of_sending_when_runtime_policy_forbids_sending() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = config(dir.path());
    config.runtime.allow_send = false;
    let smtp = Arc::new(StubSmtp::default());
    let queue = DeliveryQueueService::new(&config, Arc::clone(&smtp));
    let record = queue
        .enqueue(payload(), &in_ms(-1_000), ScheduledSend, None, None)
        .await
        .unwrap();
    assert_eq!(queue.check_due().await.unwrap().failed, 1);
    assert_eq!(smtp.sent(), 0);
    let after = queue.get(&record.id).await.unwrap();
    assert_eq!(after.status, DeliveryQueueStatus::Failed);
    assert!(after.failure_reason.unwrap().contains("policy"));
}

#[tokio::test]
async fn check_due_marks_an_item_failed_when_restrict_outbound_to_self_blocks_the_recipient() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = config(dir.path());
    config.runtime.restrict_outbound_to_self = true;
    let smtp = Arc::new(StubSmtp::default());
    let queue = DeliveryQueueService::new(&config, Arc::clone(&smtp));
    let record = queue
        .enqueue(payload(), &in_ms(-1_000), ScheduledSend, None, None)
        .await
        .unwrap();
    assert_eq!(queue.check_due().await.unwrap().failed, 1);
    assert_eq!(smtp.sent(), 0);
    let after = queue.get(&record.id).await.unwrap();
    assert!(
        after
            .failure_reason
            .unwrap()
            .contains("RESTRICT_OUTBOUND_TO_SELF")
    );
}

#[tokio::test]
async fn a_sending_record_left_over_from_a_crashed_process_is_never_auto_resent_on_the_next_start()
{
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "delivery-queue.json",
        &json!({ "version": 1, "items": { "stuck-item-1": sending_record("stuck-item-1", None) } }),
    );
    let (queue, smtp) = queue(dir.path(), StubSmtp::default());
    queue.start().await.unwrap();
    queue.stop();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(smtp.sent(), 0, "an unknown outcome is never resent");
    let after = queue.get("stuck-item-1").await.unwrap();
    assert_eq!(after.status, DeliveryQueueStatus::Failed);
    assert!(
        after
            .failure_reason
            .unwrap()
            .contains("Interrupted by a server restart")
    );
}

#[tokio::test]
async fn startup_recovery_leaves_a_sending_record_alone_when_its_owner_pid_is_still_alive() {
    let dir = tempfile::tempdir().unwrap();
    let live = sending_record("live-owner-item-1", Some(std::process::id()));
    write(
        dir.path(),
        "delivery-queue.json",
        &json!({ "version": 1, "items": { "live-owner-item-1": live } }),
    );
    let (queue, smtp) = queue(dir.path(), StubSmtp::default());
    queue.start().await.unwrap();
    queue.stop();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(smtp.sent(), 0);
    assert_eq!(
        queue.get("live-owner-item-1").await.unwrap().status,
        DeliveryQueueStatus::Sending
    );
}

#[tokio::test]
async fn startup_recovery_still_marks_a_sending_record_failed_when_its_owner_pid_is_dead_or_absent()
{
    let dir = tempfile::tempdir().unwrap();
    let mut stale = sending_record("stale-live-pid", Some(std::process::id()));
    stale["claimedAt"] = json!(in_ms(-6 * 60_000));
    write(
        dir.path(),
        "delivery-queue.json",
        &json!({ "version": 1, "items": {
            "dead-owner-item-1": sending_record("dead-owner-item-1", Some(DEAD_PID)),
            "no-owner-item-1": sending_record("no-owner-item-1", None),
            "stale-live-pid": stale,
        } }),
    );
    let (queue, smtp) = queue(dir.path(), StubSmtp::default());
    queue.start().await.unwrap();
    queue.stop();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(smtp.sent(), 0);
    for id in ["dead-owner-item-1", "no-owner-item-1", "stale-live-pid"] {
        assert_eq!(
            queue.get(id).await.unwrap().status,
            DeliveryQueueStatus::Failed,
            "{id}"
        );
    }
}

#[tokio::test]
async fn enqueue_stores_an_optional_source_draft_id_and_omits_it_when_not_given() {
    let dir = tempfile::tempdir().unwrap();
    let (queue, _) = queue(dir.path(), StubSmtp::default());
    let record = queue
        .enqueue(
            payload(),
            &in_ms(60_000),
            ScheduledSend,
            Some("draft-abc-123"),
            None,
        )
        .await
        .unwrap();
    assert_eq!(record.source_draft_id.as_deref(), Some("draft-abc-123"));
    assert_eq!(
        queue.list().await.unwrap()[0].source_draft_id.as_deref(),
        Some("draft-abc-123")
    );
    let undo = queue
        .enqueue(payload(), &in_ms(60_000), UndoSend, None, Some("slug"))
        .await
        .unwrap();
    assert_eq!(undo.source_draft_id, None);
    assert_eq!(
        undo.source_draft_store_slug, None,
        "a slug needs a draft id"
    );
}

#[tokio::test]
async fn check_due_prunes_sent_and_failed_records_past_30_days_but_keeps_recent_ones() {
    let dir = tempfile::tempdir().unwrap();
    let old = in_ms(-31 * 24 * 60 * 60 * 1000);
    let now = in_ms(0);
    write(
        dir.path(),
        "delivery-queue.json",
        &json!({ "version": 1, "items": {
            "old-sent-1": { "id": "old-sent-1", "kind": "undo_send", "createdAt": old, "sendAt": old, "status": "sent", "payload": payload(), "sentAt": old, "sentMessageId": "<old@example.com>" },
            "old-failed-1": { "id": "old-failed-1", "kind": "undo_send", "createdAt": old, "sendAt": old, "status": "failed", "payload": payload(), "failureReason": "old failure" },
            "old-canceled-1": { "id": "old-canceled-1", "kind": "undo_send", "createdAt": old, "sendAt": old, "status": "canceled", "payload": payload() },
            "recent-sent-1": { "id": "recent-sent-1", "kind": "undo_send", "createdAt": now, "sendAt": now, "status": "sent", "payload": payload(), "sentAt": now, "sentMessageId": "<recent@example.com>" },
        } }),
    );
    let (queue, _) = queue(dir.path(), StubSmtp::default());
    queue.check_due().await.unwrap();
    let mut ids: Vec<String> = queue
        .list()
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.id)
        .collect();
    ids.sort();
    assert_eq!(
        ids,
        ["old-canceled-1", "recent-sent-1"],
        "a canceled record is not pruned"
    );
}

#[tokio::test]
async fn a_second_process_writing_the_same_data_dir_is_visible_without_restarting_this_instance() {
    let dir = tempfile::tempdir().unwrap();
    let (a, _) = queue(dir.path(), StubSmtp::default());
    let record = a
        .enqueue(payload(), &in_ms(60_000), ScheduledSend, None, None)
        .await
        .unwrap();
    let (b, _) = queue(dir.path(), StubSmtp::default());
    b.cancel(&record.id).await.unwrap();
    assert_eq!(
        a.get(&record.id).await.unwrap().status,
        DeliveryQueueStatus::Canceled
    );
}

#[tokio::test]
async fn a_scheduled_send_whose_source_draft_lives_in_another_accounts_store_still_sends_and_marks_it_sent()
 {
    let (dir_a, dir_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let store_a = Arc::new(DraftStoreService::new(&config(dir_a.path())));
    let store_b = Arc::new(DraftStoreService::new(&config(dir_b.path())));
    let draft = draft(&store_a, "x@example.com", "S");
    let (queue_b, smtp) = queue(dir_b.path(), StubSmtp::default());
    queue_b.set_draft_store(store_b);
    let resolved = Arc::clone(&store_a);
    queue_b.set_draft_store_resolver(Arc::new(move |slug: &str| {
        (slug == "a").then(|| Arc::clone(&resolved) as Arc<dyn SourceDraftStore>)
    }));
    queue_b
        .enqueue(
            draft_payload(&draft),
            &in_ms(-1_000),
            ScheduledSend,
            Some(&draft.id),
            Some("a"),
        )
        .await
        .unwrap();
    let result = queue_b.check_due().await.unwrap();
    assert_eq!((result.sent, result.failed), (1, 0));
    assert_eq!(smtp.sent(), 1);
    assert_eq!(
        store_a.get_draft(&draft.id).unwrap().status,
        DraftStatus::Sent
    );
}

#[tokio::test]
async fn a_failure_to_persist_sent_after_confirmed_delivery_never_reverts_the_draft_or_marks_the_item_failed()
 {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_owned();
    let mut drafts = FlakyDrafts::new(DraftStoreService::new(&config(dir.path())), 0);
    // The queue cannot write once SMTP has delivered; the disk is back by the time the draft is finalized.
    let restore = path.clone();
    drafts.before_mark_sent = Some(Box::new(move || make_writable(&restore)));
    let drafts = Arc::new(drafts);
    let draft = draft(&drafts.store, "x@example.com", "S");
    let lock_out = path.clone();
    let (queue, smtp) = queue(
        dir.path(),
        StubSmtp {
            after_send: Some(Box::new(move || {
                make_read_only(&lock_out);
            })),
            ..StubSmtp::default()
        },
    );
    queue.set_draft_store(drafts.clone());
    let queued = queue
        .enqueue(
            draft_payload(&draft),
            &in_ms(-1_000),
            ScheduledSend,
            Some(&draft.id),
            None,
        )
        .await
        .unwrap();
    if !make_read_only(&path) {
        return; // running as root: permissions cannot make the write fail
    }
    make_writable(&path);
    let result = queue.check_due().await.unwrap();
    make_writable(&path);
    assert_eq!(smtp.sent(), 1);
    assert_eq!(result.sent, 1);
    let record = queue.get(&queued.id).await.unwrap();
    assert_eq!(
        record.status,
        DeliveryQueueStatus::Sending,
        "not failed: delivery happened"
    );
    assert_eq!(drafts.revert_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        drafts.store.get_draft(&draft.id).unwrap().status,
        DraftStatus::Sent
    );
}

#[tokio::test]
async fn a_timed_out_scheduled_send_leaves_its_draft_locked_so_it_cannot_be_sent_a_second_time() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(DraftStoreService::new(&config(dir.path())));
    let draft = draft(&store, "x@example.com", "S");
    let smtp = Arc::new(StubSmtp {
        delay_ms: 250,
        ..StubSmtp::default()
    });
    let queue = DeliveryQueueService::with_send_timeout(&config(dir.path()), Arc::clone(&smtp), 40);
    queue.set_draft_store(store.clone());
    let queued = queue
        .enqueue(
            draft_payload(&draft),
            &in_ms(-1_000),
            ScheduledSend,
            Some(&draft.id),
            None,
        )
        .await
        .unwrap();
    assert_eq!(queue.check_due().await.unwrap().failed, 1);
    let record = queue.get(&queued.id).await.unwrap();
    assert_eq!(record.status, DeliveryQueueStatus::Failed);
    let reason = record.failure_reason.unwrap();
    assert!(reason.starts_with(&format!(
        "Timed out after 40ms sending queued item {}",
        queued.id
    )));
    assert!(reason.contains("outcome is unknown") && reason.contains("left locked in \"sending\""));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(smtp.sent(), 1, "the send did complete in the background");
    assert_eq!(
        store.get_draft(&draft.id).unwrap().status,
        DraftStatus::Sending
    );
    assert!(store.claim_for_sending(&draft.id).is_err());
}

#[tokio::test]
async fn a_send_that_fails_outright_not_a_timeout_still_returns_its_draft_to_draft() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(DraftStoreService::new(&config(dir.path())));
    let draft = draft(&store, "x@example.com", "S");
    let (queue, _) = queue(dir.path(), StubSmtp::failing());
    queue.set_draft_store(store.clone());
    queue
        .enqueue(
            draft_payload(&draft),
            &in_ms(-1_000),
            ScheduledSend,
            Some(&draft.id),
            None,
        )
        .await
        .unwrap();
    queue.check_due().await.unwrap();
    assert_eq!(
        store.get_draft(&draft.id).unwrap().status,
        DraftStatus::Draft
    );
}

/// A Sent check answering `found`, recording the Message-IDs it was asked about.
fn sent_check(
    found: bool,
) -> (
    pmb_services::delivery_queue::SentCheck,
    Arc<Mutex<Vec<String>>>,
) {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&asked);
    let check: pmb_services::delivery_queue::SentCheck = Arc::new(move |message_id: String| {
        seen.lock().unwrap().push(message_id);
        Box::pin(async move { found })
    });
    (check, asked)
}

#[tokio::test]
async fn a_timed_out_scheduled_send_found_in_sent_is_recorded_sent_with_its_draft() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(DraftStoreService::new(&config(dir.path())));
    let draft = draft(&store, "x@example.com", "S");
    let smtp = Arc::new(StubSmtp {
        delay_ms: 250,
        ..StubSmtp::default()
    });
    let queue = DeliveryQueueService::with_send_timeout(&config(dir.path()), Arc::clone(&smtp), 40);
    queue.set_draft_store(store.clone());
    let (check, asked) = sent_check(true);
    queue.set_sent_check(check);
    let queued = queue
        .enqueue(
            draft_payload(&draft),
            &in_ms(-1_000),
            ScheduledSend,
            Some(&draft.id),
            None,
        )
        .await
        .unwrap();
    assert_eq!(queue.check_due().await.unwrap().sent, 1);
    let record = queue.get(&queued.id).await.unwrap();
    assert_eq!(record.status, DeliveryQueueStatus::Sent);
    assert_eq!(
        store.get_draft(&draft.id).unwrap().status,
        DraftStatus::Sent
    );
    tokio::time::sleep(Duration::from_millis(400)).await;
    // The Message-ID looked for is the one the send carried: made before SMTP.
    let sent_with = smtp.sent.lock().unwrap()[0].message_id.clone().unwrap();
    assert_eq!(*asked.lock().unwrap(), [sent_with]);
}

#[tokio::test]
async fn a_send_dropped_after_its_data_and_not_in_sent_keeps_its_draft_locked() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(DraftStoreService::new(&config(dir.path())));
    let draft = draft(&store, "x@example.com", "S");
    let (queue, smtp) = queue(
        dir.path(),
        StubSmtp {
            fail_unknown: true,
            ..StubSmtp::default()
        },
    );
    queue.set_draft_store(store.clone());
    let (check, asked) = sent_check(false);
    queue.set_sent_check(check);
    let queued = queue
        .enqueue(
            draft_payload(&draft),
            &in_ms(-1_000),
            ScheduledSend,
            Some(&draft.id),
            None,
        )
        .await
        .unwrap();
    assert_eq!(queue.check_due().await.unwrap().failed, 1);
    let reason = queue.get(&queued.id).await.unwrap().failure_reason.unwrap();
    assert!(reason.contains("outcome is unknown"), "{reason}");
    assert_eq!(asked.lock().unwrap().len(), 1);
    assert_eq!(smtp.sent(), 1);
    assert_eq!(
        store.get_draft(&draft.id).unwrap().status,
        DraftStatus::Sending,
        "may have gone out: never sendable again"
    );
}

// ---- draft-send-guards.test.mjs (the queue's parts) -----------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn a_scheduled_send_holding_smtp_mid_flight_blocks_a_concurrent_manual_send_draft() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(DraftStoreService::new(&config(dir.path())));
    let barrier = Arc::new(Semaphore::new(0));
    let (queue, scheduled) = queue(
        dir.path(),
        StubSmtp {
            barrier: Some(Arc::clone(&barrier)),
            ..StubSmtp::default()
        },
    );
    let queue = Arc::new(queue);
    queue.set_draft_store(store.clone());
    let draft = draft(&store, "someone@example.com", "Hi");
    queue
        .enqueue(
            draft_payload(&draft),
            &in_ms(-1_000),
            ScheduledSend,
            Some(&draft.id),
            None,
        )
        .await
        .unwrap();
    let pass = tokio::spawn({
        let queue = Arc::clone(&queue);
        async move { queue.check_due().await.unwrap() }
    });
    let mut waited = 0;
    while store.get_draft(&draft.id).unwrap().status != DraftStatus::Sending {
        assert!(waited < 5000, "the scheduled send never claimed the draft");
        tokio::time::sleep(Duration::from_millis(5)).await;
        waited += 5;
    }
    let manual = StubSmtp::default();
    let error = send_draft(&store, &manual, &draft.id).await.unwrap_err();
    assert!(
        error.to_string().contains("not sendable") || error.to_string().contains("already sent"),
        "{error}"
    );
    barrier.add_permits(1);
    assert_eq!(pass.await.unwrap().sent, 1);
    assert_eq!(scheduled.calls.load(Ordering::SeqCst), 1);
    assert_eq!(manual.calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        store.get_draft(&draft.id).unwrap().status,
        DraftStatus::Sent
    );
}

#[tokio::test]
async fn a_scheduled_send_that_fires_marks_the_source_draft_sent_and_a_later_manual_send_draft_throws()
 {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(DraftStoreService::new(&config(dir.path())));
    let (queue, smtp) = queue(
        dir.path(),
        StubSmtp {
            delay_ms: 5,
            ..StubSmtp::default()
        },
    );
    queue.set_draft_store(store.clone());
    let draft = draft(&store, "someone@example.com", "Hi");
    queue
        .enqueue(
            draft_payload(&draft),
            &in_ms(-1_000),
            ScheduledSend,
            Some(&draft.id),
            None,
        )
        .await
        .unwrap();
    let result = queue.check_due().await.unwrap();
    assert_eq!((result.sent, result.failed), (1, 0));
    assert_eq!(
        store.get_draft(&draft.id).unwrap().status,
        DraftStatus::Sent
    );
    let error = send_draft(&store, &smtp, &draft.id).await.unwrap_err();
    assert!(error.to_string().contains("already sent"));
    assert_eq!(smtp.calls.load(Ordering::SeqCst), 1);
}

async fn mark_sent_case(
    failures: usize,
) -> (
    Arc<FlakyDrafts>,
    DraftRecord,
    Arc<StubSmtp>,
    pmb_services::delivery_queue::CheckDueResult,
) {
    let dir = tempfile::tempdir().unwrap();
    let drafts = Arc::new(FlakyDrafts::new(
        DraftStoreService::new(&config(dir.path())),
        failures,
    ));
    let (queue, smtp) = queue(
        dir.path(),
        StubSmtp {
            delay_ms: 5,
            ..StubSmtp::default()
        },
    );
    queue.set_draft_store(drafts.clone());
    let draft = draft(&drafts.store, "someone@example.com", "Hi");
    queue
        .enqueue(
            draft_payload(&draft),
            &in_ms(-1_000),
            ScheduledSend,
            Some(&draft.id),
            None,
        )
        .await
        .unwrap();
    let result = queue.check_due().await.unwrap();
    std::mem::forget(dir); // the draft store reads from it after return
    (drafts, draft, smtp, result)
}

#[tokio::test]
async fn a_mark_sent_failure_that_recovers_on_retry_still_counts_as_sent_and_never_reverts_the_draft()
 {
    let (drafts, draft, smtp, result) = mark_sent_case(1).await;
    assert_eq!((result.sent, result.failed), (1, 0));
    assert_eq!(drafts.revert_calls.load(Ordering::SeqCst), 0);
    assert!(
        drafts.mark_sent_calls.load(Ordering::SeqCst) > 1,
        "markSent was retried"
    );
    assert_ne!(
        drafts.store.get_draft(&draft.id).unwrap().status,
        DraftStatus::Draft
    );
    assert!(send_draft(&drafts.store, &smtp, &draft.id).await.is_err());
    assert_eq!(smtp.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn mark_sent_failing_on_every_retry_leaves_the_draft_in_sending_still_counted_as_sent() {
    let (drafts, draft, smtp, result) = mark_sent_case(usize::MAX).await;
    assert_eq!((result.sent, result.failed), (1, 0));
    assert_eq!(drafts.revert_calls.load(Ordering::SeqCst), 0);
    assert_eq!(drafts.mark_sent_calls.load(Ordering::SeqCst), 3);
    assert_eq!(
        drafts.store.get_draft(&draft.id).unwrap().status,
        DraftStatus::Sending
    );
    let error = send_draft(&drafts.store, &smtp, &draft.id)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("not sendable"), "{error}");
    assert_eq!(smtp.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn smtp_and_mark_sent_both_succeeding_finalize_the_draft() {
    let (drafts, draft, smtp, result) = mark_sent_case(0).await;
    assert_eq!((result.sent, result.failed), (1, 0));
    assert_eq!(
        drafts.store.get_draft(&draft.id).unwrap().status,
        DraftStatus::Sent
    );
    assert_eq!(smtp.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn an_smtp_failure_still_reverts_the_draft_and_is_counted_as_failed() {
    let dir = tempfile::tempdir().unwrap();
    let drafts = Arc::new(FlakyDrafts::new(
        DraftStoreService::new(&config(dir.path())),
        0,
    ));
    let (queue, _) = queue(
        dir.path(),
        StubSmtp {
            delay_ms: 5,
            fail: true,
            ..StubSmtp::default()
        },
    );
    queue.set_draft_store(drafts.clone());
    let draft = draft(&drafts.store, "someone@example.com", "Hi");
    queue
        .enqueue(
            draft_payload(&draft),
            &in_ms(-1_000),
            ScheduledSend,
            Some(&draft.id),
            None,
        )
        .await
        .unwrap();
    let result = queue.check_due().await.unwrap();
    assert_eq!((result.sent, result.failed), (0, 1));
    assert_eq!(
        drafts.store.get_draft(&draft.id).unwrap().status,
        DraftStatus::Draft
    );
}

#[tokio::test]
async fn a_scheduled_send_whose_draft_was_already_claimed_is_skipped_without_smtp() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(DraftStoreService::new(&config(dir.path())));
    let (queue, smtp) = queue(dir.path(), StubSmtp::default());
    queue.set_draft_store(store.clone());
    let draft = draft(&store, "someone@example.com", "Hi");
    let queued = queue
        .enqueue(
            draft_payload(&draft),
            &in_ms(-1_000),
            ScheduledSend,
            Some(&draft.id),
            None,
        )
        .await
        .unwrap();
    store.claim_for_sending(&draft.id).unwrap();
    assert_eq!(queue.check_due().await.unwrap().failed, 1);
    assert_eq!(smtp.calls.load(Ordering::SeqCst), 0);
    let record = queue.get(&queued.id).await.unwrap();
    assert!(
        record
            .failure_reason
            .unwrap()
            .starts_with("Skipped: the source draft was already sent")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn two_concurrent_scheduled_send_enqueues_for_the_same_draft_only_one_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let store = DraftStoreService::new(&config(dir.path()));
    let (queue, _) = queue(dir.path(), StubSmtp::default());
    let draft = draft(&store, "someone@example.com", "Hi");
    let send_at = in_ms(60_000);
    let (a, b) = tokio::join!(
        queue.enqueue(
            draft_payload(&draft),
            &send_at,
            ScheduledSend,
            Some(&draft.id),
            None
        ),
        queue.enqueue(
            draft_payload(&draft),
            &send_at,
            ScheduledSend,
            Some(&draft.id),
            None
        ),
    );
    let errors: Vec<String> = [&a, &b]
        .iter()
        .filter_map(|r| r.as_ref().err().map(ToString::to_string))
        .collect();
    assert_eq!(errors.len(), 1, "exactly one enqueue is refused");
    assert!(errors[0].starts_with("This draft already has a pending scheduled send (id "));
    let pending = |records: Vec<pmb_core::types::DeliveryQueueRecord>| {
        records
            .into_iter()
            .filter(|r| {
                r.source_draft_id.as_deref() == Some(&draft.id)
                    && r.status == DeliveryQueueStatus::Pending
            })
            .count()
    };
    assert_eq!(pending(queue.list().await.unwrap()), 1);
    assert_eq!(queue.check_due().await.unwrap().sent, 0);
    assert_eq!(pending(queue.list().await.unwrap()), 1);
}

#[tokio::test]
async fn scheduled_sends_for_two_drafts_and_undo_send_enqueues_all_succeed() {
    let dir = tempfile::tempdir().unwrap();
    let store = DraftStoreService::new(&config(dir.path()));
    let (queue, _) = queue(dir.path(), StubSmtp::default());
    let one = draft(&store, "one@example.com", "One");
    let two = draft(&store, "two@example.com", "Two");
    let send_at = in_ms(60_000);
    let r1 = queue
        .enqueue(
            draft_payload(&one),
            &send_at,
            ScheduledSend,
            Some(&one.id),
            None,
        )
        .await
        .unwrap();
    let r2 = queue
        .enqueue(
            draft_payload(&two),
            &send_at,
            ScheduledSend,
            Some(&two.id),
            None,
        )
        .await
        .unwrap();
    assert_ne!(r1.id, r2.id);
    let u1 = queue
        .enqueue(payload(), &in_ms(5_000), UndoSend, None, None)
        .await
        .unwrap();
    let u2 = queue
        .enqueue(payload(), &in_ms(5_000), UndoSend, None, None)
        .await
        .unwrap();
    assert_ne!(u1.id, u2.id);
    let pending = queue
        .list()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.status == DeliveryQueueStatus::Pending)
        .count();
    assert_eq!(pending, 4);
}

// ---- account-identity, json-store-read-errors, events -----------------------------------------------------------

#[tokio::test]
async fn the_queue_refuses_a_data_dir_of_another_account_and_never_sends_its_pending_items() {
    let dir = tempfile::tempdir().unwrap();
    let (a, _) = queue(dir.path(), StubSmtp::default());
    a.enqueue(payload(), &in_ms(-1_000), ScheduledSend, None, None)
        .await
        .unwrap();
    let smtp = Arc::new(StubSmtp::default());
    let b = DeliveryQueueService::new(
        &config_for(dir.path(), "other@example.com", 1143, 1025),
        Arc::clone(&smtp),
    );
    for error in [
        b.list().await.unwrap_err(),
        b.check_due().await.unwrap_err(),
    ] {
        assert!(matches!(error, ServiceError::Identity(_)), "{error}");
        assert!(error.to_string().contains("other@example.com"));
    }
    assert_eq!(smtp.sent(), 0);
}

#[cfg(unix)]
#[tokio::test]
async fn a_queue_file_that_cannot_be_read_is_an_error_and_is_left_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("delivery-queue.json");
    let valid = r#"{"version":1,"items":{}}"#;
    std::fs::write(&path, valid).unwrap();
    std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o000)).unwrap();
    if std::fs::read(&path).is_ok() {
        return; // root
    }
    let (queue, _) = queue(dir.path(), StubSmtp::default());
    let error = queue.list().await.unwrap_err();
    std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    assert!(error.to_string().contains("ermission denied"), "{error}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), valid);
    assert!(!std::fs::read_dir(dir.path()).unwrap().any(|e| {
        e.unwrap()
            .file_name()
            .to_string_lossy()
            .contains(".corrupt")
    }));
}

#[tokio::test]
async fn invalid_queue_json_is_backed_up_and_replaced_by_an_empty_store() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("delivery-queue.json"), "{ not json").unwrap();
    let (queue, _) = queue(dir.path(), StubSmtp::default());
    assert!(queue.list().await.unwrap().is_empty());
    let backups: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("delivery-queue.json.corrupt"))
        .collect();
    assert_eq!(backups.len(), 1);
    assert_eq!(
        std::fs::read_to_string(dir.path().join(&backups[0])).unwrap(),
        "{ not json"
    );
}

#[tokio::test]
async fn the_queue_reports_what_it_sent_and_what_failed_to_the_event_sink() {
    let dir = tempfile::tempdir().unwrap();
    struct BadSubject;
    impl Mailer for BadSubject {
        async fn send_email(&self, input: &SendEmailInput) -> pmb_mail::Result<SendResult> {
            if input.subject == "bad" {
                return Err(MailError::failed("SMTP send failed"));
            }
            Ok(SendResult {
                message_id: "<m@x>".into(),
                accepted: input.to.clone(),
                ..SendResult::default()
            })
        }
    }
    let queue = DeliveryQueueService::new(&config(dir.path()), Arc::new(BadSubject));
    let events: Arc<Mutex<Vec<NewEvent>>> = Arc::default();
    let sink = Arc::clone(&events);
    queue.set_event_sink(Arc::new(move |event| sink.lock().unwrap().push(event)));
    let mail = |subject: &str| SendEmailInput {
        to: vec!["a@example.com".into()],
        subject: subject.into(),
        body: "b".into(),
        ..SendEmailInput::default()
    };
    let ok = queue
        .enqueue(mail("good"), &in_ms(-1_000), ScheduledSend, None, None)
        .await
        .unwrap();
    let bad = queue
        .enqueue(mail("bad"), &in_ms(-1_000), ScheduledSend, None, None)
        .await
        .unwrap();
    queue.check_due().await.unwrap();
    let mut seen: Vec<(String, String, String, Option<String>, String)> = events
        .lock()
        .unwrap()
        .iter()
        .map(|e| {
            (
                e.event_type.as_str().to_owned(),
                e.ref_id.clone().unwrap(),
                e.subject.clone().unwrap(),
                e.detail.clone(),
                e.key.clone().unwrap(),
            )
        })
        .collect();
    seen.sort();
    assert_eq!(
        seen,
        [
            (
                "send.failed".into(),
                bad.id.clone(),
                "bad".into(),
                Some("SMTP send failed".into()),
                format!("send.failed:{}", bad.id)
            ),
            (
                "send.sent".into(),
                ok.id.clone(),
                "good".into(),
                None,
                format!("send.sent:{}", ok.id)
            ),
        ]
    );
}

// ---- crash-and-multiprocess: SIGKILL while SMTP is in flight ----------------------------------------------------

const CHILD_DIR: &str = "PMB_QUEUE_CRASH_CHILD_DIR";

/// Only run by `sigkill_while_smtp_is_in_flight...` in a child process: claims a due send, starts "SMTP", hangs.
#[tokio::test]
#[ignore = "child process of the SIGKILL test"]
async fn crash_child_send_hang() {
    let Ok(dir) = std::env::var(CHILD_DIR) else {
        return;
    };
    let dir = Path::new(&dir).to_owned();
    struct Hang(std::path::PathBuf);
    impl Mailer for Hang {
        async fn send_email(&self, _: &SendEmailInput) -> pmb_mail::Result<SendResult> {
            std::fs::write(
                self.0.join("smtp-in-flight"),
                std::process::id().to_string(),
            )
            .unwrap();
            std::future::pending().await
        }
    }
    let store = Arc::new(DraftStoreService::new(&config(&dir)));
    let draft = draft(&store, "x@example.com", "S");
    let queue = DeliveryQueueService::new(&config(&dir), Arc::new(Hang(dir.clone())));
    queue.set_draft_store(store);
    queue
        .enqueue(
            draft_payload(&draft),
            &in_ms(-1_000),
            ScheduledSend,
            Some(&draft.id),
            None,
        )
        .await
        .unwrap();
    std::fs::write(dir.join("draft-id"), &draft.id).unwrap();
    let _ = queue.check_due().await;
}

#[tokio::test]
async fn sigkill_while_smtp_is_in_flight_the_restart_never_resends_and_reports_an_unknown_outcome()
{
    let dir = tempfile::tempdir().unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "crash_child_send_hang",
            "--ignored",
            "--test-threads=1",
        ])
        .env(CHILD_DIR, dir.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut waited = 0;
    while !dir.path().join("smtp-in-flight").exists() {
        assert!(waited < 20_000, "the child never reached SMTP");
        tokio::time::sleep(Duration::from_millis(20)).await;
        waited += 20;
    }
    child.kill().unwrap();
    child.wait().unwrap();

    let store = Arc::new(DraftStoreService::new(&config(dir.path())));
    let (queue, smtp) = queue(dir.path(), StubSmtp::default());
    queue.set_draft_store(store.clone());
    queue.start().await.unwrap();
    queue.stop();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        smtp.calls.load(Ordering::SeqCst),
        0,
        "an interrupted send is never resent"
    );
    let records = queue.list().await.unwrap();
    assert_eq!(records[0].status, DeliveryQueueStatus::Failed);
    let reason = records[0].failure_reason.clone().unwrap();
    assert!(reason.contains("outcome is unknown") && reason.contains("Sent folder"));
    let draft_id = std::fs::read_to_string(dir.path().join("draft-id")).unwrap();
    assert_eq!(
        store.get_draft(&draft_id).unwrap().status,
        DraftStatus::Sending
    );
    assert!(store.claim_for_sending(&draft_id).is_err());
}

// ---- the real SmtpService and the reference's file ------------------------------------------------------------

#[tokio::test]
async fn a_due_item_goes_out_through_smtp_service_to_a_fake_smtp_server() {
    use pmb_mail::testing::fake_smtp::{FakeSmtpOptions, start_fake_smtp};
    let server = start_fake_smtp(FakeSmtpOptions::default()).await;
    let dir = tempfile::tempdir().unwrap();
    let config = config_for(dir.path(), "owner@example.com", 1143, server.port);
    let queue = DeliveryQueueService::new(&config, Arc::new(SmtpService::new(config.clone())));
    let record = queue
        .enqueue(payload(), &in_ms(-1_000), UndoSend, None, None)
        .await
        .unwrap();
    let result = queue.check_due().await.unwrap();
    assert_eq!((result.sent, result.failed), (1, 0));
    let received = server.received();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].rcpt, ["victim@example.com"]);
    let after = queue.get(&record.id).await.unwrap();
    assert_eq!(after.status, DeliveryQueueStatus::Sent);
    assert!(after.sent_message_id.unwrap().starts_with('<'));
}

// tests/fixtures/delivery-queue/gen.mjs: a pending, a sent, a failed and a canceled item, unknown keys added.
#[tokio::test]
async fn a_queue_written_by_the_reference_loads_and_survives_a_rust_write() {
    let dir = tempfile::tempdir().unwrap();
    let text = fixture("delivery-queue", "delivery-queue.json");
    std::fs::write(dir.path().join("delivery-queue.json"), &text).unwrap();
    let original: Value = serde_json::from_str(&text).unwrap();
    let (queue, _) = queue(dir.path(), StubSmtp::default());
    let records = queue.list().await.unwrap();
    assert_eq!(records.len(), 4, "every record parses");
    let pending = records
        .iter()
        .find(|r| r.status == DeliveryQueueStatus::Pending)
        .unwrap();
    assert_eq!(pending.payload.subject, "Zażółć 😀");
    assert_eq!(
        pending.source_draft_store_slug.as_deref(),
        Some("other-account")
    );
    assert_eq!(
        pending.payload.attachments.as_ref().unwrap()[0].filename,
        "a.txt"
    );
    assert!(
        records
            .iter()
            .any(|r| r.status == DeliveryQueueStatus::Sent && r.owner_pid.is_some())
    );

    queue.cancel(&pending.id).await.unwrap();
    let mut expected = original.clone();
    expected["items"][&pending.id]["status"] = json!("canceled");
    assert_eq!(
        read_json(dir.path(), "delivery-queue.json"),
        expected,
        "only the status changed"
    );
    let written = read_json(dir.path(), "delivery-queue.json");
    let keys: Vec<&String> = written.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["version", "items", "futureTopLevel"]);
    let item_keys =
        |v: &Value| -> Vec<String> { v["items"].as_object().unwrap().keys().cloned().collect() };
    assert_eq!(
        item_keys(&written),
        item_keys(&original),
        "record order kept"
    );
}
