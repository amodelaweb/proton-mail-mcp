//! The background mailbox sync: a startup sync, one every `syncInterval` minutes, and an IMAP IDLE watch on the first
//! auto-sync folder that syncs as soon as it changes. Scheduled and IDLE-triggered runs belong to the one instance
//! holding the data directory's sync lease (`SyncLeader`); a manual run always goes ahead. A failure that only the
//! user can fix (credentials, a data directory of another account) backs off for minutes and stops the IDLE watch;
//! anything else is retried within seconds.

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use futures::future::BoxFuture;
use indexmap::IndexMap;
use pmb_core::account_identity::AccountIdentityError;
use pmb_core::js::{iso_from_millis, now_iso, now_millis};
use pmb_core::logger::logger;
use pmb_core::types::{
    BackgroundSyncStatus, EmailSummary, FailureKind, MailboxSyncCheckpoint, ProtonMailConfig,
};
use pmb_index::{IndexError, LocalIndexService, SnapshotInput};
use pmb_mail::imap_errors::is_likely_authentication_error;
use pmb_mail::simple_imap::{CollectResult, IdleResult, SyncEmailsInput};
use pmb_mail::{MailError, SimpleImapService};
use serde_json::json;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::error::ServiceError;
use crate::sync_leader::SyncLeader;

const SOURCE: &str = "BackgroundSyncService";
const AUTH_BACKOFF_MIN_MS: i64 = 5 * 60_000;
const AUTH_BACKOFF_MAX_MS: i64 = 30 * 60_000;
const TRANSIENT_BACKOFF_MIN_MS: i64 = 15_000;
const TRANSIENT_BACKOFF_MAX_MS: i64 = 2 * 60_000;
// The least time a change-free IDLE iteration takes, so the loop can never busy-spin whatever the IMAP client does.
const IDLE_ITERATION_FLOOR_MS: i64 = 1_000;
// After a change, the IDLE watch keeps watching until a quiet window passes (bounded), so a burst (several new
// messages, or one then Bridge's flag and label updates for it) is one sync, not one per change.
const IDLE_SETTLE_QUIET_MS: i64 = 1_000;
const IDLE_SETTLE_MAX_MS: i64 = 5_000;
// How often an instance without the sync lease checks whether it can take over the IDLE watch.
const IDLE_FOLLOWER_RECHECK_MS: i64 = 30_000;

/// What a sync reads from: `SimpleImapService`, or a stand-in in tests.
pub trait SyncMailbox: Send + Sync + 'static {
    fn collect_emails_for_index(
        &self,
        input: SyncEmailsInput,
    ) -> impl Future<Output = pmb_mail::Result<CollectResult>> + Send;

    fn wait_for_mailbox_changes(
        &self,
        folder: &str,
        timeout_ms: i64,
    ) -> impl Future<Output = pmb_mail::Result<IdleResult>> + Send;
}

impl SyncMailbox for SimpleImapService {
    fn collect_emails_for_index(
        &self,
        input: SyncEmailsInput,
    ) -> impl Future<Output = pmb_mail::Result<CollectResult>> + Send {
        SimpleImapService::collect_emails_for_index(self, input)
    }

    fn wait_for_mailbox_changes(
        &self,
        folder: &str,
        timeout_ms: i64,
    ) -> impl Future<Output = pmb_mail::Result<IdleResult>> + Send {
        SimpleImapService::wait_for_mailbox_changes(self, Some(folder), Some(timeout_ms))
    }
}

/// Where a sync is written: `LocalIndexService` (blocking; called off the runtime), or a stand-in in tests.
pub trait SyncIndex: Send + Sync + 'static {
    fn get_sync_checkpoint_map(
        &self,
    ) -> Result<IndexMap<String, MailboxSyncCheckpoint>, IndexError>;
    fn record_snapshot(&self, input: &SnapshotInput) -> Result<(), IndexError>;
}

impl SyncIndex for LocalIndexService {
    fn get_sync_checkpoint_map(
        &self,
    ) -> Result<IndexMap<String, MailboxSyncCheckpoint>, IndexError> {
        LocalIndexService::get_sync_checkpoint_map(self)
    }

    fn record_snapshot(&self, input: &SnapshotInput) -> Result<(), IndexError> {
        LocalIndexService::record_snapshot(self, input).map(|_| ())
    }
}

/// Called with the messages of each completed sync (the rules, then the autoresponder). A failure in one never fails
/// the sync or stops the next.
pub type NewMailHandler = Arc<
    dyn Fn(Arc<Vec<EmailSummary>>) -> BoxFuture<'static, Result<(), ServiceError>> + Send + Sync,
>;

/// Run after each successful sync on the lease holder, detached: a sync, IDLE or the next run never wait for it, and a
/// new one starts only when the last has ended (metadata enrichment, `crate::enrich`).
pub type AfterSyncTask = Arc<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>;

/// A sync failure: its message, and whether only the user can fix it.
struct Failure {
    message: String,
    kind: FailureKind,
}

impl Failure {
    fn mail(error: &MailError) -> Self {
        Self {
            message: error.to_string(),
            kind: if is_likely_authentication_error(error) {
                FailureKind::Auth
            } else {
                FailureKind::Transient
            },
        }
    }

    fn index(error: &IndexError) -> Self {
        let message = error.to_string();
        // A data directory of another account is for the user to fix, like a wrong password: retrying it every few
        // seconds only floods the log.
        let mismatch = matches!(
            error,
            IndexError::AccountIdentity(AccountIdentityError::Mismatch { .. })
        );
        Self {
            kind: if mismatch || is_likely_authentication_error(&message) {
                FailureKind::Auth
            } else {
                FailureKind::Transient
            },
            message,
        }
    }

    fn other(message: String) -> Self {
        Self {
            kind: if is_likely_authentication_error(&message) {
                FailureKind::Auth
            } else {
                FailureKind::Transient
            },
            message,
        }
    }
}

#[derive(Default)]
struct Counters {
    auth: u32,
    transient: u32,
}

struct Inner<M, X> {
    mailbox: Arc<M>,
    index: Arc<X>,
    leader: SyncLeader,
    status: Mutex<BackgroundSyncStatus>,
    started: AtomicBool,
    timer: Mutex<Option<(u64, JoinHandle<()>)>>,
    timer_generation: AtomicU64,
    // Set while a run is in progress; resolves when it ends.
    active_run: Mutex<Option<watch::Receiver<bool>>>,
    idle_loop: AtomicBool,
    handlers: Mutex<Vec<NewMailHandler>>,
    after_sync: Mutex<Option<AfterSyncTask>>,
    after_sync_running: Arc<AtomicBool>,
    failures: Mutex<Counters>,
}

pub struct BackgroundSyncService<
    M: SyncMailbox = SimpleImapService,
    X: SyncIndex = LocalIndexService,
> {
    inner: Arc<Inner<M, X>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl<M: SyncMailbox, X: SyncIndex> BackgroundSyncService<M, X> {
    pub fn new(config: &ProtonMailConfig, mailbox: Arc<M>, index: Arc<X>) -> Self {
        let runtime = &config.runtime;
        Self {
            inner: Arc::new(Inner {
                mailbox,
                index,
                leader: SyncLeader::new(&config.data_dir),
                status: Mutex::new(BackgroundSyncStatus {
                    enabled: config.auto_sync,
                    running: false,
                    interval_minutes: config.sync_interval,
                    folder: runtime.auto_sync_folder.clone(),
                    full: runtime.auto_sync_full,
                    limit_per_folder: runtime.auto_sync_limit_per_folder,
                    startup_sync: runtime.startup_sync,
                    idle_enabled: runtime.idle_watch_enabled,
                    idle_watching: false,
                    idle_max_seconds: runtime.idle_max_seconds,
                    ..BackgroundSyncStatus::default()
                }),
                started: AtomicBool::new(false),
                timer: Mutex::new(None),
                timer_generation: AtomicU64::new(0),
                active_run: Mutex::new(None),
                idle_loop: AtomicBool::new(false),
                handlers: Mutex::new(Vec::new()),
                after_sync: Mutex::new(None),
                after_sync_running: Arc::new(AtomicBool::new(false)),
                failures: Mutex::new(Counters::default()),
            }),
        }
    }

    pub fn add_new_mail_handler(&self, handler: NewMailHandler) {
        lock(&self.inner.handlers).push(handler);
    }

    pub fn set_after_sync(&self, task: AfterSyncTask) {
        *lock(&self.inner.after_sync) = Some(task);
    }

    /// Starts the startup sync (or the IDLE watch and the interval timer) when auto-sync is on. Needs a tokio runtime.
    pub fn start(&self) {
        let inner = &self.inner;
        if inner.started.load(Ordering::SeqCst) || !lock(&inner.status).enabled {
            return;
        }
        inner.started.store(true, Ordering::SeqCst);
        if lock(&inner.status).startup_sync {
            tokio::spawn(Arc::clone(inner).run_now("startup".into()));
            return;
        }
        inner.start_idle_loop();
        inner.schedule_next_run();
    }

    /// Stops the timer and releases the lease. An IDLE wait in progress ends at its timeout.
    pub fn stop(&self) {
        let inner = &self.inner;
        inner.started.store(false, Ordering::SeqCst);
        inner.clear_timer();
        {
            let mut status = lock(&inner.status);
            status.next_run_at = None;
            status.backoff_until = None;
            status.idle_watching = false;
        }
        inner.leader.release();
    }

    pub fn get_status(&self) -> BackgroundSyncStatus {
        lock(&self.inner.status).clone()
    }

    /// Whether this service is keeping the index current on its own (started, auto-sync on). Another instance holding
    /// the sync lease keeps the same index current.
    pub fn keeps_index_fresh(&self) -> bool {
        self.inner.started.load(Ordering::SeqCst) && lock(&self.inner.status).enabled
    }

    /// Runs a sync now, or waits for the one in progress. `reason` "manual" (the tool, the CLI) always runs; any
    /// other reason runs only on the instance holding the sync lease.
    pub async fn run_now(&self, reason: &str) -> BackgroundSyncStatus {
        Arc::clone(&self.inner).run_now(reason.to_owned()).await
    }
}

impl<M: SyncMailbox, X: SyncIndex> Drop for BackgroundSyncService<M, X> {
    fn drop(&mut self) {
        self.stop();
    }
}

impl<M: SyncMailbox, X: SyncIndex> Inner<M, X> {
    fn status(&self) -> MutexGuard<'_, BackgroundSyncStatus> {
        lock(&self.status)
    }

    // Boxed: a run schedules timers and the IDLE loop, which run it again.
    fn run_now(self: Arc<Self>, reason: String) -> BoxFuture<'static, BackgroundSyncStatus> {
        Box::pin(async move {
            if !self.status().enabled {
                return self.status().clone();
            }
            let mut done = {
                let mut active = lock(&self.active_run);
                if let Some(running) = active.as_ref() {
                    running.clone()
                } else {
                    if reason != "manual" {
                        let leads = self.leader.try_acquire();
                        self.status().leader = Some(leads);
                        if !leads {
                            drop(active);
                            if self.started.load(Ordering::SeqCst) {
                                self.start_idle_loop();
                                self.schedule_next_run();
                            }
                            return self.status().clone();
                        }
                    }
                    self.clear_timer();
                    self.status().next_run_at = None;
                    let (finished, receiver) = watch::channel(false);
                    *active = Some(receiver.clone());
                    let run = Arc::clone(&self);
                    tokio::spawn(async move {
                        run.run_body(reason).await;
                        let _ = finished.send(true);
                    });
                    receiver
                }
            };
            let _ = done.wait_for(|finished| *finished).await;
            self.status().clone()
        })
    }

    async fn run_body(self: &Arc<Self>, reason: String) {
        let (folder, full, limit) = {
            let mut status = self.status();
            status.running = true;
            status.last_run_at = Some(now_iso());
            (status.folder.clone(), status.full, status.limit_per_folder)
        };
        logger().info(
            "Starting background mailbox sync",
            SOURCE,
            Some(json!({ "reason": reason, "folder": folder, "full": full, "limitPerFolder": limit })),
        );

        let failure = match self.sync_once(folder, full, limit).await {
            Ok(synced_at) => {
                let mut status = self.status();
                status.last_success_at = Some(synced_at);
                status.last_error = None;
                status.last_failure_kind = None;
                status.last_failure_message = None;
                // A real success also clears an IDLE error left from earlier, which no longer says anything about health.
                status.last_idle_error = None;
                status.backoff_until = None;
                *lock(&self.failures) = Counters::default();
                drop(status);
                self.spawn_after_sync();
                None
            }
            Err(failure) => {
                {
                    let mut status = self.status();
                    status.last_error = Some(failure.message.clone());
                    status.last_failure_kind = Some(failure.kind);
                    status.last_failure_message = Some(failure.message.clone());
                }
                logger().error(
                    "Background mailbox sync failed",
                    SOURCE,
                    Some(json!({ "reason": reason, "failureKind": failure.kind, "error": failure.message })),
                );
                Some(failure.kind)
            }
        };

        self.status().running = false;
        *lock(&self.active_run) = None;
        if self.started.load(Ordering::SeqCst) {
            match failure {
                None => {
                    self.start_idle_loop();
                    self.schedule_next_run();
                }
                Some(kind) => self.schedule_failure_retry(kind),
            }
        }
    }

    fn spawn_after_sync(&self) {
        let Some(task) = lock(&self.after_sync).clone() else {
            return;
        };
        if !self.leader.is_holder() || self.after_sync_running.swap(true, Ordering::SeqCst) {
            return;
        }
        let running = Arc::clone(&self.after_sync_running);
        tokio::spawn(async move {
            // Awaited as its own task: a panic in it still clears the flag.
            let _ = tokio::spawn(task()).await;
            running.store(false, Ordering::SeqCst);
        });
    }

    /// One sync: the snapshot is written to the index, then given to the new-mail handlers. Returns its syncedAt.
    async fn sync_once(
        &self,
        folder: Option<String>,
        full: bool,
        limit: u32,
    ) -> Result<String, Failure> {
        let index = Arc::clone(&self.index);
        let checkpoints: HashMap<String, MailboxSyncCheckpoint> =
            tokio::task::spawn_blocking(move || index.get_sync_checkpoint_map())
                .await
                .map_err(|error| Failure::other(error.to_string()))?
                .map_err(|error| Failure::index(&error))?
                .into_iter()
                .collect();
        let snapshot = self
            .mailbox
            .collect_emails_for_index(SyncEmailsInput {
                folder,
                full,
                limit_per_folder: Some(i64::from(limit)),
                checkpoints: Some(checkpoints),
                ..SyncEmailsInput::default()
            })
            .await
            .map_err(|error| Failure::mail(&error))?;
        let synced_at = snapshot.synced_at.clone();
        let input = SnapshotInput {
            folders: snapshot.folders,
            folder_list_complete: true,
            emails: snapshot.emails,
            synced_at: snapshot.synced_at,
            folder_stats: snapshot.folder_stats,
        };
        let index = Arc::clone(&self.index);
        let emails = tokio::task::spawn_blocking(move || {
            index.record_snapshot(&input).map(|()| input.emails)
        })
        .await
        .map_err(|error| Failure::other(error.to_string()))?
        .map_err(|error| Failure::index(&error))?;

        let emails = Arc::new(emails);
        let handlers = lock(&self.handlers).clone();
        for handler in handlers {
            if let Err(error) = handler(Arc::clone(&emails)).await {
                logger().warn(
                    "Handling new mail failed",
                    SOURCE,
                    Some(json!({ "error": error.to_string() })),
                );
            }
        }
        Ok(synced_at)
    }

    fn clear_timer(&self) {
        if let Some((_, handle)) = lock(&self.timer).take() {
            handle.abort();
        }
    }

    fn schedule_next_run(self: &Arc<Self>) {
        if !self.started.load(Ordering::SeqCst) || !self.status().enabled {
            return;
        }
        let delay_ms = i64::from(self.status().interval_minutes.max(1)) * 60_000;
        self.schedule_timer(delay_ms, "interval");
    }

    fn schedule_failure_retry(self: &Arc<Self>, kind: FailureKind) {
        let count = {
            let mut failures = lock(&self.failures);
            match kind {
                FailureKind::Auth => {
                    failures.auth += 1;
                    failures.transient = 0;
                    failures.auth
                }
                FailureKind::Transient => {
                    failures.transient += 1;
                    failures.auth = 0;
                    failures.transient
                }
            }
        };
        let (min, max) = match kind {
            FailureKind::Auth => (AUTH_BACKOFF_MIN_MS, AUTH_BACKOFF_MAX_MS),
            FailureKind::Transient => (TRANSIENT_BACKOFF_MIN_MS, TRANSIENT_BACKOFF_MAX_MS),
        };
        let delay_ms = min
            .saturating_mul(1_i64 << count.saturating_sub(1).min(20))
            .min(max);
        self.status().backoff_until = iso_from_millis(now_millis() + delay_ms);
        let reason = match kind {
            FailureKind::Auth => "auth-retry",
            FailureKind::Transient => "transient-retry",
        };
        self.schedule_timer(delay_ms, reason);
    }

    fn schedule_timer(self: &Arc<Self>, delay_ms: i64, reason: &'static str) {
        let mut timer = lock(&self.timer);
        if let Some((_, handle)) = timer.take() {
            handle.abort();
        }
        self.status().next_run_at = iso_from_millis(now_millis() + delay_ms);
        let generation = self.timer_generation.fetch_add(1, Ordering::SeqCst);
        let this = Arc::clone(self);
        let handle = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(u64::try_from(delay_ms).unwrap_or(0))).await;
            // A fired timer is no longer this service's to cancel (clearTimeout of a fired timer does nothing).
            {
                let mut timer = lock(&this.timer);
                if timer
                    .as_ref()
                    .is_some_and(|(owner, _)| *owner == generation)
                {
                    timer.take();
                }
            }
            this.run_now(reason.to_owned()).await;
        });
        *timer = Some((generation, handle));
    }

    // autoSyncFolder may list several folders ("INBOX,Sent") for the index sync, but IDLE watches one mailbox per
    // connection: the first; INBOX for `*` (every real folder), where new mail arrives.
    fn primary_idle_folder(&self) -> Option<String> {
        let status = self.status();
        let first = status.folder.as_deref()?.split(',').next()?.trim();
        match first {
            "" => None,
            "*" => Some("INBOX".to_owned()),
            folder => Some(folder.to_owned()),
        }
    }

    fn start_idle_loop(self: &Arc<Self>) {
        if !self.status().idle_enabled || self.primary_idle_folder().is_none() {
            return;
        }
        if self.idle_loop.swap(true, Ordering::SeqCst) {
            return;
        }
        let this = Arc::clone(self);
        tokio::spawn(async move {
            this.idle_loop_body().await;
            this.status().idle_watching = false;
            this.idle_loop.store(false, Ordering::SeqCst);
        });
    }

    /// Watches on until `folder` has been quiet for IDLE_SETTLE_QUIET_MS, or IDLE_SETTLE_MAX_MS passed. A failed
    /// watch ends it: the sync runs anyway, and the loop's next IDLE reports the failure.
    async fn settle_idle_changes(&self, folder: &str) {
        let until = now_millis() + IDLE_SETTLE_MAX_MS;
        while now_millis() < until {
            match self
                .mailbox
                .wait_for_mailbox_changes(folder, IDLE_SETTLE_QUIET_MS)
                .await
            {
                Ok(result) if result.changed => {}
                _ => return,
            }
        }
    }

    async fn idle_loop_body(self: &Arc<Self>) {
        let mut fail_count: u32 = 0;
        loop {
            let (enabled, idle_enabled, idle_max_seconds) = {
                let status = self.status();
                (status.enabled, status.idle_enabled, status.idle_max_seconds)
            };
            let Some(folder) = self.primary_idle_folder() else {
                return;
            };
            if !self.started.load(Ordering::SeqCst) || !enabled || !idle_enabled {
                return;
            }
            if !self.leader.try_acquire() {
                {
                    let mut status = self.status();
                    status.leader = Some(false);
                    status.idle_watching = false;
                }
                sleep_ms(IDLE_FOLLOWER_RECHECK_MS).await;
                continue;
            }
            {
                let mut status = self.status();
                status.leader = Some(true);
                status.idle_watching = true;
            }
            let iteration_started_at = now_millis();
            match self
                .mailbox
                .wait_for_mailbox_changes(&folder, i64::from(idle_max_seconds) * 1000)
                .await
            {
                Ok(result) => {
                    fail_count = 0;
                    let changed = {
                        let mut status = self.status();
                        status.last_idle_at = Some(result.checked_at.clone());
                        status.last_idle_error = None;
                        if result.changed {
                            status.last_idle_change_at = Some(result.checked_at.clone());
                            status.last_idle_event_count = Some(result.events.len() as u64);
                        }
                        result.changed
                    };
                    if changed {
                        self.settle_idle_changes(&folder).await;
                        Arc::clone(self).run_now("idle".into()).await;
                    } else {
                        // A change-free cycle should have blocked for about idleMaxSeconds; one that returned far
                        // sooner (a no-op IDLE, a fast-failing reconnect) waits out the floor instead of spinning.
                        let remaining =
                            IDLE_ITERATION_FLOOR_MS - (now_millis() - iteration_started_at);
                        if remaining > 0 {
                            sleep_ms(remaining).await;
                        }
                    }
                }
                Err(error) => {
                    let failure = Failure::mail(&error);
                    self.status().last_idle_error = Some(failure.message.clone());
                    logger().warn(
                        "Mailbox IDLE watch failed",
                        SOURCE,
                        Some(json!({ "folder": folder, "failureKind": failure.kind, "error": failure.message })),
                    );
                    if failure.kind == FailureKind::Auth {
                        {
                            let mut status = self.status();
                            status.last_failure_kind = Some(FailureKind::Auth);
                            status.last_error = Some(failure.message);
                        }
                        self.schedule_failure_retry(FailureKind::Auth);
                        return;
                    }
                    let delay_ms = (1000_i64 << fail_count.min(20)).min(300_000);
                    fail_count += 1;
                    sleep_ms(delay_ms).await;
                }
            }
        }
    }
}

async fn sleep_ms(ms: i64) {
    tokio::time::sleep(Duration::from_millis(u64::try_from(ms).unwrap_or(0))).await;
}

// ---------------------------------------------------------------------------------------------------------------------
// The first full index (ADR-017): every folder's whole history, newest first, in bounded windows. Each window is the
// full-sync backfill (`full: true`), committed as it lands, so the walk resumes from the checkpoints after a restart
// and a folder already complete is never fetched again.

/// One folder in the first full index.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FolderIndexProgress {
    pub folder: String,
    /// Messages of this folder in the index.
    pub indexed: u64,
    /// Messages the server reports in it.
    pub total: u64,
    pub complete: bool,
    /// Why the last window of this folder failed; the folder is left for the next run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Where the first full index stands; handed to the progress callback after every window.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FirstIndexProgress {
    pub folders: Vec<FolderIndexProgress>,
    /// Windows fetched by this run.
    pub windows: u64,
}

impl FirstIndexProgress {
    pub fn indexed(&self) -> u64 {
        self.folders.iter().map(|f| f.indexed.min(f.total)).sum()
    }

    pub fn total(&self) -> u64 {
        self.folders.iter().map(|f| f.total).sum()
    }

    /// 0–100; 100 only once every folder's history is indexed.
    pub fn percent(&self) -> f64 {
        if self.complete() {
            return 100.0;
        }
        let total = self.total();
        if total == 0 {
            return 0.0;
        }
        (self.indexed() as f64 / total as f64 * 100.0).min(99.9)
    }

    pub fn complete(&self) -> bool {
        self.folders.iter().all(|f| f.complete)
    }

    pub fn failed(&self) -> impl Iterator<Item = &FolderIndexProgress> {
        self.folders.iter().filter(|f| f.error.is_some())
    }
}

#[derive(Debug, Clone, Copy)]
pub struct FirstIndexOptions {
    /// Messages fetched per folder per window.
    pub window: u32,
    /// No new window starts after this; the run returns what it has and the next one continues.
    pub deadline: Option<std::time::Instant>,
}

impl Default for FirstIndexOptions {
    fn default() -> Self {
        Self {
            window: 250,
            deadline: None,
        }
    }
}

/// A folder that can be opened (not a `\Noselect` parent).
pub fn selectable(folder: &pmb_core::types::FolderInfo) -> bool {
    folder.noselect != Some(true)
        && !folder
            .flags
            .iter()
            .any(|flag| flag.eq_ignore_ascii_case("\\noselect"))
}

/// The folder's mail is all in the index: its history, and anything that arrived since its checkpoint (the folder's
/// UIDNEXT now, from the folder list) — Bridge may still be importing a folder when its history walk finishes.
fn history_complete(
    checkpoint: &MailboxSyncCheckpoint,
    folder: &pmb_core::types::FolderInfo,
) -> bool {
    checkpoint.history_complete() && checkpoint.reaches(folder.uid_next)
}

/// How much of the first full index is done, from the folder list and the checkpoints alone (no message is read):
/// `None` once every selectable folder's history is indexed, else an estimate in percent (0–99). A folder's share is
/// the part of its UID range walked back so far.
pub fn first_index_estimate(
    folders: &[pmb_core::types::FolderInfo],
    checkpoints: &IndexMap<String, MailboxSyncCheckpoint>,
) -> Option<f64> {
    let (mut covered, mut total, mut complete) = (0.0, 0.0, true);
    for folder in folders.iter().filter(|f| selectable(f)) {
        let messages = folder.messages.unwrap_or(0) as f64;
        total += messages;
        match checkpoints.get(&folder.path) {
            Some(checkpoint) if history_complete(checkpoint, folder) => covered += messages,
            Some(checkpoint) => {
                complete = false;
                if let (Some(floor), Some(highest)) =
                    (checkpoint.backfilled_to_uid, checkpoint.highest_uid)
                    && highest > 0
                {
                    let span = f64::from(highest.saturating_sub(floor) + 1) / f64::from(highest);
                    covered += messages * span.min(1.0);
                }
            }
            None => complete = false,
        }
    }
    if complete {
        return None;
    }
    Some(if total == 0.0 {
        0.0
    } else {
        (covered / total * 100.0).min(99.0)
    })
}

async fn blocking<T: Send + 'static>(
    index: &Arc<LocalIndexService>,
    work: impl FnOnce(&LocalIndexService) -> Result<T, IndexError> + Send + 'static,
) -> Result<T, String> {
    let index = Arc::clone(index);
    tokio::task::spawn_blocking(move || work(&index))
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())
}

/// Runs the first full index until every folder's history is in the index, the deadline passes, or the connection
/// fails (`Err`; what was committed stays). Folders go round-robin, one window each per round, INBOX first, so every
/// folder's newest mail is searchable early. A folder that fails is reported and skipped for the rest of this run.
pub async fn run_first_index(
    imap: &SimpleImapService,
    index: &Arc<LocalIndexService>,
    options: FirstIndexOptions,
    mut on_progress: impl FnMut(&FirstIndexProgress) + Send,
) -> Result<FirstIndexProgress, String> {
    // On the background connection, cached for a few minutes: never the connections tool calls use (ADR-028).
    let mut folders: Vec<_> = imap
        .get_folders_in_background()
        .await
        .map_err(|error| error.to_string())?
        .into_iter()
        .filter(selectable)
        .collect();
    folders.sort_by_key(|f| !f.path.eq_ignore_ascii_case("INBOX"));
    let checkpoints = blocking(index, LocalIndexService::get_sync_checkpoint_map).await?;
    let pending = |folder: &pmb_core::types::FolderInfo| {
        !checkpoints
            .get(&folder.path)
            .is_some_and(|checkpoint| history_complete(checkpoint, folder))
    };
    // The exact per-folder counts cost a full status read: only when there is something to do.
    let counts: HashMap<String, u64> = if folders.iter().any(&pending) {
        blocking(index, LocalIndexService::get_status)
            .await?
            .history
            .into_iter()
            .map(|h| (h.folder, h.indexed_messages))
            .collect()
    } else {
        HashMap::new()
    };
    let mut progress = FirstIndexProgress {
        folders: folders
            .iter()
            .map(|f| {
                let total = f.messages.unwrap_or(0);
                let complete = !pending(f);
                FolderIndexProgress {
                    folder: f.path.clone(),
                    indexed: if complete {
                        total
                    } else {
                        counts.get(&f.path).copied().unwrap_or(0)
                    },
                    total,
                    complete,
                    error: None,
                }
            })
            .collect(),
        windows: 0,
    };
    on_progress(&progress);

    loop {
        let round: Vec<usize> = (0..progress.folders.len())
            .filter(|&i| !progress.folders[i].complete && progress.folders[i].error.is_none())
            .collect();
        if round.is_empty() {
            return Ok(progress);
        }
        for i in round {
            if options
                .deadline
                .is_some_and(|d| std::time::Instant::now() >= d)
            {
                return Ok(progress);
            }
            let folder = progress.folders[i].folder.clone();
            let checkpoints: HashMap<String, MailboxSyncCheckpoint> =
                blocking(index, LocalIndexService::get_sync_checkpoint_map)
                    .await?
                    .into_iter()
                    .collect();
            let collected = imap
                .collect_emails_for_index(SyncEmailsInput {
                    folder: Some(folder.clone()),
                    full: true,
                    limit_per_folder: Some(i64::from(options.window)),
                    checkpoints: Some(checkpoints),
                    ..SyncEmailsInput::default()
                })
                .await;
            let snapshot = match collected {
                Ok(snapshot) => snapshot,
                Err(error)
                    if is_likely_authentication_error(&error)
                        || pmb_mail::imap_errors::is_likely_connection_error(&error) =>
                {
                    return Err(error.to_string());
                }
                Err(error) => {
                    logger().warn(
                        "First index: a folder failed",
                        SOURCE,
                        Some(json!({ "folder": folder, "error": error.to_string() })),
                    );
                    progress.folders[i].error = Some(error.to_string());
                    on_progress(&progress);
                    continue;
                }
            };
            let input = SnapshotInput {
                folders: snapshot.folders,
                folder_list_complete: true,
                emails: snapshot.emails,
                synced_at: snapshot.synced_at,
                folder_stats: snapshot.folder_stats,
            };
            let status = blocking(index, move |index| index.record_snapshot(&input)).await?;
            progress.windows += 1;
            if let Some(entry) = status.history.iter().find(|h| h.folder == folder) {
                let current = &mut progress.folders[i];
                current.indexed = entry.indexed_messages;
                current.total = entry.server_messages.unwrap_or(current.total);
                current.complete = entry.history_complete;
                if current.complete {
                    // A folder whose history is all in the index counts as fully indexed, even when the server holds
                    // a message the index files elsewhere (a duplicate Message-ID).
                    current.indexed = current.total;
                }
            }
            on_progress(&progress);
        }
    }
}

/// The after-sync task of a server: continue an unfinished first full index (small windows, so tool calls are never
/// held up for long), then the usual metadata enrichment pass. Runs on the sync lease holder only.
pub fn first_index_after_sync_task(
    imap: Arc<SimpleImapService>,
    index: Arc<LocalIndexService>,
) -> AfterSyncTask {
    let enrich = crate::enrich::after_sync_task(Arc::clone(&imap), Arc::clone(&index));
    Arc::new(move || {
        let (imap, index, enrich) = (Arc::clone(&imap), Arc::clone(&index), Arc::clone(&enrich));
        Box::pin(async move {
            let options = FirstIndexOptions {
                window: 100,
                deadline: None,
            };
            match run_first_index(&imap, &index, options, |_| {}).await {
                Ok(progress) if progress.windows > 0 => logger().info(
                    "First index progress",
                    SOURCE,
                    Some(json!({
                        "complete": progress.complete(),
                        "indexed": progress.indexed(),
                        "total": progress.total(),
                        "failedFolders": progress.failed().map(|f| &f.folder).collect::<Vec<_>>(),
                    })),
                ),
                Ok(_) => {}
                Err(error) => logger().warn(
                    "First index stopped; the next sync continues it",
                    SOURCE,
                    Some(json!({ "error": error })),
                ),
            }
            enrich().await;
        })
    })
}
