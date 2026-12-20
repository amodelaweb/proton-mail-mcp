//! `tools/index-refresh.ts`: keeping the local index fresh for the tools that read it: refresh before a search or a
//! digest, with a time limit, and a probe that tells whether a folder changed.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::Duration;

use pmb_core::js::{iso_string, now_millis};
use pmb_core::logger::logger;
use pmb_core::types::{EmailSummary, LocalIndexStatus, SearchEmailsInput};
use pmb_index::{LocalIndexService, SnapshotInput};
use pmb_mail::SimpleImapService;
use pmb_mail::simple_imap::{CollectResult, PhaseTimer, SyncEmailsInput, note_phase};
use serde_json::json;
use std::sync::Arc;

use crate::context::{AccountBundle, ToolContext};
use crate::dispatch::Call;
use crate::error::{ToolError, ToolResult};

/// Runs sync index work off the runtime.
pub async fn on_index<T: Send + 'static>(
    index: &Arc<LocalIndexService>,
    work: impl FnOnce(&LocalIndexService) -> Result<T, pmb_index::IndexError> + Send + 'static,
) -> ToolResult<T> {
    let index = index.clone();
    let (result, wait, took) = tokio::task::spawn_blocking(move || {
        pmb_index::take_lock_wait();
        let started = std::time::Instant::now();
        let result = work(&index);
        (result, pmb_index::take_lock_wait(), started.elapsed())
    })
    .await
    .map_err(|error| ToolError::message(error.to_string()))?;
    note_phase(|p| &p.index_wait_ms, wait);
    note_phase(|p| &p.index_ms, took.saturating_sub(wait));
    result.map_err(ToolError::from)
}

#[derive(Debug, Default, Clone)]
pub struct RefreshInput {
    pub force: bool,
    pub folder: Option<String>,
    pub full: bool,
    pub limit_per_folder: Option<i64>,
}

/// What a refresh did: the sync's snapshot and the index status after it.
#[derive(Debug)]
pub struct Refreshed {
    pub snapshot: CollectResult,
    pub index_status: LocalIndexStatus,
}

/// `ensureFreshLocalIndex`: collect the folder(s) from the Bridge and record the snapshot.
pub async fn ensure_fresh_local_index(
    imap: &SimpleImapService,
    index: &Arc<LocalIndexService>,
    folder: Option<String>,
    full: bool,
    limit_per_folder: Option<i64>,
) -> ToolResult<Refreshed> {
    let checkpoints: HashMap<_, _> = on_index(index, |index| index.get_sync_checkpoint_map())
        .await?
        .into_iter()
        .collect();
    let snapshot = imap
        .collect_emails_for_index(SyncEmailsInput {
            folder,
            full,
            limit_per_folder,
            include_attachment_text: Some(true),
            checkpoints: Some(checkpoints),
            ..SyncEmailsInput::default()
        })
        .await?;
    let input = SnapshotInput {
        folders: snapshot.folders.clone(),
        folder_list_complete: true,
        emails: snapshot.emails.clone(),
        synced_at: snapshot.synced_at.clone(),
        folder_stats: snapshot.folder_stats.clone(),
    };
    let index_status = on_index(index, move |index| index.record_snapshot(&input)).await?;
    Ok(Refreshed {
        snapshot,
        index_status,
    })
}

/// Whether a folder moved since its stored checkpoint (UIDNEXT, message count, a pending catch-up). A failed probe
/// is "no change": it never blocks serving the index.
pub async fn mailbox_changed_since_checkpoint(
    imap: &SimpleImapService,
    index: &Arc<LocalIndexService>,
    folder: &str,
) -> bool {
    let owned = folder.to_owned();
    let Ok(checkpoints) = on_index(index, |index| index.get_sync_checkpoint_map()).await else {
        return false;
    };
    let Some(checkpoint) = checkpoints.get(&owned) else {
        return true;
    };
    let Ok(live) = imap.get_folder_stats_in_background(folder).await else {
        return false;
    };
    matches!((live.uid_next, checkpoint.uid_next), (Some(a), Some(b)) if a != b)
        || checkpoint.total.is_some_and(|total| total != live.total)
        // A backfill/catch-up cursor still pending means the index is knowingly incomplete.
        || checkpoint.incremental_resume_uid.is_some()
}

/// Bounded, best-effort refresh before an indexed search: give up after a few seconds, and after a failure skip the
/// probe for a while instead of paying the timeout on every search.
pub const SEARCH_REFRESH_TIMEOUT_MS: u64 = 3_000;
pub const SEARCH_REFRESH_BACKOFF_MS: i64 = 60_000;
/// Bound of a refresh run in the background, so a hung one never holds the single flight forever.
pub const SEARCH_REFRESH_BACKGROUND_TIMEOUT_MS: u64 = 120_000;

/// One account's refresh-before-search state. Kept on the account, not in a process-wide map keyed by its address:
/// an account dropped with a refresh still running (a test's runtime ending, a panic) must not leave a stale
/// "in flight" behind for the next account at that address, or for itself.
#[derive(Debug, Default)]
pub struct SearchRefreshState {
    /// Epoch ms until which refreshes are skipped after a failure.
    skip_until: AtomicI64,
    /// A background refresh is running.
    in_flight: AtomicBool,
}

/// Clears `in_flight` however the background refresh ends: finished, cancelled with its runtime, or panicked.
struct InFlight(Arc<SearchRefreshState>);

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.in_flight.store(false, Ordering::SeqCst);
    }
}

/// Before a search of the index. While the background sync (interval and IDLE watch) keeps the index current, the
/// search is served at once and the refresh runs in the background, one per account at a time. Otherwise (auto-sync
/// off, or an empty index) the search waits for it, up to `SEARCH_REFRESH_TIMEOUT_MS`.
pub async fn refresh_index_for_search(bundle: &AccountBundle) {
    let _timer = PhaseTimer::start(|p| &p.refresh_ms);
    let state = &bundle.search_refresh;
    if now_millis() < state.skip_until.load(Ordering::SeqCst) {
        return;
    }
    let indexed = on_index(&bundle.index, |index| index.get_freshness())
        .await
        .is_ok_and(|status| status.stored_message_count > 0);
    if indexed && bundle.background_sync.keeps_index_fresh() {
        if state.in_flight.swap(true, Ordering::SeqCst) {
            return;
        }
        let in_flight = InFlight(state.clone());
        let (imap, index, slug) = (
            bundle.imap.clone(),
            bundle.index.clone(),
            bundle.account.slug.clone(),
        );
        tokio::spawn(async move {
            let _in_flight = in_flight;
            run_search_refresh(
                &imap,
                &index,
                &_in_flight.0,
                &slug,
                SEARCH_REFRESH_BACKGROUND_TIMEOUT_MS,
            )
            .await;
        });
        return;
    }
    run_search_refresh(
        &bundle.imap,
        &bundle.index,
        state,
        &bundle.account.slug,
        SEARCH_REFRESH_TIMEOUT_MS,
    )
    .await;
}

/// The refresh of the indexed folders, within `timeout_ms`; a failure backs off the next ones.
async fn run_search_refresh(
    imap: &SimpleImapService,
    index: &Arc<LocalIndexService>,
    state: &SearchRefreshState,
    slug: &str,
    timeout_ms: u64,
) {
    let input = RefreshInput {
        folder: Some("INBOX".into()),
        limit_per_folder: Some(100),
        ..RefreshInput::default()
    };
    let outcome = tokio::time::timeout(
        Duration::from_millis(timeout_ms),
        maybe_refresh_local_index(imap, index, input),
    )
    .await;
    let error = match outcome {
        Ok(Ok(_)) => return,
        Ok(Err(error)) => error.to_string(),
        Err(_) => format!("refresh did not finish in {timeout_ms} ms"),
    };
    state
        .skip_until
        .store(now_millis() + SEARCH_REFRESH_BACKOFF_MS, Ordering::SeqCst);
    logger().warn(
        "search_indexed_emails: refresh skipped, serving the local index",
        "MCPServer",
        Some(json!({ "account": slug, "error": error })),
    );
}

/// `maybeRefreshLocalIndex`: a stale or empty index (or `force`) is synced; otherwise only the folders whose server
/// state moved since their checkpoint. "INBOX" stands for the folders the account indexes (its autoSyncFolder list).
pub async fn maybe_refresh_local_index(
    imap: &SimpleImapService,
    index: &Arc<LocalIndexService>,
    input: RefreshInput,
) -> ToolResult<Option<Refreshed>> {
    let folders: Option<Vec<String>> = match input.folder.as_deref() {
        Some("INBOX") => Some(imap.get_sync_folder_list().await),
        Some(folder) if !folder.is_empty() => Some(vec![folder.to_owned()]),
        _ => None,
    };
    let status = on_index(index, |index| index.get_freshness()).await?;
    if !input.force && status.stored_message_count > 0 && !status.is_stale {
        // Age alone cannot see mail that arrived since the last sync: probe each folder and refresh only those that
        // moved (an unscoped refresh would sync every folder whenever one message arrives).
        let mut changed = Vec::new();
        for folder in folders.clone().unwrap_or_else(|| vec!["INBOX".into()]) {
            if mailbox_changed_since_checkpoint(imap, index, &folder).await {
                changed.push(folder);
            }
        }
        if changed.is_empty() {
            return Ok(None);
        }
        return ensure_fresh_local_index(
            imap,
            index,
            Some(changed.join(",")),
            input.full,
            Some(input.limit_per_folder.unwrap_or(100)),
        )
        .await
        .map(Some);
    }
    ensure_fresh_local_index(
        imap,
        index,
        folders.map(|f| f.join(",")),
        input.full,
        input.limit_per_folder,
    )
    .await
    .map(Some)
}

/// The statistics tools' sample: the index's messages of the last `days`, newest first (after a lazy refresh).
pub async fn get_analytics_sample_from_index(
    imap: &SimpleImapService,
    index: &Arc<LocalIndexService>,
    days: i64,
    limit: i64,
) -> ToolResult<Vec<EmailSummary>> {
    maybe_refresh_local_index(imap, index, RefreshInput::default()).await?;
    let date_from =
        iso_string(chrono::Utc::now() - chrono::Duration::milliseconds(days * 24 * 60 * 60 * 1000));
    let input = SearchEmailsInput {
        date_from: Some(date_from),
        limit: Some(limit as u32),
        ..SearchEmailsInput::default()
    };
    Ok(on_index(index, move |index| index.search(&input))
        .await?
        .emails)
}

/// index-refresh.ts has no tool of its own.
pub async fn handle(_ctx: &ToolContext, _call: &Call) -> Option<ToolResult> {
    None
}

/// The tools that answer from the index, whose results miss older mail while the first full index is unfinished.
const INDEX_READ_TOOLS: &[&str] = &[
    "search_indexed_emails",
    "search_mail",
    "get_threads",
    "get_thread_by_id",
    "get_thread_brief",
    "get_thread_graph",
    "get_actionable_threads",
    "find_document_threads",
];

/// How long the note may hold up a result when the folder list is not cached and Bridge is slow.
const FIRST_INDEX_NOTE_TIMEOUT_MS: u64 = 1_500;

/// While an account's first full index is unfinished (ADR-017), a one-line note for the index-backed search and
/// thread tools. Cheap: the IMAP service's cached folder list and the checkpoints; nothing when the check fails.
pub async fn first_index_note(ctx: &ToolContext, tool: &str) -> Option<String> {
    if !INDEX_READ_TOOLS.contains(&tool) {
        return None;
    }
    let bundles = ctx.accounts.all();
    let mut parts = Vec::new();
    for bundle in bundles {
        let estimate = async {
            let folders = bundle.imap.get_folders(false).await.ok()?;
            let checkpoints = on_index(&bundle.index, LocalIndexService::get_sync_checkpoint_map)
                .await
                .ok()?;
            pmb_services::background_sync::first_index_estimate(&folders, &checkpoints)
        };
        let timeout = Duration::from_millis(FIRST_INDEX_NOTE_TIMEOUT_MS);
        if let Ok(Some(percent)) = tokio::time::timeout(timeout, estimate).await {
            parts.push(if bundles.len() > 1 {
                format!("{} about {percent:.0}%", bundle.account.slug)
            } else {
                format!("about {percent:.0}%")
            });
        }
    }
    (!parts.is_empty()).then(|| {
        format!(
            "Note: the first full index of the mailbox is still running ({} complete); older mail may be missing from these results until it finishes.",
            parts.join(", ")
        )
    })
}
