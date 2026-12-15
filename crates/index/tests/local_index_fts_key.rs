//! Ported from test/local-index-fts-key.test.mjs: the full-text index stores each column's search key and the query is
//! expanded into the same forms, so ł, ß, ø and the Müller/Mueller pair are found; older indexes are rebuilt once.
#![allow(clippy::unwrap_used)]

mod common;

use std::path::Path;

use common::{raw, service, snapshot, temp_dir};
use pmb_core::types::SearchEmailsInput;
use pmb_index::{LocalIndexService, SnapshotInput};
use serde_json::{Value, json};

fn mail(uid: u32, subject: &str, preview: &str) -> Value {
    let date = format!("2026-03-{:02}T09:00:00.000Z", 10 + uid);
    json!({
        "id": format!("INBOX::{uid}"), "folder": "INBOX", "uid": uid, "seq": uid, "messageId": format!("<m{uid}@example.com>"),
        "subject": subject, "from": [{ "name": "Sender", "address": "s@example.com" }], "to": [{ "address": "owner@example.com" }],
        "date": date, "internalDate": date, "preview": preview,
    })
}

const EMAILS: [(u32, &str, &str); 5] = [
    (1, "Wycieczka", "Jedziemy do Łodzi w piątek"),
    (2, "Rechnung", "Die Straße ist gesperrt, Größe 42"),
    (3, "Angebot", "Herr Müller schickt die Rücksendung"),
    (4, "Offer", "Mr Mueller will call, regards Dueck"),
    (5, "Hej", "Søren och Åsa kommer imorgon"),
];

fn inbox(emails: Vec<Value>) -> SnapshotInput {
    let count = emails.len();
    snapshot(json!({
        "syncedAt": "2026-03-25T10:00:00.000Z",
        "folders": [{ "path": "INBOX", "name": "INBOX", "delimiter": "/", "specialUse": "\\Inbox", "listed": true, "subscribed": true, "flags": [], "messages": count, "unseen": count }],
        "folderStats": [{ "folder": "INBOX", "fetched": count, "total": count, "strategy": "recent" }],
        "emails": emails,
    }))
}

fn base() -> SnapshotInput {
    inbox(
        EMAILS
            .iter()
            .map(|(uid, subject, preview)| mail(*uid, subject, preview))
            .collect(),
    )
}

fn found(service: &LocalIndexService, query: &str) -> Vec<String> {
    let filters = SearchEmailsInput {
        query: Some(query.into()),
        limit: Some(10),
        ..SearchEmailsInput::default()
    };
    let mut ids: Vec<String> = service
        .search(&filters)
        .unwrap()
        .emails
        .into_iter()
        .map(|e| e.id)
        .collect();
    ids.sort();
    ids
}

fn indexed(f: impl FnOnce(&LocalIndexService)) {
    let dir = temp_dir();
    let service = service(dir.path());
    service.record_snapshot(&base()).unwrap();
    f(&service);
    service.close();
}

fn scalar<T: rusqlite::types::FromSql>(dir: &Path, sql: &str) -> T {
    raw(dir).query_row(sql, [], |r| r.get(0)).unwrap()
}

const NONE: [&str; 0] = [];

#[test]
fn free_text_finds_l_stroke_sharp_s_and_the_spelling_pair_with_or_without_the_special_letters() {
    indexed(|s| {
        assert_eq!(found(s, "lodzi"), ["INBOX::1"]);
        assert_eq!(found(s, "Łodzi"), ["INBOX::1"]);
        assert_eq!(found(s, "strasse"), ["INBOX::2"]);
        assert_eq!(found(s, "Straße"), ["INBOX::2"]);
        assert_eq!(found(s, "grosse"), ["INBOX::2"]);
        assert_eq!(found(s, "rucksendung"), ["INBOX::3"]);
        assert_eq!(found(s, "ruecksendung"), ["INBOX::3"]);
        assert_eq!(found(s, "soeren"), ["INBOX::5"]);
        assert_eq!(found(s, "aasa"), ["INBOX::5"]);
    });
}

#[test]
fn muller_and_mueller_find_each_other_in_either_direction_plain_spelling_is_not_widened() {
    indexed(|s| {
        assert_eq!(found(s, "mueller"), ["INBOX::3", "INBOX::4"]);
        assert_eq!(found(s, "Müller"), ["INBOX::3", "INBOX::4"]);
        assert_eq!(found(s, "muller"), ["INBOX::3"]);
        assert_eq!(found(s, "dueck"), ["INBOX::4"]);
        assert_eq!(found(s, "duck"), NONE);
    });
}

#[test]
fn a_multi_word_query_still_needs_every_word() {
    indexed(|s| {
        assert_eq!(found(s, "herr mueller"), ["INBOX::3"]);
        assert_eq!(found(s, "herr dueck"), NONE);
    });
}

// A database written by an older version: the full-text rows hold the text as-is and the version marker is missing.
fn downgrade_to_legacy_fts(dir: &Path) {
    let db = raw(dir);
    db.execute_batch("DELETE FROM metadata WHERE key = 'ftsKeyVersion'; DELETE FROM messages_fts;")
        .unwrap();
    for (uid, subject, preview) in EMAILS {
        db.execute(
            "INSERT INTO messages_fts (email_id, subject, preview, folder, labels, participants, attachment_names) VALUES (?, ?, ?, ?, '', '', '')",
            rusqlite::params![format!("INBOX::{uid}"), subject, preview, "INBOX"],
        )
        .unwrap();
    }
}

#[test]
fn an_index_written_by_an_older_version_is_rebuilt_once_on_open() {
    let dir = temp_dir();
    let first = service(dir.path());
    first.record_snapshot(&base()).unwrap();
    first.close();
    downgrade_to_legacy_fts(dir.path());

    let reopened = service(dir.path());
    assert_eq!(found(&reopened, "lodzi"), ["INBOX::1"]);
    assert_eq!(found(&reopened, "mueller"), ["INBOX::3", "INBOX::4"]);
    assert_eq!(reopened.get_status().unwrap().stored_message_count, 5);
    reopened.close();

    assert_eq!(
        scalar::<String>(
            dir.path(),
            "SELECT value FROM metadata WHERE key = 'ftsKeyVersion'"
        ),
        "2"
    );
    assert_eq!(
        scalar::<i64>(dir.path(), "SELECT COUNT(*) FROM messages_fts"),
        5
    );
}

#[test]
fn an_up_to_date_index_is_not_rebuilt_again_on_the_next_open() {
    let dir = temp_dir();
    let first = service(dir.path());
    first.record_snapshot(&base()).unwrap();
    first.close();

    // Remove one row behind the service's back: a rebuild would bring it back.
    raw(dir.path())
        .execute("DELETE FROM messages_fts WHERE email_id = 'INBOX::1'", [])
        .unwrap();

    let reopened = service(dir.path());
    assert_eq!(found(&reopened, "lodzi"), NONE);
    assert_eq!(found(&reopened, "mueller"), ["INBOX::3", "INBOX::4"]);
    reopened.close();
}

#[test]
fn an_empty_new_index_just_records_the_version() {
    let dir = temp_dir();
    let service = service(dir.path());
    service.get_status().unwrap();
    service.close();
    assert_eq!(
        scalar::<String>(
            dir.path(),
            "SELECT value FROM metadata WHERE key = 'ftsKeyVersion'"
        ),
        "2"
    );
}

#[test]
fn a_rebuild_of_more_than_one_batch_500_rows_with_gaps_in_the_row_ids_converts_every_message() {
    let dir = temp_dir();
    let first = service(dir.path());
    let many = (1..=1230u32)
        .map(|uid| {
            mail(
                uid,
                &format!("Bulk {uid}"),
                if (uid - 1) % 2 == 1 {
                    "Łódź"
                } else {
                    "plain"
                },
            )
        })
        .collect();
    first.record_snapshot(&inbox(many)).unwrap();
    first.close();

    let db = raw(dir.path());
    db.execute_batch("DELETE FROM messages WHERE uid % 7 = 0")
        .unwrap(); // leaves gaps in the row ids
    let remaining: i64 = db
        .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))
        .unwrap();
    db.execute_batch("DELETE FROM metadata WHERE key = 'ftsKeyVersion'; DELETE FROM messages_fts;")
        .unwrap();
    drop(db);

    let reopened = service(dir.path());
    reopened.get_status().unwrap();
    reopened.close();
    assert!(remaining > 1000 && remaining < 1230);
    assert_eq!(
        scalar::<i64>(dir.path(), "SELECT COUNT(*) FROM messages_fts"),
        remaining
    );
    assert_eq!(
        scalar::<i64>(
            dir.path(),
            "SELECT COUNT(DISTINCT email_id) FROM messages_fts"
        ),
        remaining,
        "no message indexed twice"
    );
}
