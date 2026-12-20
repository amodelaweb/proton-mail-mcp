//! The reply graph (ADR-009.2), stored in `thread_nodes`, `thread_members` and `thread_refs` and kept in step with
//! `messages` by every snapshot write. Thread keys are the ones `threads::assign_resolved_thread_keys` gives over the
//! whole index; a write recomputes only the threads it can change.

use std::collections::{HashMap, HashSet};

use indexmap::IndexSet;
use pmb_core::helpers::{
    extract_message_id_list, is_outgoing_message, lower_case_address, normalize_message_id,
};
use pmb_core::types::{EmailSummary, FolderInfo, MailboxMessage, PendingOn};
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use serde::Serialize;

use crate::query::{js_time, non_empty};
use crate::schema::row_to_email_summary;
use crate::threads::{
    assign_resolved_thread_keys, build_mailbox_messages, canonical_message_key, group_threads,
    thread_stat,
};

/// Bump when what the graph stores changes: the next open rebuilds it.
pub(crate) const GRAPH_VERSION: &str = "2";

/// Records which messages rows a write touched, for this connection only.
// No OR IGNORE in the trigger bodies: an outer statement's conflict clause (an upsert's) would override it.
pub(crate) const TOUCH_SQL: &str = r"
      CREATE TEMP TABLE IF NOT EXISTS touched_messages (email_id TEXT PRIMARY KEY);
      CREATE TEMP TABLE IF NOT EXISTS label_refresh (message_id TEXT PRIMARY KEY);
      CREATE TEMP TRIGGER IF NOT EXISTS label_view_added AFTER INSERT ON view_rows
        WHEN new.folder LIKE 'Labels/%' AND new.message_id IS NOT NULL BEGIN
        INSERT INTO label_refresh (message_id) SELECT new.message_id
        WHERE NOT EXISTS (SELECT 1 FROM label_refresh WHERE message_id = new.message_id);
      END;
      CREATE TEMP TRIGGER IF NOT EXISTS label_view_removed AFTER DELETE ON view_rows
        WHEN old.folder LIKE 'Labels/%' AND old.message_id IS NOT NULL BEGIN
        INSERT INTO label_refresh (message_id) SELECT old.message_id
        WHERE NOT EXISTS (SELECT 1 FROM label_refresh WHERE message_id = old.message_id);
      END;
      CREATE TEMP TRIGGER IF NOT EXISTS touched_on_insert AFTER INSERT ON messages BEGIN
        INSERT INTO touched_messages (email_id) SELECT new.email_id
        WHERE NOT EXISTS (SELECT 1 FROM touched_messages WHERE email_id = new.email_id);
      END;
      CREATE TEMP TRIGGER IF NOT EXISTS touched_on_update AFTER UPDATE ON messages BEGIN
        INSERT INTO touched_messages (email_id) SELECT old.email_id
        WHERE NOT EXISTS (SELECT 1 FROM touched_messages WHERE email_id = old.email_id);
        INSERT INTO touched_messages (email_id) SELECT new.email_id
        WHERE NOT EXISTS (SELECT 1 FROM touched_messages WHERE email_id = new.email_id);
      END;
      CREATE TEMP TRIGGER IF NOT EXISTS touched_on_delete AFTER DELETE ON messages BEGIN
        INSERT INTO touched_messages (email_id) SELECT old.email_id
        WHERE NOT EXISTS (SELECT 1 FROM touched_messages WHERE email_id = old.email_id);
      END;
    ";

const CHUNK: usize = 500;

fn placeholders(count: usize) -> String {
    vec!["?"; count].join(", ")
}

/// Runs `sql` (with one `{}` for an IN list) over `values` in chunks and collects the first column.
fn strings_in(db: &Connection, sql: &str, values: &[String]) -> rusqlite::Result<Vec<String>> {
    let mut out = Vec::new();
    for chunk in values.chunks(CHUNK) {
        let mut stmt = db.prepare(&sql.replace("{}", &placeholders(chunk.len())))?;
        let rows = stmt.query_map(params_from_iter(chunk.iter()), |row| row.get(0))?;
        for row in rows {
            out.push(row?);
        }
    }
    Ok(out)
}

fn execute_in(db: &Connection, sql: &str, values: &[String]) -> rusqlite::Result<()> {
    for chunk in values.chunks(CHUNK) {
        db.execute(
            &sql.replace("{}", &placeholders(chunk.len())),
            params_from_iter(chunk.iter()),
        )?;
    }
    Ok(())
}

/// The rows of `email_ids` in rowid order (the order a full read gives); a row that cannot be read is left out, as the
/// full-text rebuild does, so one broken row never stops the index from opening.
fn read_messages(db: &Connection, email_ids: &[String]) -> rusqlite::Result<Vec<EmailSummary>> {
    let mut rows: Vec<(i64, EmailSummary)> = Vec::new();
    for chunk in email_ids.chunks(CHUNK) {
        let mut stmt = db.prepare(&format!(
            "SELECT rowid AS _rowid, * FROM messages WHERE email_id IN ({})",
            placeholders(chunk.len())
        ))?;
        let mapped = stmt.query_map(params_from_iter(chunk.iter()), |row| {
            Ok((row.get::<_, i64>("_rowid")?, row_to_email_summary(row)))
        })?;
        for row in mapped {
            let (rowid, email) = row?;
            if let Ok(email) = email {
                rows.push((rowid, for_threading(email)));
            }
        }
    }
    rows.sort_by_key(|(rowid, _)| *rowid);
    Ok(rows.into_iter().map(|(_, email)| email).collect())
}

/// What threading reads of a message, and nothing more: the preview, attachment list and texts are most of a row, and
/// a step holds every message of the threads it rebuilds (ADR-034).
fn for_threading(email: EmailSummary) -> EmailSummary {
    EmailSummary {
        preview: None,
        index_text: None,
        attachments: Vec::new(),
        attachment_text: None,
        bcc: Vec::new(),
        reply_to: Vec::new(),
        flags: Vec::new(),
        delivered_to: None,
        ..email
    }
}

/// In-Reply-To first, then References newest first: the order the thread builder tries parents in.
fn parent_candidates(email: &EmailSummary) -> Vec<String> {
    let references =
        extract_message_id_list(&email.references.as_deref().unwrap_or_default().join(" "));
    normalize_message_id(email.in_reply_to.as_deref())
        .into_iter()
        .chain(references.into_iter().rev())
        .filter(|id| !id.is_empty())
        .collect::<IndexSet<_>>()
        .into_iter()
        .collect()
}

/// Writes the nodes of `messages` (whole threads, or the whole index). Parents outside the set are looked up among
/// the nodes already stored.
fn write_nodes(
    db: &Connection,
    messages: &[EmailSummary],
    folders: &[FolderInfo],
    owner: Option<&str>,
) -> rusqlite::Result<()> {
    let resolved =
        assign_resolved_thread_keys(build_mailbox_messages(messages, folders), owner, None);
    write_stats(db, &resolved, owner)?;
    let in_set: HashSet<&str> = resolved.iter().map(|m| m.canonical_id.as_str()).collect();
    let mut stored = db.prepare_cached("SELECT 1 FROM thread_nodes WHERE canonical_id = ?")?;
    let mut parents = Vec::with_capacity(resolved.len());
    for message in &resolved {
        let mut parent = None;
        let candidates = parent_candidates(&message.summary);
        for candidate in &candidates {
            if *candidate == message.canonical_id {
                continue;
            }
            if in_set.contains(candidate.as_str())
                || stored
                    .query_row([candidate], |_| Ok(()))
                    .optional()?
                    .is_some()
            {
                parent = Some(candidate.clone());
                break;
            }
        }
        parents.push((parent, candidates));
    }
    drop(stored);
    let mut node = db.prepare_cached(
        "INSERT OR REPLACE INTO thread_nodes (canonical_id, message_id, parent_id, thread_key, primary_email_id, sender,
           subject, date, sort_time, uid, outgoing) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )?;
    let mut member = db.prepare_cached(
        "INSERT OR REPLACE INTO thread_members (email_id, canonical_id, uid) VALUES (?, ?, ?)",
    )?;
    let mut reference = db
        .prepare_cached("INSERT OR IGNORE INTO thread_refs (canonical_id, ref_id) VALUES (?, ?)")?;
    for (message, (parent, candidates)) in resolved.iter().zip(parents) {
        let s = &message.summary;
        let date = non_empty(s.internal_date.as_deref()).or(non_empty(s.date.as_deref()));
        node.execute(params![
            message.canonical_id,
            normalize_message_id(s.message_id.as_deref()),
            parent,
            message.thread_key,
            message.primary_email_id,
            lower_case_address(s.from.first().and_then(|a| a.address.as_deref())),
            s.subject,
            date,
            js_time(s.internal_date.as_deref(), s.date.as_deref()) as i64,
            s.uid,
            i64::from(is_outgoing_message(&s.from, Some(&s.folder), owner)),
        ])?;
        for location in &message.locations {
            member.execute(params![
                location.email_id,
                message.canonical_id,
                location.uid
            ])?;
        }
        for candidate in candidates {
            reference.execute(params![message.canonical_id, candidate])?;
        }
    }
    Ok(())
}

/// The ranking stats of the whole threads in `resolved` (`thread_stats`), as `thread_stat` gives them.
fn write_stats(
    db: &Connection,
    resolved: &[MailboxMessage],
    owner: Option<&str>,
) -> rusqlite::Result<()> {
    let mut insert = db.prepare_cached(
        "INSERT OR REPLACE INTO thread_stats (thread_key, latest_date, unread_count, pending_on, is_starred,
           has_attachments) VALUES (?, ?, ?, ?, ?, ?)",
    )?;
    for thread in group_threads(resolved.to_vec()) {
        let stat = thread_stat(&thread, owner);
        insert.execute(params![
            stat.key,
            stat.latest_date,
            stat.unread_count as i64,
            pending_on_name(stat.pending_on),
            i64::from(stat.is_starred),
            i64::from(stat.has_attachments),
        ])?;
    }
    Ok(())
}

pub(crate) fn pending_on_name(pending_on: PendingOn) -> &'static str {
    match pending_on {
        PendingOn::You => "you",
        PendingOn::Them => "them",
        PendingOn::Unknown => "unknown",
    }
}

/// Messages per step of a full rebuild, and per step of a large update: what the graph holds in memory at once is
/// the threads of one step, never the whole index (ADR-034).
const GRAPH_WINDOW: usize = 2_000;

/// Rebuilds the whole graph from `messages`, `GRAPH_WINDOW` messages at a time, each step written as an update.
pub(crate) fn rebuild_graph(
    db: &Connection,
    folders: &[FolderInfo],
    owner: Option<&str>,
) -> rusqlite::Result<()> {
    rebuild_graph_in(db, folders, owner, GRAPH_WINDOW)
}

fn rebuild_graph_in(
    db: &Connection,
    folders: &[FolderInfo],
    owner: Option<&str>,
    window: usize,
) -> rusqlite::Result<()> {
    db.execute_batch(
        "DELETE FROM thread_nodes; DELETE FROM thread_members; DELETE FROM thread_refs; DELETE FROM thread_stats; DELETE FROM temp.touched_messages;",
    )?;
    let mut after = i64::MIN;
    loop {
        let step: Vec<(i64, String)> = db
            .prepare_cached(
                "SELECT rowid, email_id FROM messages WHERE rowid > ? ORDER BY rowid LIMIT ?",
            )?
            .query_map(params![after, window as i64], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let Some(&(last, _)) = step.last() else {
            return Ok(());
        };
        after = last;
        update_threads(
            db,
            step.into_iter().map(|(_, id)| id).collect(),
            folders,
            owner,
        )?;
    }
}

/// Brings the graph in line with the messages rows written since the last call: every thread a touched message was
/// in, will be in, or can pull in (a message it names, or one that names it) is rebuilt from all its messages. A
/// parent is always in its child's thread unless the child has its own IMAP thread id, and such a child's parent is
/// looked up among the stored nodes, so the result equals a full rebuild.
pub(crate) fn update_graph(
    db: &Connection,
    folders: &[FolderInfo],
    owner: Option<&str>,
) -> rusqlite::Result<()> {
    let touched: Vec<String> = db
        .prepare("SELECT email_id FROM temp.touched_messages")?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    db.execute_batch("DELETE FROM temp.touched_messages")?;
    for step in touched.chunks(GRAPH_WINDOW) {
        update_threads(db, step.to_vec(), folders, owner)?;
    }
    Ok(())
}

/// The update of the threads `touched` (email ids) were, are or can be in.
fn update_threads(
    db: &Connection,
    touched: Vec<String>,
    folders: &[FolderInfo],
    owner: Option<&str>,
) -> rusqlite::Result<()> {
    let old: Vec<String> = strings_in(
        db,
        "SELECT DISTINCT canonical_id FROM thread_members WHERE email_id IN ({})",
        &touched,
    )?;
    let current = read_messages(db, &touched)?;
    let mut named: IndexSet<String> = old.iter().cloned().collect();
    let mut seeds: IndexSet<String> = old.iter().cloned().collect();
    for email in &current {
        let canonical = canonical_message_key(email);
        named.insert(canonical.clone());
        seeds.insert(canonical);
        seeds.extend(parent_candidates(email));
    }
    let seeds: Vec<String> = seeds.into_iter().collect();
    let named: Vec<String> = named.into_iter().collect();
    let mut keys: IndexSet<String> = strings_in(
        db,
        "SELECT DISTINCT thread_key FROM thread_nodes WHERE canonical_id IN ({})",
        &seeds,
    )?
    .into_iter()
    .collect();
    keys.extend(strings_in(
        db,
        "SELECT DISTINCT n.thread_key FROM thread_refs r JOIN thread_nodes n ON n.canonical_id = r.canonical_id
         WHERE r.ref_id IN ({})",
        &named,
    )?);
    let keys: Vec<String> = keys.into_iter().collect();
    execute_in(
        db,
        "DELETE FROM thread_stats WHERE thread_key IN ({})",
        &keys,
    )?;
    let mut remove: IndexSet<String> = strings_in(
        db,
        "SELECT canonical_id FROM thread_nodes WHERE thread_key IN ({})",
        &keys,
    )?
    .into_iter()
    .collect();
    remove.extend(old);
    let remove: Vec<String> = remove.into_iter().collect();
    let mut email_ids: IndexSet<String> = strings_in(
        db,
        "SELECT email_id FROM thread_members WHERE canonical_id IN ({})",
        &remove,
    )?
    .into_iter()
    .collect();
    email_ids.extend(touched.iter().cloned());
    let email_ids: Vec<String> = email_ids.into_iter().collect();
    execute_in(
        db,
        "DELETE FROM thread_nodes WHERE canonical_id IN ({})",
        &remove,
    )?;
    execute_in(
        db,
        "DELETE FROM thread_refs WHERE canonical_id IN ({})",
        &remove,
    )?;
    execute_in(
        db,
        "DELETE FROM thread_members WHERE email_id IN ({})",
        &email_ids,
    )?;
    write_nodes(db, &read_messages(db, &email_ids)?, folders, owner)
}

/// The graph is missing, from an older version, or out of step with `messages` (rows changed behind the app's back).
pub(crate) fn graph_needs_rebuild(
    db: &Connection,
    version: Option<&str>,
) -> rusqlite::Result<bool> {
    if version != Some(GRAPH_VERSION) {
        return Ok(true);
    }
    let (messages, members): (i64, i64) = db.query_row(
        "SELECT (SELECT COUNT(*) FROM messages), (SELECT COUNT(*) FROM thread_members)",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok(messages != members)
}

// ---- reads ----

pub(crate) fn thread_key_of(
    db: &Connection,
    canonical_id: &str,
) -> rusqlite::Result<Option<String>> {
    db.prepare_cached("SELECT thread_key FROM thread_nodes WHERE canonical_id = ?")?
        .query_row([canonical_id], |row| row.get(0))
        .optional()
}

pub(crate) fn canonical_of_email(
    db: &Connection,
    email_id: &str,
) -> rusqlite::Result<Option<String>> {
    db.prepare_cached("SELECT canonical_id FROM thread_members WHERE email_id = ?")?
        .query_row([email_id], |row| row.get(0))
        .optional()
}

/// Every copy of every message of a thread, newest message first.
pub(crate) fn thread_email_ids(db: &Connection, thread_key: &str) -> rusqlite::Result<Vec<String>> {
    db.prepare_cached(
        "SELECT m.email_id FROM thread_nodes n JOIN thread_members m ON m.canonical_id = n.canonical_id
         WHERE n.thread_key = ? ORDER BY n.sort_time DESC, n.uid DESC, m.uid DESC",
    )?
    .query_map([thread_key], |row| row.get(0))?
    .collect()
}

/// The stored thread key of each of `canonical_ids` that has one.
pub(crate) fn keys_of(
    db: &Connection,
    canonical_ids: &[String],
) -> rusqlite::Result<HashMap<String, String>> {
    let mut out = HashMap::new();
    for chunk in canonical_ids.chunks(CHUNK) {
        let mut stmt = db.prepare(&format!(
            "SELECT canonical_id, thread_key FROM thread_nodes WHERE canonical_id IN ({})",
            placeholders(chunk.len())
        ))?;
        let rows = stmt.query_map(params_from_iter(chunk.iter()), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (canonical, key) = row?;
            out.insert(canonical, key);
        }
    }
    Ok(out)
}

/// One message of a thread graph.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GraphNode {
    /// The message's Message-ID (normalized), or a synthetic key when it has none.
    pub id: String,
    pub email_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    pub subject: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    /// Written by the account owner.
    pub outgoing: bool,
    pub depth: u32,
}

/// One reply: `from` answered `to`.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ReplyEdge {
    pub parent_id: String,
    pub child_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
}

/// A thread as a graph, and where one of its messages sits in it.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ThreadGraph {
    pub thread_id: String,
    /// Oldest first.
    pub nodes: Vec<GraphNode>,
    /// Messages with no indexed parent.
    pub roots: Vec<String>,
    pub replies: Vec<ReplyEdge>,
    /// Messages nobody replied to that the owner did not write: the open ends of the conversation.
    pub unanswered: Vec<String>,
    pub focus: String,
    /// Parent first, root last. Can leave the thread when a message has its own IMAP thread id.
    pub ancestors: Vec<String>,
    pub descendants: Vec<String>,
}

/// The graph of the thread holding `email_id` (or the message whose Message-ID is `message_id`).
pub(crate) fn thread_graph(
    db: &Connection,
    email_id: Option<&str>,
    message_id: Option<&str>,
) -> rusqlite::Result<Option<ThreadGraph>> {
    let focus = match normalize_message_id(message_id) {
        Some(id) if thread_key_of(db, &id)?.is_some() => Some(id),
        _ => match email_id {
            Some(email_id) => canonical_of_email(db, email_id)?,
            None => None,
        },
    };
    let Some(focus) = focus else {
        return Ok(None);
    };
    let Some(key) = thread_key_of(db, &focus)? else {
        return Ok(None);
    };
    type Row = (
        String,
        String,
        Option<String>,
        Option<String>,
        String,
        Option<String>,
        bool,
    );
    let rows: Vec<Row> = db
        .prepare_cached(
            "SELECT canonical_id, primary_email_id, parent_id, sender, subject, date, outgoing FROM thread_nodes
             WHERE thread_key = ? ORDER BY sort_time, uid",
        )?
        .query_map([&key], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get::<_, i64>(6)? != 0,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let ids: HashSet<&str> = rows.iter().map(|r| r.0.as_str()).collect();
    let parent_of: HashMap<&str, &str> = rows
        .iter()
        .filter_map(|r| {
            r.2.as_deref()
                .filter(|p| ids.contains(p))
                .map(|p| (r.0.as_str(), p))
        })
        .collect();
    let sender_of: HashMap<&str, Option<&str>> = rows
        .iter()
        .map(|r| (r.0.as_str(), r.3.as_deref()))
        .collect();
    let has_child: HashSet<&str> = parent_of.values().copied().collect();
    let depth = |id: &str| {
        let mut depth = 0u32;
        let mut seen = HashSet::new();
        let mut at = id;
        while let Some(parent) = parent_of.get(at) {
            if !seen.insert(at) {
                break;
            }
            depth += 1;
            at = parent;
        }
        depth
    };
    let nodes: Vec<GraphNode> = rows
        .iter()
        .map(|r| GraphNode {
            id: r.0.clone(),
            email_id: r.1.clone(),
            parent_id: r.2.clone(),
            from: r.3.clone(),
            subject: r.4.clone(),
            date: r.5.clone(),
            outgoing: r.6,
            depth: depth(&r.0),
        })
        .collect();
    let replies = rows
        .iter()
        .filter_map(|r| {
            let parent = parent_of.get(r.0.as_str())?;
            Some(ReplyEdge {
                parent_id: (*parent).to_owned(),
                child_id: r.0.clone(),
                from: r.3.clone(),
                to: sender_of.get(parent).copied().flatten().map(str::to_owned),
            })
        })
        .collect();
    Ok(Some(ThreadGraph {
        thread_id: key,
        roots: rows
            .iter()
            .filter(|r| !parent_of.contains_key(r.0.as_str()))
            .map(|r| r.0.clone())
            .collect(),
        unanswered: rows
            .iter()
            .filter(|r| !r.6 && !has_child.contains(r.0.as_str()))
            .map(|r| r.0.clone())
            .collect(),
        nodes,
        replies,
        ancestors: ancestors(db, &focus)?,
        descendants: descendants(db, &focus)?,
        focus,
    }))
}

/// Parent first, up to the root; stops at a cycle.
pub(crate) fn ancestors(db: &Connection, canonical_id: &str) -> rusqlite::Result<Vec<String>> {
    let mut out = Vec::new();
    let mut seen = HashSet::from([canonical_id.to_owned()]);
    let mut at = canonical_id.to_owned();
    let mut stmt =
        db.prepare_cached("SELECT parent_id FROM thread_nodes WHERE canonical_id = ?")?;
    while let Some(Some(parent)) = stmt
        .query_row([&at], |row| row.get::<_, Option<String>>(0))
        .optional()?
    {
        if !seen.insert(parent.clone()) {
            break;
        }
        out.push(parent.clone());
        at = parent;
    }
    Ok(out)
}

/// Every reply below a message, breadth first.
pub(crate) fn descendants(db: &Connection, canonical_id: &str) -> rusqlite::Result<Vec<String>> {
    db.prepare_cached(
        "WITH RECURSIVE below(id) AS (
           SELECT canonical_id FROM thread_nodes WHERE parent_id = ?1
           UNION
           SELECT n.canonical_id FROM thread_nodes n JOIN below b ON n.parent_id = b.id
         )
         SELECT id FROM below WHERE id <> ?1",
    )?
    .query_map([canonical_id], |row| row.get(0))?
    .collect()
}
