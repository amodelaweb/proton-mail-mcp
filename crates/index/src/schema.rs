//! The SQLite schema and row conversion. Version 4 is the Rust app's own (ADR-008): the tables of version 3 (the
//! TypeScript app's) unchanged, full-text rows keyed by the messages rowid, the thread graph and per-message metadata.

use pmb_core::types::{
    EmailSummary, FolderInfo, IndexFolderStatus, MailboxSyncCheckpoint, SyncStrategy,
};
use rusqlite::{Connection, Row};
use serde::de::DeserializeOwned;
use serde_json::Value;

pub(crate) const DB_SCHEMA_VERSION: u32 = 4;
/// 2 = every column holds the text's searchKey. Bumping it rebuilds the full-text index once.
pub(crate) const FTS_KEY_VERSION: &str = "2";
/// Version of what message_keys stores; bump when searchKey changes so the table is rebuilt once.
pub(crate) const MESSAGE_KEY_VERSION: &str = "1";

pub(crate) const SCHEMA_SQL: &str = r"
      CREATE TABLE IF NOT EXISTS metadata (
        key TEXT PRIMARY KEY,
        value TEXT NOT NULL
      );

      CREATE TABLE IF NOT EXISTS folders (
        path TEXT PRIMARY KEY,
        name TEXT NOT NULL,
        delimiter TEXT NOT NULL,
        special_use TEXT,
        listed INTEGER NOT NULL,
        subscribed INTEGER NOT NULL,
        flags_json TEXT NOT NULL,
        messages INTEGER,
        unseen INTEGER,
        uid_next INTEGER,
        last_indexed_at TEXT,
        last_indexed_count INTEGER
      );

      CREATE TABLE IF NOT EXISTS messages (
        email_id TEXT PRIMARY KEY,
        folder TEXT NOT NULL,
        uid INTEGER NOT NULL,
        seq INTEGER NOT NULL,
        message_id TEXT,
        in_reply_to TEXT,
        references_json TEXT NOT NULL DEFAULT '[]',
        thread_id TEXT,
        subject TEXT NOT NULL,
        from_json TEXT NOT NULL,
        to_json TEXT NOT NULL,
        cc_json TEXT NOT NULL,
        bcc_json TEXT NOT NULL,
        reply_to_json TEXT NOT NULL,
        date TEXT,
        internal_date TEXT,
        is_read INTEGER NOT NULL,
        is_starred INTEGER NOT NULL,
        flags_json TEXT NOT NULL,
        size INTEGER,
        preview TEXT,
        has_attachments INTEGER NOT NULL,
        attachments_json TEXT NOT NULL,
        attachment_text TEXT,
        labels_json TEXT NOT NULL,
        is_automated INTEGER,
        delivered_to TEXT
      );

      CREATE TABLE IF NOT EXISTS sync_state (
        folder TEXT PRIMARY KEY,
        uid_validity TEXT,
        uid_next INTEGER,
        highest_uid INTEGER,
        last_sync_at TEXT,
        last_full_sync_at TEXT,
        strategy TEXT,
        changed INTEGER NOT NULL DEFAULT 0,
        fetched INTEGER,
        total INTEGER,
        backfilled_to_uid INTEGER,
        incremental_resume_uid INTEGER,
        reconcile_resume_uid INTEGER
      );

      CREATE INDEX IF NOT EXISTS idx_messages_folder ON messages(folder);
      CREATE INDEX IF NOT EXISTS idx_messages_message_id ON messages(message_id);
      CREATE INDEX IF NOT EXISTS idx_messages_in_reply_to ON messages(in_reply_to);
      CREATE INDEX IF NOT EXISTS idx_messages_thread_id ON messages(thread_id);
      CREATE INDEX IF NOT EXISTS idx_messages_internal_date ON messages(internal_date);
      CREATE INDEX IF NOT EXISTS idx_messages_folder_date ON messages(folder, internal_date DESC);
      -- The newest-first order every capped read uses (see loadMessages); without it each call sorted the whole table.
      CREATE INDEX IF NOT EXISTS idx_messages_recent ON messages(COALESCE(internal_date, date) DESC, uid DESC);

      CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
        email_id UNINDEXED,
        subject,
        preview,
        folder,
        labels,
        participants,
        attachment_names,
        tokenize = 'porter unicode61'
      );
    ";

pub(crate) const SIDE_TABLES_SQL: &str = r"
      CREATE TABLE IF NOT EXISTS message_keys (
        email_id TEXT PRIMARY KEY REFERENCES messages(email_id) ON DELETE CASCADE,
        subject_key TEXT, preview_key TEXT, from_key TEXT, to_key TEXT,
        cc_key TEXT, bcc_key TEXT, labels_key TEXT, folder_key TEXT
      );

      -- Text beyond the preview, only for messages synced with PROTONMAIL_INDEX_BODY_CHARS above its default. A table of
      -- its own so the wide text is not read with every messages row; it is what messages_fts is rebuilt from.
      CREATE TABLE IF NOT EXISTS message_bodies (
        email_id TEXT PRIMARY KEY REFERENCES messages(email_id) ON DELETE CASCADE,
        body TEXT NOT NULL
      );
      -- The views Bridge builds over real folders (All Mail, Starred, Labels/*): which message each view UID is, and
      -- nothing more (ADR-038). A message is indexed once, from its real folder; its labels are on that row.
      CREATE TABLE IF NOT EXISTS view_rows (
        folder TEXT NOT NULL,
        uid INTEGER NOT NULL,
        message_id TEXT,
        PRIMARY KEY (folder, uid)
      ) WITHOUT ROWID;
      CREATE INDEX IF NOT EXISTS idx_view_rows_message_id ON view_rows(message_id);
      -- A message's text, HTML and headers, brotli-compressed JSON (ADR-039): a read answers from here without Bridge.
      CREATE TABLE IF NOT EXISTS message_store (
        email_id TEXT PRIMARY KEY REFERENCES messages(email_id) ON DELETE CASCADE,
        content BLOB NOT NULL
      );
    ";

/// The reply graph (ADR-009): one node per physical message (its copies in several folders are one node, keyed as
/// threads.rs keys them), its parent (the first of In-Reply-To and References, newest first, that is indexed) and the
/// thread it belongs to (the same key the thread builder gives it).
pub(crate) const GRAPH_SQL: &str = r"
      CREATE TABLE IF NOT EXISTS thread_nodes (
        canonical_id TEXT PRIMARY KEY,
        message_id TEXT,
        parent_id TEXT,
        thread_key TEXT NOT NULL,
        primary_email_id TEXT NOT NULL,
        sender TEXT,
        subject TEXT NOT NULL,
        date TEXT,
        sort_time INTEGER NOT NULL,
        uid INTEGER NOT NULL,
        outgoing INTEGER NOT NULL
      );
      CREATE INDEX IF NOT EXISTS idx_thread_nodes_key ON thread_nodes(thread_key);
      CREATE INDEX IF NOT EXISTS idx_thread_nodes_parent ON thread_nodes(parent_id);
      CREATE TABLE IF NOT EXISTS thread_members (
        email_id TEXT PRIMARY KEY,
        canonical_id TEXT NOT NULL,
        uid INTEGER NOT NULL
      );
      CREATE INDEX IF NOT EXISTS idx_thread_members_canonical ON thread_members(canonical_id);
      -- What the digest and follow-up rankings read of each thread (ADR-037), kept with the graph so a ranking never
      -- rebuilds every thread of the index.
      CREATE TABLE IF NOT EXISTS thread_stats (
        thread_key TEXT PRIMARY KEY,
        latest_date TEXT,
        unread_count INTEGER NOT NULL,
        pending_on TEXT NOT NULL,
        is_starred INTEGER NOT NULL,
        has_attachments INTEGER NOT NULL
      ) WITHOUT ROWID;
      -- Every id a node's In-Reply-To and References name, found or not: a message arriving later re-links them.
      CREATE TABLE IF NOT EXISTS thread_refs (
        canonical_id TEXT NOT NULL,
        ref_id TEXT NOT NULL,
        PRIMARY KEY (canonical_id, ref_id)
      ) WITHOUT ROWID;
      CREATE INDEX IF NOT EXISTS idx_thread_refs_ref ON thread_refs(ref_id);
    ";

/// Per-message metadata (ADR-011, ADR-012). Deleted with the message.
pub(crate) const METADATA_SQL: &str = r"
      CREATE TABLE IF NOT EXISTS message_headers (
        email_id TEXT NOT NULL REFERENCES messages(email_id) ON DELETE CASCADE,
        position INTEGER NOT NULL,
        name TEXT NOT NULL,
        value TEXT NOT NULL,
        PRIMARY KEY (email_id, position)
      ) WITHOUT ROWID;
      CREATE INDEX IF NOT EXISTS idx_message_headers_name ON message_headers(name, value);

      CREATE TABLE IF NOT EXISTS message_links (
        email_id TEXT NOT NULL REFERENCES messages(email_id) ON DELETE CASCADE,
        position INTEGER NOT NULL,
        href TEXT NOT NULL,
        text TEXT NOT NULL,
        role TEXT NOT NULL COLLATE NOCASE,
        host TEXT,
        target TEXT,
        shown_host TEXT,
        PRIMARY KEY (email_id, position)
      ) WITHOUT ROWID;
      CREATE INDEX IF NOT EXISTS idx_message_links_role ON message_links(role);
      CREATE INDEX IF NOT EXISTS idx_message_links_host ON message_links(host);

      CREATE TABLE IF NOT EXISTS message_entities (
        email_id TEXT NOT NULL REFERENCES messages(email_id) ON DELETE CASCADE,
        position INTEGER NOT NULL,
        kind TEXT NOT NULL COLLATE NOCASE,
        value TEXT NOT NULL,
        normalized TEXT,
        PRIMARY KEY (email_id, position)
      ) WITHOUT ROWID;
      CREATE INDEX IF NOT EXISTS idx_message_entities_kind ON message_entities(kind, value);
      CREATE INDEX IF NOT EXISTS idx_message_entities_normalized ON message_entities(kind, normalized);

      CREATE TABLE IF NOT EXISTS message_attachment_details (
        email_id TEXT NOT NULL REFERENCES messages(email_id) ON DELETE CASCADE,
        position INTEGER NOT NULL,
        filename TEXT,
        content_type TEXT,
        size INTEGER,
        pages INTEGER,
        text TEXT,
        PRIMARY KEY (email_id, position)
      ) WITHOUT ROWID;
      CREATE INDEX IF NOT EXISTS idx_message_attachment_details_type ON message_attachment_details(content_type);

      -- Which analyzer version last recorded a message's metadata; no row: never recorded.
      CREATE TABLE IF NOT EXISTS message_metadata_state (
        email_id TEXT PRIMARY KEY REFERENCES messages(email_id) ON DELETE CASCADE,
        version INTEGER NOT NULL
      );

      CREATE TABLE IF NOT EXISTS message_content (
        email_id TEXT PRIMARY KEY REFERENCES messages(email_id) ON DELETE CASCADE,
        clean_text TEXT NOT NULL
      );

      -- The clean body and the link texts as searchKeys; rowid = messages.rowid.
      CREATE VIRTUAL TABLE IF NOT EXISTS message_content_fts USING fts5(
        clean_text,
        link_texts,
        tokenize = 'porter unicode61'
      );

      -- messages_fts and message_content_fts rows have rowid = messages.rowid: a deleted message takes its rows with it.
      CREATE TRIGGER IF NOT EXISTS messages_fts_on_delete AFTER DELETE ON messages BEGIN
        DELETE FROM messages_fts WHERE rowid = old.rowid;
        DELETE FROM message_content_fts WHERE rowid = old.rowid;
      END;
    ";

fn table_columns(db: &Connection, table: &str) -> rusqlite::Result<Vec<String>> {
    let mut stmt = db.prepare(&format!("PRAGMA table_info({table})"))?;
    let names = stmt
        .query_map([], |row| row.get::<_, String>("name"))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(names)
}

/// Columns added after the first release; existing rows read back NULL (unknown), which a full re-sync backfills.
/// `own` then the labels of `views` not already in it.
pub(crate) fn merged_labels(mut own: Vec<String>, views: Vec<String>) -> Vec<String> {
    for label in views {
        if !own.contains(&label) {
            own.push(label);
        }
    }
    own
}

pub(crate) fn ensure_messages_columns(db: &Connection) -> rusqlite::Result<()> {
    let columns = table_columns(db, "messages")?;
    let has = |name: &str| columns.iter().any(|c| c == name);
    if !has("references_json") {
        db.execute_batch(
            "ALTER TABLE messages ADD COLUMN references_json TEXT NOT NULL DEFAULT '[]'",
        )?;
    }
    if !has("attachment_text") {
        db.execute_batch("ALTER TABLE messages ADD COLUMN attachment_text TEXT")?;
    }
    if !has("is_automated") {
        db.execute_batch("ALTER TABLE messages ADD COLUMN is_automated INTEGER")?;
    }
    if !has("delivered_to") {
        db.execute_batch("ALTER TABLE messages ADD COLUMN delivered_to TEXT")?;
    }
    if !has("view_labels_json") {
        db.execute_batch(
            "ALTER TABLE messages ADD COLUMN view_labels_json TEXT NOT NULL DEFAULT '[]'",
        )?;
    }
    let sync_columns = table_columns(db, "sync_state")?;
    let has_sync = |name: &str| sync_columns.iter().any(|c| c == name);
    if !has_sync("backfilled_to_uid") {
        db.execute_batch("ALTER TABLE sync_state ADD COLUMN backfilled_to_uid INTEGER")?;
    }
    if !has_sync("incremental_resume_uid") {
        db.execute_batch("ALTER TABLE sync_state ADD COLUMN incremental_resume_uid INTEGER")?;
    }
    if !has_sync("reconcile_resume_uid") {
        db.execute_batch("ALTER TABLE sync_state ADD COLUMN reconcile_resume_uid INTEGER")?;
        // Once, with the column: before it, a reconcile re-walk raised the history floor of a folder that was fully
        // indexed (ADR-031). A folder with a floor above 1 whose rows already number at least the server's count was
        // covered and is again; a folder whose history is really unfinished has fewer rows, and keeps its floor.
        db.execute_batch(
            "UPDATE sync_state SET backfilled_to_uid = 1
             WHERE backfilled_to_uid > 1 AND total IS NOT NULL AND total > 0
               AND (SELECT COUNT(*) FROM messages WHERE messages.folder = sync_state.folder) >= total",
        )?;
    }
    Ok(())
}

/// A JSON column read as a list: invalid JSON, or valid JSON of the wrong shape (null, {}, a number), is an empty
/// list; an element of the wrong shape is left out.
pub(crate) fn json_array<T: DeserializeOwned>(value: Option<&str>) -> Vec<T> {
    let Some(text) = value.filter(|v| !v.is_empty()) else {
        return Vec::new();
    };
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Array(items)) => items
            .into_iter()
            .filter_map(|item| serde_json::from_value(item).ok())
            .collect(),
        _ => Vec::new(),
    }
}

fn to_u32(value: Option<i64>) -> Option<u32> {
    value.and_then(|v| u32::try_from(v).ok())
}

fn to_u64(value: Option<i64>) -> Option<u64> {
    value.and_then(|v| u64::try_from(v).ok())
}

pub(crate) fn row_to_email_summary(row: &Row<'_>) -> rusqlite::Result<EmailSummary> {
    let text = |name: &str| row.get::<_, Option<String>>(name);
    Ok(EmailSummary {
        id: row.get("email_id")?,
        folder: row.get("folder")?,
        uid: to_u32(row.get("uid")?).unwrap_or(0),
        seq: to_u32(row.get("seq")?).unwrap_or(0),
        message_id: text("message_id")?,
        in_reply_to: text("in_reply_to")?,
        references: Some(json_array(text("references_json")?.as_deref())),
        thread_id: text("thread_id")?,
        subject: row.get("subject")?,
        from: json_array(text("from_json")?.as_deref()),
        to: json_array(text("to_json")?.as_deref()),
        cc: json_array(text("cc_json")?.as_deref()),
        bcc: json_array(text("bcc_json")?.as_deref()),
        reply_to: json_array(text("reply_to_json")?.as_deref()),
        date: text("date")?,
        internal_date: text("internal_date")?,
        is_read: row.get::<_, i64>("is_read")? != 0,
        is_starred: row.get::<_, i64>("is_starred")? != 0,
        flags: json_array(text("flags_json")?.as_deref()),
        size: to_u64(row.get("size")?),
        preview: text("preview")?,
        index_text: None,
        has_attachments: row.get::<_, i64>("has_attachments")? != 0,
        attachments: json_array(text("attachments_json")?.as_deref()),
        attachment_text: text("attachment_text")?,
        // The sync's own labels, then the Labels/ views that hold the message (ADR-038).
        labels: merged_labels(
            json_array(text("labels_json")?.as_deref()),
            json_array(text("view_labels_json")?.as_deref()),
        ),
        is_automated: row.get::<_, Option<i64>>("is_automated")?.map(|v| v != 0),
        delivered_to: text("delivered_to")?,
        stored_body: None,
    })
}

pub(crate) fn row_to_folder_info(row: &Row<'_>) -> rusqlite::Result<FolderInfo> {
    Ok(FolderInfo {
        path: row.get("path")?,
        name: row.get("name")?,
        delimiter: row.get("delimiter")?,
        special_use: row.get("special_use")?,
        listed: row.get::<_, Option<i64>>("listed")?.unwrap_or(0) != 0,
        subscribed: row.get::<_, Option<i64>>("subscribed")?.unwrap_or(0) != 0,
        noselect: None,
        flags: json_array(row.get::<_, Option<String>>("flags_json")?.as_deref()),
        messages: to_u64(row.get("messages")?),
        unseen: to_u64(row.get("unseen")?),
        uid_next: to_u32(row.get("uid_next")?),
    })
}

pub(crate) fn row_to_indexed_folder(row: &Row<'_>) -> rusqlite::Result<IndexFolderStatus> {
    Ok(IndexFolderStatus {
        path: row.get("path")?,
        messages: to_u64(row.get("messages")?),
        unseen: to_u64(row.get("unseen")?),
        special_use: row.get("special_use")?,
        last_indexed_at: row.get("last_indexed_at")?,
        last_indexed_count: to_u64(row.get("last_indexed_count")?),
    })
}

pub(crate) fn strategy_name(strategy: SyncStrategy) -> String {
    serde_json::to_value(strategy)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

pub(crate) fn row_to_checkpoint(row: &Row<'_>) -> rusqlite::Result<MailboxSyncCheckpoint> {
    Ok(MailboxSyncCheckpoint {
        folder: row.get("folder")?,
        uid_validity: row.get("uid_validity")?,
        uid_next: to_u32(row.get("uid_next")?),
        highest_uid: to_u32(row.get("highest_uid")?),
        last_sync_at: row.get("last_sync_at")?,
        last_full_sync_at: row.get("last_full_sync_at")?,
        strategy: row
            .get::<_, Option<String>>("strategy")?
            .and_then(|s| serde_json::from_value(Value::String(s)).ok()),
        changed: Some(row.get::<_, Option<i64>>("changed")?.unwrap_or(0) != 0),
        fetched: to_u64(row.get("fetched")?),
        total: to_u64(row.get("total")?),
        range_start_uid: None,
        range_end_uid: None,
        // NULL reads as "never set": planFolderSync tells that apart from a real floor or resume point.
        backfilled_to_uid: to_u32(row.get("backfilled_to_uid")?),
        folder_observed_empty: None,
        incremental_resume_uid: to_u32(row.get("incremental_resume_uid")?),
        reconcile_resume_uid: to_u32(row.get("reconcile_resume_uid")?),
        flag_sweep: None,
    })
}
