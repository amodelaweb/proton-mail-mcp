//! The local send queue (`delivery-queue.json`) shared by undo-send (seconds-long hold) and scheduled send (minutes to
//! days out). A queued item only fires while a server process is alive: one that was due while nothing ran fires at
//! the next start (`start` runs a catch-up pass), not at the requested time. Best effort, tied to the app being open.
//!
//! Every item is claimed (`pending` -> `sending`, tagged with this process's pid and the time) under the file lock
//! before it is sent, so a cancel or a second pass racing it sees `sending` and leaves it alone. A `sending` record
//! whose outcome is unknown (its process died, or the send timed out) is never sent again automatically.

use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use pmb_core::dates::parse_js_date;
use pmb_core::file_lock::is_process_alive;
use pmb_core::js::{now_iso, now_millis};
use pmb_core::logger::logger;
use pmb_core::runtime_policy::{ensure_outbound_recipients_allowed, ensure_send_allowed};
use pmb_core::types::{
    DeliveryQueueKind, DeliveryQueueRecord, DeliveryQueueStatus, DraftRecord, DraftSendResult,
    ProtonMailConfig, SendEmailInput,
};
use pmb_mail::SmtpService;
use pmb_mail::smtp::{SendResult, new_message_id, send_outcome_is_unknown};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::draft_store::DraftStoreService;
use crate::error::{Result, ServiceError};
use crate::event_log::{EventType, NewEvent};
use crate::store::{ItemsFile, blocking};

const SOURCE: &str = "DeliveryQueueService";
const SEND_ITEM_TIMEOUT_MS: u64 = 30_000;
// A sent/failed record is kept this long, then pruned by check_due: nothing else ever removes one.
const TERMINAL_RECORD_RETENTION_MS: i64 = 30 * 24 * 60 * 60 * 1000;
// A claim older than this is abandoned even when its owner pid looks alive: the pid may have been reused by an
// unrelated process. A live owner resolves "sending" well within it.
const RECOVERY_STALE_MS: i64 = 5 * 60 * 1000;
const CHECK_INTERVAL: Duration = Duration::from_millis(15_000);
const PERSIST_SENT_ATTEMPTS: usize = 3;
const MARK_SENT_ATTEMPTS: usize = 3;

/// Where a send that went out or failed (and a snooze that woke or gave up) is reported: the account's event log.
pub type EventSink = Arc<dyn Fn(NewEvent) + Send + Sync>;

/// What sends a queued item: `SmtpService`, or a stand-in in tests.
/// Whether a message is in the account's Sent folder, by Message-ID (bounded by the caller): how a send whose outcome
/// SMTP left unknown is told apart from one that never went out.
pub type SentCheck = Arc<dyn Fn(String) -> futures::future::BoxFuture<'static, bool> + Send + Sync>;

pub trait Mailer: Send + Sync + 'static {
    fn send_email(
        &self,
        input: &SendEmailInput,
    ) -> impl Future<Output = pmb_mail::Result<SendResult>> + Send;
}

impl Mailer for SmtpService {
    fn send_email(
        &self,
        input: &SendEmailInput,
    ) -> impl Future<Output = pmb_mail::Result<SendResult>> + Send {
        SmtpService::send_email(self, input)
    }
}

/// The draft a scheduled send came from: claimed before SMTP, marked sent after, returned to "draft" when the send
/// failed outright. `DraftStoreService`, or a stand-in in tests.
pub trait SourceDraftStore: Send + Sync {
    fn claim_for_sending(&self, id: &str) -> Result<DraftRecord>;
    fn mark_sent(&self, id: &str, result: DraftSendResult) -> Result<DraftRecord>;
    fn revert_sending(&self, id: &str) -> Result<()>;
}

impl SourceDraftStore for DraftStoreService {
    fn claim_for_sending(&self, id: &str) -> Result<DraftRecord> {
        DraftStoreService::claim_for_sending(self, id)
    }
    fn mark_sent(&self, id: &str, result: DraftSendResult) -> Result<DraftRecord> {
        DraftStoreService::mark_sent(self, id, result)
    }
    fn revert_sending(&self, id: &str) -> Result<()> {
        DraftStoreService::revert_sending(self, id)
    }
}

/// Finds the draft store of another account by its slug (`sourceDraftStoreSlug`).
pub type DraftStoreResolver = Arc<dyn Fn(&str) -> Option<Arc<dyn SourceDraftStore>> + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CancelSendResult {
    pub id: String,
    pub canceled: bool,
    pub status: DeliveryQueueStatus,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct CheckDueResult {
    pub sent: u32,
    pub failed: u32,
}

/// Whether a claim (`sending` / `waking`) belongs to a process that is gone: no pid at all (a record from before the
/// field existed), a pid that is confirmed dead, or a claim older than `stale_ms` (pid reuse).
pub(crate) fn is_abandoned_claim(
    owner_pid: Option<u32>,
    reference_timestamp: &str,
    now: i64,
    stale_ms: i64,
) -> bool {
    let Some(pid) = owner_pid else {
        return true;
    };
    if is_process_alive(pid) == Some(false) {
        return true;
    }
    // An unreadable timestamp is NaN in the reference: never older than anything.
    parse_js_date(reference_timestamp).is_some_and(|at| now - at.timestamp_millis() > stale_ms)
}

/// `Date.parse(value) <= now`; false for an unreadable date.
pub(crate) fn is_at_or_before(value: &str, now: i64) -> bool {
    parse_js_date(value).is_some_and(|at| at.timestamp_millis() <= now)
}

fn recipients(payload: &SendEmailInput) -> Vec<String> {
    payload
        .to
        .iter()
        .chain(payload.cc.iter().flatten())
        .chain(payload.bcc.iter().flatten())
        .cloned()
        .collect()
}

fn status_value(status: DeliveryQueueStatus) -> Value {
    json!(status)
}

fn send_failed_event(id: &str, subject: &str, detail: &str) -> NewEvent {
    NewEvent {
        ref_id: Some(id.to_owned()),
        subject: Some(subject.to_owned()),
        detail: Some(detail.to_owned()),
        key: Some(format!("send.failed:{id}")),
        ..NewEvent::new(EventType::SendFailed)
    }
}

struct Inner<M> {
    config: ProtonMailConfig,
    smtp: Arc<M>,
    file: Arc<ItemsFile>,
    send_timeout_ms: u64,
    started: AtomicBool,
    epoch: AtomicU64,
    stopped: Notify,
    sink: RwLock<Option<EventSink>>,
    draft_store: RwLock<Option<Arc<dyn SourceDraftStore>>>,
    resolver: RwLock<Option<DraftStoreResolver>>,
    sent_check: RwLock<Option<SentCheck>>,
}

pub struct DeliveryQueueService<M: Mailer = SmtpService> {
    inner: Arc<Inner<M>>,
}

impl<M: Mailer> DeliveryQueueService<M> {
    pub fn new(config: &ProtonMailConfig, smtp: Arc<M>) -> Self {
        Self::with_send_timeout(config, smtp, SEND_ITEM_TIMEOUT_MS)
    }

    /// `sendTimeoutMs`: how long one send may take before its outcome is reported as unknown (default 30 s).
    pub fn with_send_timeout(
        config: &ProtonMailConfig,
        smtp: Arc<M>,
        send_timeout_ms: u64,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                file: Arc::new(ItemsFile::new(
                    &config.data_dir,
                    "delivery-queue.json",
                    &config.smtp.username,
                    SOURCE,
                )),
                config: config.clone(),
                smtp,
                send_timeout_ms,
                started: AtomicBool::new(false),
                epoch: AtomicU64::new(0),
                stopped: Notify::new(),
                sink: RwLock::new(None),
                draft_store: RwLock::new(None),
                resolver: RwLock::new(None),
                sent_check: RwLock::new(None),
            }),
        }
    }

    /// Where a send that went out or failed is reported (the account's event log).
    pub fn set_event_sink(&self, sink: EventSink) {
        *self
            .inner
            .sink
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(sink);
    }

    /// The store whose draft a scheduled send is marked sent in, so the draft does not stay "draft" after delivery.
    pub fn set_draft_store(&self, store: Arc<dyn SourceDraftStore>) {
        *self
            .inner
            .draft_store
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(store);
    }

    /// How a send whose outcome is unknown is looked for in Sent before it is reported (none: reported unknown).
    pub fn set_sent_check(&self, check: SentCheck) {
        *self
            .inner
            .sent_check
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(check);
    }

    /// For records whose source draft lives in another account's store (`sourceDraftStoreSlug`).
    pub fn set_draft_store_resolver(&self, resolver: DraftStoreResolver) {
        *self
            .inner
            .resolver
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(resolver);
    }

    /// Resolves the `sending` records of processes that died mid-send (never resending them), then runs a catch-up
    /// pass in the background and one every 15 seconds until `stop`. Needs a tokio runtime.
    pub async fn start(&self) -> Result<()> {
        let inner = &self.inner;
        if inner.started.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let epoch = inner.epoch.fetch_add(1, Ordering::SeqCst) + 1;
        // Before the catch-up pass can touch anything, so an unknown outcome is never guessed at and sent twice.
        inner.recover_interrupted_sends().await?;
        let catch_up = Arc::clone(inner);
        tokio::spawn(async move {
            if let Err(error) = catch_up.check_due().await {
                log_check_due_failure(&error);
            }
        });
        let ticker = Arc::clone(inner);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = tokio::time::sleep(CHECK_INTERVAL) => {}
                    () = ticker.stopped.notified() => {}
                }
                if !ticker.started.load(Ordering::SeqCst)
                    || ticker.epoch.load(Ordering::SeqCst) != epoch
                {
                    return;
                }
                // A failing pass (e.g. a lock timeout) is logged; the next tick still comes.
                if let Err(error) = ticker.check_due().await {
                    log_check_due_failure(&error);
                }
            }
        });
        Ok(())
    }

    /// Stops the periodic pass. A pass already sending finishes.
    pub fn stop(&self) {
        self.inner.started.store(false, Ordering::SeqCst);
        self.inner.epoch.fetch_add(1, Ordering::SeqCst);
        self.inner.stopped.notify_waiters();
    }

    pub async fn enqueue(
        &self,
        payload: SendEmailInput,
        send_at: &str,
        kind: DeliveryQueueKind,
        source_draft_id: Option<&str>,
        source_draft_store_slug: Option<&str>,
    ) -> Result<DeliveryQueueRecord> {
        let source_draft_id = source_draft_id
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        let record = DeliveryQueueRecord {
            id: uuid::Uuid::new_v4().to_string(),
            kind,
            created_at: now_iso(),
            send_at: send_at.to_owned(),
            status: DeliveryQueueStatus::Pending,
            payload,
            sent_at: None,
            sent_message_id: None,
            failure_reason: None,
            source_draft_store_slug: source_draft_id.as_ref().and(
                source_draft_store_slug
                    .filter(|slug| !slug.is_empty())
                    .map(str::to_owned),
            ),
            source_draft_id,
            owner_pid: None,
            claimed_at: None,
        };
        let file = Arc::clone(&self.inner.file);
        let stored = record.clone();
        blocking(move || {
            file.locked(|store| {
                // Checked under the same lock as the write: two schedule_draft calls racing for one draft cannot both
                // see "nothing pending" and enqueue it twice.
                if let Some(draft_id) = &stored.source_draft_id
                    && let Some(existing) = store.items.values().find(|item| {
                        item.get("sourceDraftId").and_then(Value::as_str) == Some(draft_id)
                            && item.get("status").and_then(Value::as_str) == Some("pending")
                    })
                {
                    let text = |key: &str| {
                        existing.get(key).and_then(Value::as_str).unwrap_or_default().to_owned()
                    };
                    return Err(ServiceError::message(format!(
                        "This draft already has a pending scheduled send (id {}, sendAt {}). Scheduling it again would deliver it twice. Cancel the existing one with cancel_send first if you want a different sendAt.",
                        text("id"),
                        text("sendAt")
                    )));
                }
                store.insert(&stored.id, &stored)?;
                file.save(store)
            })
        })
        .await?;
        Ok(record)
    }

    pub async fn cancel(&self, id: &str) -> Result<CancelSendResult> {
        let file = Arc::clone(&self.inner.file);
        let id = id.to_owned();
        blocking(move || {
            file.locked(|store| {
                let Some(record) = store.record::<DeliveryQueueRecord>(&id) else {
                    return Err(not_found(&id));
                };
                if record.status != DeliveryQueueStatus::Pending {
                    return Ok(CancelSendResult {
                        id,
                        canceled: false,
                        status: record.status,
                    });
                }
                store.set(&id, "status", status_value(DeliveryQueueStatus::Canceled));
                file.save(store)?;
                Ok(CancelSendResult {
                    id,
                    canceled: true,
                    status: DeliveryQueueStatus::Canceled,
                })
            })
        })
        .await
    }

    pub async fn get(&self, id: &str) -> Result<DeliveryQueueRecord> {
        self.inner.get(id).await
    }

    /// Newest first.
    pub async fn list(&self) -> Result<Vec<DeliveryQueueRecord>> {
        self.inner.list().await
    }

    /// Sends every pending item whose sendAt has passed, then prunes old finished records. Safe to run repeatedly and
    /// concurrently with another pass or a cancel: only the caller that claims an item sends it.
    pub async fn check_due(&self) -> Result<CheckDueResult> {
        self.inner.check_due().await
    }
}

impl<M: Mailer> Drop for DeliveryQueueService<M> {
    fn drop(&mut self) {
        self.stop();
    }
}

fn not_found(id: &str) -> ServiceError {
    ServiceError::message(format!("Queued send not found for id {id}"))
}

fn log_check_due_failure(error: &ServiceError) {
    logger().error(
        "checkDue failed",
        SOURCE,
        Some(json!({ "error": error.to_string() })),
    );
}

impl<M: Mailer> Inner<M> {
    fn emit(&self, event: NewEvent) {
        let sink = self
            .sink
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(sink) = sink {
            sink(event);
        }
    }

    fn source_draft_store_for(
        &self,
        record: &DeliveryQueueRecord,
    ) -> Option<Arc<dyn SourceDraftStore>> {
        let own = self
            .draft_store
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let resolver = self
            .resolver
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match (&record.source_draft_store_slug, resolver) {
            (Some(slug), Some(resolver)) => resolver(slug).or(own),
            _ => own,
        }
    }

    async fn get(&self, id: &str) -> Result<DeliveryQueueRecord> {
        let file = Arc::clone(&self.file);
        let id = id.to_owned();
        blocking(move || file.load()?.record(&id).ok_or_else(|| not_found(&id))).await
    }

    async fn list(&self) -> Result<Vec<DeliveryQueueRecord>> {
        let file = Arc::clone(&self.file);
        let mut records: Vec<DeliveryQueueRecord> =
            blocking(move || Ok(file.load()?.records())).await?;
        records.sort_by(|left, right| right.created_at.cmp(&left.created_at));
        Ok(records)
    }

    /// Runs `f` under the file lock, off the runtime.
    async fn locked<T: Send + 'static>(
        self: &Arc<Self>,
        f: impl FnOnce(&Self, &mut crate::store::Items) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let this = Arc::clone(self);
        blocking(move || this.file.locked(|store| f(&this, store))).await
    }

    async fn check_due(self: &Arc<Self>) -> Result<CheckDueResult> {
        let now = now_millis();
        let due: Vec<String> = self
            .list()
            .await?
            .into_iter()
            .filter(|item| {
                item.status == DeliveryQueueStatus::Pending && is_at_or_before(&item.send_at, now)
            })
            .map(|item| item.id)
            .collect();

        let mut result = CheckDueResult::default();
        for id in due {
            let claim_id = id.clone();
            let claimed = self
                .locked(move |this, store| {
                    let Some(record) = store.record::<DeliveryQueueRecord>(&claim_id) else {
                        return Ok(None);
                    };
                    if record.status != DeliveryQueueStatus::Pending {
                        return Ok(None);
                    }
                    let claimed_at = now_iso();
                    store.set(
                        &claim_id,
                        "status",
                        status_value(DeliveryQueueStatus::Sending),
                    );
                    // Tagged with this process, so another process's startup recovery leaves a live send alone.
                    store.set(&claim_id, "ownerPid", json!(std::process::id()));
                    store.set(&claim_id, "claimedAt", json!(claimed_at));
                    this.file.save(store)?;
                    Ok(store.record::<DeliveryQueueRecord>(&claim_id))
                })
                .await?;
            let Some(claimed) = claimed else {
                continue;
            };
            if self.send_claimed(&id, claimed).await? {
                result.sent += 1;
            } else {
                result.failed += 1;
            }
        }

        // Once per pass, after processing, and only written when something was pruned.
        self.locked(|this, store| {
            if prune_old_records(store) {
                this.file.save(store)?;
            }
            Ok(())
        })
        .await?;
        Ok(result)
    }

    /// Sends one claimed item; true when it was delivered.
    async fn send_claimed(
        self: &Arc<Self>,
        id: &str,
        claimed: DeliveryQueueRecord,
    ) -> Result<bool> {
        // The source draft is claimed BEFORE SMTP, as send_draft does, so the two paths race on one lock instead of
        // both sending.
        let draft_store = self.source_draft_store_for(&claimed);
        let mut claimed_draft: Option<DraftRecord> = None;
        if let (Some(draft_id), Some(store)) =
            (claimed.source_draft_id.clone(), draft_store.clone())
        {
            match blocking(move || store.claim_for_sending(&draft_id)).await {
                Ok(draft) => claimed_draft = Some(draft),
                Err(draft_claim_error) => {
                    // Another path (most likely a manual send_draft) claimed or sent the draft first: sending now
                    // would duplicate it. There is no "skipped" status; "failed" with a reason that says so is the
                    // least surprising fit.
                    logger().warn(
                        "Scheduled send's source draft was already claimed or sent via another path — skipping this queued item without calling SMTP",
                        SOURCE,
                        Some(json!({ "id": id, "draftId": claimed.source_draft_id, "error": draft_claim_error.to_string() })),
                    );
                    let id = id.to_owned();
                    self.locked(move |this, store| {
                        if let Some(record) = store.record::<DeliveryQueueRecord>(&id)
                            && record.status == DeliveryQueueStatus::Sending
                        {
                            let reason = "Skipped: the source draft was already sent (or is being sent) via another path, most likely a manual send_draft call that won the race. This scheduled send did not call SMTP and did not deliver a duplicate.";
                            store.set(&id, "status", status_value(DeliveryQueueStatus::Failed));
                            store.set(&id, "failureReason", json!(reason));
                            this.file.save(store)?;
                            this.emit(send_failed_event(&id, &record.payload.subject, reason));
                        }
                        Ok(())
                    })
                    .await?;
                    return Ok(false);
                }
            }
        }

        // Runtime policy was checked when the item was queued; the server may have restarted under another policy
        // (e.g. read-only) since.
        // The Message-ID is made before SMTP, so a send whose outcome is unknown can be looked for in Sent.
        let mut payload = claimed.payload.clone();
        let message_id = payload
            .message_id
            .get_or_insert_with(new_message_id)
            .clone();
        let sent = match self.policy_check(&payload) {
            Ok(()) => self.send_with_timeout(id, &payload).await,
            Err(error) => Err((error.to_string(), false)),
        };
        let sent = match sent {
            Err((raw_message, true)) if self.found_in_sent(&message_id).await => Ok(SendResult {
                message_id,
                accepted: recipients(&payload),
                rejected: Vec::new(),
                response: format!("Found in Sent after: {raw_message}"),
            }),
            other => other,
        };
        match sent {
            Ok(result) => {
                self.finish_delivered(id, &claimed, &result, draft_store, claimed_draft)
                    .await;
                Ok(true)
            }
            Err((raw_message, unknown)) => {
                // Not when the outcome is unknown (a timeout, or the connection dropped after the data) and the
                // message is not in Sent: it may still deliver, so the draft stays locked in "sending" (a later
                // send_draft would deliver it twice).
                if let (Some(draft), Some(store), false) = (&claimed_draft, &draft_store, unknown) {
                    let (draft_id, store) = (draft.id.clone(), Arc::clone(store));
                    blocking(move || store.revert_sending(&draft_id)).await?;
                }
                let message = if unknown {
                    format!(
                        "{raw_message} — delivery outcome is unknown and the message is not in Sent yet: the send may still complete. Check the mailbox's Sent folder to confirm before resending.{}",
                        if claimed_draft.is_some() {
                            " The source draft is left locked in \"sending\" so it cannot be sent twice; delete it, or recreate it, once you have checked."
                        } else {
                            ""
                        }
                    )
                } else {
                    raw_message
                };
                logger().warn(
                    "Delivery queue item failed to send",
                    SOURCE,
                    Some(json!({ "id": id, "error": message })),
                );
                let id = id.to_owned();
                self.locked(move |this, store| {
                    if let Some(record) = store.record::<DeliveryQueueRecord>(&id)
                        && record.status == DeliveryQueueStatus::Sending
                    {
                        store.set(&id, "status", status_value(DeliveryQueueStatus::Failed));
                        store.set(&id, "failureReason", json!(message));
                        this.file.save(store)?;
                        this.emit(send_failed_event(&id, &record.payload.subject, &message));
                    }
                    Ok(())
                })
                .await?;
                Ok(false)
            }
        }
    }

    fn policy_check(
        &self,
        payload: &SendEmailInput,
    ) -> std::result::Result<(), pmb_core::runtime_policy::PolicyError> {
        ensure_send_allowed(&self.config.runtime)?;
        let recipients = recipients(payload);
        ensure_outbound_recipients_allowed(
            &self.config.runtime,
            &self.config.smtp.username,
            &recipients,
        )
    }

    /// The send runs in its own task: past the timeout it keeps going (SMTP cannot be cancelled), and only the wait
    /// for it ends. Errors are the message text and whether the message may still have been delivered.
    async fn send_with_timeout(
        &self,
        id: &str,
        payload: &SendEmailInput,
    ) -> std::result::Result<SendResult, (String, bool)> {
        let smtp = Arc::clone(&self.smtp);
        let payload = payload.clone();
        let send = tokio::spawn(async move { smtp.send_email(&payload).await });
        match tokio::time::timeout(Duration::from_millis(self.send_timeout_ms), send).await {
            Ok(Ok(Ok(result))) => Ok(result),
            Ok(Ok(Err(error))) => Err((error.to_string(), send_outcome_is_unknown(&error))),
            // The send's task ended without an answer: what it did is not known.
            Ok(Err(join_error)) => Err((join_error.to_string(), true)),
            Err(_) => Err((
                format!(
                    "Timed out after {}ms sending queued item {id}",
                    self.send_timeout_ms
                ),
                true,
            )),
        }
    }

    /// Whether the message is in Sent (`set_sent_check`); false without a check.
    async fn found_in_sent(&self, message_id: &str) -> bool {
        let check = self
            .sent_check
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match check {
            Some(check) => check(message_id.to_owned()).await,
            None => false,
        }
    }

    /// SMTP confirmed delivery: everything from here is persistence, and a persistence failure is never handled like
    /// a failed send (that would make the draft resendable).
    async fn finish_delivered(
        self: &Arc<Self>,
        id: &str,
        claimed: &DeliveryQueueRecord,
        result: &SendResult,
        draft_store: Option<Arc<dyn SourceDraftStore>>,
        claimed_draft: Option<DraftRecord>,
    ) {
        self.emit(NewEvent {
            ref_id: Some(id.to_owned()),
            subject: Some(claimed.payload.subject.clone()),
            key: Some(format!("send.sent:{id}")),
            ..NewEvent::new(EventType::SendSent)
        });
        // If every attempt fails the record stays "sending" (never "failed", never resendable): startup recovery then
        // reports it as an unknown outcome to verify in the Sent folder.
        let mut persist_sent_error = None;
        for _ in 0..PERSIST_SENT_ATTEMPTS {
            let (record_id, message_id) = (id.to_owned(), result.message_id.clone());
            let attempt = self
                .locked(move |this, store| {
                    if store
                        .record::<DeliveryQueueRecord>(&record_id)
                        .is_some_and(|record| record.status == DeliveryQueueStatus::Sending)
                    {
                        store.set(
                            &record_id,
                            "status",
                            status_value(DeliveryQueueStatus::Sent),
                        );
                        store.set(&record_id, "sentAt", json!(now_iso()));
                        store.set(&record_id, "sentMessageId", json!(message_id));
                        this.file.save(store)?;
                    }
                    Ok(())
                })
                .await;
            match attempt {
                Ok(()) => {
                    persist_sent_error = None;
                    break;
                }
                Err(error) => persist_sent_error = Some(error),
            }
        }
        if let Some(error) = persist_sent_error {
            logger().error(
                "Delivery succeeded but recording the queue item as \"sent\" failed after retries — leaving it in \"sending\" (not \"failed\") and NOT reverting the draft, so nothing can be sent twice. Verify in the Sent folder; the message went out.",
                SOURCE,
                Some(json!({ "id": id, "messageId": result.message_id, "error": error.to_string() })),
            );
        }

        // Its own retries: a draft-store write failure says nothing about delivery. If it never succeeds the draft is
        // left in "sending" (which already blocks a new claim) rather than reverted, at the cost of manual cleanup.
        let (Some(draft), Some(store)) = (claimed_draft, draft_store) else {
            return;
        };
        let mut mark_sent_error = None;
        for _ in 0..MARK_SENT_ATTEMPTS {
            let (store, draft_id) = (Arc::clone(&store), draft.id.clone());
            let send_result = DraftSendResult {
                message_id: Some(result.message_id.clone()),
                accepted: result.accepted.clone(),
                rejected: result.rejected.clone(),
                response: result.response.clone(),
            };
            match blocking(move || store.mark_sent(&draft_id, send_result)).await {
                Ok(_) => {
                    mark_sent_error = None;
                    break;
                }
                Err(error) => mark_sent_error = Some(error),
            }
        }
        if let Some(error) = mark_sent_error {
            logger().error(
                "Delivery succeeded and the queue record is marked \"sent\", but finalizing the source draft (markSent) failed after retries — leaving the draft in \"sending\" rather than reverting it, since reverting would make it resendable and risk a duplicate delivery. Needs manual reconciliation: flip the draft to \"sent\" using this queue record as the source of truth.",
                SOURCE,
                Some(json!({ "id": id, "draftId": draft.id, "error": error.to_string() })),
            );
        }
    }

    /// A `sending` record whose process is gone has an unknown outcome: marked failed, never resent. A live owner's
    /// record (another server process on this data directory, mid-send) is left alone.
    async fn recover_interrupted_sends(self: &Arc<Self>) -> Result<()> {
        self.locked(|this, store| {
            let now = now_millis();
            let mut changed = false;
            let mut events = Vec::new();
            for (key, record) in store.keyed::<DeliveryQueueRecord>() {
                if record.status != DeliveryQueueStatus::Sending
                    || !is_abandoned_claim(
                        record.owner_pid,
                        record.claimed_at.as_deref().unwrap_or(&record.created_at),
                        now,
                        RECOVERY_STALE_MS,
                    )
                {
                    continue;
                }
                let reason = "Interrupted by a server restart while sending — delivery outcome is unknown. Not auto-resent; check the mailbox's Sent folder to confirm whether it actually went out before resending manually.";
                store.set(&key, "status", status_value(DeliveryQueueStatus::Failed));
                store.set(&key, "failureReason", json!(reason));
                changed = true;
                events.push(send_failed_event(&record.id, &record.payload.subject, reason));
            }
            if changed {
                this.file.save(store)?;
            }
            for event in events {
                this.emit(event);
            }
            Ok(())
        })
        .await
    }
}

// Sent/failed records past the retention window; "failed" has no completion time, so createdAt (earlier) is used.
fn prune_old_records(store: &mut crate::store::Items) -> bool {
    let cutoff = now_millis() - TERMINAL_RECORD_RETENTION_MS;
    let old: Vec<String> = store
        .keyed::<DeliveryQueueRecord>()
        .into_iter()
        .filter(|(_, record)| {
            let timestamp = match record.status {
                DeliveryQueueStatus::Sent => {
                    record.sent_at.as_deref().unwrap_or(&record.created_at)
                }
                DeliveryQueueStatus::Failed => &record.created_at,
                _ => return false,
            };
            parse_js_date(timestamp).is_some_and(|at| at.timestamp_millis() < cutoff)
        })
        .map(|(key, _)| key)
        .collect();
    for id in &old {
        store.remove(id);
    }
    !old.is_empty()
}
