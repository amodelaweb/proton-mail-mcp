//! A message's labels (ADR-015). Bridge reports none on the message (no X-GM-LABELS): a label is a `Labels/` folder
//! holding a copy, found by Message-ID. The reference opened up to 20 label folders and searched each on every read;
//! Bridge is slow to open a folder on a cold session, so here:
//! - the local index answers when it is current for the message (`LabelSource`);
//! - each label folder's Message-IDs are kept with the folder state they were read under (UIDVALIDITY, UIDNEXT,
//!   MESSAGES). A read re-opens the folder (EXAMINE, cheap on the warm session that opened it before) and reads it
//!   again only when that state changed: never staler than what Bridge reports;
//! - the folders are checked concurrently on a few long-lived connections of their own, within a read's budget
//!   (`LABEL_READ_BUDGET_MS`, 5 s at most per folder; `LABEL_RESOLVE_BUDGET_MS` for a read that plans a change from
//!   the labels). A folder not checked in time leaves the answer marked
//!   incomplete (`MessageLabels::complete`), never shown as complete; its command finishes on its connection and the
//!   background warm-up catches the folder up for the next read;
//! - a read never waits for a folder to be read whole: a folder not complete yet is asked the reference's way
//!   (`UID SEARCH HEADER MESSAGE-ID`), and the whole-folder read runs in the background (`start_label_warmup`) on a
//!   connection of its own, one batch at a time, pausing while any read is looking up labels.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use futures::future::join_all;
use serde::{Deserialize, Serialize};

use super::SimpleImapService;
use super::conn::MailboxStatus;
use super::pure::{LABEL_READ_BUDGET_MS, LABEL_RESOLVE_PER_FOLDER_TIMEOUT_MS};
use crate::error::Result;

/// Connections kept for label lookups, beside the main one.
pub(crate) const LABEL_POOL_SIZE: usize = 3;
/// The reference's bound on the label folders looked at per read.
const MAX_LABEL_FOLDERS: usize = 20;

/// Labels known without asking Bridge, e.g. from the local index. Return `None` unless the source is current for
/// this message: Bridge is asked then.
pub trait LabelSource: Send + Sync {
    /// The `Labels/...` paths holding the message `message_id` read from `folder`.
    fn labels_for(&self, folder: &str, message_id: &str) -> Option<Vec<String>>;
}

/// A message's labels. `complete` is false when a label folder that may hold it was not checked within the read's
/// budget (or past the first 20 label folders): `labels` may then miss some.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageLabels {
    pub labels: Vec<String>,
    pub complete: bool,
}

/// A label folder's Message-IDs by UID (lower-cased, as SEARCH HEADER matches) and the state they were read under.
/// `pending` are UIDs of that state not read yet: a big folder is read in batches, and a batch a read had no time
/// for is read by the next one, so a folder too big for one read's budget still fills.
#[derive(Default)]
pub(crate) struct Membership {
    state: MailboxStatus,
    message_ids: HashMap<u32, String>,
    pending: Vec<u32>,
}

impl Membership {
    /// Which of `wanted` the folder is known to hold.
    fn found(&self, wanted: &HashSet<String>) -> HashSet<String> {
        self.message_ids
            .values()
            .filter(|id| wanted.contains(*id))
            .cloned()
            .collect()
    }
}

/// UIDs per FETCH while filling a label folder in the background, newest first: small, so the fill soon notices a
/// read and pauses.
const FILL_BATCH: usize = 200;
/// Missing UIDs a read reads itself (a few new messages since the last state); more are left to the background.
const INLINE_FILL: usize = 50;
/// How often the background warm-up checks whether reads are still going on, or whether the service is gone.
const WARMUP_PAUSE: Duration = Duration::from_millis(25);

/// The label cache kept in the account's data dir, so a new server process starts warm. Checked on use exactly as
/// in memory (each folder's STATUS against the state stored with it); a file of another version or server, or one
/// that does not parse, is ignored and rebuilt.
const LABEL_CACHE_FILE: &str = "label-cache.json";
const LABEL_CACHE_VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredCache {
    version: u32,
    /// `user@host:port`: a data dir pointed at another Bridge account starts cold.
    server: String,
    folders: HashMap<String, StoredFolder>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredFolder {
    uid_validity: Option<u32>,
    uid_next: Option<u32>,
    messages: Option<u32>,
    message_ids: HashMap<u32, String>,
    pending: Vec<u32>,
}

pub(crate) type LabelCache = HashMap<String, Membership>;

impl SimpleImapService {
    /// Where labels come from before Bridge is asked.
    pub fn set_label_source(&self, source: Option<Arc<dyn LabelSource>>) {
        *self
            .label_source
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = source;
    }

    /// One message's labels by `deadline`; `prechecked` are folders `precheck_label_folders` already brought up to
    /// date.
    pub(crate) async fn resolve_message_labels(
        &self,
        message_id: Option<&str>,
        own_folder: &str,
        prechecked: &HashSet<String>,
        deadline: Instant,
    ) -> MessageLabels {
        self.resolve_labels(
            &[(message_id.map(str::to_owned), own_folder.to_owned())],
            prechecked,
            deadline,
        )
        .await
        .pop()
        .unwrap_or(MessageLabels {
            labels: Vec::new(),
            complete: false,
        })
    }

    /// The part of a label lookup that needs no Message-ID (each label folder's STATUS, and its live UID list when
    /// it changed), so a read runs it while the message itself is fetched, until `deadline`. Returns the folders
    /// brought up to date.
    pub(crate) async fn precheck_label_folders(
        &self,
        own_folder: &str,
        deadline: Instant,
    ) -> HashSet<String> {
        // A label source is expected to answer without Bridge.
        if self
            .label_source
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
        {
            return HashSet::new();
        }
        self.load_label_cache();
        // The folder list too is a step of the read: bounded by the label deadline (ADR-030).
        let remaining = deadline.saturating_duration_since(Instant::now());
        let Ok(Ok(folders)) = tokio::time::timeout(remaining, self.get_folder_structure()).await
        else {
            return HashSet::new();
        };
        let labels: Vec<String> = folders
            .into_iter()
            .map(|f| f.path)
            .filter(|p| p.starts_with("Labels/") && p != own_folder)
            .take(MAX_LABEL_FOLDERS)
            .collect();
        let _reading = self.reading();
        let checked = std::sync::Mutex::new(HashSet::new());
        let lanes = (0..LABEL_POOL_SIZE).map(|lane| {
            let folders: Vec<&String> = labels.iter().skip(lane).step_by(LABEL_POOL_SIZE).collect();
            let checked = &checked;
            async move {
                for folder in folders {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    let check = async {
                        let slot = &self.label_pool[lane];
                        let mut guard = slot.lock().await;
                        self.ensure_connected(&mut guard).await?;
                        self.start_keepalive(lane + 1, slot);
                        // INFALLIBLE: just connected.
                        let conn = guard.as_mut().expect("connected");
                        let state = self.validate_label_folder(conn, folder).await?;
                        // A few new UIDs are read now, while the folder is open; more are left to SEARCH and the
                        // background.
                        let pending = self
                            .label_cache()
                            .get(folder)
                            .map_or(0, |m| m.pending.len());
                        if pending <= INLINE_FILL {
                            while self
                                .fill_label_batch(conn, folder, state, INLINE_FILL)
                                .await?
                            {}
                        }
                        Ok::<_, crate::error::MailError>(state)
                    };
                    let limit =
                        remaining.min(Duration::from_millis(LABEL_RESOLVE_PER_FOLDER_TIMEOUT_MS));
                    if let Ok(Ok(_)) = tokio::time::timeout(limit, check).await {
                        checked
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .insert(folder.clone());
                    }
                }
            }
        });
        join_all(lanes).await;
        checked
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The labels of many messages (`(Message-ID, folder it was read from)`, answers in the same order). Each label
    /// folder is checked once for the whole call (one STATUS), then every message is answered from what is known,
    /// filling what is missing within a read's budget (`LABEL_READ_BUDGET_MS`).
    pub async fn resolve_labels_for(
        &self,
        messages: &[(Option<String>, String)],
    ) -> Vec<MessageLabels> {
        let deadline = Instant::now() + Duration::from_millis(LABEL_READ_BUDGET_MS);
        self.resolve_labels(messages, &HashSet::new(), deadline)
            .await
    }

    async fn resolve_labels(
        &self,
        messages: &[(Option<String>, String)],
        prechecked: &HashSet<String>,
        deadline: Instant,
    ) -> Vec<MessageLabels> {
        // A message without a Message-ID cannot be found in a label folder: none, and nothing left to check.
        let mut answers = vec![
            MessageLabels {
                labels: Vec::new(),
                complete: true,
            };
            messages.len()
        ];
        self.load_label_cache();
        let source = self
            .label_source
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        // The messages Bridge has to be asked about: (index, lower-cased Message-ID, own folder).
        let mut asked: Vec<(usize, String, &str)> = Vec::new();
        for (index, (message_id, own_folder)) in messages.iter().enumerate() {
            let Some(message_id) = message_id.as_deref().filter(|m| !m.is_empty()) else {
                continue;
            };
            match source
                .as_ref()
                .and_then(|s| s.labels_for(own_folder, message_id))
            {
                Some(labels) => answers[index].labels = labels,
                None => asked.push((index, message_id.to_lowercase(), own_folder)),
            }
        }
        if asked.is_empty() {
            return answers;
        }
        // Paths only: the counts a STATUS of every folder would add are not needed here. Bounded by the deadline.
        let remaining = deadline.saturating_duration_since(Instant::now());
        let Ok(Ok(folders)) = tokio::time::timeout(remaining, self.get_folder_structure()).await
        else {
            for (index, _, _) in &asked {
                answers[*index].complete = false;
            }
            return answers;
        };
        let all_labels: Vec<String> = folders
            .into_iter()
            .map(|f| f.path)
            .filter(|p| p.starts_with("Labels/"))
            .collect();
        // The reference's bound per message: its first 20 label folders other than its own.
        let per_message: Vec<Vec<&String>> = asked
            .iter()
            .map(|(_, _, own)| {
                all_labels
                    .iter()
                    .filter(|p| p.as_str() != *own)
                    .take(MAX_LABEL_FOLDERS)
                    .collect()
            })
            .collect();
        let checked: Vec<&String> = all_labels
            .iter()
            .filter(|p| per_message.iter().any(|list| list.contains(p)))
            .collect();
        let wanted: HashSet<String> = asked.iter().map(|(_, id, _)| id.clone()).collect();
        let validated = std::sync::Mutex::new(HashSet::new());
        // Folders whose answer is in: brought up to date and asked about every wanted message.
        let answered = std::sync::Mutex::new(HashSet::new());
        let _reading = self.reading();
        // Folder i goes to connection i % LABEL_POOL_SIZE; each connection takes its folders in turn.
        let lanes = (0..LABEL_POOL_SIZE).map(|lane| {
            let folders: Vec<&String> = checked
                .iter()
                .skip(lane)
                .step_by(LABEL_POOL_SIZE)
                .copied()
                .collect();
            let (wanted, validated, answered) = (&wanted, &validated, &answered);
            async move {
                for folder in folders {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    let limit =
                        remaining.min(Duration::from_millis(LABEL_RESOLVE_PER_FOLDER_TIMEOUT_MS));
                    // Best effort: a folder that fails or runs out of time answers with what it knew once checked,
                    // and leaves the answer incomplete. A command cut off here still finishes on its connection
                    // (`Conn::settle`).
                    let done = tokio::time::timeout(
                        limit,
                        self.label_members(
                            lane,
                            folder,
                            wanted,
                            validated,
                            prechecked.contains(folder.as_str()),
                        ),
                    )
                    .await;
                    if let Ok(Ok(())) = done {
                        answered
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .insert(folder.as_str());
                    }
                }
            }
        });
        join_all(lanes).await;
        self.save_label_cache();
        let validated = validated
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let found: HashMap<&String, HashSet<String>> = {
            let cache = self.label_cache();
            checked
                .iter()
                .filter(|f| validated.contains(f.as_str()))
                .filter_map(|f| Some((*f, cache.get(f.as_str())?.found(&wanted))))
                .collect()
        };
        let answered = answered
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for ((index, message_id, own), folders) in asked.iter().zip(per_message) {
            let beyond_bound =
                all_labels.iter().filter(|p| p.as_str() != *own).count() > folders.len();
            answers[*index] = MessageLabels {
                complete: !beyond_bound && folders.iter().all(|f| answered.contains(f.as_str())),
                labels: folders
                    .into_iter()
                    .filter(|f| found.get(f).is_some_and(|ids| ids.contains(message_id)))
                    .cloned()
                    .collect(),
            };
        }
        // What this read had no time for is caught up in the background, for the next one.
        if answers.iter().any(|a| !a.complete) {
            self.label_fill_wanted.notify_one();
        }
        answers
    }

    /// The read path for one label folder: brings its cache up to the state Bridge reports (marking it `validated`),
    /// then answers what the cache does not know yet by SEARCH (a few new UIDs are read instead). Never reads a whole
    /// folder: that is the background's work.
    async fn label_members(
        &self,
        lane: usize,
        folder: &str,
        wanted: &HashSet<String>,
        validated: &std::sync::Mutex<HashSet<String>>,
        prechecked: bool,
    ) -> Result<()> {
        let slot = &self.label_pool[lane];
        let mut guard = slot.lock().await;
        self.ensure_connected(&mut guard).await?;
        self.start_keepalive(lane + 1, slot);
        // INFALLIBLE: just connected.
        let conn = guard.as_mut().expect("connected");
        let known = self.label_cache().get(folder).map(|m| m.state);
        let state = match known {
            Some(state) if prechecked => state,
            _ => self.validate_label_folder(conn, folder).await?,
        };
        validated
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(folder.to_owned());
        let (pending, missing) = {
            let cache = self.label_cache();
            let Some(entry) = cache.get(folder) else {
                return Ok(());
            };
            let found = entry.found(wanted);
            let missing: Vec<String> = wanted
                .iter()
                .filter(|id| !found.contains(*id))
                .cloned()
                .collect();
            (entry.pending.len(), missing)
        };
        if missing.is_empty() || pending == 0 {
            return Ok(());
        }
        if pending <= INLINE_FILL {
            while self
                .fill_label_batch(conn, folder, state, INLINE_FILL)
                .await?
            {}
            return Ok(());
        }
        // Not read whole yet: ask Bridge about these messages only, and leave the rest to the background.
        conn.open_mailbox(folder, true).await?;
        let hits: Vec<(u32, String)> = if let [only] = missing.as_slice() {
            conn.search(&super::messages::header_search("Message-ID", only))
                .await?
                .into_iter()
                .map(|uid| (uid, only.clone()))
                .collect()
        } else {
            let keys: Vec<String> = missing
                .iter()
                .map(|id| super::messages::header_search("Message-ID", id))
                .collect();
            let query = format!("{}{}", "OR ".repeat(keys.len() - 1), keys.join(" "));
            let uids = conn.search(&query).await?;
            if uids.is_empty() {
                Vec::new()
            } else {
                let set = uids
                    .iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(",");
                conn.fetch(&set, "(UID ENVELOPE)", true)
                    .await?
                    .into_iter()
                    .filter_map(|m| Some((m.uid, m.envelope?.message_id?.to_lowercase())))
                    .collect()
            }
        };
        if !hits.is_empty() {
            let mut cache = self.label_cache();
            if let Some(entry) = cache.get_mut(folder).filter(|e| e.state == state) {
                for (uid, id) in hits {
                    entry.pending.retain(|p| *p != uid);
                    entry.message_ids.insert(uid, id);
                }
                self.label_cache_dirty.store(true, Ordering::SeqCst);
            }
        }
        self.label_fill_wanted.notify_one();
        Ok(())
    }

    /// Asks the folder's STATUS and, when it changed, its live UID list: what left is dropped, what is new joins the
    /// pending UIDs (all of them after a new UIDVALIDITY). Returns the state the cache now holds.
    async fn validate_label_folder(
        &self,
        conn: &mut super::conn::Conn,
        folder: &str,
    ) -> Result<MailboxStatus> {
        // EXAMINE, not STATUS: on a session that opened the folder before, Bridge answers it from the session's own
        // state, while a STATUS goes to its store, which a syncing Bridge keeps busy (seconds per STATUS, measured).
        // It also leaves the folder open for the SEARCH or FETCH that may follow.
        conn.reopen_mailbox(folder).await?;
        let selected = conn.selected.clone().unwrap_or_default();
        let state = MailboxStatus {
            messages: Some(selected.exists),
            unseen: None,
            uid_next: selected.uid_next,
            uid_validity: selected.uid_validity,
        };
        let known = self.label_cache().get(folder).map(|m| m.state);
        if known == Some(state) {
            return Ok(state);
        }
        let uids = if selected.exists == 0 {
            Vec::new()
        } else {
            conn.search("ALL").await?
        };
        let mut cache = self.label_cache();
        let entry = cache.entry(folder.to_owned()).or_default();
        if entry.state.uid_validity != state.uid_validity {
            entry.message_ids.clear();
        }
        let live: HashSet<u32> = uids.iter().copied().collect();
        entry.message_ids.retain(|uid, _| live.contains(uid));
        entry.pending = uids
            .into_iter()
            .filter(|uid| !entry.message_ids.contains_key(uid))
            .collect();
        entry.state = state;
        self.label_cache_dirty.store(true, Ordering::SeqCst);
        Ok(state)
    }

    /// Reads up to `count` pending UIDs of the folder, newest first, kept as soon as they are read. `false` when
    /// nothing is left (or the folder changed since `state`).
    async fn fill_label_batch(
        &self,
        conn: &mut super::conn::Conn,
        folder: &str,
        state: MailboxStatus,
        count: usize,
    ) -> Result<bool> {
        let batch: Vec<u32> = self
            .label_cache()
            .get(folder)
            .filter(|e| e.state == state)
            .map_or_else(Vec::new, |m| {
                m.pending.iter().rev().take(count).copied().collect()
            });
        if batch.is_empty() {
            return Ok(false);
        }
        conn.open_mailbox(folder, true).await?;
        let set = batch
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let fetched = conn.fetch(&set, "(UID ENVELOPE)", true).await?;
        let mut cache = self.label_cache();
        let Some(entry) = cache.get_mut(folder).filter(|e| e.state == state) else {
            return Ok(false);
        };
        for message in fetched {
            let id = message
                .envelope
                .and_then(|e| e.message_id)
                .map(|id| id.to_lowercase())
                .unwrap_or_default();
            entry.message_ids.insert(message.uid, id);
        }
        let done: HashSet<u32> = batch.into_iter().collect();
        entry.pending.retain(|uid| !done.contains(uid));
        self.label_cache_dirty.store(true, Ordering::SeqCst);
        Ok(!entry.pending.is_empty())
    }

    /// Warms the label lookups in the background: connects, lists the folders, and reads every label folder whole on
    /// a connection of its own, a batch at a time, pausing between batches while any read looks up labels. It runs
    /// again when a read meets a folder not read whole, and ends with the service.
    pub fn start_label_warmup(self: &Arc<Self>) {
        if self.label_warmup_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let service = Arc::downgrade(self);
        let wanted = self.label_fill_wanted.clone();
        wanted.notify_one();
        tokio::spawn(async move {
            loop {
                // Wakes now and then to end once the service is gone.
                if tokio::time::timeout(Duration::from_secs(60), wanted.notified())
                    .await
                    .is_err()
                {
                    if service.strong_count() == 0 {
                        return;
                    }
                    continue;
                }
                let Some(service) = service.upgrade() else {
                    return;
                };
                service.warm_labels().await;
            }
        });
    }

    /// Marks an interactive call (a read, a write, a tool call) in progress until the guard is dropped: background
    /// work (`wait_for_reads`) pauses meanwhile and INTERACTIVE_QUIET_MS after.
    pub fn reading(&self) -> super::InteractiveGuard<'_> {
        self.label_readers.fetch_add(1, Ordering::SeqCst);
        super::InteractiveGuard {
            active: &self.label_readers,
            ended_at: &self.interactive_ended_at,
        }
    }

    /// The gate of background-class work: returns once no interactive call is queued or running and the last one ended
    /// INTERACTIVE_QUIET_MS ago (ADR-029). At once on the task of an interactive call, which waits for nothing of its
    /// own.
    pub(crate) async fn wait_for_reads(&self) {
        if super::in_interactive_task() {
            return;
        }
        while self.label_readers.load(Ordering::SeqCst) > 0
            || super::now_ms() - self.interactive_ended_at.load(Ordering::SeqCst)
                < super::INTERACTIVE_QUIET_MS
        {
            tokio::time::sleep(WARMUP_PAUSE).await;
        }
    }

    /// No interactive call is running, and none has for INTERACTIVE_QUIET_MS: background work may start more now.
    pub fn background_may_run(&self) -> bool {
        self.label_readers.load(Ordering::SeqCst) == 0
            && super::now_ms() - self.interactive_ended_at.load(Ordering::SeqCst)
                >= super::INTERACTIVE_QUIET_MS
    }

    /// The background-class connection (sync, label warm-up, enrichment): never one an interactive call uses, and
    /// taken only once interactive calls leave room (`wait_for_reads`).
    pub(crate) async fn background_connection(
        &self,
    ) -> Result<tokio::sync::MutexGuard<'_, Option<super::conn::Conn>>> {
        self.wait_for_reads().await;
        let slot = &self.label_warm_slot;
        let mut guard = slot.lock().await;
        self.ensure_connected(&mut guard).await?;
        self.start_keepalive(LABEL_POOL_SIZE + 1, slot);
        Ok(guard)
    }

    /// Opens the label connections now (they are otherwise opened by the first label lookup), all at once.
    pub async fn connect_label_pool(&self) {
        join_all(
            self.label_pool
                .iter()
                .enumerate()
                .map(|(lane, slot)| async move {
                    let mut guard = slot.lock().await;
                    if self.ensure_connected(&mut guard).await.is_ok() {
                        self.start_keepalive(lane + 1, slot);
                    }
                }),
        )
        .await;
    }

    async fn warm_labels(&self) {
        self.wait_for_reads().await;
        self.load_label_cache();
        // The first read finds its connections open.
        tokio::join!(self.connect_label_pool(), async {
            let _ = self.connect().await;
        });
        let Ok(folders) = self.background_folder_structure().await else {
            return;
        };
        let labels: Vec<String> = folders
            .into_iter()
            .map(|f| f.path)
            .filter(|p| p.starts_with("Labels/"))
            .take(MAX_LABEL_FOLDERS + 1)
            .collect();
        for folder in &labels {
            // Best effort: a folder that fails is tried again on the next warm-up.
            let _ = self.warm_label_folder(folder).await;
            self.save_label_cache();
        }
        self.save_label_cache();
    }

    /// On a connection of its own, so a read never waits for it.
    async fn warm_label_folder(&self, folder: &str) -> Result<()> {
        let mut state = None;
        loop {
            self.wait_for_reads().await;
            let mut guard = self.background_connection().await?;
            // INFALLIBLE: just connected.
            let conn = guard.as_mut().expect("connected");
            let current = match state {
                Some(state) => state,
                None => *state.insert(self.validate_label_folder(conn, folder).await?),
            };
            if !self
                .fill_label_batch(conn, folder, current, FILL_BATCH)
                .await?
            {
                return Ok(());
            }
        }
    }

    fn label_cache_path(&self) -> PathBuf {
        std::path::Path::new(&self.config.data_dir).join(LABEL_CACHE_FILE)
    }

    fn label_cache_server(&self) -> String {
        let imap = &self.config.imap;
        format!("{}@{}:{}", imap.username, imap.host, imap.port)
    }

    /// Once per service: what an earlier process learned, if the file is ours and readable.
    fn load_label_cache(&self) {
        if self.label_cache_loaded.swap(true, Ordering::SeqCst) {
            return;
        }
        let Ok(text) = std::fs::read_to_string(self.label_cache_path()) else {
            return;
        };
        let Ok(stored) = serde_json::from_str::<StoredCache>(&text) else {
            return;
        };
        if stored.version != LABEL_CACHE_VERSION || stored.server != self.label_cache_server() {
            return;
        }
        let mut cache = self.label_cache();
        for (folder, f) in stored.folders {
            cache.entry(folder).or_insert(Membership {
                state: MailboxStatus {
                    messages: f.messages,
                    unseen: None,
                    uid_next: f.uid_next,
                    uid_validity: f.uid_validity,
                },
                message_ids: f.message_ids,
                pending: f.pending,
            });
        }
    }

    /// Writes the cache back when a read changed it. Best effort: a cache that cannot be written is rebuilt later.
    fn save_label_cache(&self) {
        if !self.label_cache_dirty.swap(false, Ordering::SeqCst) {
            return;
        }
        let stored = {
            let cache = self.label_cache();
            StoredCache {
                version: LABEL_CACHE_VERSION,
                server: self.label_cache_server(),
                folders: cache
                    .iter()
                    .map(|(folder, m)| {
                        (
                            folder.clone(),
                            StoredFolder {
                                uid_validity: m.state.uid_validity,
                                uid_next: m.state.uid_next,
                                messages: m.state.messages,
                                message_ids: m.message_ids.clone(),
                                pending: m.pending.clone(),
                            },
                        )
                    })
                    .collect(),
            }
        };
        let Ok(json) = serde_json::to_vec(&stored) else {
            return;
        };
        let path = self.label_cache_path();
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = pmb_core::atomic_write::write_file_atomic(&path, json);
    }

    /// Empties the in-memory label cache; the next use reads the file again (changes not yet written are dropped
    /// with it: each folder is checked against its STATUS on use, so the older file is safe). The folders dropped.
    pub(crate) fn drop_label_cache(&self) -> usize {
        let dropped = std::mem::take(&mut *self.label_cache()).len();
        self.label_cache_dirty.store(false, Ordering::SeqCst);
        self.label_cache_loaded.store(false, Ordering::SeqCst);
        dropped
    }

    fn label_cache(&self) -> std::sync::MutexGuard<'_, LabelCache> {
        self.label_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}
