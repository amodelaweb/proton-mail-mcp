//! Ported from test/index-freshness-sync-shaping.test.mjs (the LocalIndexService parts): freshness on search results,
//! never-synced folders in the status, bounded thread-list rows, offset paging, and folder-list-only commits.
#![allow(clippy::unwrap_used)]

mod common;

use common::{service, snapshot, temp_dir};
use pmb_core::js::{iso_from_millis, now_iso, now_millis};
use pmb_core::types::SearchEmailsInput;
use pmb_index::{
    ActionableQuery, DigestQuery, FollowUpQuery, LocalIndexService, PendingFilter,
    THREAD_MAX_MESSAGE_IDS, THREAD_MAX_PARTICIPANTS, THREAD_PREVIEW_MAX_CHARS, ThreadsQuery,
    shape_thread_for_list,
};
use serde_json::{Value, json};

fn folder_json(path: &str, extra: Value) -> Value {
    let mut value = json!({ "path": path, "name": path, "delimiter": "/", "listed": true, "subscribed": true, "flags": [] });
    for (k, v) in extra.as_object().unwrap() {
        value[k] = v.clone();
    }
    value
}

fn make_email(i: u32) -> Value {
    let when = iso_from_millis(now_millis() - i64::from(i) * 3_600_000).unwrap();
    let mut value = json!({
        "id": format!("INBOX::{i}"), "folder": "INBOX", "uid": i, "seq": i, "messageId": format!("<m{i}@x>"),
        "subject": format!("Thread {}", i / 8),
        "from": [{ "name": format!("Sender {}", i % 40), "address": format!("s{}@example.com", i % 40) }],
        "to": [{ "address": "owner@example.com" }],
        "cc": (0..6).map(|k| json!({ "address": format!("cc{k}-{}@example.com", i % 9) })).collect::<Vec<_>>(),
        "date": when, "internalDate": when, "isRead": false, "preview": "Lorem ipsum ".repeat(60),
        "hasAttachments": true, "attachments": [{ "id": "a", "filename": "f.pdf", "contentType": "application/pdf", "size": 10 }],
        "labels": ["Foo"],
    });
    if !i.is_multiple_of(8) {
        value["inReplyTo"] = json!(format!("<m{}@x>", i - 1));
    }
    value
}

fn with_index(f: impl FnOnce(&LocalIndexService)) {
    let dir = temp_dir();
    let service = service(dir.path());
    f(&service);
    service.close();
}

fn search(query: &str) -> SearchEmailsInput {
    SearchEmailsInput {
        query: Some(query.into()),
        ..SearchEmailsInput::default()
    }
}

// ---------- Defect A: freshness ----------

#[test]
fn search_reports_stale_and_warning_when_the_index_has_not_synced_recently_and_not_when_fresh() {
    with_index(|service| {
        let old = iso_from_millis(now_millis() - 3 * 3_600_000).unwrap();
        let commit = |synced_at: &str| {
            service
                .record_snapshot(&snapshot(json!({
                    "syncedAt": synced_at, "folders": [folder_json("INBOX", json!({}))],
                    "folderStats": [{ "folder": "INBOX", "fetched": 1, "total": 1 }], "emails": [make_email(1)],
                })))
                .unwrap();
        };
        commit(&old);
        let stale = service.search(&search("Thread")).unwrap();
        assert_eq!(stale.freshness.stale, Some(true));
        assert!(stale.freshness.index_freshness_minutes.unwrap() >= 179);
        let warning = stale.stale_warning.unwrap();
        assert!(
            regex::Regex::new(r"last synced \d+ minutes ago")
                .unwrap()
                .is_match(&warning),
            "{warning}"
        );

        commit(&now_iso());
        let fresh = service.search(&search("Thread")).unwrap();
        assert_eq!(fresh.freshness.stale, None);
        assert_eq!(fresh.stale_warning, None);
    });
}

#[test]
fn get_index_status_data_lists_selectable_folders_that_were_never_synced() {
    with_index(|service| {
        service
            .record_snapshot(&snapshot(json!({
                "syncedAt": now_iso(),
                "folders": [folder_json("INBOX", json!({})), folder_json("Archive", json!({})),
                    folder_json("Labels/x", json!({ "flags": ["\\Noselect"], "noselect": true }))],
                "folderStats": [{ "folder": "INBOX", "fetched": 1, "total": 1 }],
                "emails": [make_email(1)],
            })))
            .unwrap();
        let status = service.get_status().unwrap();
        assert_eq!(status.unsynced_folders, ["Archive"]);
        assert_eq!(status.last_sync_at, status.updated_at);
    });
}

// ---------- Defect C: response size ----------

fn seed_large_index(service: &LocalIndexService, count: u32) {
    let emails: Vec<Value> = (1..=count).map(make_email).collect();
    service
        .record_snapshot(&snapshot(json!({
            "syncedAt": now_iso(),
            "folders": [folder_json("INBOX", json!({ "specialUse": "\\Inbox", "messages": count, "unseen": count }))],
            "folderStats": [{ "folder": "INBOX", "fetched": count, "total": count }],
            "emails": emails,
        })))
        .unwrap();
}

fn len(value: &impl serde::Serialize) -> usize {
    serde_json::to_string(value).unwrap().len()
}

#[test]
fn thread_list_tools_bound_per_thread_payload_on_a_2000_message_index() {
    with_index(|service| {
        seed_large_index(service, 2000);
        let actionable = service
            .get_actionable_threads(&ActionableQuery {
                limit: Some(50),
                ..ActionableQuery::default()
            })
            .unwrap();
        let digest = service.get_inbox_digest(&DigestQuery::default()).unwrap();
        let follow_ups = service
            .get_follow_up_candidates(&FollowUpQuery {
                limit: Some(25),
                pending_on: Some(PendingFilter::Any),
                ..FollowUpQuery::default()
            })
            .unwrap();
        let threads = service
            .get_threads(&ThreadsQuery {
                limit: Some(100),
                ..ThreadsQuery::default()
            })
            .unwrap();

        // Before shaping these were 879K / 350K / 429K / 232K characters for this index.
        assert!(len(&actionable) < 75_000, "actionable {}", len(&actionable));
        assert!(len(&digest) < 40_000, "digest {}", len(&digest));
        assert!(len(&follow_ups) < 50_000, "followUps {}", len(&follow_ups));
        assert!(len(&threads) < 90_000, "threads {}", len(&threads));

        let rows = actionable
            .threads
            .iter()
            .chain(digest["topThreads"].as_array().unwrap())
            .chain(follow_ups["threads"].as_array().unwrap())
            .chain(&threads.threads);
        for thread in rows {
            assert!(
                thread.get("messages").is_none(),
                "full per-message payload must not be embedded in list rows"
            );
            assert!(thread["participants"].as_array().unwrap().len() <= THREAD_MAX_PARTICIPANTS);
            assert!(thread["messageIds"].as_array().unwrap().len() <= THREAD_MAX_MESSAGE_IDS);
            if let Some(preview) = thread
                .get("latestPreview")
                .and_then(Value::as_str)
                .filter(|p| !p.is_empty())
            {
                assert!(preview.encode_utf16().count() <= THREAD_PREVIEW_MAX_CHARS + 1);
            }
            assert!(thread["messageCount"].is_number());
            assert!(len(thread) < 2500, "a single thread row stays small");
        }
        assert!(!actionable.threads.is_empty());
        assert!(
            actionable.threads[0].get("id").is_some()
                && actionable.threads[0].get("latestEmailId").is_some(),
            "field names stay stable"
        );
    });
}

fn ids(threads: &[Value]) -> Vec<&Value> {
    threads.iter().map(|t| &t["id"]).collect()
}

#[test]
fn get_actionable_threads_get_threads_get_follow_up_candidates_paginate_with_offset_next_offset_without_overlap()
 {
    with_index(|service| {
        seed_large_index(service, 400);
        let first = service
            .get_actionable_threads(&ActionableQuery {
                limit: Some(10),
                ..ActionableQuery::default()
            })
            .unwrap();
        assert!(first.has_more);
        assert_eq!(first.offset, 0);
        assert_eq!(first.next_offset, Some(10));
        let second = service
            .get_actionable_threads(&ActionableQuery {
                limit: Some(10),
                offset: first.next_offset.map(|o| i64::try_from(o).unwrap()),
                ..ActionableQuery::default()
            })
            .unwrap();
        assert_eq!(second.offset, 10);
        let first_ids = ids(&first.threads);
        assert!(
            !second.threads.is_empty()
                && second
                    .threads
                    .iter()
                    .all(|t| !first_ids.contains(&&t["id"]))
        );

        let tp = service
            .get_threads(&ThreadsQuery {
                limit: Some(5),
                ..ThreadsQuery::default()
            })
            .unwrap();
        let tp2 = service
            .get_threads(&ThreadsQuery {
                limit: Some(5),
                offset: tp.next_offset.map(|o| i64::try_from(o).unwrap()),
                ..ThreadsQuery::default()
            })
            .unwrap();
        let tp_ids = ids(&tp.threads);
        assert!(tp2.threads.iter().all(|t| !tp_ids.contains(&&t["id"])));

        let follow = |offset: Option<i64>| {
            service
                .get_follow_up_candidates(&FollowUpQuery {
                    limit: Some(5),
                    pending_on: Some(PendingFilter::Any),
                    offset,
                    ..FollowUpQuery::default()
                })
                .unwrap()
        };
        let f1 = follow(None);
        let f2 = follow(f1["nextOffset"].as_i64());
        let f1_ids = ids(f1["threads"].as_array().unwrap());
        assert!(
            f2["threads"]
                .as_array()
                .unwrap()
                .iter()
                .all(|t| !f1_ids.contains(&&t["id"]))
        );
    });
}

#[test]
fn shape_thread_for_list_truncates_oversize_fields_and_flags_them() {
    let shaped = shape_thread_for_list(json!({
        "id": "t",
        "messages": [{}],
        "participants": (0..50).map(|i| json!({ "address": format!("p{i}@x") })).collect::<Vec<_>>(),
        "messageIds": (0..50).map(|i| format!("m{i}")).collect::<Vec<_>>(),
        "normalizedLabels": [],
        "latestPreview": "y".repeat(1000),
    }));
    assert!(shaped.get("messages").is_none());
    assert_eq!(
        shaped["participants"].as_array().unwrap().len(),
        THREAD_MAX_PARTICIPANTS
    );
    assert_eq!(shaped["participantsTruncated"], true);
    assert_eq!(
        shaped["messageIds"].as_array().unwrap().len(),
        THREAD_MAX_MESSAGE_IDS
    );
    assert_eq!(
        shaped["messageIds"].as_array().unwrap().last().unwrap(),
        "m49",
        "newest ids are kept"
    );
    assert_eq!(shaped["messageIdsTruncated"], true);
}

#[test]
fn a_folder_list_only_commit_keeps_each_folders_last_indexed_values() {
    with_index(|service| {
        let f = json!({ "path": "INBOX", "name": "INBOX", "delimiter": "/", "listed": true, "subscribed": true, "flags": [],
            "messages": 1, "unseen": 0 });
        service
            .record_snapshot(&snapshot(json!({
                "syncedAt": "2026-01-01T00:00:00.000Z", "folders": [f],
                "folderStats": [{ "folder": "INBOX", "fetched": 7, "total": 9 }], "emails": [make_email(1)],
            })))
            .unwrap();
        service
            .record_snapshot(&snapshot(json!({
                "syncedAt": "2026-01-02T00:00:00.000Z", "folders": [f], "folderListComplete": true,
                "folderStats": [], "emails": [],
            })))
            .unwrap();
        let status = service.get_status().unwrap();
        let inbox = status.folders.iter().find(|x| x.path == "INBOX").unwrap();
        assert_eq!(
            inbox.last_indexed_at.as_deref(),
            Some("2026-01-01T00:00:00.000Z")
        );
        assert_eq!(inbox.last_indexed_count, Some(7));
    });
}
