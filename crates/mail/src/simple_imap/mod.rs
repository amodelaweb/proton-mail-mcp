//! IMAP against Proton Bridge (reference `services/simple-imap-service.ts`).
//!
//! One connection per service, shared by every operation. `with_mailbox` is imapflow's mailbox lock: it waits for
//! the connection, opens the folder (EXAMINE for reads, SELECT for changes) and hands the connection over until the
//! returned guard is dropped. The IDLE watcher holds the same lock and yields it as soon as anyone else waits.

mod attachments;
pub(crate) mod conn;
mod labels;
pub(crate) mod lenient;
mod messages;
pub mod parse;
pub mod pure;

use std::collections::{HashMap, HashSet};
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::time::{Duration, Instant};

use async_imap::imap_proto::{AttributeValue, MailboxDatum, Response};
use async_imap::types::UnsolicitedResponse;
use indexmap::IndexMap;
use pmb_core::logger::logger;
use pmb_core::types::{EmailDetail, EmailSummary, FolderInfo, HtmlBody, ProtonMailConfig};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::{Mutex, MutexGuard, Notify, watch};

pub use attachments::*;
pub use labels::{LabelSource, MessageLabels};
pub use messages::*;
pub use parse::{ParsedAttachment, ParsedMail};
pub use pure::*;

use self::conn::Conn;
use crate::error::{MailError, Result};
use crate::imap_errors::is_likely_authentication_error;

/// What one IDLE wait saw.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IdleResult {
    pub folder: String,
    pub timeout_ms: u64,
    pub checked_at: String,
    pub changed: bool,
    pub events: Vec<Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ServerInfo {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub greeting: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FoldersSync {
    pub synced_at: String,
    pub folders: Vec<FolderInfo>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateFolderResult {
    pub path: String,
    pub created: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub folder: Option<FolderInfo>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RenameFolderResult {
    pub path: String,
    pub new_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub folder: Option<FolderInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteFolderResult {
    pub path: String,
    pub deleted: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClearCacheResult {
    pub cleared_messages: usize,
    pub cleared_folders: bool,
}

#[derive(Default)]
struct State {
    folder_cache: Option<(Vec<FolderInfo>, i64)>,
    /// Paths, flags and roles without fresh counts: kept across count invalidations (see `get_folder_structure`).
    folder_structure: Option<(Vec<FolderInfo>, i64)>,
    message_cache: IndexMap<String, EmailSummary>,
    last_sync_at: Option<String>,
    last_idle_at: Option<String>,
    last_idle_change_at: Option<String>,
    last_idle_event_count: Option<usize>,
    last_idle_error: Option<String>,
    consecutive_fast_idle_returns: u32,
    identity_checked: bool,
    last_flag_sweep_at: HashMap<String, i64>,
    /// How long each folder's last SELECT or EXAMINE took (ms), or the bound it ran past: a read allows twice that.
    open_ms: HashMap<String, u64>,
    /// When this process last changed mail (epoch ms): the local store answers reads only from folders synced after.
    last_write_ms: i64,
}

type IdleWatch = watch::Receiver<Option<Result<IdleResult>>>;
type IdleRef<'a> = watch::Ref<'a, Option<Result<IdleResult>>>;

pub struct SimpleImapService {
    config: ProtonMailConfig,
    op_delay_ms: u64,
    conn: Arc<Mutex<Option<Conn>>>,
    /// Long-lived connections for label lookups (`labels`), beside `conn`.
    label_pool: Vec<Arc<Mutex<Option<Conn>>>>,
    label_cache: StdMutex<labels::LabelCache>,
    /// The background-class connection (label warm-up, enrichment's `fetch_sources`).
    label_warm_slot: Arc<Mutex<Option<Conn>>>,
    /// The label cache was read from the data dir (once), and has changes not written back yet.
    label_cache_loaded: AtomicBool,
    label_cache_dirty: AtomicBool,
    /// Reads running right now (a message read, a label lookup): background-class work pauses while any is.
    label_readers: AtomicUsize,
    /// When the last interactive call ended (epoch ms): background work stays paused INTERACTIVE_QUIET_MS after it.
    interactive_ended_at: std::sync::atomic::AtomicI64,
    label_warmup_started: AtomicBool,
    /// Wakes the background warm-up (a folder is not read whole).
    label_fill_wanted: Arc<Notify>,
    label_source: StdMutex<Option<Arc<dyn LabelSource>>>,
    /// Where a view id's copy in a real folder is found (the index, in the server): ADR-032.
    copy_source: StdMutex<Option<Arc<dyn CopySource>>>,
    /// How long a search of every folder may run (`SEARCH_ALL_FOLDERS_BUDGET_MS`).
    pub(crate) search_budget: Duration,
    /// Testing: replaces a MOVE's own bound (`BULK_ITEM_TIMEOUT_MS`, `BULK_BATCH_TIMEOUT_MS`).
    move_timeout: Option<Duration>,
    /// Testing: replaces the PDF reader's own time limit (`PDF_EXTRACTION_TIMEOUT`); held in a lock so a test can set it
    /// on a service the dispatcher already shares.
    pub(crate) pdf_timeout: StdMutex<Option<Duration>>,
    /// A connection idle this long gets a NOOP, so Bridge keeps the warm session (`conn` is index 0, then the pool).
    keepalive: Duration,
    keepalive_started: Vec<AtomicBool>,
    /// Operations waiting for the connection; the IDLE watcher yields while this is not zero.
    pending_ops: AtomicUsize,
    abort_connect: Notify,
    last_op: Mutex<Option<Instant>>,
    state: StdMutex<State>,
    /// One running IDLE session per folder; later callers wait on it.
    idle_sessions: StdMutex<HashMap<String, (u64, IdleWatch)>>,
    idle_ids: AtomicU64,
    /// Added to the clock of the caches (folder TTL, flag-sweep interval); moved forward by tests only.
    clock_offset_ms: std::sync::atomic::AtomicI64,
}

/// The connection with a folder open, held until dropped (imapflow's mailbox lock).
pub(crate) struct Mailbox<'a> {
    guard: MutexGuard<'a, Option<Conn>>,
    /// An interactive call's mark, released with the connection (after it, by field order).
    _interactive: Option<InteractiveGuard<'a>>,
}

impl Deref for Mailbox<'_> {
    type Target = Conn;
    fn deref(&self) -> &Conn {
        // INFALLIBLE: a Mailbox is only made from a connected guard.
        self.guard.as_ref().expect("connected")
    }
}

impl DerefMut for Mailbox<'_> {
    fn deref_mut(&mut self) -> &mut Conn {
        // INFALLIBLE: a Mailbox is only made from a connected guard.
        self.guard.as_mut().expect("connected")
    }
}

impl Mailbox<'_> {
    /// Drops the connection (a hung command, or one lost under its caller): the next user opens a fresh one.
    pub(crate) fn discard(mut self) {
        *self.guard = None;
    }

    pub(crate) fn uid_validity(&self) -> Option<String> {
        self.selected
            .as_ref()
            .and_then(|s| s.uid_validity)
            .map(|v| v.to_string())
    }

    pub(crate) fn exists(&self) -> u32 {
        self.selected.as_ref().map_or(0, |s| s.exists)
    }

    /// Refuses when the open folder's UIDVALIDITY is not the one the caller's id was made under.
    pub(crate) fn assert_uid_validity(&self, expected: Option<&str>) -> Result<()> {
        let Some(expected) = expected.filter(|e| !e.is_empty()) else {
            return Ok(());
        };
        if self.uid_validity().as_deref() != Some(expected) {
            return Err(MailError::failed(UID_VALIDITY_MISMATCH_ERROR));
        }
        Ok(())
    }
}

/// An interactive call in progress (queued or running): background work waits until none is, and then for
/// INTERACTIVE_QUIET_MS more (`wait_for_reads`).
pub struct InteractiveGuard<'a> {
    active: &'a AtomicUsize,
    ended_at: &'a std::sync::atomic::AtomicI64,
}

impl Drop for InteractiveGuard<'_> {
    fn drop(&mut self) {
        self.ended_at.store(now_ms(), Ordering::SeqCst);
        self.active.fetch_sub(1, Ordering::SeqCst);
    }
}

tokio::task_local! {
    /// Set on the task an interactive call runs on: background-class work it does inline (a refresh before a search,
    /// a sync it asked for) does not wait for the call itself.
    static INTERACTIVE_TASK: ();
}

/// Runs `call` as an interactive call (a tool call): marked on every `services` until it ends, and work it does
/// inline is not held back as background work.
pub async fn interactive_scope<F: std::future::Future>(
    services: &[&SimpleImapService],
    call: F,
) -> F::Output {
    let _marks: Vec<InteractiveGuard<'_>> = services.iter().map(|s| s.reading()).collect();
    INTERACTIVE_TASK.scope((), call).await
}

/// Runs `work` as part of an interactive call that spawned it (work the caller waits for on another task): it does not
/// wait for that call's own mark.
pub async fn on_interactive_task<F: std::future::Future>(work: F) -> F::Output {
    INTERACTIVE_TASK.scope((), work).await
}

pub(crate) fn in_interactive_task() -> bool {
    INTERACTIVE_TASK.try_with(|()| ()).is_ok()
}

/// Where one tool call's IMAP time went, summed over its connections (ADR-030): set up by the caller with
/// `with_call_phases`, filled in by the steps below, read back when the call ends. Milliseconds.
#[derive(Debug, Default)]
pub struct CallPhases {
    /// Waiting for a connection (the main one, then any label connection).
    pub wait_ms: AtomicU64,
    /// Reading off a command another caller gave up on.
    pub settle_ms: AtomicU64,
    /// Opening a connection: TCP, TLS, LOGIN, CAPABILITY.
    pub connect_ms: AtomicU64,
    /// SELECT or EXAMINE.
    pub select_ms: AtomicU64,
    /// A message read's FETCH.
    pub fetch_ms: AtomicU64,
    /// A message read's label lookup after its FETCH.
    pub labels_ms: AtomicU64,
    /// Steps of a message read taken as hung and made again on a connection of its own.
    pub retries: AtomicU64,
    /// When the call started: what its audit entry measures from.
    pub started: Option<Instant>,
    /// When the tool's own work started, after any approval asked of the person: what a send's budget measures from.
    pub work_started: std::sync::OnceLock<Instant>,
    /// Waiting for the local index's connection (a write holding it).
    pub index_wait_ms: AtomicU64,
    /// Local index work once it has its connection: queries, and writes a call makes.
    pub index_ms: AtomicU64,
    /// Checking that the index covers the folders a search needs.
    pub coverage_ms: AtomicU64,
    /// A refresh of the index run before a search.
    pub refresh_ms: AtomicU64,
}

impl CallPhases {
    /// The phases as log fields; `total` is the whole call, so what no phase covers shows as `otherMs`.
    pub fn fields(&self, total: Duration) -> Value {
        let get = |a: &AtomicU64| a.load(Ordering::Relaxed);
        let counted = get(&self.wait_ms)
            + get(&self.settle_ms)
            + get(&self.connect_ms)
            + get(&self.select_ms)
            + get(&self.fetch_ms)
            + get(&self.labels_ms)
            + get(&self.index_wait_ms)
            + get(&self.index_ms);
        let total = total.as_millis() as u64;
        json!({
            "ms": total,
            "waitMs": get(&self.wait_ms),
            "settleMs": get(&self.settle_ms),
            "connectMs": get(&self.connect_ms),
            "selectMs": get(&self.select_ms),
            "fetchMs": get(&self.fetch_ms),
            "labelsMs": get(&self.labels_ms),
            "indexWaitMs": get(&self.index_wait_ms),
            "indexMs": get(&self.index_ms),
            // Spans that contain the phases above (IMAP or index time inside them), so not added to `counted`.
            "coverageMs": get(&self.coverage_ms),
            "refreshMs": get(&self.refresh_ms),
            "otherMs": total.saturating_sub(counted),
            "readRetries": get(&self.retries),
        })
    }
}

tokio::task_local! {
    static CALL_PHASES: Arc<CallPhases>;
}

/// Runs `call` with `phases` collecting where its IMAP time goes.
pub async fn with_call_phases<F: std::future::Future>(
    phases: Arc<CallPhases>,
    call: F,
) -> F::Output {
    CALL_PHASES.scope(phases, call).await
}

/// How long the current tool call has run, when it is one (`with_call_phases` with `started`).
pub fn call_elapsed() -> Option<Duration> {
    CALL_PHASES
        .try_with(|phases| phases.started.map(|started| started.elapsed()))
        .ok()
        .flatten()
}

/// Marks the start of the current call's own work (once).
pub fn mark_call_work_started() {
    let _ = CALL_PHASES.try_with(|phases| phases.work_started.set(Instant::now()));
}

/// How long the current call's own work has run (`mark_call_work_started`, else the call's start).
pub fn call_work_elapsed() -> Option<Duration> {
    CALL_PHASES
        .try_with(|phases| {
            phases
                .work_started
                .get()
                .copied()
                .or(phases.started)
                .map(|started| started.elapsed())
        })
        .ok()
        .flatten()
}

/// Counts a message read's step made again on a connection of its own.
pub(crate) fn note_retry() {
    let _ = CALL_PHASES.try_with(|phases| phases.retries.fetch_add(1, Ordering::Relaxed));
}

/// Times one phase of the current call until dropped, so a step that is given up on (its future dropped by a
/// timeout) still counts the time it took.
pub struct PhaseTimer {
    phase: fn(&CallPhases) -> &AtomicU64,
    started: Instant,
}

impl PhaseTimer {
    pub fn start(phase: fn(&CallPhases) -> &AtomicU64) -> Self {
        Self {
            phase,
            started: Instant::now(),
        }
    }
}

impl Drop for PhaseTimer {
    fn drop(&mut self) {
        note_phase(self.phase, self.started.elapsed());
    }
}

/// Adds `elapsed` to one phase of the current call, if anyone is collecting.
pub fn note_phase(phase: fn(&CallPhases) -> &AtomicU64, elapsed: Duration) {
    let _ = CALL_PHASES.try_with(|phases| {
        phase(phases).fetch_add(elapsed.as_millis() as u64, Ordering::Relaxed);
    });
}

/// Finds the copy of a message in a real folder for a read of a view id (All Mail, Starred, Labels/*), so the read
/// opens that folder, not the view Bridge builds from every message it covers (ADR-032).
pub trait CopySource: Send + Sync {
    /// The id of `view_id`'s copy in a real folder, by its Message-ID when known.
    fn real_copy(&self, view_id: &str, message_id: Option<&str>) -> Option<String>;
    /// The message as the local store holds it (summary as of its folder's last sync, its content, and when that
    /// sync ran, epoch ms), so a read needs no Bridge (ADR-039). `None`: read it from Bridge.
    fn stored_email(
        &self,
        _email_id: &str,
    ) -> Option<(EmailSummary, pmb_core::types::StoredBody, Option<i64>)> {
        None
    }
}

pub(crate) struct PendingGuard<'a>(&'a AtomicUsize);

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Removes the per-folder IDLE mark however the session ends, a failed connect or a dropped caller included.
struct IdleMark<'a> {
    sessions: &'a StdMutex<HashMap<String, (u64, IdleWatch)>>,
    folder: String,
    id: u64,
}

impl Drop for IdleMark<'_> {
    fn drop(&mut self) {
        let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        if sessions
            .get(&self.folder)
            .is_some_and(|(id, _)| *id == self.id)
        {
            sessions.remove(&self.folder);
        }
    }
}

pub(crate) fn now_ms() -> i64 {
    pmb_core::js::now_millis()
}

pub(crate) fn now_iso() -> String {
    pmb_core::js::now_iso()
}

fn clamp(value: Option<i64>, default: i64, min: i64, max: i64) -> i64 {
    value.map_or(default, |v| v.clamp(min, max))
}

fn idle_event(response: &Response<'_>, exists: &mut u32) -> Option<Value> {
    match response {
        Response::MailboxData(MailboxDatum::Exists(count)) => (*count != *exists).then(|| {
            *exists = *count;
            json!({ "type": "exists", "count": count })
        }),
        Response::Expunge(seq) => {
            *exists = exists.saturating_sub(1);
            Some(json!({ "type": "expunge", "seq": seq }))
        }
        Response::Fetch(seq, attributes) => {
            let uid = attributes.iter().find_map(|a| match a {
                AttributeValue::Uid(uid) => Some(*uid),
                _ => None,
            });
            attributes
                .iter()
                .any(|a| matches!(a, AttributeValue::Flags(_)))
                .then(|| json!({ "type": "flags", "seq": seq, "uid": uid }))
        }
        _ => None,
    }
}

impl SimpleImapService {
    pub fn new(config: ProtonMailConfig) -> Self {
        let op_delay_ms = config.runtime.op_delay_ms;
        Self::with_op_delay(config, op_delay_ms)
    }

    /// `op_delay_ms`: the least time between two operations (PROTONMAIL_OP_DELAY_MS).
    pub fn with_op_delay(config: ProtonMailConfig, op_delay_ms: u64) -> Self {
        Self {
            config,
            op_delay_ms,
            conn: Arc::new(Mutex::new(None)),
            label_pool: (0..labels::LABEL_POOL_SIZE)
                .map(|_| Arc::new(Mutex::new(None)))
                .collect(),
            label_cache: StdMutex::new(HashMap::new()),
            label_warm_slot: Arc::new(Mutex::new(None)),
            label_cache_loaded: AtomicBool::new(false),
            label_cache_dirty: AtomicBool::new(false),
            label_readers: AtomicUsize::new(0),
            interactive_ended_at: std::sync::atomic::AtomicI64::new(0),
            label_warmup_started: AtomicBool::new(false),
            label_fill_wanted: Arc::new(Notify::new()),
            label_source: StdMutex::new(None),
            copy_source: StdMutex::new(None),
            search_budget: Duration::from_millis(SEARCH_ALL_FOLDERS_BUDGET_MS),
            move_timeout: None,
            pdf_timeout: StdMutex::new(None),
            keepalive: Duration::from_millis(KEEPALIVE_MS),
            keepalive_started: (0..=labels::LABEL_POOL_SIZE + 1)
                .map(|_| AtomicBool::new(false))
                .collect(),
            pending_ops: AtomicUsize::new(0),
            abort_connect: Notify::new(),
            last_op: Mutex::new(None),
            state: StdMutex::new(State::default()),
            idle_sessions: StdMutex::new(HashMap::new()),
            idle_ids: AtomicU64::new(0),
            clock_offset_ms: std::sync::atomic::AtomicI64::new(0),
        }
    }

    /// The clock the caches are timed by.
    pub(crate) fn clock_ms(&self) -> i64 {
        now_ms() + self.clock_offset_ms.load(Ordering::SeqCst)
    }

    /// Moves the cache clock forward, so a test sees the folder cache expire without waiting for it.
    #[cfg(feature = "testing")]
    pub fn advance_clock(&self, ms: i64) {
        self.clock_offset_ms.fetch_add(ms, Ordering::SeqCst);
    }

    pub fn config(&self) -> &ProtonMailConfig {
        &self.config
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    // ---- connection ------------------------------------------------------------------------------------------------

    /// Waits for the connection (counted as a waiter, so IDLE yields) and makes sure it is open.
    async fn acquire(&self) -> Result<MutexGuard<'_, Option<Conn>>> {
        self.pending_ops.fetch_add(1, Ordering::SeqCst);
        let pending = PendingGuard(&self.pending_ops);
        let mut guard = self.conn.lock().await;
        drop(pending);
        self.ensure_connected(&mut guard).await?;
        self.start_keepalive(0, &self.conn);
        Ok(guard)
    }

    /// Once per connection slot: a task that NOOPs the slot's connection when it has been idle `keepalive`, so
    /// Bridge does not log the warm session out (RFC 3501 5.4: a server's inactivity timer is at least 30 minutes).
    /// It holds the slot weakly and ends with the service; a NOOP that fails drops the connection.
    fn start_keepalive(&self, index: usize, slot: &Arc<Mutex<Option<Conn>>>) {
        if self.keepalive_started[index].swap(true, Ordering::SeqCst) {
            return;
        }
        let slot = Arc::downgrade(slot);
        let every = self.keepalive;
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(every / 2).await;
                let Some(slot) = slot.upgrade() else { return };
                // Held: in use, so not idle.
                let Ok(mut guard) = slot.try_lock() else {
                    continue;
                };
                let Some(conn) = guard.as_mut() else { continue };
                if conn.idle_for() < every || !conn.is_usable() {
                    continue;
                }
                let alive = tokio::time::timeout(Duration::from_secs(30), conn.noop()).await;
                if !matches!(alive, Ok(Ok(()))) {
                    *guard = None;
                }
            }
        });
    }

    /// Testing: how long a connection may sit idle before its keep-alive NOOP.
    #[cfg(feature = "testing")]
    pub fn set_keepalive(&mut self, every: Duration) {
        self.keepalive = every;
    }

    /// Testing: how long a search of every folder may run.
    #[cfg(feature = "testing")]
    pub fn set_search_budget(&mut self, budget: Duration) {
        self.search_budget = budget;
    }

    /// Testing: how long a MOVE may take before its outcome is checked.
    #[cfg(feature = "testing")]
    pub fn set_move_timeout(&mut self, timeout: Duration) {
        self.move_timeout = Some(timeout);
    }

    /// Testing: the PDF reader's time limit, to reach its timeout with a small file.
    #[cfg(feature = "testing")]
    pub fn set_pdf_timeout(&self, timeout: Duration) {
        *self
            .pdf_timeout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(timeout);
    }

    /// A MOVE's bound in ms: `default`, unless a test set another.
    pub(crate) fn move_bound(&self, default: u64) -> u64 {
        self.move_timeout.map_or(default, |t| {
            u64::try_from(t.as_millis()).unwrap_or(u64::MAX)
        })
    }

    /// The most one email's move takes: its MOVE's bound and the check after a timeout (`MOVE_CHECK_MS`).
    pub fn single_move_budget_ms(&self) -> u64 {
        self.move_bound(BULK_ITEM_TIMEOUT_MS) + MOVE_CHECK_MS
    }

    /// The slot's connection, ready for a command. One left with a command a caller gave up on gets READ_SETTLE_MS
    /// for its answer, then is replaced: Bridge may take minutes over an abandoned search (ADR-025, ADR-027).
    async fn ensure_connected(&self, guard: &mut Option<Conn>) -> Result<()> {
        if let Some(conn) = guard.as_mut() {
            let timer = PhaseTimer::start(|p| &p.settle_ms);
            let settled =
                tokio::time::timeout(Duration::from_millis(READ_SETTLE_MS), conn.settle()).await;
            drop(timer);
            if matches!(settled, Ok(Ok(())))
                && conn.is_usable()
                && (!conn.has_pending_data() || conn.noop().await.is_ok())
            {
                return Ok(());
            }
            // Gone, or left mid-command by a caller that gave up: never reused.
            *guard = None;
        }
        let timer = PhaseTimer::start(|p| &p.connect_ms);
        let opened = tokio::select! {
            opened = conn::open(&self.config) => opened,
            () = self.abort_connect.notified() => {
                Err(MailError::imap("Connection closed", Some("NoConnection")))
            }
        };
        drop(timer);
        *guard = Some(opened?);
        Ok(())
    }

    /// Opens the connection now (it is otherwise opened on first use).
    pub async fn connect(&self) -> Result<()> {
        self.acquire().await.map(drop)
    }

    /// Drops a connection that is still being opened, so it cannot finish after the caller gave up.
    pub fn abort_connecting(&self) {
        self.abort_connect.notify_waiters();
    }

    pub async fn disconnect(&self) -> Result<()> {
        self.pending_ops.fetch_add(1, Ordering::SeqCst);
        let pending = PendingGuard(&self.pending_ops);
        let mut guard = self.conn.lock().await;
        drop(pending);
        let mut conns: Vec<Conn> = guard.take().into_iter().collect();
        drop(guard);
        for slot in self.label_pool.iter().chain([&self.label_warm_slot]) {
            conns.extend(slot.lock().await.take());
        }
        for mut conn in conns {
            // A command a caller gave up on finishes first: Bridge never sees it cut off.
            let settled = tokio::time::timeout(Duration::from_secs(5), conn.settle()).await;
            if matches!(settled, Ok(Ok(()))) && conn.is_usable() {
                conn.logout().await;
            }
        }
        Ok(())
    }

    /// Whether a usable connection is open right now (without waiting for it).
    pub fn is_connected(&self) -> bool {
        match self.conn.try_lock() {
            Ok(mut guard) => guard.as_mut().is_some_and(Conn::is_usable),
            // Held by an operation or the IDLE watcher: in use, so connected.
            Err(_) => true,
        }
    }

    pub async fn ping(&self) -> Result<()> {
        let mut guard = self.acquire().await?;
        // INFALLIBLE: acquire connected it.
        guard.as_mut().expect("connected").noop().await
    }

    /// What Bridge announces about itself (its greeting and ID answer), for bug reports. Empty before a connection.
    pub fn get_server_info(&self) -> ServerInfo {
        let text = |value: Option<&String>| {
            value
                .map(|v| v.trim())
                .filter(|v| !v.is_empty())
                .map(|v| pmb_core::js::utf16_prefix(v, 120).to_owned())
        };
        let Ok(guard) = self.conn.try_lock() else {
            return ServerInfo::default();
        };
        let Some(conn) = guard.as_ref() else {
            return ServerInfo::default();
        };
        ServerInfo {
            greeting: text(conn.info.greeting.as_ref()),
            version: text(conn.info.id.get("version")),
            os: text(conn.info.id.get("os")),
            name: text(conn.info.id.get("name")),
        }
    }

    async fn throttle(&self) {
        if self.op_delay_ms == 0 {
            return;
        }
        let mut last = self.last_op.lock().await;
        if let Some(previous) = *last {
            let gap = Duration::from_millis(self.op_delay_ms).saturating_sub(previous.elapsed());
            if !gap.is_zero() {
                tokio::time::sleep(gap).await;
            }
        }
        *last = Some(Instant::now());
    }

    /// The mailbox lock: an interactive connection (`interactive_connection`) with `folder` open, read-only (EXAMINE)
    /// or not (SELECT).
    pub(crate) async fn with_mailbox(&self, folder: &str, read_only: bool) -> Result<Mailbox<'_>> {
        self.throttle().await;
        let (guard, mark) = self.interactive_connection().await?;
        self.open_in(guard, folder, read_only, Some(mark)).await
    }

    /// The background connection with `folder` open read-only, for a sync's long fetches: a read on `conn` never
    /// queues behind them (its own connection, as label warm-up and enrichment use).
    pub(crate) async fn with_background_mailbox(&self, folder: &str) -> Result<Mailbox<'_>> {
        self.throttle().await;
        let guard = self.background_connection().await?;
        self.open_in(guard, folder, true, None).await
    }

    /// A message read's connection, `folder` open read-only.
    pub(crate) async fn with_read_mailbox(&self, folder: &str) -> Result<Mailbox<'_>> {
        self.with_mailbox(folder, true).await
    }

    /// The connection an interactive call (a read or a write) runs on: the main one, or, when that is still taken
    /// after READ_CONN_WAIT_MS, whichever of it and the label connections frees first (ADR-025, ADR-029). Waiting
    /// counts as pending, so the IDLE watch on the main connection yields. A command another caller gave up on gets
    /// READ_SETTLE_MS to answer before its connection is replaced (`ensure_connected`).
    async fn interactive_connection(
        &self,
    ) -> Result<(MutexGuard<'_, Option<Conn>>, InteractiveGuard<'_>)> {
        let mark = self.reading();
        self.pending_ops.fetch_add(1, Ordering::SeqCst);
        let pending = PendingGuard(&self.pending_ops);
        let waited = PhaseTimer::start(|p| &p.wait_ms);
        let main = self.conn.lock();
        tokio::pin!(main);
        let (mut guard, index) =
            match tokio::time::timeout(Duration::from_millis(READ_CONN_WAIT_MS), &mut main).await {
                Ok(guard) => (guard, 0),
                Err(_) => {
                    let lanes = self.label_pool.iter().map(|slot| Box::pin(slot.lock()));
                    tokio::select! {
                        guard = &mut main => (guard, 0),
                        (guard, lane, _) = futures::future::select_all(lanes) => (guard, lane + 1),
                    }
                }
            };
        drop(waited);
        drop(pending);
        self.ensure_connected(&mut guard).await?;
        let slot = match index {
            0 => &self.conn,
            lane => &self.label_pool[lane - 1],
        };
        self.start_keepalive(index, slot);
        Ok((guard, mark))
    }

    async fn open_in<'a>(
        &self,
        mut guard: MutexGuard<'a, Option<Conn>>,
        folder: &str,
        read_only: bool,
        interactive: Option<InteractiveGuard<'a>>,
    ) -> Result<Mailbox<'a>> {
        let timer = PhaseTimer::start(|p| &p.select_ms);
        let opened = self.open_folder(&mut guard, folder, read_only).await;
        drop(timer);
        opened?;
        Ok(Mailbox {
            guard,
            _interactive: interactive,
        })
    }

    /// SELECT (or EXAMINE) on a connected slot, once more on a fresh connection when Bridge closed this one.
    async fn open_folder(
        &self,
        guard: &mut MutexGuard<'_, Option<Conn>>,
        folder: &str,
        read_only: bool,
    ) -> Result<()> {
        let started = Instant::now();
        // INFALLIBLE: the caller connected it.
        let first = guard
            .as_mut()
            .expect("connected")
            .open_mailbox(folder, read_only)
            .await;
        // A folder left open by an earlier call costs nothing; one opened now says how long the folder takes.
        if first.is_ok()
            && let Some(selected) = guard.as_ref().and_then(|c| c.selected.as_ref())
            && !selected.reused
        {
            self.state()
                .open_ms
                .insert(folder.to_owned(), started.elapsed().as_millis() as u64);
        }
        match first {
            Ok(()) => {}
            // Bridge closes a connection whose open folder another client deleted; nothing was sent for this call
            // yet, so open a new connection and take the lock once more.
            Err(error) if error.is_no_connection() => {
                **guard = None;
                self.ensure_connected(guard).await?;
                // INFALLIBLE: just connected.
                guard
                    .as_mut()
                    .expect("connected")
                    .open_mailbox(folder, read_only)
                    .await?;
            }
            Err(error) => return Err(error),
        }
        Ok(())
    }

    /// How long a read allows for getting a connection and opening `folder` (ADR-032): twice its last opening plus
    /// READ_HANG_MS for the connection, between READ_HANG_MS and READ_OPEN_MAX_MS. A view never opened yet (All Mail,
    /// Starred, Labels/*: Bridge builds it from every message it covers) gets the most.
    pub(crate) fn read_open_bound(&self, folder: &str) -> Duration {
        let known = self.state().open_ms.get(folder).copied();
        let ms = match known {
            Some(last) => (2 * last + READ_HANG_MS).clamp(READ_HANG_MS, READ_OPEN_MAX_MS),
            None if is_virtual_mail_view(folder, None) => READ_OPEN_MAX_MS,
            None => READ_HANG_MS,
        };
        Duration::from_millis(ms)
    }

    /// A read gave up opening `folder` after `bound`: the folder takes at least that long, so the next try allows
    /// twice it.
    pub(crate) fn note_slow_open(&self, folder: &str, bound: Duration) {
        let mut state = self.state();
        let entry = state.open_ms.entry(folder.to_owned()).or_insert(0);
        *entry = (*entry).max(bound.as_millis() as u64);
    }

    /// A message read's fallback (ADR-030): a connection of its own, opened and with `folder` EXAMINEd, outside the
    /// shared ones, which may all be taken or wedged. It is closed when `slot` is dropped.
    pub(crate) async fn with_own_read_mailbox<'a>(
        &'a self,
        slot: &'a Mutex<Option<Conn>>,
        folder: &str,
    ) -> Result<Mailbox<'a>> {
        let mut guard = slot.lock().await;
        self.ensure_connected(&mut guard).await?;
        self.open_in(guard, folder, true, Some(self.reading()))
            .await
    }

    /// An interactive connection without opening a folder (STATUS, LIST, APPEND, CREATE...).
    pub(crate) async fn with_connection(&self) -> Result<Mailbox<'_>> {
        self.throttle().await;
        let (guard, mark) = self.interactive_connection().await?;
        Ok(Mailbox {
            guard,
            _interactive: Some(mark),
        })
    }

    /// Bounds the wait for one IMAP round trip, as the reference's Promise.race does: the command still finishes on
    /// the connection, and the next caller reads its reply off first (`Conn::settle`). Dropping the connection
    /// instead cancelled the command in Bridge and started every later call on a cold session.
    pub async fn with_timeout<T>(
        &self,
        future: impl std::future::Future<Output = Result<T>>,
        ms: u64,
        message: &str,
    ) -> Result<T> {
        tokio::time::timeout(Duration::from_millis(ms), future)
            .await
            .unwrap_or_else(|_| Err(MailError::failed(message)))
    }

    async fn drop_connection(&self) {
        self.pending_ops.fetch_add(1, Ordering::SeqCst);
        let pending = PendingGuard(&self.pending_ops);
        let mut guard = self.conn.lock().await;
        drop(pending);
        *guard = None;
    }

    // ---- caches ----------------------------------------------------------------------------------------------------

    pub fn set_copy_source(&self, source: Option<Arc<dyn CopySource>>) {
        *self
            .copy_source
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = source;
    }

    /// The id a read of `email_id` uses: a view id's copy in a real folder when one is known (by the Message-ID this
    /// service saw for it, or the index's), otherwise `email_id`.
    /// `email_id` (resolved to its real copy) as an EmailDetail from the local store, when it holds it.
    pub(crate) fn stored_detail(&self, email_id: &str) -> Option<EmailDetail> {
        let asked = pmb_core::helpers::parse_email_id(email_id).ok()?;
        let resolved = self.read_id_for(email_id, &asked.folder);
        let source = self
            .copy_source
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()?;
        let (summary, stored, synced_at) = source.stored_email(&resolved)?;
        // As fresh as a live read: its folder synced since this process last changed mail, and recently (a server
        // whose background sync is off reads from Bridge).
        let synced_at = synced_at?;
        let last_write = self.state().last_write_ms;
        if synced_at <= last_write || now_ms() - synced_at > STORED_READ_MAX_AGE_MS {
            return None;
        }
        let text = stored
            .text
            .or_else(|| pmb_core::helpers::html_to_markdown(stored.html.as_deref()));
        let detail = EmailDetail {
            text: self.maybe_shorten_links(text),
            html: Some(match stored.html {
                Some(html) => HtmlBody::Html(html),
                None => HtmlBody::Absent(false),
            }),
            headers: stored.headers,
            labels_complete: None,
            summary,
        };
        self.cache_message(&detail.summary);
        Some(detail)
    }

    pub(crate) fn read_id_for(&self, email_id: &str, folder: &str) -> String {
        if !is_virtual_mail_view(folder, None) {
            return email_id.to_owned();
        }
        let source = self
            .copy_source
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let Some(source) = source else {
            return email_id.to_owned();
        };
        let message_id = self
            .state()
            .message_cache
            .get(email_id)
            .and_then(|e| e.message_id.clone());
        source
            .real_copy(email_id, message_id.as_deref())
            .unwrap_or_else(|| email_id.to_owned())
    }

    pub(crate) fn cache_message(&self, email: &EmailSummary) {
        let mut state = self.state();
        state.message_cache.insert(email.id.clone(), email.clone());
        while state.message_cache.len() > MAX_MESSAGE_CACHE_SIZE {
            state.message_cache.shift_remove_index(0);
        }
    }

    pub(crate) fn uncache_message(&self, email_id: &str) -> Option<EmailSummary> {
        let mut state = self.state();
        state.last_write_ms = now_ms();
        state.message_cache.shift_remove(email_id)
    }

    pub(crate) fn update_cached_message(
        &self,
        email_id: &str,
        update: impl FnOnce(&mut EmailSummary),
    ) {
        let mut state = self.state();
        state.last_write_ms = now_ms();
        if let Some(cached) = state.message_cache.get_mut(email_id) {
            update(cached);
        }
    }

    pub(crate) fn invalidate_folder_counts(&self) {
        let mut state = self.state();
        state.folder_cache = None;
        state.last_write_ms = now_ms();
    }

    pub(crate) fn invalidate_folders(&self) {
        let mut state = self.state();
        state.folder_cache = None;
        state.folder_structure = None;
    }

    pub(crate) fn touch_sync(&self) -> String {
        let now = now_iso();
        self.state().last_sync_at = Some(now.clone());
        now
    }

    pub fn cached_message_count(&self) -> usize {
        self.state().message_cache.len()
    }

    pub fn last_sync_at(&self) -> Option<String> {
        self.state().last_sync_at.clone()
    }

    /// Memory pressure (ADR-034): the message summaries and the in-memory label membership go; both refill on use
    /// (labels from the cache file or Bridge). The entries dropped.
    pub fn drop_memory_caches(&self) -> usize {
        let messages = std::mem::take(&mut self.state().message_cache).len();
        let labels = self.drop_label_cache();
        messages + labels
    }

    pub fn clear_cache(&self) -> ClearCacheResult {
        let mut state = self.state();
        let result = ClearCacheResult {
            cleared_messages: state.message_cache.len(),
            cleared_folders: state.folder_cache.is_some(),
        };
        state.message_cache.clear();
        state.folder_cache = None;
        state.folder_structure = None;
        state.last_sync_at = None;
        result
    }

    // ---- settings --------------------------------------------------------------------------------------------------

    /// PROTONMAIL_SHORTEN_LINKS (off by default): long tracking links in the Markdown body become host/….
    pub(crate) fn maybe_shorten_links(&self, text: Option<String>) -> Option<String> {
        match text {
            Some(text) if !text.is_empty() && self.config.runtime.shorten_links == Some(true) => {
                Some(pmb_core::helpers::shorten_long_links(&text, 100))
            }
            other => other,
        }
    }

    /// The folders this account keeps in its index (PROTONMAIL_AUTO_SYNC_FOLDER, or the account's own); `*` is every
    /// real folder now, or INBOX when the folder list cannot be read.
    pub async fn get_sync_folder_list(&self) -> Vec<String> {
        let list: Vec<String> = self
            .config
            .runtime
            .auto_sync_folder
            .as_deref()
            .unwrap_or("INBOX,Sent")
            .split(',')
            .map(|entry| entry.trim().to_owned())
            .filter(|entry| !entry.is_empty())
            .collect();
        if list.iter().any(|entry| entry == ALL_REAL_FOLDERS) {
            return self
                .all_folders_search_scope()
                .await
                .unwrap_or_else(|_| vec!["INBOX".to_owned()]);
        }
        if list.is_empty() {
            vec!["INBOX".to_owned()]
        } else {
            list
        }
    }

    pub fn get_idle_status(&self) -> Value {
        let state = self.state();
        let mut status = serde_json::Map::new();
        status.insert(
            "enabled".into(),
            json!(self.config.runtime.idle_watch_enabled),
        );
        status.insert("connected".into(), json!(self.is_connected()));
        status.insert(
            "maxSeconds".into(),
            json!(self.config.runtime.idle_max_seconds),
        );
        let mut optional = |key: &str, value: Option<Value>| {
            if let Some(value) = value {
                status.insert(key.into(), value);
            }
        };
        optional("lastIdleAt", state.last_idle_at.clone().map(Value::String));
        optional(
            "lastIdleChangeAt",
            state.last_idle_change_at.clone().map(Value::String),
        );
        optional(
            "lastIdleEventCount",
            state.last_idle_event_count.map(|n| json!(n)),
        );
        optional(
            "lastIdleError",
            state.last_idle_error.clone().map(Value::String),
        );
        Value::Object(status)
    }

    // ---- IDLE ------------------------------------------------------------------------------------------------------

    /// Waits up to `timeout_ms` (default PROTONMAIL_IDLE_MAX_SECONDS) for a change in `folder` (default INBOX).
    pub async fn wait_for_mailbox_changes(
        &self,
        folder: Option<&str>,
        timeout_ms: Option<i64>,
    ) -> Result<IdleResult> {
        let folder = folder
            .map(str::trim)
            .filter(|f| !f.is_empty())
            .unwrap_or("INBOX")
            .to_owned();
        let timeout_ms = clamp(
            timeout_ms,
            i64::from(self.config.runtime.idle_max_seconds) * 1000,
            1_000,
            300_000,
        ) as u64;

        // One IDLE session per folder: stacking them would exhaust Bridge's connections. A caller arriving while one
        // runs waits, up to its own timeout, for a session to see a change instead of answering "no changes" at once.
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            let active = self
                .idle_sessions
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(&folder)
                .map(|(_, rx)| rx.clone());
            let Some(mut rx) = active else { break };
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            // Cloned out at once: the watch guard must not be held across an await.
            let changed = Self::changed_result(
                tokio::time::timeout(remaining, rx.wait_for(Option::is_some)).await,
            );
            if let Some(result) = changed {
                return Ok(IdleResult {
                    timeout_ms,
                    ..result
                });
            }
            // That session ended without a change: give the next one a moment to start.
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        if self
            .idle_sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(&folder)
        {
            return Ok(IdleResult {
                folder,
                timeout_ms,
                checked_at: now_iso(),
                changed: false,
                events: Vec::new(),
            });
        }

        let id = self.idle_ids.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = watch::channel(None);
        self.idle_sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(folder.clone(), (id, rx));
        // Cleared whatever happens, a failed connect included: otherwise the folder would look watched forever.
        let _mark = IdleMark {
            sessions: &self.idle_sessions,
            folder: folder.clone(),
            id,
        };
        let result = self.idle_with_retry(&folder, timeout_ms).await;
        let _ = tx.send(Some(result.clone()));
        result
    }

    fn changed_result(
        seen: std::result::Result<
            std::result::Result<IdleRef<'_>, watch::error::RecvError>,
            tokio::time::error::Elapsed,
        >,
    ) -> Option<IdleResult> {
        match seen {
            Ok(Ok(value)) => value
                .as_ref()
                .and_then(|result| result.as_ref().ok())
                .filter(|result| result.changed)
                .cloned(),
            _ => None,
        }
    }

    async fn idle_with_retry(&self, folder: &str, timeout_ms: u64) -> Result<IdleResult> {
        let mut allow_retry = true;
        loop {
            match self.idle_once(folder, timeout_ms).await {
                Err(IdleFailure::BeforeIdle(error)) => return Err(error),
                Err(IdleFailure::During(error)) => {
                    self.state().last_idle_error = Some(error.message.clone());
                    if allow_retry && !is_likely_authentication_error(&error) {
                        allow_retry = false;
                        self.drop_connection().await;
                        continue;
                    }
                    return Err(error);
                }
                Ok(result) => return Ok(result),
            }
        }
    }

    fn record_idle(&self, folder: &str, timeout_ms: u64, events: Vec<Value>) -> IdleResult {
        let checked_at = now_iso();
        let changed = !events.is_empty();
        let mut state = self.state();
        state.last_idle_at = Some(checked_at.clone());
        state.last_idle_error = None;
        if changed {
            state.last_idle_change_at = Some(checked_at.clone());
            state.last_idle_event_count = Some(events.len());
        }
        IdleResult {
            folder: folder.to_owned(),
            timeout_ms,
            checked_at,
            changed,
            events,
        }
    }

    async fn idle_once(
        &self,
        folder: &str,
        timeout_ms: u64,
    ) -> std::result::Result<IdleResult, IdleFailure> {
        let mut guard = self.acquire().await.map_err(IdleFailure::BeforeIdle)?;
        {
            // INFALLIBLE: acquire connected it.
            let conn = guard.as_mut().expect("connected");
            conn.open_mailbox(folder, true)
                .await
                .map_err(IdleFailure::BeforeIdle)?;
        }
        // INFALLIBLE: acquire connected it.
        let (session, state) = guard.take().expect("connected").into_session();
        let mut exists = state.selected.as_ref().map_or(0, |s| s.exists);
        let mut events: Vec<Value> = Vec::new();
        let started = Instant::now();
        let hard_deadline =
            started + Duration::from_millis(timeout_ms + HARD_IDLE_TIMEOUT_GRACE_MS);
        let idle_deadline = started + Duration::from_millis(timeout_ms);
        let mut handle = session.idle();

        enum Ended {
            Normally { broken_for_ops: bool },
            YieldForced,
        }
        let pending = &self.pending_ops;
        let run = async {
            handle.init().await.map_err(conn::imap_error)?;
            let mut broken_for_ops = false;
            let mut waiter_seen: Option<Instant> = None;
            loop {
                let remaining = idle_deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let (wait, stop) = handle.wait_with_timeout(remaining);
                let mut stop = Some(stop);
                tokio::pin!(wait);
                let mut tick = tokio::time::interval(Duration::from_millis(IDLE_YIELD_POLL_MS));
                let response = loop {
                    tokio::select! {
                        response = &mut wait => break response,
                        _ = tick.tick() => {
                            if pending.load(Ordering::SeqCst) == 0 {
                                waiter_seen = None;
                                continue;
                            }
                            // Someone waits for the connection: break IDLE gracefully (dropping the stop source),
                            // and give up on the connection if that does not end it in time.
                            broken_for_ops = true;
                            let seen = *waiter_seen.get_or_insert_with(Instant::now);
                            stop.take();
                            if seen.elapsed() >= Duration::from_millis(IDLE_YIELD_FORCE_MS) {
                                return Ok::<Ended, MailError>(Ended::YieldForced);
                            }
                        }
                    }
                };
                match response.map_err(conn::imap_error)? {
                    async_imap::extensions::idle::IdleResponse::NewData(data) => {
                        if let Some(event) = idle_event(data.parsed(), &mut exists) {
                            events.push(event);
                            break;
                        }
                    }
                    _ => break,
                }
            }
            Ok(Ended::Normally { broken_for_ops })
        };
        let outcome = tokio::time::timeout_at(hard_deadline.into(), run).await;

        let broken_for_ops = match outcome {
            Ok(Ok(Ended::Normally { broken_for_ops })) => broken_for_ops,
            Ok(Err(error)) => return Err(IdleFailure::During(error)),
            Ok(Ok(Ended::YieldForced)) | Err(_) => {
                // Dropped rather than unwound: the graceful break just proved unreliable, and a dropped connection
                // cannot leave a stuck IDLE behind.
                drop(handle);
                logger().warn(
                    "IMAP IDLE exceeded its hard timeout; disconnecting to clear stuck state",
                    "IMAPService",
                    Some(json!({ "folder": folder, "timeoutMs": timeout_ms })),
                );
                self.state().consecutive_fast_idle_returns = 0;
                return Ok(self.record_idle(folder, timeout_ms, events));
            }
        };

        // DONE. Bridge can end an IDLE without a tagged answer; a DONE that fails or hangs costs the connection, not
        // the result.
        let done_budget = hard_deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_secs(5));
        if let Ok(Ok(session)) = tokio::time::timeout(done_budget, handle.done()).await {
            while let Ok(unsolicited) = session.unsolicited_responses.try_recv() {
                match unsolicited {
                    UnsolicitedResponse::Exists(count) if count != exists => {
                        exists = count;
                        events.push(json!({ "type": "exists", "count": count }));
                    }
                    UnsolicitedResponse::Expunge(seq) => {
                        exists = exists.saturating_sub(1);
                        events.push(json!({ "type": "expunge", "seq": seq }));
                    }
                    UnsolicitedResponse::Other(data) => {
                        if let Some(event) = idle_event(data.parsed(), &mut exists) {
                            events.push(event);
                        }
                    }
                    _ => {}
                }
            }
            let mut restored = Conn::restore(session, state);
            if let Some(selected) = &mut restored.selected {
                selected.exists = exists;
            }
            *guard = Some(restored);
        }

        let elapsed = started.elapsed();
        if !events.is_empty()
            || elapsed >= Duration::from_millis(MIN_HEALTHY_IDLE_MS)
            || broken_for_ops
        {
            self.state().consecutive_fast_idle_returns = 0;
        } else {
            // A lone fast, event-less return is connection sharing; several in a row are a stuck IDLE.
            let count = {
                let mut state = self.state();
                state.consecutive_fast_idle_returns += 1;
                state.consecutive_fast_idle_returns
            };
            if count >= MAX_CONSECUTIVE_FAST_IDLE_RETURNS {
                logger().warn(
                    "IMAP IDLE returned without blocking several times in a row; resetting connection",
                    "IMAPService",
                    Some(json!({
                        "folder": folder,
                        "idleElapsedMs": elapsed.as_millis() as u64,
                        "consecutiveFastIdleReturns": count,
                    })),
                );
                *guard = None;
                self.state().consecutive_fast_idle_returns = 0;
            }
        }
        drop(guard);
        Ok(self.record_idle(folder, timeout_ms, events))
    }

    // ---- folders ---------------------------------------------------------------------------------------------------

    /// Every folder with its counts; cached for FOLDER_CACHE_TTL_MS unless `force_refresh`.
    pub async fn get_folders(&self, force_refresh: bool) -> Result<Vec<FolderInfo>> {
        {
            let state = self.state();
            if let Some((folders, at)) = &state.folder_cache
                && !force_refresh
                && self.clock_ms() - at <= FOLDER_CACHE_TTL_MS
            {
                return Ok(folders.clone());
            }
        }
        let mut entries = {
            let mut mailbox = self.with_connection().await?;
            match mailbox.list().await {
                Ok(entries) => entries,
                // A plain read has no side effect to double up on: reconnect and retry once.
                Err(error) if error.is_no_connection() => {
                    drop(mailbox);
                    self.drop_connection().await;
                    self.with_connection().await?.list().await?
                }
                Err(error) => return Err(error),
            }
        };
        self.fill_statuses(&mut entries).await?;
        let folders: Vec<FolderInfo> = entries.iter().map(map_folder).collect();
        let at = self.clock_ms();
        let mut state = self.state();
        state.folder_cache = Some((folders.clone(), at));
        state.folder_structure = Some((folders.clone(), at));
        Ok(folders)
    }

    /// The STATUS counts of every selectable folder (imapflow's list statusQuery, one STATUS each), spread over the
    /// main connection and the label connections so a cold list of many folders is not one long serial run.
    async fn fill_statuses(&self, entries: &mut [conn::ListEntry]) -> Result<()> {
        let wanted: Vec<(usize, String)> = entries
            .iter()
            .enumerate()
            .filter(|(_, e)| !e.flags.iter().any(|f| f.eq_ignore_ascii_case("\\Noselect")))
            .map(|(i, e)| (i, e.path.clone()))
            .collect();
        // A short list stays on the main connection: opening another costs more than the few STATUS it would take.
        let lanes = wanted
            .len()
            .div_ceil(STATUS_PER_EXTRA_CONNECTION)
            .clamp(1, labels::LABEL_POOL_SIZE + 1);
        let lane_work = (0..lanes).map(|lane| {
            let share: Vec<&(usize, String)> = wanted.iter().skip(lane).step_by(lanes).collect();
            async move {
                if share.is_empty() {
                    return Ok(Vec::new());
                }
                let mut guard = if lane == 0 {
                    self.throttle().await;
                    self.acquire().await?
                } else {
                    let slot = &self.label_pool[lane - 1];
                    let mut guard = slot.lock().await;
                    self.ensure_connected(&mut guard).await?;
                    self.start_keepalive(lane, slot);
                    guard
                };
                // INFALLIBLE: connected above.
                let conn = guard.as_mut().expect("connected");
                let mut counts = Vec::with_capacity(share.len());
                for (index, path) in share {
                    counts.push((*index, conn.status(path, "MESSAGES UNSEEN UIDNEXT").await?));
                }
                Ok::<_, MailError>(counts)
            }
        });
        for lane in futures::future::join_all(lane_work).await {
            for (index, status) in lane? {
                entries[index].status = Some(status);
            }
        }
        Ok(())
    }

    /// The folder list with counts for background work (the first index): on the background connection only, so it
    /// never holds a connection an interactive call needs (ADR-029). The cached list while it is younger than
    /// FOLDER_CACHE_TTL_MS; otherwise LIST, then one STATUS per selectable folder, each after any running read.
    pub async fn get_folders_in_background(&self) -> Result<Vec<FolderInfo>> {
        {
            let state = self.state();
            if let Some((folders, at)) = &state.folder_cache
                && self.clock_ms() - at <= FOLDER_CACHE_TTL_MS
            {
                return Ok(folders.clone());
            }
        }
        self.wait_for_reads().await;
        let mut guard = self.background_connection().await?;
        // INFALLIBLE: background_connection connected it.
        let mut entries = guard.as_mut().expect("connected").list().await?;
        for entry in entries
            .iter_mut()
            .filter(|e| !e.flags.iter().any(|f| f.eq_ignore_ascii_case("\\Noselect")))
        {
            self.wait_for_reads().await;
            // INFALLIBLE: as above; a failed command marks the connection dead, and the next call replaces it.
            let conn = guard.as_mut().expect("connected");
            entry.status = Some(conn.status(&entry.path, "MESSAGES UNSEEN UIDNEXT").await?);
        }
        drop(guard);
        let folders: Vec<FolderInfo> = entries.iter().map(map_folder).collect();
        let at = self.clock_ms();
        let mut state = self.state();
        state.folder_cache = Some((folders.clone(), at));
        state.folder_structure = Some((folders.clone(), at));
        Ok(folders)
    }

    /// `get_folder_structure` for background work: a LIST, when one is needed, on the background connection.
    pub(crate) async fn background_folder_structure(&self) -> Result<Vec<FolderInfo>> {
        {
            let state = self.state();
            if let Some((folders, at)) = &state.folder_structure
                && self.clock_ms() - at <= FOLDER_CACHE_TTL_MS
            {
                return Ok(folders.clone());
            }
        }
        self.wait_for_reads().await;
        let mut guard = self.background_connection().await?;
        // INFALLIBLE: background_connection connected it.
        let entries = guard.as_mut().expect("connected").list().await?;
        drop(guard);
        let folders: Vec<FolderInfo> = entries.iter().map(map_folder).collect();
        let at = self.clock_ms();
        self.state().folder_structure = Some((folders.clone(), at));
        Ok(folders)
    }

    /// Where folders are (paths, flags, roles), without fresh counts: kept across message changes, refreshed when a
    /// folder is created, renamed or deleted, or after the TTL.
    pub(crate) async fn get_folder_structure(&self) -> Result<Vec<FolderInfo>> {
        {
            let state = self.state();
            if let Some((folders, at)) = &state.folder_structure
                && self.clock_ms() - at <= FOLDER_CACHE_TTL_MS
            {
                return Ok(folders.clone());
            }
        }
        // LIST (and LSUB) only: a cold STATUS of every folder costs seconds on a busy Bridge.
        let entries = self.with_connection().await?.list().await?;
        let folders: Vec<FolderInfo> = entries.iter().map(map_folder).collect();
        let at = self.clock_ms();
        self.state().folder_structure = Some((folders.clone(), at));
        Ok(folders)
    }

    pub async fn sync_folders(&self) -> Result<FoldersSync> {
        let folders = self.get_folders(true).await?;
        Ok(FoldersSync {
            synced_at: now_iso(),
            folders,
        })
    }

    /// Bridge can apply create/rename/delete and still drop the connection, or answer NO for a goal that already
    /// holds. Check the folder list before failing or retrying: only re-send after a dropped connection, and only when
    /// the goal was not met.
    async fn mutate_folder_with_reconnect_check(&self, mutation: &FolderMutation) -> Result<()> {
        match self.run_folder_mutation(mutation).await {
            Ok(()) => Ok(()),
            Err(error) => {
                let no_connection = error.is_no_connection();
                if no_connection {
                    self.drop_connection().await;
                }
                let folders = self.get_folders(true).await?;
                if mutation.applied(&folders) {
                    return Ok(());
                }
                if !no_connection {
                    let described = crate::imap_errors::describe_imap_error(&error);
                    return Err(match described {
                        Some(text) if text != error.message => MailError::failed(text),
                        _ => error,
                    });
                }
                self.run_folder_mutation(mutation).await
            }
        }
    }

    /// Bounded like a message write; a timeout goes to the caller's check of the folder list, which tells whether the
    /// change happened after all.
    async fn run_folder_mutation(&self, mutation: &FolderMutation) -> Result<()> {
        let run = async {
            let mut connection = self.with_connection().await?;
            match mutation {
                FolderMutation::Create(path) => connection.create(path).await,
                FolderMutation::Rename(from, to) => connection.rename(from, to).await,
                FolderMutation::Delete(path) => connection.delete_mailbox(path).await,
            }
        };
        self.with_timeout(
            run,
            BULK_ITEM_TIMEOUT_MS,
            &format!("Timed out after {BULK_ITEM_TIMEOUT_MS}ms changing the folder list"),
        )
        .await
    }

    pub async fn create_folder(&self, path: &str) -> Result<CreateFolderResult> {
        let trimmed = path.trim().to_owned();
        if trimmed.is_empty() {
            return Err(MailError::failed("Folder path is required."));
        }
        // The server creates a missing parent along with the folder; when the folder itself is refused, the parents
        // this call made are removed again.
        let known: HashSet<String> = self
            .get_folders(false)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|f| f.path)
            .collect();
        let parents = if known.is_empty() {
            Vec::new()
        } else {
            missing_parents(&trimmed, &known)
        };
        let created = self
            .mutate_folder_with_reconnect_check(&FolderMutation::Create(trimmed.clone()))
            .await
            .map(|()| trimmed.clone());
        let created_path = match created {
            Ok(path) => path,
            Err(error) => {
                self.remove_created_parents(&parents).await;
                return Err(error);
            }
        };
        self.invalidate_folders();
        let folders = self.get_folders(true).await?;
        Ok(CreateFolderResult {
            folder: folders.into_iter().find(|f| f.path == created_path),
            path: created_path,
            created: true,
        })
    }

    async fn remove_created_parents(&self, parents: &[String]) {
        if parents.is_empty() {
            return;
        }
        self.invalidate_folders();
        let now: HashSet<String> = self
            .get_folders(true)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|f| f.path)
            .collect();
        for parent in parents.iter().rev() {
            if now.contains(parent) {
                // Not removable (or already gone): nothing more to do for a leftover empty folder.
                let _ = Box::pin(self.delete_folder(parent)).await;
            }
        }
    }

    pub async fn rename_folder(&self, path: &str, new_path: &str) -> Result<RenameFolderResult> {
        let from = path.trim().to_owned();
        let to = new_path.trim().to_owned();
        if from.is_empty() {
            return Err(MailError::failed("Source folder path is required."));
        }
        if to.is_empty() {
            return Err(MailError::failed("Target folder path is required."));
        }
        if from == to {
            return Err(MailError::failed("Source and target paths are identical."));
        }
        self.refuse_system_folder(&from, "rename").await?;
        self.mutate_folder_with_reconnect_check(&FolderMutation::Rename(from.clone(), to.clone()))
            .await?;
        self.invalidate_folders();
        self.state()
            .message_cache
            .retain(|_, cached| cached.folder != from);
        let folders = self.get_folders(true).await?;
        // RENAME's OK is not proof the source is gone: Bridge has left both labels behind.
        let still_exists = folders.iter().any(|f| f.path == from);
        Ok(RenameFolderResult {
            folder: folders.iter().find(|f| f.path == to).cloned(),
            warning: still_exists.then(|| format!(
                "Rename reported success, but \"{from}\" still exists alongside \"{to}\" — this looks like a duplicate, not a clean rename. Verify both and delete the stale one manually if so."
            )),
            path: from,
            new_path: to,
        })
    }

    /// System folders by name (any case, with or without slashes) and by the special-use the server reports.
    async fn refuse_system_folder(&self, path: &str, verb: &str) -> Result<()> {
        const RESERVED: [&str; 13] = [
            "inbox",
            "drafts",
            "sent",
            "sent mail",
            "trash",
            "deleted messages",
            "spam",
            "junk",
            "archive",
            "all mail",
            "starred",
            "folders",
            "labels",
        ];
        let normalized = pmb_core::helpers::trim_slashes(path, true)
            .trim()
            .to_lowercase();
        if RESERVED.contains(&normalized.as_str()) {
            return Err(MailError::failed(format!(
                "Refusing to {verb} reserved system folder {path}."
            )));
        }
        let known = self.get_folders(false).await.unwrap_or_default();
        if let Some(special) = known
            .iter()
            .find(|f| pmb_core::helpers::trim_slashes(&f.path, true).to_lowercase() == normalized)
            .and_then(|f| f.special_use.as_deref())
        {
            return Err(MailError::failed(format!(
                "Refusing to {verb} system folder {path} (it is the server's {special} folder)."
            )));
        }
        Ok(())
    }

    pub async fn delete_folder(&self, path: &str) -> Result<DeleteFolderResult> {
        let trimmed = path.trim().to_owned();
        if trimmed.is_empty() {
            return Err(MailError::failed("Folder path is required."));
        }
        self.refuse_system_folder(&trimmed, "delete").await?;
        self.mutate_folder_with_reconnect_check(&FolderMutation::Delete(trimmed.clone()))
            .await?;
        self.invalidate_folders();
        self.state()
            .message_cache
            .retain(|_, cached| cached.folder != trimmed);
        self.get_folders(true).await?;
        Ok(DeleteFolderResult {
            path: trimmed,
            deleted: true,
        })
    }

    /// The current UIDVALIDITY of `folder` (STATUS: the folder is not opened).
    pub async fn get_mailbox_uid_validity(&self, folder: &str) -> Result<Option<String>> {
        let status = self
            .with_connection()
            .await?
            .status(folder, "UIDVALIDITY")
            .await?;
        Ok(status.uid_validity.map(|v| v.to_string()))
    }
}

/// A folder change, and how to tell from the folder list that it already holds.
enum FolderMutation {
    Create(String),
    Rename(String, String),
    Delete(String),
}

impl FolderMutation {
    fn applied(&self, folders: &[FolderInfo]) -> bool {
        match self {
            Self::Create(path) => folders.iter().any(|f| f.path == *path),
            Self::Rename(_, to) => folders.iter().any(|f| f.path == *to),
            Self::Delete(path) => !folders.iter().any(|f| f.path == *path),
        }
    }
}

enum IdleFailure {
    /// Connecting or opening the folder failed: reported as is.
    BeforeIdle(MailError),
    /// IDLE itself failed: retried once on a fresh connection.
    During(MailError),
}
