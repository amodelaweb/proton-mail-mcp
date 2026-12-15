//! Snoozed messages (`snoozed.json`): moved into `Folders/MCP-Snoozed` and moved back to their folder at the wake
//! time (or on cancel). Same process-lifetime caveat as the delivery queue: a wake only fires while a server runs.
//!
//! A wake claims its record (`pending` -> `waking`, tagged with this process) under the file lock, moves the message
//! outside the lock, then records the outcome under the lock again; a second wake of the same record waits for the
//! first one's outcome instead of moving the message twice.

use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use pmb_core::dates::parse_js_date;
use pmb_core::helpers::parse_email_id;
use pmb_core::js::{now_iso, now_millis};
use pmb_core::logger::logger;
use pmb_core::runtime_policy::ensure_mailbox_write_allowed;
use pmb_core::types::{ProtonMailConfig, SnoozeRecord, SnoozeStatus};
use pmb_mail::imap_errors::is_likely_connection_error;
use pmb_mail::simple_imap::MoveResult;
use pmb_mail::{MailError, SimpleImapService};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::delivery_queue::{EventSink, is_abandoned_claim, is_at_or_before};
use crate::error::{Result, ServiceError};
use crate::event_log::{EventType, NewEvent};
use crate::store::{Items, ItemsFile, blocking};

const SOURCE: &str = "SnoozeService";
// "Folders/Snoozed" is refused by Proton ("Invalid name", Code=2011): it reserves that name for its own Snooze.
pub const SNOOZE_FOLDER: &str = "Folders/MCP-Snoozed";
const CHECK_INTERVAL: Duration = Duration::from_millis(15_000);
// After this many failed wakes that retrying cannot fix (the message was moved or deleted), the snooze is "failed".
pub const MAX_WAKE_FAILURES: u32 = 5;
const SNOOZE_WAKE_TIMEOUT_MS: u64 = 30_000;
const TERMINAL_RECORD_RETENTION_MS: i64 = 30 * 24 * 60 * 60 * 1000;
// A "waking" claim older than this is abandoned even when its owner pid looks alive (pid reuse).
const RECOVERY_STALE_MS: i64 = 5 * 60 * 1000;
const AWAIT_POLL: Duration = Duration::from_millis(200);

/// What moves snoozed messages: `SimpleImapService`, or a stand-in in tests.
pub trait SnoozeMailbox: Send + Sync + 'static {
    fn create_folder(&self, path: &str) -> impl Future<Output = pmb_mail::Result<()>> + Send;

    fn move_email(
        &self,
        email_id: &str,
        target_folder: &str,
    ) -> impl Future<Output = pmb_mail::Result<MoveResult>> + Send;

    /// `move_email` bounded by `ms`, failing with `message` after it.
    fn move_email_within(
        &self,
        email_id: &str,
        target_folder: &str,
        ms: u64,
        message: &str,
    ) -> impl Future<Output = pmb_mail::Result<MoveResult>> + Send {
        async move {
            tokio::time::timeout(
                Duration::from_millis(ms),
                self.move_email(email_id, target_folder),
            )
            .await
            .unwrap_or_else(|_| Err(MailError::failed(message)))
        }
    }
}

impl SnoozeMailbox for SimpleImapService {
    async fn create_folder(&self, path: &str) -> pmb_mail::Result<()> {
        SimpleImapService::create_folder(self, path)
            .await
            .map(|_| ())
    }

    fn move_email(
        &self,
        email_id: &str,
        target_folder: &str,
    ) -> impl Future<Output = pmb_mail::Result<MoveResult>> + Send {
        SimpleImapService::move_email(self, email_id, target_folder, None)
    }

    // The IMAP service's own timeout also drops the wedged connection.
    async fn move_email_within(
        &self,
        email_id: &str,
        target_folder: &str,
        ms: u64,
        message: &str,
    ) -> pmb_mail::Result<MoveResult> {
        self.with_timeout(
            SimpleImapService::move_email(self, email_id, target_folder, None),
            ms,
            message,
        )
        .await
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct SnoozeCheckResult {
    pub woken: u32,
    pub failed: u32,
}

// An outage, a timeout or a read-only server is not a problem with the snooze: retrying later works. Counting them
// marked a snooze failed after about 75 s of an outage, stranding the message.
fn is_transient_wake_failure(error: &ServiceError) -> bool {
    if let ServiceError::Mail(mail) = error
        && (is_likely_connection_error(mail) || mail.is_no_connection())
    {
        return true;
    }
    let message = error.to_string();
    message.starts_with("Timed out after") || message.to_lowercase().contains("read-only mode")
}

fn not_found(id: &str) -> ServiceError {
    ServiceError::message(format!("Snoozed email not found for id {id}"))
}

fn status_value(status: SnoozeStatus) -> Value {
    json!(status)
}

struct Claim {
    record: SnoozeRecord,
    claimed_by_me: bool,
    revert_to: SnoozeStatus,
}

struct Inner<I> {
    config: ProtonMailConfig,
    imap: Arc<I>,
    file: Arc<ItemsFile>,
    started: AtomicBool,
    epoch: AtomicU64,
    stopped: Notify,
    sink: RwLock<Option<EventSink>>,
}

pub struct SnoozeService<I: SnoozeMailbox = SimpleImapService> {
    inner: Arc<Inner<I>>,
}

impl<I: SnoozeMailbox> SnoozeService<I> {
    pub fn new(config: &ProtonMailConfig, imap: Arc<I>) -> Self {
        Self {
            inner: Arc::new(Inner {
                file: Arc::new(ItemsFile::new(
                    &config.data_dir,
                    "snoozed.json",
                    &config.smtp.username,
                    SOURCE,
                )),
                config: config.clone(),
                imap,
                started: AtomicBool::new(false),
                epoch: AtomicU64::new(0),
                stopped: Notify::new(),
                sink: RwLock::new(None),
            }),
        }
    }

    /// Where a wake or a give-up is reported (the account's event log).
    pub fn set_event_sink(&self, sink: EventSink) {
        *self
            .inner
            .sink
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(sink);
    }

    /// In the background: reverts the wakes of processes that died mid-wake to "pending" (retrying a move is safe),
    /// runs a catch-up pass, then one every 15 seconds until `stop`. Needs a tokio runtime.
    pub fn start(&self) {
        let inner = &self.inner;
        if inner.started.swap(true, Ordering::SeqCst) {
            return;
        }
        let epoch = inner.epoch.fetch_add(1, Ordering::SeqCst) + 1;
        let catch_up = Arc::clone(inner);
        tokio::spawn(async move {
            let result = match catch_up.recover_interrupted_wakes().await {
                Ok(()) => catch_up.check_due().await.map(|_| ()),
                Err(error) => Err(error),
            };
            if let Err(error) = result {
                logger().error(
                    "Startup recovery/checkDue failed",
                    SOURCE,
                    Some(json!({ "error": error.to_string() })),
                );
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
                if let Err(error) = ticker.check_due().await {
                    logger().error(
                        "checkDue failed",
                        SOURCE,
                        Some(json!({ "error": error.to_string() })),
                    );
                }
            }
        });
    }

    /// Stops the periodic pass. A wake in progress finishes.
    pub fn stop(&self) {
        self.inner.started.store(false, Ordering::SeqCst);
        self.inner.epoch.fetch_add(1, Ordering::SeqCst);
        self.inner.stopped.notify_waiters();
    }

    /// Moves `email_id` into the snooze folder and records when to move it back.
    pub async fn snooze(&self, email_id: &str, wake_at: &str) -> Result<SnoozeRecord> {
        let original_folder = parse_email_id(email_id)
            .map_err(|error| ServiceError::invalid(error.to_string()))?
            .folder;
        if original_folder == SNOOZE_FOLDER {
            // It would be recorded as "originally in the snooze folder" and never come back.
            return Err(ServiceError::message(
                "This message is already snoozed (it is in the snooze folder). Use cancel_snooze on its snooze first.",
            ));
        }
        let imap = &self.inner.imap;
        // Creating an existing folder is fine; a real problem surfaces in the move.
        let _ = imap.create_folder(SNOOZE_FOLDER).await;
        let moved = imap.move_email(email_id, SNOOZE_FOLDER).await?;
        let Some(target_email_id) = moved.target_email_id else {
            return Err(ServiceError::message(format!(
                "Failed to move {email_id} into the snooze folder."
            )));
        };
        let record = SnoozeRecord {
            id: uuid::Uuid::new_v4().to_string(),
            created_at: now_iso(),
            wake_at: wake_at.to_owned(),
            status: SnoozeStatus::Pending,
            original_folder: original_folder.clone(),
            current_email_id: target_email_id.clone(),
            woken_at: None,
            failure_reason: None,
            failure_count: None,
            owner_pid: None,
            claimed_at: None,
        };
        let stored = record.clone();
        let saved = self
            .inner
            .locked(move |this, store| {
                store.insert(&stored.id, &stored)?;
                this.file.save(store)
            })
            .await;
        if let Err(save_error) = saved {
            // With no record nothing would ever wake the message: put it back, best effort, and report the failure.
            match imap.move_email(&target_email_id, &original_folder).await {
                Ok(_) => logger().warn(
                    "Snooze record could not be saved — moved the message back to its original folder",
                    SOURCE,
                    Some(json!({ "emailId": target_email_id, "error": save_error.to_string() })),
                ),
                Err(rollback_error) => logger().error(
                    "Snooze record could not be saved AND moving the message back failed — it is in the snooze folder with no wake-up record; move it back by hand",
                    SOURCE,
                    Some(json!({
                        "emailId": target_email_id,
                        "originalFolder": original_folder,
                        "saveError": save_error.to_string(),
                        "rollbackError": rollback_error.to_string(),
                    })),
                ),
            }
            return Err(save_error);
        }
        Ok(record)
    }

    /// Moves the message back now. A failed snooze is retried by hand this way.
    pub async fn cancel(&self, id: &str) -> Result<SnoozeRecord> {
        let record = self.inner.get(id).await?;
        self.inner
            .wake(
                id,
                SnoozeStatus::Canceled,
                record.status == SnoozeStatus::Failed,
            )
            .await
    }

    pub async fn get(&self, id: &str) -> Result<SnoozeRecord> {
        self.inner.get(id).await
    }

    /// Newest first.
    pub async fn list(&self) -> Result<Vec<SnoozeRecord>> {
        self.inner.list().await
    }

    /// Wakes every pending snooze whose wake time has passed, then prunes old finished records.
    pub async fn check_due(&self) -> Result<SnoozeCheckResult> {
        self.inner.check_due().await
    }

    /// Reverts "waking" records whose process is gone to "pending". `start` runs it first.
    pub async fn recover_interrupted_wakes(&self) -> Result<()> {
        self.inner.recover_interrupted_wakes().await
    }
}

impl<I: SnoozeMailbox> Drop for SnoozeService<I> {
    fn drop(&mut self) {
        self.stop();
    }
}

impl<I: SnoozeMailbox> Inner<I> {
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

    async fn locked<T: Send + 'static>(
        self: &Arc<Self>,
        f: impl FnOnce(&Self, &mut Items) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let this = Arc::clone(self);
        blocking(move || this.file.locked(|store| f(&this, store))).await
    }

    async fn get(&self, id: &str) -> Result<SnoozeRecord> {
        let file = Arc::clone(&self.file);
        let id = id.to_owned();
        blocking(move || file.load()?.record(&id).ok_or_else(|| not_found(&id))).await
    }

    async fn list(&self) -> Result<Vec<SnoozeRecord>> {
        let file = Arc::clone(&self.file);
        let mut records: Vec<SnoozeRecord> = blocking(move || Ok(file.load()?.records())).await?;
        records.sort_by(|left, right| right.created_at.cmp(&left.created_at));
        Ok(records)
    }

    /// Two-phase: claim under the lock, move outside it (a network round trip under the file lock could outlast the
    /// lock's stale timeout and have it stolen), record the outcome under the lock.
    async fn wake(
        self: &Arc<Self>,
        id: &str,
        status: SnoozeStatus,
        from_failed: bool,
    ) -> Result<SnoozeRecord> {
        let claim_id = id.to_owned();
        let claim = self
            .locked(move |this, store| {
                let Some(record) = store.record::<SnoozeRecord>(&claim_id) else {
                    return Err(not_found(&claim_id));
                };
                // A failed snooze can be retried by hand: the message may still be in the snooze folder.
                let wakeable = record.status == SnoozeStatus::Pending
                    || (from_failed && record.status == SnoozeStatus::Failed);
                if !wakeable {
                    return Ok(Claim {
                        record,
                        claimed_by_me: false,
                        revert_to: SnoozeStatus::Pending,
                    });
                }
                let revert_to = if record.status == SnoozeStatus::Failed {
                    SnoozeStatus::Failed
                } else {
                    SnoozeStatus::Pending
                };
                store.set(&claim_id, "status", status_value(SnoozeStatus::Waking));
                // Tagged with this process, so another process's startup recovery leaves a live wake alone.
                store.set(&claim_id, "ownerPid", json!(std::process::id()));
                store.set(&claim_id, "claimedAt", json!(now_iso()));
                this.file.save(store)?;
                let record = store
                    .record::<SnoozeRecord>(&claim_id)
                    .ok_or_else(|| not_found(&claim_id))?;
                Ok(Claim {
                    record,
                    claimed_by_me: true,
                    revert_to,
                })
            })
            .await?;

        if !claim.claimed_by_me {
            // Already finished, or another wake is moving it: never move from here.
            if claim.record.status != SnoozeStatus::Waking {
                return Ok(claim.record);
            }
            return self.await_wake_outcome(id).await;
        }

        let claimed = claim.record;
        let moved = match self.move_back(id, &claimed).await {
            Ok(moved) => moved,
            Err(error) => {
                // Back to where it was, so check_due's failure accounting (which only touches a "pending" record)
                // finds it and it is retried next pass instead of staying "waking".
                let (revert_id, revert_to, message) =
                    (id.to_owned(), claim.revert_to, error.to_string());
                self.locked(move |this, store| {
                    if store
                        .record::<SnoozeRecord>(&revert_id)
                        .is_some_and(|record| record.status == SnoozeStatus::Waking)
                    {
                        store.set(&revert_id, "status", status_value(revert_to));
                        if revert_to == SnoozeStatus::Failed {
                            store.set(&revert_id, "failureReason", json!(message));
                        }
                        this.file.save(store)?;
                    }
                    Ok(())
                })
                .await?;
                return Err(error);
            }
        };

        let finish_id = id.to_owned();
        self.locked(move |this, store| {
            let Some(record) = store.record::<SnoozeRecord>(&finish_id) else {
                return Err(not_found(&finish_id));
            };
            // Another process's recovery may have reverted it meanwhile, and a second wake may be in flight.
            if record.status != SnoozeStatus::Waking {
                logger().warn(
                    "Skipped duplicate snooze finalize — record no longer \"waking\"",
                    SOURCE,
                    Some(json!({ "id": finish_id, "status": record.status })),
                );
                return Ok(record);
            }
            if let Some(target) = &moved.target_email_id {
                store.set(&finish_id, "currentEmailId", json!(target));
            }
            store.set(&finish_id, "status", status_value(status));
            store.set(&finish_id, "wokenAt", json!(now_iso()));
            this.file.save(store)?;
            store
                .record::<SnoozeRecord>(&finish_id)
                .ok_or_else(|| not_found(&finish_id))
        })
        .await
    }

    async fn move_back(&self, id: &str, claimed: &SnoozeRecord) -> Result<MoveResult> {
        // Policy is checked again at wake time: the server may have restarted read-only since the snooze.
        ensure_mailbox_write_allowed(&self.config.runtime)?;
        // Bounded: one wedged move would otherwise stall every later due snooze.
        Ok(self
            .imap
            .move_email_within(
                &claimed.current_email_id,
                &claimed.original_folder,
                SNOOZE_WAKE_TIMEOUT_MS,
                &format!("Timed out after {SNOOZE_WAKE_TIMEOUT_MS}ms waking snooze {id}"),
            )
            .await?)
    }

    /// Polls for the claiming wake's outcome, no longer than that wake's own move may take.
    async fn await_wake_outcome(&self, id: &str) -> Result<SnoozeRecord> {
        let deadline = now_millis() + SNOOZE_WAKE_TIMEOUT_MS as i64;
        let mut record = self.get(id).await?;
        while record.status == SnoozeStatus::Waking && now_millis() < deadline {
            tokio::time::sleep(AWAIT_POLL).await;
            record = self.get(id).await?;
        }
        Ok(record)
    }

    async fn check_due(self: &Arc<Self>) -> Result<SnoozeCheckResult> {
        let now = now_millis();
        let due: Vec<SnoozeRecord> = self
            .list()
            .await?
            .into_iter()
            .filter(|item| {
                item.status == SnoozeStatus::Pending && is_at_or_before(&item.wake_at, now)
            })
            .collect();

        let mut result = SnoozeCheckResult::default();
        for item in due {
            match self.wake(&item.id, SnoozeStatus::Woken, false).await {
                Ok(record) => {
                    result.woken += 1;
                    if record.status == SnoozeStatus::Woken {
                        self.emit(NewEvent {
                            ref_id: Some(item.id.clone()),
                            email_id: Some(record.current_email_id.clone()),
                            key: Some(format!("snooze.woke:{}", item.id)),
                            ..NewEvent::new(EventType::SnoozeWoke)
                        });
                    }
                }
                Err(error) => {
                    logger().warn(
                        "Snooze wake failed",
                        SOURCE,
                        Some(json!({ "id": item.id, "error": error.to_string() })),
                    );
                    let (id, message, transient) = (
                        item.id.clone(),
                        error.to_string(),
                        is_transient_wake_failure(&error),
                    );
                    self.locked(move |this, store| {
                        let Some(record) = store.record::<SnoozeRecord>(&id) else {
                            return Ok(());
                        };
                        if record.status != SnoozeStatus::Pending {
                            return Ok(());
                        }
                        store.set(&id, "failureReason", json!(message));
                        // Only a failure retrying cannot fix counts toward the cap.
                        if !transient {
                            let count = record.failure_count.unwrap_or(0) + 1;
                            store.set(&id, "failureCount", json!(count));
                            if count >= MAX_WAKE_FAILURES {
                                store.set(&id, "status", status_value(SnoozeStatus::Failed));
                                this.emit(NewEvent {
                                    ref_id: Some(id.clone()),
                                    email_id: Some(record.current_email_id.clone()),
                                    detail: Some(message.clone()),
                                    key: Some(format!("snooze.failed:{id}")),
                                    ..NewEvent::new(EventType::SnoozeFailed)
                                });
                            }
                        }
                        this.file.save(store)
                    })
                    .await?;
                    result.failed += 1;
                }
            }
        }

        self.locked(|this, store| {
            if prune_old_records(store) {
                this.file.save(store)?;
            }
            Ok(())
        })
        .await?;
        Ok(result)
    }

    async fn recover_interrupted_wakes(self: &Arc<Self>) -> Result<()> {
        self.locked(|this, store| {
            let now = now_millis();
            let mut changed = false;
            for (key, record) in store.keyed::<SnoozeRecord>() {
                if record.status == SnoozeStatus::Waking
                    && is_abandoned_claim(
                        record.owner_pid,
                        record.claimed_at.as_deref().unwrap_or(&record.created_at),
                        now,
                        RECOVERY_STALE_MS,
                    )
                {
                    store.set(&key, "status", status_value(SnoozeStatus::Pending));
                    changed = true;
                }
            }
            if changed {
                this.file.save(store)?;
            }
            Ok(())
        })
        .await
    }
}

// Woken/canceled/failed records past the retention window; a failed one has no wokenAt, so createdAt is used.
fn prune_old_records(store: &mut Items) -> bool {
    let cutoff = now_millis() - TERMINAL_RECORD_RETENTION_MS;
    let old: Vec<String> = store
        .keyed::<SnoozeRecord>()
        .into_iter()
        .filter(|(_, record)| {
            matches!(
                record.status,
                SnoozeStatus::Woken | SnoozeStatus::Canceled | SnoozeStatus::Failed
            ) && parse_js_date(record.woken_at.as_deref().unwrap_or(&record.created_at))
                .is_some_and(|at| at.timestamp_millis() < cutoff)
        })
        .map(|(key, _)| key)
        .collect();
    for key in &old {
        store.remove(key);
    }
    !old.is_empty()
}
