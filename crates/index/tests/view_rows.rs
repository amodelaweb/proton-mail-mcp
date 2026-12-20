//! The views Bridge builds over real folders (All Mail, Starred, Labels/*) are kept as which message each UID is, not
//! as rows of their own (ADR-038): a message is indexed once, from its real folder, its labels on that row; and an
//! index from before is moved over on open.
#![allow(clippy::unwrap_used)]

mod common;

use common::{raw, service, snapshot, temp_dir};
use pmb_core::types::SearchEmailsInput;
use pmb_index::{LocalIndexService, SearchResult};
use serde_json::{Value, json};

fn folder(path: &str, special_use: Option<&str>) -> Value {
    json!({
        "path": path, "name": path, "delimiter": "/", "specialUse": special_use,
        "listed": true, "subscribed": true, "flags": [],
    })
}

fn folders() -> Value {
    json!([
        folder("INBOX", Some("\\Inbox")),
        folder("All Mail", Some("\\All")),
        folder("Starred", Some("\\Flagged")),
        folder("Labels/Work", None),
    ])
}

fn mail(folder: &str, uid: u32, n: u32) -> Value {
    json!({
        "id": format!("{folder}::{uid}"), "folder": folder, "uid": uid, "seq": uid,
        "messageId": format!("<m{n}@example.com>"), "subject": format!("Quarterly report {n}"),
        "from": [{ "address": "ann@example.com" }], "to": [{ "address": "owner@example.com" }],
        "date": "2026-03-01T10:00:00.000Z", "internalDate": "2026-03-01T10:00:00.000Z",
        "preview": format!("Numbers for {n}"), "isStarred": n == 2,
    })
}

fn write(index: &LocalIndexService, emails: Vec<Value>, stats: Value) {
    index
        .record_snapshot(&snapshot(json!({
            "syncedAt": "2026-03-02T00:00:00.000Z", "folders": folders(), "folderListComplete": true,
            "emails": emails, "folderStats": stats,
        })))
        .unwrap();
}

fn search(index: &LocalIndexService, filters: Value) -> SearchResult {
    index
        .search(&serde_json::from_value::<SearchEmailsInput>(filters).unwrap())
        .unwrap()
}

fn ids(result: &SearchResult) -> Vec<String> {
    let mut ids: Vec<String> = result.emails.iter().map(|e| e.id.clone()).collect();
    ids.sort();
    ids
}

fn count(dir: &std::path::Path, sql: &str) -> i64 {
    raw(dir).query_row(sql, [], |row| row.get(0)).unwrap()
}

/// INBOX holds messages 1-3; All Mail all three, Starred message 2, Labels/Work messages 1 and 2.
fn mailbox(index: &LocalIndexService) {
    write(
        index,
        vec![
            mail("INBOX", 1, 1),
            mail("INBOX", 2, 2),
            mail("INBOX", 3, 3),
        ],
        json!([]),
    );
    write(
        index,
        vec![
            mail("All Mail", 11, 1),
            mail("All Mail", 12, 2),
            mail("All Mail", 13, 3),
            mail("Starred", 5, 2),
            mail("Labels/Work", 7, 1),
            mail("Labels/Work", 8, 2),
        ],
        json!([]),
    );
}

#[test]
fn a_message_is_indexed_once_and_its_views_are_where_it_is() {
    let dir = temp_dir();
    let index = service(dir.path());
    mailbox(&index);
    index.close();
    assert_eq!(count(dir.path(), "SELECT COUNT(*) FROM messages"), 3);
    assert_eq!(count(dir.path(), "SELECT COUNT(*) FROM view_rows"), 6);
    let index = service(dir.path());

    // A word search finds each message once, as its real row.
    let found = search(&index, json!({ "query": "quarterly", "limit": 50 }));
    assert_eq!(ids(&found), ["INBOX::1", "INBOX::2", "INBOX::3"]);
    // Its labels are on the real row: the label, and the Labels/ view taken as a folder, both find it.
    assert_eq!(
        ids(&search(&index, json!({ "label": "Work" }))),
        ["INBOX::1", "INBOX::2"]
    );
    assert_eq!(
        ids(&search(&index, json!({ "folder": "Labels/Work" }))),
        ["INBOX::1", "INBOX::2"]
    );
    assert_eq!(
        ids(&search(&index, json!({ "folder": "Starred" }))),
        ["INBOX::2"]
    );
    assert_eq!(
        ids(&search(&index, json!({ "folder": "All Mail" }))),
        ["INBOX::1", "INBOX::2", "INBOX::3"]
    );
    // A view id resolves to its real copy.
    assert_eq!(
        index
            .real_copy_of("All%20Mail::13", None)
            .unwrap()
            .as_deref(),
        Some("INBOX::3")
    );

    // Message 1 taken off Labels/Work (a sweep of the view without UID 7): the label goes from the real row.
    write(
        &index,
        Vec::new(),
        json!([{ "folder": "Labels/Work", "strategy": "recent",
                 "flagSweep": { "present": [8], "unseen": [], "flagged": [] } }]),
    );
    assert_eq!(
        ids(&search(&index, json!({ "label": "Work" }))),
        ["INBOX::2"]
    );
    // A sync of INBOX again keeps the labels the views give.
    write(&index, vec![mail("INBOX", 2, 2)], json!([]));
    assert_eq!(
        ids(&search(&index, json!({ "label": "Work" }))),
        ["INBOX::2"]
    );
    index.close();
}

#[test]
fn an_index_holding_views_as_rows_is_moved_over_on_open() {
    let dir = temp_dir();
    let index = service(dir.path());
    write(
        &index,
        vec![
            mail("INBOX", 1, 1),
            mail("INBOX", 2, 2),
            mail("INBOX", 3, 3),
        ],
        json!([]),
    );
    index.close();
    // The shape before: each view's messages as rows of their own, full-text rows and keys included.
    let db = raw(dir.path());
    for (folder, uid, from_uid) in [
        ("All Mail", 11, 1),
        ("All Mail", 12, 2),
        ("All Mail", 13, 3),
        ("Labels/Work", 7, 1),
    ] {
        let id = format!("{folder}::{uid}");
        db.execute(
            "INSERT INTO messages (email_id, folder, uid, seq, message_id, in_reply_to, references_json, thread_id,
               subject, from_json, to_json, cc_json, bcc_json, reply_to_json, date, internal_date, is_read, is_starred,
               flags_json, size, preview, has_attachments, attachments_json, attachment_text, labels_json)
             SELECT ?, ?, ?, seq, message_id, in_reply_to, references_json, thread_id, subject, from_json, to_json,
               cc_json, bcc_json, reply_to_json, date, internal_date, is_read, is_starred, flags_json, size, preview,
               has_attachments, attachments_json, attachment_text, labels_json
             FROM messages WHERE folder = 'INBOX' AND uid = ?",
            rusqlite::params![id, folder, uid, from_uid],
        )
        .unwrap();
    }
    drop(db);
    assert_eq!(count(dir.path(), "SELECT COUNT(*) FROM messages"), 7);

    let index = service(dir.path());
    assert_eq!(
        ids(&search(&index, json!({ "label": "Work" }))),
        ["INBOX::1"]
    );
    let found = search(&index, json!({ "query": "quarterly", "limit": 50 }));
    assert_eq!(ids(&found), ["INBOX::1", "INBOX::2", "INBOX::3"]);
    assert_eq!(
        index
            .real_copy_of("All%20Mail::12", None)
            .unwrap()
            .as_deref(),
        Some("INBOX::2")
    );
    index.close();
    assert_eq!(count(dir.path(), "SELECT COUNT(*) FROM messages"), 3);
    assert_eq!(count(dir.path(), "SELECT COUNT(*) FROM messages_fts"), 3);
    assert_eq!(count(dir.path(), "SELECT COUNT(*) FROM view_rows"), 4);
    assert_eq!(count(dir.path(), "SELECT COUNT(*) FROM thread_members"), 3);
}
