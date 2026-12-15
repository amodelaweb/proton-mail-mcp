//! Ported from test/thread-map.test.mjs: get_threads takes each message's thread from a map kept until the index
//! changes; the threads it returns must be the ones a full read gives, and the map must follow every write.
#![allow(clippy::unwrap_used)]

mod common;

use std::sync::atomic::{AtomicU32, Ordering};

use common::{service, snapshot, temp_dir};
use pmb_index::{LocalIndexService, SnapshotInput, ThreadsQuery};
use serde_json::{Value, json};

static SEQ: AtomicU32 = AtomicU32::new(0);

fn folders() -> Value {
    json!(
        ["INBOX", "Archive"]
            .iter()
            .map(|path| json!({
                "path": path, "name": path, "delimiter": "/",
                "specialUse": if *path == "INBOX" { "\\Inbox" } else { "\\Archive" },
                "listed": true, "subscribed": true, "flags": [], "messages": 9, "unseen": 0,
            }))
            .collect::<Vec<_>>()
    )
}

fn mail(
    folder: &str,
    uid: u32,
    subject: &str,
    message_id: &str,
    in_reply_to: Option<&str>,
    from: &str,
) -> Value {
    let seq = SEQ.fetch_add(1, Ordering::SeqCst) % 18 + 1;
    let date = format!("2026-03-{:02}T09:00:00.000Z", 10 + seq);
    let mut value = json!({
        "id": format!("{folder}::{uid}"), "folder": folder, "uid": uid, "seq": uid,
        "messageId": format!("<{message_id}@example.com>"), "subject": subject,
        "from": [{ "name": from, "address": from }], "to": [{ "address": "owner@example.com" }],
        "date": date, "internalDate": date, "preview": "",
    });
    if let Some(parent) = in_reply_to {
        value["inReplyTo"] = json!(format!("<{parent}@example.com>"));
        value["references"] = json!([format!("<{parent}@example.com>")]);
    }
    value
}

fn snap(emails: Vec<Value>) -> SnapshotInput {
    let count = emails.len();
    snapshot(json!({
        "syncedAt": "2026-03-25T10:00:00.000Z", "folders": folders(),
        "folderStats": [{ "folder": "INBOX", "fetched": count, "total": count, "strategy": "recent" }],
        "emails": emails,
    }))
}

fn base() -> Vec<Value> {
    vec![
        mail("INBOX", 1, "Plan for May", "a1", None, "ann@example.com"),
        mail(
            "INBOX",
            2,
            "Re: Plan for May",
            "a2",
            Some("a1"),
            "bob@example.com",
        ),
        mail("INBOX", 3, "Lunch", "c1", None, "carl@example.com"),
        mail("Archive", 1, "Budget", "d1", None, "dora@example.com"),
        mail(
            "Archive",
            2,
            "Re: Budget",
            "d2",
            Some("d1"),
            "eve@example.com",
        ),
    ]
}

fn with_index(emails: Vec<Value>, f: impl FnOnce(&LocalIndexService)) {
    let dir = temp_dir();
    let service = service(dir.path());
    service.record_snapshot(&snap(emails)).unwrap();
    f(&service);
    service.close();
}

fn query(q: &str) -> ThreadsQuery {
    ThreadsQuery {
        query: Some(q.into()),
        ..ThreadsQuery::default()
    }
}

fn folder(f: &str) -> ThreadsQuery {
    ThreadsQuery {
        folder: Some(f.into()),
        ..ThreadsQuery::default()
    }
}

fn ids(thread: &Value) -> Vec<String> {
    let mut ids: Vec<String> = thread["messageIds"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect();
    ids.sort();
    ids
}

#[test]
fn a_reply_that_matches_the_query_brings_in_its_whole_thread() {
    with_index(base(), |service| {
        let result = service.get_threads(&query("plan")).unwrap();
        assert_eq!(result.total, 1);
        assert_eq!(result.threads[0]["messageCount"], json!(2));
        assert_eq!(ids(&result.threads[0]), ["INBOX::1", "INBOX::2"]);
    });
}

#[test]
fn a_folder_filter_returns_only_the_threads_that_have_a_message_in_that_folder() {
    with_index(base(), |service| {
        let archive = service.get_threads(&folder("Archive")).unwrap();
        assert_eq!(archive.total, 1);
        assert_eq!(ids(&archive.threads[0]), ["Archive::1", "Archive::2"]);
        assert_eq!(service.get_threads(&folder("INBOX")).unwrap().total, 2);
    });
}

#[test]
fn every_thread_a_filtered_call_returns_can_be_opened_by_its_id_with_the_same_messages() {
    with_index(base(), |service| {
        for filter in [
            query("plan"),
            query("budget"),
            folder("Archive"),
            folder("INBOX"),
        ] {
            let threads = service.get_threads(&filter).unwrap().threads;
            assert!(!threads.is_empty());
            for thread in threads {
                let detail = service
                    .get_thread_by_id(thread["id"].as_str().unwrap())
                    .unwrap();
                assert_eq!(
                    json!(detail.summary.message_count),
                    thread["messageCount"],
                    "{filter:?}"
                );
            }
        }
    });
}

#[test]
fn the_thread_map_follows_writes_a_new_reply_is_in_the_thread_on_the_next_call() {
    with_index(base(), |service| {
        assert_eq!(
            service.get_threads(&query("lunch")).unwrap().threads[0]["messageCount"],
            json!(1)
        );
        service
            .record_snapshot(&snap(vec![mail(
                "INBOX",
                4,
                "Re: Lunch",
                "c2",
                Some("c1"),
                "dan@example.com",
            )]))
            .unwrap();
        let after = service.get_threads(&query("lunch")).unwrap();
        assert_eq!(after.total, 1);
        assert_eq!(after.threads[0]["messageCount"], json!(2));
    });
}

#[test]
fn a_message_that_arrives_before_its_parent_joins_the_parents_thread_once_the_parent_arrives() {
    with_index(
        vec![mail(
            "INBOX",
            1,
            "Re: Later",
            "x2",
            Some("x1"),
            "bob@example.com",
        )],
        |service| {
            assert_eq!(
                service.get_threads(&query("later")).unwrap().threads[0]["messageCount"],
                json!(1)
            );
            service
                .record_snapshot(&snap(vec![mail(
                    "INBOX",
                    2,
                    "Later",
                    "x1",
                    None,
                    "ann@example.com",
                )]))
                .unwrap();
            let after = service.get_threads(&query("later")).unwrap();
            assert_eq!(after.total, 1);
            assert_eq!(after.threads[0]["messageCount"], json!(2));
        },
    );
}

#[test]
fn a_write_made_through_another_connection_to_the_same_index_is_seen_too() {
    let dir = temp_dir();
    let first = service(dir.path());
    let second = service(dir.path());
    first
        .record_snapshot(&snap(vec![mail(
            "INBOX",
            1,
            "Re: Shared",
            "s2",
            Some("s1"),
            "bob@example.com",
        )]))
        .unwrap();
    assert_eq!(
        first.get_threads(&query("shared")).unwrap().threads[0]["messageCount"],
        json!(1)
    );
    second
        .record_snapshot(&snap(vec![mail(
            "INBOX",
            2,
            "Shared",
            "s1",
            None,
            "ann@example.com",
        )]))
        .unwrap();
    let after = first.get_threads(&query("shared")).unwrap();
    assert_eq!(after.total, 1);
    assert_eq!(after.threads[0]["messageCount"], json!(2));
    first.close();
    second.close();
}
