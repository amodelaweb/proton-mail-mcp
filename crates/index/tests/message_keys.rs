//! Ported from test/message-keys.test.mjs: filters read precomputed search keys from message_keys; the keys follow the
//! messages (written on insert and update, removed with the row, rebuilt for an index created before the table).
#![allow(clippy::unwrap_used)]

mod common;

use std::path::Path;

use common::{raw, service, snapshot, temp_dir};
use pmb_core::types::SearchEmailsInput;
use pmb_index::{LocalIndexService, SnapshotInput};
use serde_json::{Value, json};

fn mail(uid: u32, subject: &str, name: &str) -> Value {
    let date = format!("2026-03-{:02}T09:00:00.000Z", 10 + uid);
    json!({
        "id": format!("INBOX::{uid}"), "folder": "INBOX", "uid": uid, "seq": uid, "messageId": format!("<m{uid}@example.com>"),
        "subject": subject, "from": [{ "name": name, "address": format!("a{uid}@example.com") }], "to": [{ "address": "owner@example.com" }],
        "date": date, "internalDate": date, "preview": "",
    })
}

fn snap(emails: Vec<Value>) -> SnapshotInput {
    let count = emails.len();
    snapshot(json!({
        "syncedAt": "2026-03-25T10:00:00.000Z",
        "folders": [{ "path": "INBOX", "name": "INBOX", "delimiter": "/", "specialUse": "\\Inbox", "listed": true, "subscribed": true, "flags": [], "messages": 2, "unseen": 2 }],
        "folderStats": [{ "folder": "INBOX", "fetched": count, "total": count, "strategy": "recent" }],
        "emails": emails,
    }))
}

fn search(service: &LocalIndexService, filters: SearchEmailsInput) -> Vec<String> {
    service
        .search(&filters)
        .unwrap()
        .emails
        .into_iter()
        .map(|e| e.id)
        .collect()
}

fn subject(s: &str) -> SearchEmailsInput {
    SearchEmailsInput {
        subject: Some(s.into()),
        ..SearchEmailsInput::default()
    }
}

fn key_count(dir: &Path) -> i64 {
    raw(dir)
        .query_row("SELECT COUNT(*) FROM message_keys", [], |r| r.get(0))
        .unwrap()
}

#[test]
fn a_changed_subject_is_searchable_under_its_new_text_only() {
    let dir = temp_dir();
    let service = service(dir.path());
    service
        .record_snapshot(&snap(vec![mail(1, "Faktura Łódź", "Ann")]))
        .unwrap();
    assert_eq!(search(&service, subject("lodz")).len(), 1);
    service
        .record_snapshot(&snap(vec![mail(1, "Umowa", "Ann")]))
        .unwrap();
    assert_eq!(search(&service, subject("lodz")).len(), 0);
    assert_eq!(search(&service, subject("umowa")).len(), 1);
    service.close();
}

#[test]
fn an_index_created_before_message_keys_existed_is_rebuilt_on_open_and_searches_the_same() {
    let dir = temp_dir();
    let first = service(dir.path());
    first
        .record_snapshot(&snap(vec![
            mail(1, "Grüße", "Herr Müller"),
            mail(2, "Hello", "Ann"),
        ]))
        .unwrap();
    first.close();
    raw(dir.path())
        .execute_batch(
            "DROP TABLE message_keys; DELETE FROM metadata WHERE key = 'messageKeyVersion'",
        )
        .unwrap();
    let reopened = service(dir.path());
    let from = SearchEmailsInput {
        from: Some("mueller".into()),
        ..SearchEmailsInput::default()
    };
    assert_eq!(search(&reopened, from), ["INBOX::1"]);
    assert_eq!(search(&reopened, subject("grusse")).len(), 1);
    reopened.close();
    assert_eq!(key_count(dir.path()), 2);
}

#[test]
fn a_message_removed_from_the_index_loses_its_key() {
    let dir = temp_dir();
    let service = service(dir.path());
    service
        .record_snapshot(&snap(vec![mail(1, "one", "Ann"), mail(2, "two", "Ann")]))
        .unwrap();
    service.close();
    assert_eq!(key_count(dir.path()), 2);
    let db = raw(dir.path());
    db.execute_batch("PRAGMA foreign_keys = ON; DELETE FROM messages WHERE uid = 1")
        .unwrap();
    drop(db);
    assert_eq!(key_count(dir.path()), 1);
}
