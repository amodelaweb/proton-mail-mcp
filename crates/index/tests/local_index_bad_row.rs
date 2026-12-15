//! Ported from test/local-index-bad-row.test.mjs: one bad row used to make the full-text rebuild throw, the version
//! marker was never written, and every later open failed again.
#![allow(clippy::unwrap_used)]

mod common;

use std::path::Path;

use common::{raw, service, snapshot, temp_dir};
use pmb_core::types::SearchEmailsInput;
use pmb_index::{LocalIndexService, SearchResult};
use serde_json::{Value, json};

fn mail(uid: u32) -> Value {
    json!({
        "id": format!("INBOX::{uid}"), "folder": "INBOX", "uid": uid, "seq": uid, "messageId": format!("<m{uid}@example.com>"),
        "subject": format!("Subject {uid}"), "from": [{ "address": "a@example.com" }], "to": [{ "address": "owner@example.com" }],
        "date": "2026-03-25T09:00:00.000Z", "internalDate": "2026-03-25T09:00:00.000Z", "preview": "hello",
    })
}

fn with_broken_index(break_rows: &str, f: impl FnOnce(&LocalIndexService, &Path)) {
    let dir = temp_dir();
    let first = service(dir.path());
    first
        .record_snapshot(&snapshot(json!({
            "syncedAt": "2026-03-25T10:00:00.000Z",
            "folders": [{ "path": "INBOX", "name": "INBOX", "delimiter": "/", "specialUse": "\\Inbox", "listed": true, "subscribed": true, "flags": [], "messages": 3, "unseen": 3 }],
            "folderStats": [{ "folder": "INBOX", "fetched": 3, "total": 3, "strategy": "recent" }],
            "emails": [mail(1), mail(2), mail(3)],
        })))
        .unwrap();
    first.close();
    let db = raw(dir.path());
    db.execute_batch("DELETE FROM metadata WHERE key = 'ftsKeyVersion'")
        .unwrap();
    db.execute_batch(break_rows).unwrap();
    drop(db);
    let reopened = service(dir.path());
    f(&reopened, dir.path());
    reopened.close();
}

fn search_subject(service: &LocalIndexService, subject: &str) -> SearchResult {
    let filters = SearchEmailsInput {
        subject: Some(subject.into()),
        limit: Some(10),
        ..SearchEmailsInput::default()
    };
    service.search(&filters).unwrap()
}

fn fts_state(dir: &Path) -> (String, i64) {
    let db = raw(dir);
    let version = db
        .query_row(
            "SELECT value FROM metadata WHERE key = 'ftsKeyVersion'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let count = db
        .query_row("SELECT COUNT(*) FROM messages_fts", [], |r| r.get(0))
        .unwrap();
    (version, count)
}

#[test]
fn json_columns_of_the_wrong_shape_do_not_stop_the_index_from_opening() {
    with_broken_index(
        "UPDATE messages SET from_json = 'null', labels_json = '{}', attachments_json = '7' WHERE uid = 3",
        |service, dir| {
            let result = search_subject(service, "Subject 1");
            assert_eq!(
                result
                    .emails
                    .iter()
                    .map(|e| e.id.as_str())
                    .collect::<Vec<_>>(),
                ["INBOX::1"]
            );
            let broken = search_subject(service, "Subject 3");
            assert_eq!(
                broken.emails.len(),
                1,
                "the damaged message is still listed"
            );
            assert!(broken.emails[0].from.is_empty());
            assert_eq!(fts_state(dir), ("2".to_owned(), 3));
        },
    );
}

// The reference swaps rowToEmailSummary for one that throws on uid 2; here the row itself cannot be converted: its
// subject is a BLOB, which row_to_email_summary cannot read as a String. The row stays in messages.
#[test]
fn one_row_that_cannot_be_converted_is_skipped_instead_of_aborting_the_whole_rebuild() {
    with_broken_index(
        "UPDATE messages SET subject = X'00ff' WHERE uid = 2",
        |service, dir| {
            let found = search_subject(service, "Subject 1");
            assert_eq!(
                found
                    .emails
                    .iter()
                    .map(|e| e.id.as_str())
                    .collect::<Vec<_>>(),
                ["INBOX::1"]
            );
            // The rows that could be converted are indexed; the skipped one just has no full-text entry.
            assert_eq!(fts_state(dir), ("2".to_owned(), 2));
            let kept: i64 = raw(dir)
                .query_row("SELECT COUNT(*) FROM messages WHERE uid = 2", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(kept, 1, "the unreadable row is still in messages");
        },
    );
}
