//! Schema 4 (ADR-008): an index of schema 3 (the TypeScript app's, fixtures/reference-index.sqlite) migrates in place
//! on open: no row lost, full-text rows re-keyed by the messages rowid, the thread graph built. Afterwards a message's
//! full-text row is replaced or deleted by key.
#![allow(clippy::unwrap_used)]

mod common;

use std::path::Path;

use common::{raw, service, snapshot, temp_dir};
use pmb_core::types::SearchEmailsInput;
use serde_json::json;

const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/reference-index.sqlite"
);

fn scalar<T: rusqlite::types::FromSql>(dir: &Path, sql: &str) -> T {
    raw(dir).query_row(sql, [], |r| r.get(0)).unwrap()
}

fn search(index: &pmb_index::LocalIndexService, query: &str) -> Vec<String> {
    index
        .search(&SearchEmailsInput {
            query: Some(query.into()),
            ..SearchEmailsInput::default()
        })
        .unwrap()
        .emails
        .into_iter()
        .map(|e| e.id)
        .collect()
}

// Every full-text row sits at its message's rowid, once.
fn fts_keyed_by_rowid(dir: &Path) -> bool {
    let joined: i64 = scalar(
        dir,
        "SELECT COUNT(*) FROM messages m JOIN messages_fts f ON f.rowid = m.rowid AND f.email_id = m.email_id",
    );
    let messages: i64 = scalar(dir, "SELECT COUNT(*) FROM messages");
    let fts: i64 = scalar(dir, "SELECT COUNT(*) FROM messages_fts");
    joined == messages && fts == messages
}

#[test]
fn a_schema_3_index_migrates_in_place_without_losing_a_row() {
    let dir = temp_dir();
    std::fs::copy(FIXTURE, common::db_path(dir.path())).unwrap();
    let before: Vec<Vec<String>> = {
        let db = raw(dir.path());
        assert_eq!(
            db.query_row(
                "SELECT value FROM metadata WHERE key = 'schemaVersion'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "3"
        );
        db.prepare("SELECT email_id, subject, preview, labels_json FROM messages ORDER BY email_id")
            .unwrap()
            .query_map([], |r| Ok(vec![r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?]))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };

    let index = service(dir.path());
    assert_eq!(
        search(&index, "mueller invoice"),
        ["INBOX::7::1::abcd", "Sent::7::1::abcd"]
    );
    index.close();

    assert_eq!(
        scalar::<String>(
            dir.path(),
            "SELECT value FROM metadata WHERE key = 'schemaVersion'"
        ),
        "4"
    );
    let after: Vec<Vec<String>> = raw(dir.path())
        .prepare("SELECT email_id, subject, preview, labels_json FROM messages ORDER BY email_id")
        .unwrap()
        .query_map([], |r| Ok(vec![r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?]))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(before, after);
    assert!(fts_keyed_by_rowid(dir.path()));
    assert_eq!(
        scalar::<i64>(dir.path(), "SELECT COUNT(*) FROM thread_members"),
        3
    );
    // Two threads, as the reference counted them: the invoice question and its answer, and the lunch thread.
    assert_eq!(
        scalar::<i64>(
            dir.path(),
            "SELECT COUNT(DISTINCT thread_key) FROM thread_nodes"
        ),
        2
    );

    // A second open migrates nothing: a row removed behind the app's back stays removed.
    raw(dir.path())
        .execute(
            "DELETE FROM messages_fts WHERE email_id = 'INBOX::7::2::abcd'",
            [],
        )
        .unwrap();
    let reopened = service(dir.path());
    assert!(search(&reopened, "pizza").is_empty());
    reopened.close();
}

#[test]
fn a_rewritten_or_expunged_message_replaces_or_drops_its_full_text_row() {
    let dir = temp_dir();
    let index = service(dir.path());
    let mail = |uid: u32, subject: &str| {
        json!({ "id": format!("INBOX::{uid}"), "folder": "INBOX", "uid": uid, "seq": uid, "subject": subject,
            "messageId": format!("<m{uid}@example.com>"), "from": [{ "address": "a@example.com" }],
            "date": "2026-03-10T09:00:00.000Z", "internalDate": "2026-03-10T09:00:00.000Z", "preview": subject })
    };
    let folders = json!([{ "path": "INBOX", "specialUse": "\\Inbox" }]);
    index
        .record_snapshot(&snapshot(json!({
            "syncedAt": "2026-03-25T10:00:00.000Z", "folders": folders,
            "folderStats": [{ "folder": "INBOX", "strategy": "recent" }],
            "emails": [mail(1, "Alpha"), mail(2, "Beta"), mail(3, "Gamma")],
        })))
        .unwrap();
    // The same messages again (a re-sync), one renamed.
    index
        .record_snapshot(&snapshot(json!({
            "syncedAt": "2026-03-25T11:00:00.000Z", "folders": folders,
            "folderStats": [{ "folder": "INBOX", "strategy": "recent" }],
            "emails": [mail(1, "Alpha"), mail(2, "Delta")],
        })))
        .unwrap();
    assert!(search(&index, "beta").is_empty());
    assert_eq!(search(&index, "delta"), ["INBOX::2"]);
    // A full sync of the range 1..3 without uid 3: it was expunged.
    index
        .record_snapshot(&snapshot(json!({
            "syncedAt": "2026-03-25T12:00:00.000Z", "folders": folders,
            "folderStats": [{ "folder": "INBOX", "strategy": "full", "rangeStartUid": 1, "rangeEndUid": 3 }],
            "emails": [mail(1, "Alpha"), mail(2, "Delta")],
        })))
        .unwrap();
    assert!(search(&index, "gamma").is_empty());
    index.close();
    assert!(fts_keyed_by_rowid(dir.path()));
    assert_eq!(
        scalar::<i64>(dir.path(), "SELECT COUNT(*) FROM messages_fts"),
        2
    );
}

#[test]
fn the_full_text_delete_is_a_key_lookup_not_a_scan() {
    let dir = temp_dir();
    service(dir.path()).get_status().unwrap();
    let db = raw(dir.path());
    let plan: Vec<String> = db
        .prepare("EXPLAIN QUERY PLAN DELETE FROM messages_fts WHERE rowid = ?")
        .unwrap()
        .query_map([1], |r| r.get::<_, String>(3))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    // FTS5 reports a rowid lookup as an "INDEX 0:=" plan; a scan has no constraint.
    assert!(
        plan.iter().any(|p| p.contains("VIRTUAL TABLE INDEX 0:=")),
        "{plan:?}"
    );
}
