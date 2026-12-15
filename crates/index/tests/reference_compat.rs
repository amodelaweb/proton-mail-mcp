//! A mail-index.sqlite written by the TypeScript app (fixtures/reference-index.sqlite, seeded through the
//! reference's LocalIndexService.recordSnapshot) opens, searches and accepts writes in Rust. Opening it migrates it to
//! schema 4 once (tests/schema_v4.rs); the reference's own answers stay the same.
#![allow(clippy::unwrap_used)]

mod common;

use common::{raw, service, snapshot, temp_dir};
use pmb_core::types::SearchEmailsInput;
use pmb_index::ThreadsQuery;
use serde_json::json;

const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/reference-index.sqlite"
);

fn ids(result: &pmb_index::SearchResult) -> Vec<&str> {
    result.emails.iter().map(|e| e.id.as_str()).collect()
}

fn search(query: &str) -> SearchEmailsInput {
    SearchEmailsInput {
        query: Some(query.into()),
        ..SearchEmailsInput::default()
    }
}

#[test]
fn an_index_written_by_the_reference_opens_and_searches_in_rust() {
    let dir = temp_dir();
    std::fs::copy(FIXTURE, common::db_path(dir.path())).unwrap();
    let index = service(dir.path());

    // The reference's own answer for this query, recorded when the fixture was made.
    assert_eq!(
        ids(&index.search(&search("mueller invoice")).unwrap()),
        ["INBOX::7::1::abcd", "Sent::7::1::abcd"]
    );
    assert_eq!(
        ids(&index.search(&search("lodz")).unwrap()),
        ["INBOX::7::1::abcd"]
    );
    assert_eq!(
        ids(&index.search(&search("pizza")).unwrap()),
        ["INBOX::7::2::abcd"]
    );
    let by_label = SearchEmailsInput {
        label: Some("Friends".into()),
        ..SearchEmailsInput::default()
    };
    assert_eq!(
        ids(&index.search(&by_label).unwrap()),
        ["INBOX::7::2::abcd"]
    );

    let status = index.get_status().unwrap();
    assert_eq!(status.stored_message_count, 3);
    assert_eq!(status.thread_count, 2);
    assert_eq!(status.owner_email.as_deref(), Some("owner@example.com"));
    assert_eq!(
        status.updated_at.as_deref(),
        Some("2026-03-12T13:00:00.000Z")
    );
    let checkpoints = index.get_sync_checkpoint_map().unwrap();
    assert_eq!(checkpoints["INBOX"].uid_validity.as_deref(), Some("7"));
    assert_eq!(checkpoints["INBOX"].highest_uid, Some(2));

    let invoice = index
        .get_threads(&ThreadsQuery {
            query: Some("invoice".into()),
            ..ThreadsQuery::default()
        })
        .unwrap();
    assert_eq!(invoice.total, 1);
    assert_eq!(invoice.threads[0]["messageCount"], json!(2));
    let lunch = index.get_thread_by_id("imap:T-42").unwrap();
    assert_eq!(lunch.messages[0].summary.is_automated, Some(false));
    assert_eq!(
        lunch.messages[0].summary.delivered_to.as_deref(),
        Some("owner@example.com")
    );
    assert_eq!(lunch.messages[0].summary.attachments.len(), 0);

    let integrity = index.run_integrity_check().unwrap();
    assert!(integrity.ok);
    assert_eq!(integrity.fts_row_count, 3);

    // A Rust write lands beside the reference's rows.
    index
        .record_snapshot(&snapshot(json!({
            "syncedAt": "2026-03-13T08:00:00.000Z",
            "folders": [{ "path": "INBOX", "specialUse": "\\Inbox" }],
            "folderStats": [{ "folder": "INBOX", "uidValidity": "7", "fetched": 1, "total": 3, "strategy": "recent" }],
            "emails": [{ "id": "INBOX::7::3::abcd", "folder": "INBOX", "uid": 3, "seq": 3, "messageId": "<new@example.com>",
                "subject": "Kraków trip", "from": [{ "address": "bob@example.com" }], "date": "2026-03-13T07:00:00.000Z",
                "internalDate": "2026-03-13T07:00:00.000Z", "preview": "Tickets booked" }],
        })))
        .unwrap();
    assert_eq!(
        ids(&index.search(&search("krakow")).unwrap()),
        ["INBOX::7::3::abcd"]
    );
    assert_eq!(ids(&index.search(&search("mueller")).unwrap()).len(), 2);
    index.close();

    let db = raw(dir.path());
    let version: String = db
        .query_row(
            "SELECT value FROM metadata WHERE key = 'ftsKeyVersion'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(version, "2");
    let mode: String = db
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
}
