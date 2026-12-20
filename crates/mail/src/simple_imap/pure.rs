//! The pure parts of the reference's simple-imap-service.ts: sync planning, bulk-match and thread-id checks, folder
//! mapping, header sniffing. No connection state.

use std::collections::HashSet;

use pmb_core::helpers::{optional_boolean, optional_number};
use pmb_core::js::{decode_uri_component, encode_uri_component};
use pmb_core::types::{FolderInfo, MailboxSyncCheckpoint, SearchEmailsInput, SyncStrategy};
use serde_json::Value;

use super::conn::ListEntry;
use crate::error::{MailError, Result};

pub const FLAG_SWEEP_INTERVAL_MS: i64 = 10 * 60 * 1000;
pub const FLAG_SWEEP_MAX_MESSAGES: u32 = 30_000;
pub const MAX_ATTACHMENT_TEXT_BYTES: usize = 512_000;
pub const INDEX_DOCUMENT_TEXT_MAX_CHARS: usize = 8_000;
pub const INDEX_MESSAGE_DOCUMENT_TEXT_MAX_CHARS: usize = 32_000;
pub const INDEX_PDF_MAX_PAGES: usize = 20;
pub const INDEX_PDF_TIMEOUT_MS: u64 = 10_000;
/// Newest candidates examined when a non-ASCII criterion has to be verified locally.
pub const NON_ASCII_SCAN_CAP: usize = 500;
/// A count with a local-only filter fetches every candidate; beyond this many only the newest, marked approximate.
pub const LOCAL_FILTER_COUNT_SCAN_CAP: usize = 5000;
/// Floor of each detail-fetch batch of a locally filtered search, so a small `limit` cannot mean one fetch per
/// candidate.
pub const SEARCH_FILTER_BATCH_SIZE: usize = 50;
/// A healthy IDLE blocks until a change or its timeout; a faster event-less return may be a stuck IDLE.
pub const MIN_HEALTHY_IDLE_MS: u64 = 500;
/// The IDLE watcher holds the one connection; an operation waiting for it makes the watcher yield (polled this
/// often), and a watcher that has not let go this long after the first waiter is dropped.
pub const IDLE_YIELD_POLL_MS: u64 = 50;
pub const IDLE_YIELD_FORCE_MS: u64 = 3_000;
/// A fast event-less IDLE return is ordinary connection sharing; only several in a row reset the connection.
pub const MAX_CONSECUTIVE_FAST_IDLE_RETURNS: u32 = 5;
/// Grace past the caller's timeout before the IDLE is given up on the hard way.
pub const HARD_IDLE_TIMEOUT_GRACE_MS: u64 = 5_000;
/// Bound of one item of a bulk operation, and of a single-message operation: a round trip wedged behind connection
/// churn becomes a reported failure, and the connection is reset for the next one.
pub const BULK_ITEM_TIMEOUT_MS: u64 = 30_000;
/// A MOVE that timed out is checked (source UID, then Message-ID in the target) within this: room for READ_SETTLE_MS,
/// a fresh login and two searches, and the 30 s write plus this stays inside a client's 60 s call limit.
pub const MOVE_CHECK_MS: u64 = 10_000;
/// An interactive call (a read or a write) waits this long for the main connection, then takes whichever of it and the
/// label connections frees first: a long command (or one Bridge never answers) on the main connection never holds it
/// for long (ADR-025, ADR-029).
pub const READ_CONN_WAIT_MS: u64 = 1_000;
/// Background work (sync windows, refresh probes, folder counts, label warm-up, enrichment) starts no IMAP command
/// while an interactive call runs, nor for this long after the last one ended: an agent's burst of calls runs back to
/// back, on a Bridge our own fetches do not keep busy (ADR-029).
pub const INTERACTIVE_QUIET_MS: i64 = 2_000;
/// A read that finds a command another caller gave up on still unanswered waits this long for it, then drops that
/// connection and opens a new one instead of inheriting the wait (up to the socket timeout).
pub const READ_SETTLE_MS: u64 = 2_000;
/// A search of every folder stops this long after it started and answers with what it found (`incomplete`): MCP
/// PROTONMAIL_AUTO_SYNC_FOLDER (or a sync's `folder`) naming every real folder: the list a search without folder
/// covers, resolved at each sync so a new folder is picked up.
pub const ALL_REAL_FOLDERS: &str = "*";
/// clients give up on a call at 60 s, and Bridge's TEXT search of a large mailbox takes about that long.
pub const SEARCH_ALL_FOLDERS_BUDGET_MS: u64 = 20_000;
/// Each step of a message read (getting a connection, logging in, SELECT, FETCH) that takes longer than this is taken
/// as hung: the read is made once more on a connection of its own (Bridge answers a message read in 1.5 s; the read's
/// whole budget is BULK_ITEM_TIMEOUT_MS, 30 s, well under a client's 60 s; ADR-030).
pub const READ_HANG_MS: u64 = 10_000;
/// The most a read allows for getting a connection and opening a folder: Bridge opens a large view such as All Mail
/// (every message of the account) in about 17 s, and a read allows twice a folder's last opening (ADR-032).
pub const READ_OPEN_MAX_MS: u64 = 40_000;
/// A message read's whole budget, under a client's 60 s with room for what the calling tool does after (a reply's
/// send): enough for one slow All Mail opening and the FETCH.
pub const READ_BUDGET_MS: u64 = 45_000;
/// The oldest folder sync a read answers from the local store (ADR-039): the background sync runs every few minutes;
/// a server without it reads from Bridge.
pub const STORED_READ_MAX_AGE_MS: i64 = 15 * 60_000;
/// A tool call slower than this logs, at info level, where its time went (`CallPhases`).
pub const SLOW_CALL_LOG_MS: u64 = 5_000;
/// A sync fetches its window this many UIDs at a time, and pauses between them while a read runs.
pub const SYNC_FETCH_CHUNK: u32 = 25;
/// FIFO bound of the message cache.
pub const MAX_MESSAGE_CACHE_SIZE: usize = 5000;
/// How long the folder list is trusted: folders made elsewhere show up within this.
pub const FOLDER_CACHE_TTL_MS: i64 = 5 * 60_000;
/// Bound of one command over a whole bulk set.
pub const BULK_BATCH_TIMEOUT_MS: u64 = 60_000;
/// Label lookups: the most one label folder may take.
pub const LABEL_RESOLVE_PER_FOLDER_TIMEOUT_MS: u64 = 5_000;
/// What a read waits for label folders in all, from its start; folders not checked by then leave the labels marked
/// incomplete and are caught up in the background (ADR-015).
pub const LABEL_READ_BUDGET_MS: u64 = 1_000;
/// What a read made to plan a change from the message's labels waits for label folders in all (the reference's limit):
/// a plan must not take a label it had no time to check for absent.
pub const LABEL_RESOLVE_BUDGET_MS: u64 = 15_000;
/// The least a read's label answer gets after a fetch that used up the budget: enough for folders already checked.
pub const LABEL_ANSWER_MIN_MS: u64 = 300;
/// Folders per connection before a cold folder list spreads its STATUS over more connections.
pub const STATUS_PER_EXTRA_CONNECTION: usize = 16;
/// A connection idle this long is sent a NOOP (well inside the 30-minute minimum of RFC 3501 5.4).
pub const KEEPALIVE_MS: u64 = 10 * 60 * 1000;
/// All folder lookups of one conversation export together.
pub const LOCATE_BUDGET_MS: u64 = 20_000;
/// How long a fully backfilled folder goes without a history re-walk.
const RECONCILE_INTERVAL_MS: i64 = 24 * 60 * 60 * 1000;
/// UIDs per reconcile window: flags only (`(UID FLAGS)`), so a 60,000-message folder is re-checked in 12 syncs, not
/// re-fetched 100 bodies at a time (ADR-031).
pub const RECONCILE_WINDOW_UIDS: i64 = 5_000;

/// A stale id: the folder was recreated since the id was made, so its UID may now name another message.
pub const UID_VALIDITY_MISMATCH_ERROR: &str = "This email reference is from before the mailbox changed (folder was recreated or migrated) and no longer points to a valid message. Re-fetch the email (e.g. via search_emails or get_emails) to get a current reference.";

/// A folder name inside an id may already be percent-encoded: decode first, then encode once.
pub fn attachment_dir_name(email_id: &str) -> String {
    let decoded = decode_uri_component(email_id).unwrap_or_else(|| email_id.to_owned());
    encode_uri_component(&decoded)
}

/// All Mail, Labels/* and Starred are views over mail that lives in a real folder; searching them as well scans
/// the same messages several times.
pub use pmb_core::helpers::is_virtual_mail_view;

/// Every real folder of `folders`: not the All Mail / Labels / Starred views (all of them on a server without real
/// ones), and none that cannot be opened.
pub fn real_folder_paths(folders: &[FolderInfo]) -> Vec<String> {
    let selectable: Vec<&FolderInfo> = folders
        .iter()
        .filter(|f| !f.flags.iter().any(|flag| flag == "\\Noselect"))
        .collect();
    let real: Vec<String> = selectable
        .iter()
        .filter(|f| !is_virtual_mail_view(&f.path, f.special_use.as_deref()))
        .map(|f| f.path.clone())
        .collect();
    if real.is_empty() {
        selectable.into_iter().map(|f| f.path.clone()).collect()
    } else {
        real
    }
}

pub const BULK_MATCH_FIELDS: [&str; 9] = [
    "from",
    "subject",
    "text",
    "since",
    "before",
    "isRead",
    "isStarred",
    "sizeLarger",
    "sizeSmaller",
];

/// A bulk `match` must say what to select: no usable criterion used to mean every message in the folder. Values are
/// read as the client sent them ("false", "1000").
pub fn normalize_bulk_match(raw: &Value, folder: &str) -> Result<SearchEmailsInput> {
    let empty = serde_json::Map::new();
    let object = raw.as_object().unwrap_or(&empty);
    let unknown: Vec<&str> = object
        .iter()
        .filter(|(key, value)| !BULK_MATCH_FIELDS.contains(&key.as_str()) && !value.is_null())
        .map(|(key, _)| key.as_str())
        .collect();
    if !unknown.is_empty() {
        return Err(MailError::invalid_argument(format!(
            "Unknown match field{}: {}. Valid fields: {}.",
            if unknown.len() > 1 { "s" } else { "" },
            unknown.join(", "),
            BULK_MATCH_FIELDS.join(", ")
        )));
    }
    let text = |key: &str| -> Result<Option<String>> {
        match object.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(value)) => {
                Ok(Some(value.trim().to_owned()).filter(|v| !v.is_empty()))
            }
            Some(_) => Err(MailError::invalid_argument(format!(
                "match.{key} must be a string."
            ))),
        }
    };
    let number = |key: &str| -> Result<Option<u64>> {
        Ok(optional_number(object.get(key), 0.0, 9_007_199_254_740_991.0)?.map(|n| n as u64))
    };
    let input = SearchEmailsInput {
        folder: Some(folder.to_owned()),
        from: text("from")?,
        subject: text("subject")?,
        query: text("text")?,
        date_from: text("since")?,
        date_to: text("before")?,
        is_read: optional_boolean(object.get("isRead"))?,
        is_starred: optional_boolean(object.get("isStarred"))?,
        size_larger: number("sizeLarger")?,
        size_smaller: number("sizeSmaller")?,
        ..SearchEmailsInput::default()
    };
    let given = input.from.is_some()
        || input.subject.is_some()
        || input.query.is_some()
        || input.date_from.is_some()
        || input.date_to.is_some()
        || input.is_read.is_some()
        || input.is_starred.is_some()
        || input.size_larger.is_some()
        || input.size_smaller.is_some();
    if !given {
        return Err(MailError::invalid_argument(format!(
            "match needs at least one criterion ({}); with none it would select every message in the folder.",
            BULK_MATCH_FIELDS.join(", ")
        )));
    }
    Ok(input)
}

/// A thread operation acts on every message whose Message-ID or References contains this value, and HEADER search
/// is a substring match: only a real Message-ID is accepted.
pub fn validate_thread_message_id(value: &str) -> Result<String> {
    let invalid = || {
        MailError::invalid_argument("messageId must be a Message-ID such as <abc123@mail.example>.")
    };
    let trimmed = value.trim();
    let inner = if trimmed.starts_with('<') && trimmed.ends_with('>') && trimmed.len() >= 2 {
        &trimmed[1..trimmed.len() - 1]
    } else {
        trimmed
    };
    let length = pmb_core::js::utf16_len(inner);
    if !(3..=500).contains(&length)
        || inner
            .chars()
            .any(|c| c.is_whitespace() || c == '<' || c == '>')
    {
        return Err(invalid());
    }
    match inner.rfind('@') {
        Some(at) if at >= 1 && at != inner.len() - 1 => {}
        _ => return Err(invalid()),
    }
    Ok(if trimmed.starts_with('<') {
        trimmed.to_owned()
    } else {
        format!("<{trimmed}>")
    })
}

pub(crate) fn describe_thread_failure(folder: &str, uid: u32, error: &MailError) -> String {
    format!("{folder} uid {uid}: {}", error.message)
}

pub(crate) fn assert_thread_batch_size(count: usize, max: Option<usize>) -> Result<()> {
    match max {
        Some(max) if count > max => Err(MailError::failed(format!(
            "The thread has {count} messages, which exceeds the limit of {max} (maxBatchSize). Nothing was changed; raise maxBatchSize to act on all of them."
        ))),
        _ => Ok(()),
    }
}

/// UID order does not track date order (after an import): the newest by INTERNALDATE, newest first.
pub fn pick_newest_uids(dated: &[(u32, i64)], limit: usize) -> Vec<u32> {
    let mut sorted = dated.to_vec();
    sorted.sort_by_key(|entry| std::cmp::Reverse(entry.1));
    sorted.into_iter().take(limit).map(|(uid, _)| uid).collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderSyncPlan {
    pub folder: String,
    pub strategy: SyncStrategy,
    pub changed: bool,
    pub start_uid: Option<u32>,
    pub end_uid: Option<u32>,
    pub highest_known_uid: u32,
    pub backfilled_to_uid: Option<u32>,
    pub folder_observed_empty: Option<bool>,
    pub incremental_resume_uid: Option<u32>,
    /// The bounded forward catch-up of new mail after backfill; it never looks at older UIDs, so it must not reset
    /// the history-reconcile clock.
    pub catch_up: bool,
    /// A reconcile window over covered history (ADR-031): its UIDs' flags and presence only, `(start, end)`.
    pub reconcile: Option<(u32, u32)>,
    /// Where the reconcile continues next (the next window ends below it); `None`: none in progress.
    pub reconcile_resume_uid: Option<u32>,
}

#[derive(Debug, Clone, Default)]
pub struct PlanInput<'a> {
    pub folder: &'a str,
    pub exists: u32,
    pub uid_next: Option<u32>,
    pub uid_validity: Option<&'a str>,
    pub full: bool,
    pub limit: u32,
    pub checkpoint: Option<&'a MailboxSyncCheckpoint>,
    /// Epoch ms; now when absent.
    pub now: Option<i64>,
}

/// What to persist as lastFullSyncAt, the history-reconcile clock: only a pass that walked history moves it.
pub fn next_last_full_sync_at(
    plan: &FolderSyncPlan,
    previous: Option<&str>,
    synced_at: &str,
) -> Option<String> {
    if plan.strategy == SyncStrategy::Full && plan.changed && !plan.catch_up {
        Some(synced_at.to_owned())
    } else {
        previous.map(str::to_owned)
    }
}

fn plan(
    folder: &str,
    strategy: SyncStrategy,
    changed: bool,
    highest_known_uid: u32,
) -> FolderSyncPlan {
    FolderSyncPlan {
        folder: folder.to_owned(),
        strategy,
        changed,
        start_uid: None,
        end_uid: None,
        highest_known_uid,
        backfilled_to_uid: None,
        folder_observed_empty: None,
        incremental_resume_uid: None,
        catch_up: false,
        reconcile: None,
        reconcile_resume_uid: None,
    }
}

fn clamp_uid(value: i64) -> u32 {
    value.clamp(0, i64::from(u32::MAX)) as u32
}

pub fn plan_folder_sync(input: &PlanInput<'_>) -> FolderSyncPlan {
    let uid_next = i64::from(input.uid_next.unwrap_or(1));
    let highest = (uid_next - 1).max(0);
    let highest_known_uid = clamp_uid(highest);
    let limit = i64::from(input.limit);
    let folder = input.folder;
    let checkpoint = input.checkpoint;

    if input.exists == 0 || highest == 0 {
        return FolderSyncPlan {
            // Only a server-reported exists === 0 means the mailbox is empty; a missing uidNext is no proof.
            folder_observed_empty: Some(input.exists == 0),
            ..plan(folder, SyncStrategy::Empty, false, highest_known_uid)
        };
    }

    if input.full {
        // Continue from where the last full/backfill call left off, walking backward through history one call at a
        // time: repeated full calls used to fetch the same newest window forever.
        let uid_validity_matches = checkpoint
            .and_then(|c| c.uid_validity.as_deref())
            .is_none_or(|stored| input.uid_validity.is_none_or(|current| stored == current));
        let prior_floor = if uid_validity_matches {
            checkpoint.and_then(|c| c.backfilled_to_uid)
        } else {
            None
        };

        if let Some(floor) = prior_floor.filter(|floor| *floor <= 1) {
            // History is covered; full:true must still surface mail that arrived after backfill finished.
            let prior_highest = i64::from(checkpoint.and_then(|c| c.highest_uid).unwrap_or(0));
            let catch_up_cursor = checkpoint
                .and_then(|c| c.incremental_resume_uid)
                .map(i64::from);
            // Deletions and flag changes on indexed mail are only noticed by re-walking old UIDs: when the last
            // history pass is over a day old, or the count changed with no new mail to explain it.
            let previous_total = checkpoint.and_then(|c| c.total);
            let last_full_ms = checkpoint
                .and_then(|c| c.last_full_sync_at.as_deref())
                .and_then(pmb_core::dates::parse_js_date)
                .map(|d| d.timestamp_millis());
            let now_ms = input.now.unwrap_or_else(pmb_core::js::now_millis);
            let reconcile_due =
                last_full_ms.is_some_and(|last| now_ms - last > RECONCILE_INTERVAL_MS);
            let count_changed =
                previous_total.is_some_and(|total| u64::from(input.exists) != total);
            // A reconcile re-checks covered history for deletions and flag changes: a window of flags below `top`,
            // continued from its own cursor. It never lowers the history floor, which stays at `floor` (ADR-031).
            let reconcile_cursor = checkpoint
                .and_then(|c| c.reconcile_resume_uid)
                .map(i64::from);
            let reconcile = |top: i64| {
                let start = (top - RECONCILE_WINDOW_UIDS + 1).max(1);
                FolderSyncPlan {
                    backfilled_to_uid: Some(floor),
                    reconcile: Some((clamp_uid(start), clamp_uid(top))),
                    reconcile_resume_uid: (start > 1).then(|| clamp_uid(start)),
                    ..plan(folder, SyncStrategy::Full, true, highest_known_uid)
                }
            };
            // A catch-up already in progress finishes first: its cursor is only valid until the window reaches the
            // top.
            if reconcile_due && catch_up_cursor.is_none() && reconcile_cursor.is_none() {
                return reconcile(highest);
            }
            if highest > prior_highest {
                // A bounded catch-up of the new range, walked forward; highestUid only advances once it reaches the
                // top.
                let start = match catch_up_cursor {
                    Some(cursor) if cursor >= prior_highest => cursor + 1,
                    _ => prior_highest + 1,
                }
                .max(1);
                let end = highest.min(start + limit - 1);
                return FolderSyncPlan {
                    start_uid: Some(clamp_uid(start)),
                    end_uid: Some(clamp_uid(end)),
                    backfilled_to_uid: Some(floor),
                    incremental_resume_uid: (end != highest).then(|| clamp_uid(end)),
                    catch_up: true,
                    reconcile_resume_uid: reconcile_cursor.map(clamp_uid),
                    ..plan(folder, SyncStrategy::Full, true, highest_known_uid)
                };
            }
            if let Some(cursor) = reconcile_cursor {
                return reconcile(cursor - 1);
            }
            if count_changed || reconcile_due {
                return reconcile(highest);
            }
            return FolderSyncPlan {
                backfilled_to_uid: Some(floor),
                ..plan(folder, SyncStrategy::Full, false, highest_known_uid)
            };
        }

        let end = match prior_floor {
            Some(floor) => i64::from(floor) - 1,
            None => highest,
        };
        let start = (end - limit + 1).max(1);
        return FolderSyncPlan {
            start_uid: Some(clamp_uid(start)),
            end_uid: Some(clamp_uid(end)),
            backfilled_to_uid: Some(clamp_uid(start)),
            ..plan(folder, SyncStrategy::Full, true, highest_known_uid)
        };
    }

    let stored_highest = checkpoint.and_then(|c| c.highest_uid).filter(|h| *h != 0);
    let validity_changed = checkpoint
        .and_then(|c| c.uid_validity.as_deref())
        .filter(|s| !s.is_empty())
        .zip(input.uid_validity.filter(|s| !s.is_empty()))
        .is_some_and(|(stored, current)| stored != current);
    let (Some(checkpoint), Some(known_high), false) =
        (checkpoint, stored_highest, validity_changed)
    else {
        return FolderSyncPlan {
            start_uid: Some(clamp_uid((highest - limit + 1).max(1))),
            end_uid: Some(highest_known_uid),
            ..plan(folder, SyncStrategy::Recent, true, highest_known_uid)
        };
    };
    let known_high = i64::from(known_high);

    if highest < known_high {
        return FolderSyncPlan {
            start_uid: Some(clamp_uid((highest - limit + 1).max(1))),
            end_uid: Some(highest_known_uid),
            ..plan(folder, SyncStrategy::Full, true, highest_known_uid)
        };
    }

    let overlap = limit.min(25.max(100.min((limit + 1) / 2)));
    let resume = checkpoint.incremental_resume_uid.map(i64::from);

    if resume.is_none() && highest - known_high <= limit {
        // Caught up, or the gap closes in one call: re-fetch a small overlap for flag changes, then forward to the top.
        let changed = highest > known_high
            || uid_next != checkpoint.uid_next.map_or(uid_next, i64::from)
            || u64::from(input.exists) != checkpoint.total.unwrap_or(u64::from(input.exists));
        return FolderSyncPlan {
            start_uid: Some(clamp_uid((highest.min(known_high) - overlap + 1).max(1))),
            end_uid: Some(highest_known_uid),
            // An incremental sync never walks history, so it keeps the full-sync backfill floor.
            backfilled_to_uid: checkpoint.backfilled_to_uid,
            ..plan(
                folder,
                if changed {
                    SyncStrategy::Incremental
                } else {
                    SyncStrategy::IncrementalWindow
                },
                changed,
                highest_known_uid,
            )
        };
    }

    // A gap larger than `limit`: one bounded slice per call, continued from incrementalResumeUid.
    let start = match resume {
        Some(resume) => resume + 1,
        None => (known_high - overlap + 1).max(1),
    };
    let end = highest.min(start + limit - 1);
    FolderSyncPlan {
        start_uid: Some(clamp_uid(start)),
        end_uid: Some(clamp_uid(end)),
        incremental_resume_uid: (end != highest).then(|| clamp_uid(end)),
        backfilled_to_uid: checkpoint.backfilled_to_uid,
        ..plan(folder, SyncStrategy::Incremental, true, highest_known_uid)
    }
}

pub(crate) fn map_folder(entry: &ListEntry) -> FolderInfo {
    let noselect = entry
        .flags
        .iter()
        .any(|f| f.eq_ignore_ascii_case("\\noselect"));
    // The server's special-use first, then the usual names.
    let special_use = entry.special_use.clone().or_else(|| {
        let (path, name) = (entry.path.as_str(), entry.name.as_str());
        let role = if path == "Sent" || path.ends_with("/Sent") || name == "Sent" {
            "\\Sent"
        } else if path == "Trash" || path.ends_with("/Trash") || name == "Trash" {
            "\\Trash"
        } else if path == "Drafts" || path.ends_with("/Drafts") || name == "Drafts" {
            "\\Drafts"
        } else if path == "Spam" || path == "Junk" || name == "Spam" || name == "Junk" {
            "\\Junk"
        } else if path == "Archive" || name == "Archive" {
            "\\Archive"
        } else if path == "INBOX" || name == "INBOX" {
            "\\Inbox"
        } else {
            return None;
        };
        Some(role.to_owned())
    });
    FolderInfo {
        path: entry.path.clone(),
        name: entry.name.clone(),
        delimiter: entry.delimiter.clone(),
        special_use,
        listed: true,
        subscribed: entry.subscribed,
        noselect: Some(noselect),
        flags: entry.flags.clone(),
        messages: entry.status.and_then(|s| s.messages).map(u64::from),
        unseen: entry.status.and_then(|s| s.unseen).map(u64::from),
        uid_next: entry.status.and_then(|s| s.uid_next),
    }
}

fn header_lines(headers: &[u8]) -> Vec<(String, String)> {
    let text = String::from_utf8_lossy(headers);
    let unfolded = pmb_core::regex!(r"\r?\n[ \t]+").replace_all(&text, " ");
    unfolded
        .split('\n')
        .filter_map(|line| {
            let line = line.strip_suffix('\r').unwrap_or(line);
            let separator = line.find(':').filter(|s| *s > 0)?;
            Some((
                line[..separator].trim().to_lowercase(),
                line[separator + 1..].trim().to_lowercase(),
            ))
        })
        .collect()
}

/// Whether the raw HEADER.FIELDS block marks one-way automated or bulk mail. `None` when no header data was fetched,
/// so a fetch without headers never passes as "human".
pub fn detect_automated_from_headers(headers: Option<&[u8]>) -> Option<bool> {
    let headers = headers?;
    for (name, value) in header_lines(headers) {
        match name.as_str() {
            "list-unsubscribe" | "list-id" | "x-auto-response-suppress" => return Some(true),
            "precedence" if matches!(value.as_str(), "bulk" | "list" | "junk") => {
                return Some(true);
            }
            "auto-submitted" if value != "no" => return Some(true),
            _ => {}
        }
    }
    Some(false)
}

/// The first Delivered-To line (Proton's own delivery hop): which of the account's addresses the mail arrived at.
pub fn parse_delivered_to_from_headers(headers: Option<&[u8]>) -> Option<String> {
    header_lines(headers?)
        .into_iter()
        .find(|(name, _)| name == "delivered-to")
        .map(|(_, value)| value)
        .filter(|value| !value.is_empty())
}

/// The ancestors of a path ("A/B/C" → "A", "A/B") not in `known`; the top-level Folders and Labels never count.
pub(crate) fn missing_parents(path: &str, known: &HashSet<String>) -> Vec<String> {
    let parts: Vec<&str> = path.split('/').collect();
    let mut missing = Vec::new();
    for depth in 1..parts.len() {
        let ancestor = parts[..depth].join("/");
        if depth == 1 && (ancestor == "Folders" || ancestor == "Labels") {
            continue;
        }
        if !known.contains(&ancestor) {
            missing.push(ancestor);
        }
    }
    missing
}

/// The bulk error of a batch the mailbox changed under, told apart from one stale id.
pub(crate) fn bulk_execution_error_message(error: &MailError) -> String {
    if error.message == UID_VALIDITY_MISMATCH_ERROR {
        return format!(
            "Bulk operation aborted: the mailbox's UIDVALIDITY changed after this batch's UIDs were resolved and before the mutation ran, invalidating the entire resolved batch (not just individual ids). {UID_VALIDITY_MISMATCH_ERROR}"
        );
    }
    format!("Error: {}", error.message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attachment_dir_name_encodes_once() {
        assert_eq!(
            attachment_dir_name("Folders/News::5::7"),
            "Folders%2FNews%3A%3A5%3A%3A7"
        );
        assert_eq!(
            attachment_dir_name("Folders%2FNews::5"),
            attachment_dir_name("Folders/News::5")
        );
        assert_eq!(attachment_dir_name("bad%zz"), "bad%25zz");
    }

    #[test]
    fn missing_parents_skip_the_proton_roots() {
        let known: HashSet<String> = ["Folders/A".to_owned()].into();
        assert_eq!(
            missing_parents("Folders/A/B/C", &known),
            vec!["Folders/A/B".to_owned()]
        );
        assert!(missing_parents("Labels/X", &HashSet::new()).is_empty());
    }

    #[test]
    fn thread_ids_are_checked() {
        assert_eq!(validate_thread_message_id("abc@x").unwrap(), "<abc@x>");
        assert_eq!(validate_thread_message_id(" <abc@x> ").unwrap(), "<abc@x>");
        for bad in ["@", "ab", "<a b@x>", "abc@", "@abc", ""] {
            assert!(
                validate_thread_message_id(bad)
                    .unwrap_err()
                    .is_invalid_argument(),
                "{bad}"
            );
        }
    }
}
