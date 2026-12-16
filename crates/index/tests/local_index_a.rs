//! Ported from test/local-index.test.mjs (the tests from "local index groups replies by In-Reply-To" through
//! "getThreads and getThreadById find a thread beyond the DEFAULT_SNAPSHOT_LIMIT-capped snapshot").
#![allow(clippy::unwrap_used)]

mod common;

use common::{service, snapshot, temp_dir};
use pmb_core::dates::parse_when;
use pmb_core::js::iso_from_millis;
use pmb_core::types::SearchEmailsInput;
use pmb_index::{
    DocumentCategory, DocumentQuery, LocalIndexService, MeetingPrepQuery, SearchResult,
    ThreadsQuery,
};
use serde_json::{Value, json};

fn folder_info(path: &str, special_use: &str, messages: usize, unseen: usize) -> Value {
    json!({
        "path": path, "name": path, "delimiter": "/", "specialUse": special_use,
        "listed": true, "subscribed": true, "flags": [], "messages": messages, "unseen": unseen,
    })
}

fn inbox(messages: usize, unseen: usize) -> Value {
    folder_info("INBOX", "\\Inbox", messages, unseen)
}

/// The reference's message fixture: every field the tests spell out, with `extra` laid over it.
fn mail(id: &str, folder: &str, uid: u32, extra: Value) -> Value {
    let mut base = json!({
        "id": id, "folder": folder, "uid": uid, "seq": uid,
        "from": [{ "address": "sender@example.com" }], "to": [{ "address": "owner@example.com" }],
        "cc": [], "bcc": [], "replyTo": [],
        "date": "2026-01-01T00:00:00.000Z", "internalDate": "2026-01-01T00:00:00.000Z",
        "isRead": false, "isStarred": false, "flags": [],
        "preview": "Body", "hasAttachments": false, "attachments": [], "labels": [],
    });
    for (key, value) in extra.as_object().unwrap() {
        if value.is_null() {
            base.as_object_mut().unwrap().remove(key);
        } else {
            base[key] = value.clone();
        }
    }
    base
}

fn with_service(f: impl FnOnce(&LocalIndexService, &std::path::Path)) {
    let dir = temp_dir();
    let service = service(dir.path());
    f(&service, dir.path());
    service.close();
}

fn search(service: &LocalIndexService, filters: Value) -> SearchResult {
    service
        .search(&serde_json::from_value::<SearchEmailsInput>(filters).unwrap())
        .unwrap()
}

fn threads(limit: usize) -> ThreadsQuery {
    ThreadsQuery {
        limit: Some(limit),
        ..ThreadsQuery::default()
    }
}

fn threads_matching(query: &str) -> ThreadsQuery {
    ThreadsQuery {
        query: Some(query.into()),
        limit: Some(10),
        ..ThreadsQuery::default()
    }
}

fn primary_ids(service: &LocalIndexService, thread_id: &str) -> Vec<String> {
    service
        .get_thread_by_id(thread_id)
        .unwrap()
        .messages
        .into_iter()
        .map(|m| m.primary_email_id)
        .collect()
}

/// The computer's own clock reading, as a UTC ISO instant (the reference's `new Date(y, m, d, ...)`).
fn local_millis(wall: &str) -> i64 {
    parse_when(wall, None).unwrap().timestamp_millis()
}

fn iso(ms: i64) -> String {
    iso_from_millis(ms).unwrap()
}

#[test]
fn local_index_groups_replies_by_in_reply_to_even_when_subject_changes() {
    with_service(|service, _| {
        service
            .record_snapshot(&snapshot(json!({
                "syncedAt": "2026-03-24T12:00:00.000Z",
                "folders": [inbox(2, 1)],
                "folderStats": [{ "folder": "INBOX", "fetched": 2, "total": 2 }],
                "emails": [
                    mail("INBOX::1", "INBOX", 1, json!({
                        "messageId": "<root@example.com>", "subject": "Quarterly update",
                        "from": [{ "address": "alice@example.com" }],
                        "date": "2026-03-24T11:00:00.000Z", "internalDate": "2026-03-24T11:00:00.000Z",
                        "preview": "Initial note",
                    })),
                    mail("INBOX::2", "INBOX", 2, json!({
                        "messageId": "<reply@example.com>", "inReplyTo": "<root@example.com>", "subject": "Thanks",
                        "from": [{ "address": "owner@example.com" }], "to": [{ "address": "alice@example.com" }],
                        "date": "2026-03-24T11:05:00.000Z", "internalDate": "2026-03-24T11:05:00.000Z",
                        "isRead": true, "flags": ["\\Seen"], "preview": "Thanks for the update",
                    })),
                ],
            })))
            .unwrap();

        let page = service.get_threads(&threads(10)).unwrap();
        assert_eq!(page.total, 1);
        assert_eq!(page.threads[0]["messageCount"], 2);

        let id = page.threads[0]["id"].as_str().unwrap();
        assert_eq!(primary_ids(service, id), ["INBOX::1", "INBOX::2"]);
    });
}

#[test]
fn local_index_groups_siblings_by_references_when_the_parent_message_is_missing() {
    with_service(|service, _| {
        service
            .record_snapshot(&snapshot(json!({
                "syncedAt": "2026-03-24T12:00:00.000Z",
                "folders": [inbox(2, 2)],
                "folderStats": [{ "folder": "INBOX", "fetched": 2, "total": 2, "strategy": "recent" }],
                "emails": [
                    mail("INBOX::10", "INBOX", 10, json!({
                        "messageId": "<child-a@example.com>", "inReplyTo": "<missing-root@example.com>",
                        "references": ["<missing-root@example.com>"], "subject": "Re: Project status",
                        "from": [{ "address": "alice@example.com" }],
                        "date": "2026-03-24T11:00:00.000Z", "internalDate": "2026-03-24T11:00:00.000Z",
                        "preview": "First reply",
                    })),
                    mail("INBOX::11", "INBOX", 11, json!({
                        "messageId": "<child-b@example.com>", "inReplyTo": "<missing-root@example.com>",
                        "references": ["<missing-root@example.com>"], "subject": "Re: Project status",
                        "from": [{ "address": "bob@example.com" }],
                        "date": "2026-03-24T11:05:00.000Z", "internalDate": "2026-03-24T11:05:00.000Z",
                        "preview": "Second reply",
                    })),
                ],
            })))
            .unwrap();

        let page = service.get_threads(&threads(10)).unwrap();
        assert_eq!(page.total, 1);
        assert_eq!(page.threads[0]["messageCount"], 2);
    });
}

#[test]
fn get_threads_query_reports_full_membership_for_a_reference_chain_thread_even_when_the_query_only_matches_its_root()
 {
    with_service(|service, _| {
        service
            .record_snapshot(&snapshot(json!({
                "syncedAt": "2026-03-24T12:00:00.000Z",
                "folders": [inbox(2, 1)],
                "folderStats": [{ "folder": "INBOX", "fetched": 2, "total": 2, "strategy": "recent" }],
                "emails": [
                    mail("INBOX::1", "INBOX", 1, json!({
                        "messageId": "<root@example.com>", "subject": "Invoice 03/2026",
                        "from": [{ "address": "alice@example.com" }],
                        "date": "2026-03-01T09:00:00.000Z", "internalDate": "2026-03-01T09:00:00.000Z",
                        "isRead": true, "flags": ["\\Seen"], "preview": "Please find the attached invoice",
                    })),
                    mail("INBOX::2", "INBOX", 2, json!({
                        "messageId": "<reply@example.com>", "inReplyTo": "<root@example.com>",
                        "references": ["<root@example.com>"], "subject": "Question about VAT",
                        "from": [{ "address": "owner@example.com" }], "to": [{ "address": "alice@example.com" }],
                        "date": "2026-03-03T09:00:00.000Z", "internalDate": "2026-03-03T09:00:00.000Z",
                        "preview": "One question about the VAT line",
                    })),
                ],
            })))
            .unwrap();

        let unfiltered = service.get_threads(&threads(10)).unwrap();
        assert_eq!(unfiltered.total, 1);
        assert_eq!(
            unfiltered.threads[0]["messageCount"], 2,
            "sanity check: the two messages form one thread"
        );
        let full_thread_id = unfiltered.threads[0]["id"].as_str().unwrap().to_owned();

        // "invoice" matches only INBOX::1's subject/preview; INBOX::2 has neither word anywhere.
        let filtered = service.get_threads(&threads_matching("invoice")).unwrap();
        assert_eq!(filtered.total, 1);
        assert_eq!(
            filtered.threads[0]["id"],
            full_thread_id.as_str(),
            "must resolve to the SAME thread id as the unfiltered call"
        );
        assert_eq!(
            filtered.threads[0]["messageCount"], 2,
            "must report full membership, not just the root that matched the query"
        );

        let mut ids = primary_ids(service, &full_thread_id);
        ids.sort();
        assert_eq!(ids, ["INBOX::1", "INBOX::2"]);
    });
}

#[test]
fn local_index_imports_a_legacy_json_snapshot_into_sqlite_once() {
    let dir = temp_dir();
    let legacy = json!({
        "version": 1,
        "ownerEmail": "owner@example.com",
        "updatedAt": "2026-03-24T12:00:00.000Z",
        "folders": [inbox(1, 0)],
        "indexedFolders": {
            "INBOX": {
                "path": "INBOX", "messages": 1, "unseen": 0, "specialUse": "\\Inbox",
                "lastIndexedAt": "2026-03-24T12:00:00.000Z", "lastIndexedCount": 1,
            },
        },
        "messages": {
            "INBOX::1": mail("INBOX::1", "INBOX", 1, json!({
                "messageId": "<root@example.com>", "subject": "Imported",
                "from": [{ "address": "alice@example.com" }],
                "date": "2026-03-24T11:00:00.000Z", "internalDate": "2026-03-24T11:00:00.000Z",
                "isRead": true, "flags": ["\\Seen"], "preview": "Imported preview",
            })),
        },
    });
    std::fs::write(
        dir.path().join("mail-index.json"),
        serde_json::to_string(&legacy).unwrap(),
    )
    .unwrap();

    let service = service(dir.path());
    let status = service.get_status().unwrap();
    assert_eq!(status.stored_message_count, 1);

    let result = search(&service, json!({ "query": "Imported", "limit": 10 }));
    assert_eq!(result.total, 1);
    assert_eq!(result.emails[0].id, "INBOX::1");
    service.close();
}

#[test]
fn indexed_search_supports_domain_and_label_normalization_shortcuts() {
    with_service(|service, _| {
        service
            .record_snapshot(&snapshot(json!({
                "syncedAt": "2026-03-25T10:00:00.000Z",
                "folders": [inbox(2, 1)],
                "folderStats": [{ "folder": "INBOX", "fetched": 2, "total": 2, "strategy": "recent" }],
                "emails": [
                    mail("INBOX::21", "INBOX", 21, json!({
                        "messageId": "<vendor@example.com>", "subject": "Invoice for March",
                        "from": [{ "address": "billing@example.com" }],
                        "date": "2026-03-25T09:00:00.000Z", "internalDate": "2026-03-25T09:00:00.000Z",
                        "preview": "Please find your invoice attached", "hasAttachments": true,
                        "attachments": [{ "filename": "invoice.pdf", "contentType": "application/pdf", "kind": "document" }],
                        "labels": ["Labels/Finance"],
                    })),
                    mail("INBOX::22", "INBOX", 22, json!({
                        "messageId": "<other@another.com>", "subject": "Status update",
                        "from": [{ "address": "person@another.com" }],
                        "date": "2026-03-25T08:00:00.000Z", "internalDate": "2026-03-25T08:00:00.000Z",
                        "isRead": true, "flags": ["\\Seen"], "preview": "Quick update",
                    })),
                ],
            })))
            .unwrap();

        let result = search(
            service,
            json!({ "query": "domain:example.com label:Finance invoice", "limit": 10 }),
        );
        assert_eq!(result.total, 1);
        assert_eq!(result.emails[0].id, "INBOX::21");
        assert_eq!(result.warnings, None);
    });
}

#[test]
fn search_indexed_emails_mailbox_role_filter_actually_filters_by_folder_not_silently_ignored() {
    with_service(|service, _| {
        service
            .record_snapshot(&snapshot(json!({
                "syncedAt": "2026-03-25T10:00:00.000Z",
                "folders": [inbox(1, 0), folder_info("Sent", "\\Sent", 1, 0)],
                "folderStats": [
                    { "folder": "INBOX", "fetched": 1, "total": 1, "strategy": "recent" },
                    { "folder": "Sent", "fetched": 1, "total": 1, "strategy": "recent" },
                ],
                "emails": [
                    mail("INBOX::30", "INBOX", 30, json!({
                        "messageId": "<inbound@example.com>", "subject": "Inbound message",
                        "from": [{ "address": "someone@example.com" }],
                        "date": "2026-03-25T09:00:00.000Z", "internalDate": "2026-03-25T09:00:00.000Z",
                        "preview": "Inbound",
                    })),
                    mail("Sent::31", "Sent", 31, json!({
                        "messageId": "<outbound@example.com>", "subject": "Outbound message",
                        "from": [{ "address": "owner@example.com" }], "to": [{ "address": "someone@example.com" }],
                        "date": "2026-03-25T08:00:00.000Z", "internalDate": "2026-03-25T08:00:00.000Z",
                        "isRead": true, "flags": ["\\Seen"], "preview": "Outbound",
                    })),
                ],
            })))
            .unwrap();

        let trash = search(service, json!({ "mailboxRole": "trash", "limit": 10 }));
        assert_eq!(trash.total, 0, "neither message is in Trash");

        let sent = search(service, json!({ "mailboxRole": "sent", "limit": 10 }));
        assert_eq!(sent.total, 1);
        assert_eq!(sent.emails[0].id, "Sent::31");

        let inbox_result = search(service, json!({ "mailboxRole": "inbox", "limit": 10 }));
        assert_eq!(inbox_result.total, 1);
        assert_eq!(inbox_result.emails[0].id, "INBOX::30");
    });
}

#[test]
fn search_indexed_emails_from_filter_finds_matches_older_than_the_sql_candidate_window() {
    with_service(|service, _| {
        let mut emails: Vec<Value> = (0..500u32)
            .map(|i| {
                let date = format!("2026-08-{:02}T10:00:00.000Z", 2 + (i % 27));
                mail(
                    &format!("INBOX::{}", 1000 + i),
                    "INBOX",
                    1000 + i,
                    json!({
                        "messageId": format!("<noise-{i}@example.com>"), "subject": "Noise",
                        "from": [{ "address": "noise@example.com" }],
                        "date": date, "internalDate": date, "preview": "Noise",
                    }),
                )
            })
            .collect();
        emails.push(mail(
            "INBOX::1",
            "INBOX",
            1,
            json!({
                "messageId": "<real-match@example.com>", "subject": "The one I'm looking for",
                "from": [{ "address": "target@example.com" }],
                "date": "2020-01-01T00:00:00.000Z", "internalDate": "2020-01-01T00:00:00.000Z",
                "preview": "Old but relevant",
            }),
        ));
        let count = emails.len();
        service
            .record_snapshot(&snapshot(json!({
                "syncedAt": "2026-08-29T00:00:00.000Z",
                "folders": [inbox(count, 0)],
                "folderStats": [{ "folder": "INBOX", "fetched": count, "total": count, "strategy": "full" }],
                "emails": emails,
            })))
            .unwrap();

        let by_from = search(
            service,
            json!({ "from": "target@example.com", "limit": 10 }),
        );
        assert_eq!(
            by_from.total, 1,
            "from filter must find the match even though it's older than the 500-row candidate window"
        );
        assert_eq!(by_from.emails[0].id, "INBOX::1");

        let by_message_id = search(
            service,
            json!({ "messageId": "<real-match@example.com>", "limit": 10 }),
        );
        assert_eq!(by_message_id.total, 1);
        assert_eq!(by_message_id.emails[0].id, "INBOX::1");
    });
}

fn numbered(folder: &str, uid: u32, message_id: String) -> Value {
    mail(
        &format!("{folder}::{uid}"),
        folder,
        uid,
        json!({
            "messageId": message_id, "subject": format!("Message {uid}"),
        }),
    )
}

#[test]
fn a_windowed_full_sync_only_prunes_expunged_messages_within_its_own_scanned_uid_range() {
    with_service(|service, _| {
        let make = |uid: u32| numbered("Archive", uid, format!("<msg-{uid}@example.com>"));
        let archive = |messages: usize| folder_info("Archive", "\\Archive", messages, 0);

        // First full-sync window: the newest batch, UIDs 501-1000.
        service
            .record_snapshot(&snapshot(json!({
                "syncedAt": "2026-09-07T00:00:00.000Z",
                "folders": [archive(1000)],
                "folderStats": [{ "folder": "Archive", "fetched": 500, "total": 1000, "strategy": "full", "rangeStartUid": 501, "rangeEndUid": 1000 }],
                "emails": (501..=1000).map(make).collect::<Vec<_>>(),
            })))
            .unwrap();
        assert_eq!(
            service.get_status().unwrap().stored_message_count,
            500,
            "first window should have indexed 500 messages"
        );

        // Second, older backfill window: UIDs 1-500 must NOT delete the first window's messages.
        service
            .record_snapshot(&snapshot(json!({
                "syncedAt": "2026-09-07T00:01:00.000Z",
                "folders": [archive(1000)],
                "folderStats": [{ "folder": "Archive", "fetched": 500, "total": 1000, "strategy": "full", "rangeStartUid": 1, "rangeEndUid": 500 }],
                "emails": (1..=500).map(make).collect::<Vec<_>>(),
            })))
            .unwrap();
        assert_eq!(
            service.get_status().unwrap().stored_message_count,
            1000,
            "backfilling an older window must not delete the previously-synced newer window"
        );

        // A genuine expunge WITHIN a re-scanned range must still be detected.
        service
            .record_snapshot(&snapshot(json!({
                "syncedAt": "2026-09-07T00:02:00.000Z",
                "folders": [archive(999)],
                "folderStats": [{ "folder": "Archive", "fetched": 499, "total": 999, "strategy": "full", "rangeStartUid": 1, "rangeEndUid": 500 }],
                "emails": (1..=500).filter(|uid| *uid != 250).map(make).collect::<Vec<_>>(),
            })))
            .unwrap();
        assert_eq!(
            service.get_status().unwrap().stored_message_count,
            999,
            "a message genuinely missing from a re-scanned range must still be pruned"
        );
    });
}

#[test]
fn a_folder_observed_genuinely_empty_on_the_server_has_its_indexed_messages_purged() {
    with_service(|service, _| {
        let make = |folder: &str, uid: u32| {
            numbered(folder, uid, format!("<msg-{folder}-{uid}@example.com>"))
        };

        service
            .record_snapshot(&snapshot(json!({
                "syncedAt": "2026-09-07T00:00:00.000Z",
                "folders": [inbox(2, 0), folder_info("Archive", "\\Archive", 1, 0)],
                "folderStats": [
                    { "folder": "INBOX", "fetched": 2, "total": 2, "strategy": "full", "rangeStartUid": 1, "rangeEndUid": 2 },
                    { "folder": "Archive", "fetched": 1, "total": 1, "strategy": "full", "rangeStartUid": 1, "rangeEndUid": 1 },
                ],
                "emails": [make("INBOX", 1), make("INBOX", 2), make("Archive", 1)],
            })))
            .unwrap();
        assert_eq!(
            service.get_status().unwrap().stored_message_count,
            3,
            "both folders should be indexed before the emptying"
        );

        // INBOX is now observed genuinely empty on the server; Archive is untouched by this sync.
        service
            .record_snapshot(&snapshot(json!({
                "syncedAt": "2026-09-07T00:01:00.000Z",
                "folders": [inbox(0, 0)],
                "folderStats": [
                    { "folder": "INBOX", "fetched": 0, "total": 0, "strategy": "empty", "changed": false, "folderObservedEmpty": true },
                ],
                "emails": [],
            })))
            .unwrap();
        assert_eq!(
            service.get_status().unwrap().stored_message_count,
            1,
            "INBOX's stale messages must be purged, leaving only Archive's"
        );

        let inbox_search = search(service, json!({ "folder": "INBOX", "limit": 10 }));
        assert_eq!(
            inbox_search.total, 0,
            "search must no longer return INBOX's stale messages"
        );

        let archive_search = search(service, json!({ "folder": "Archive", "limit": 10 }));
        assert_eq!(
            archive_search.total, 1,
            "Archive's messages must be untouched by INBOX's emptying"
        );
    });
}

#[test]
fn an_empty_strategy_without_a_confirmed_folder_observed_empty_signal_does_not_purge_the_index() {
    with_service(|service, _| {
        service
            .record_snapshot(&snapshot(json!({
                "syncedAt": "2026-09-07T00:00:00.000Z",
                "folders": [inbox(1, 0)],
                "folderStats": [{ "folder": "INBOX", "fetched": 1, "total": 1, "strategy": "full", "rangeStartUid": 1, "rangeEndUid": 1 }],
                "emails": [numbered("INBOX", 1, "<msg-1@example.com>".into())],
            })))
            .unwrap();

        service
            .record_snapshot(&snapshot(json!({
                "syncedAt": "2026-09-07T00:01:00.000Z",
                "folders": [inbox(1, 0)],
                "folderStats": [{ "folder": "INBOX", "fetched": 0, "total": 1, "strategy": "empty", "changed": false }],
                "emails": [],
            })))
            .unwrap();

        assert_eq!(
            service.get_status().unwrap().stored_message_count,
            1,
            "without folderObservedEmpty, the previously-indexed message must survive"
        );
    });
}

#[test]
fn get_sync_checkpoint_map_returns_backfilled_to_uid_as_undefined_not_null_when_never_set() {
    with_service(|service, _| {
        service
            .record_snapshot(&snapshot(json!({
                "syncedAt": "2026-09-07T00:00:00.000Z",
                "folders": [folder_info("Archive", "\\Archive", 1, 0)],
                "folderStats": [{ "folder": "Archive", "fetched": 1, "total": 1, "strategy": "full", "rangeStartUid": 1, "rangeEndUid": 1 }],
                "emails": [numbered("Archive", 1, "<msg-1@example.com>".into())],
            })))
            .unwrap();

        let checkpoints = service.get_sync_checkpoint_map().unwrap();
        assert_eq!(
            checkpoints["Archive"].backfilled_to_uid, None,
            "must be undefined, not SQLite's null, or planFolderSync misreads it as backfill-complete"
        );
    });
}

#[test]
fn get_sync_checkpoint_map_returns_incremental_resume_uid_as_undefined_not_null_when_never_set() {
    with_service(|service, _| {
        service
            .record_snapshot(&snapshot(json!({
                "syncedAt": "2026-09-07T00:00:00.000Z",
                "folders": [inbox(1, 0)],
                "folderStats": [{ "folder": "INBOX", "fetched": 1, "total": 1, "strategy": "incremental", "rangeStartUid": 1, "rangeEndUid": 1, "highestUid": 1 }],
                "emails": [numbered("INBOX", 1, "<msg-1@example.com>".into())],
            })))
            .unwrap();

        let checkpoints = service.get_sync_checkpoint_map().unwrap();
        assert_eq!(
            checkpoints["INBOX"].incremental_resume_uid, None,
            "must be undefined, not SQLite's null, or planFolderSync could misread it as a real resume cursor"
        );
    });
}

#[test]
fn record_snapshot_round_trips_a_set_incremental_resume_uid_through_get_sync_checkpoint_map() {
    with_service(|service, _| {
        let mut email = numbered("INBOX", 1025, "<msg-1025@example.com>".into());
        email["seq"] = json!(1);
        service
            .record_snapshot(&snapshot(json!({
                "syncedAt": "2026-09-07T00:00:00.000Z",
                "folders": [inbox(1, 0)],
                "folderStats": [{
                    "folder": "INBOX", "fetched": 1, "total": 1, "strategy": "incremental",
                    "rangeStartUid": 976, "rangeEndUid": 1025, "highestUid": 1000, "incrementalResumeUid": 1025,
                }],
                "emails": [email],
            })))
            .unwrap();

        let checkpoints = service.get_sync_checkpoint_map().unwrap();
        assert_eq!(checkpoints["INBOX"].incremental_resume_uid, Some(1025));
    });
}

#[test]
fn date_from_date_to_set_to_the_same_day_includes_that_days_messages_instead_of_excluding_it() {
    with_service(|service, _| {
        // Days are the computer's own, so the messages are timed by its clock.
        let today_ms = local_millis("2026-09-02T17:14:06");
        let today = iso(today_ms);
        let yesterday = iso(local_millis("2026-09-01T10:00:00"));

        service
            .record_snapshot(&snapshot(json!({
                "syncedAt": "2026-09-02T18:00:00.000Z",
                "folders": [inbox(2, 0)],
                "folderStats": [{ "folder": "INBOX", "fetched": 2, "total": 2, "strategy": "recent" }],
                "emails": [
                    mail("INBOX::40", "INBOX", 40, json!({
                        "messageId": "<today@example.com>", "subject": "Today's message",
                        "from": [{ "address": "someone@example.com" }],
                        "date": today, "internalDate": today, "preview": "Today",
                    })),
                    mail("INBOX::41", "INBOX", 41, json!({
                        "messageId": "<yesterday@example.com>", "subject": "Yesterday's message",
                        "from": [{ "address": "someone@example.com" }],
                        "date": yesterday, "internalDate": yesterday, "preview": "Yesterday",
                    })),
                ],
            })))
            .unwrap();

        let same_day = search(
            service,
            json!({ "dateFrom": "2026-09-02", "dateTo": "2026-09-02", "limit": 10 }),
        );
        assert_eq!(
            same_day.total, 1,
            "today's message must be included when dateFrom/dateTo are both today"
        );
        assert_eq!(same_day.emails[0].id, "INBOX::40");

        let excludes_yesterday = search(service, json!({ "dateFrom": "2026-09-02", "limit": 10 }));
        assert_eq!(
            excludes_yesterday.total, 1,
            "yesterday's message must still be excluded by dateFrom"
        );

        let date_to_yesterday = search(service, json!({ "dateTo": "2026-09-01", "limit": 10 }));
        assert_eq!(date_to_yesterday.total, 1);
        assert_eq!(
            date_to_yesterday.emails[0].id, "INBOX::41",
            "dateTo boundary must still exclude the next day"
        );

        // One hour before the message, written with an offset: "...+02:00" sorts after "...Z" as a string.
        let hour_before = format!("{}+02:00", &iso(today_ms + 3_600_000)[..19]);
        let tz_offset = search(service, json!({ "dateFrom": hour_before, "limit": 10 }));
        assert_eq!(
            tz_offset.total, 1,
            "a timezone-offset dateFrom naming an earlier real instant must still include the message"
        );
        assert_eq!(tz_offset.emails[0].id, "INBOX::40");
    });
}

#[test]
fn record_snapshot_preserves_preview_attachment_text_across_a_flags_only_re_sync_of_the_same_uid() {
    with_service(|service, _| {
        let base = |extra: Value| {
            let mut base = json!({
                "messageId": "<x@example.com>", "subject": "Quarterly report",
                "from": [{ "address": "person@example.com" }],
                "date": "2026-03-25T09:00:00.000Z", "internalDate": "2026-03-25T09:00:00.000Z",
                "preview": null,
            });
            for (key, value) in extra.as_object().unwrap() {
                base[key] = value.clone();
            }
            mail("INBOX::40", "INBOX", 40, base)
        };

        // First sync: full detail fetch, preview and attachmentText populated.
        service
            .record_snapshot(&snapshot(json!({
                "syncedAt": "2026-03-25T10:00:00.000Z",
                "folders": [inbox(1, 1)],
                "folderStats": [{ "folder": "INBOX", "fetched": 1, "total": 1, "strategy": "recent" }],
                "emails": [base(json!({ "preview": "Attached is the quarterly report", "attachmentText": "revenue figures" }))],
            })))
            .unwrap();

        // Second sync: flags-only fetch, so preview/attachmentText are unset on the incoming row.
        service
            .record_snapshot(&snapshot(json!({
                "syncedAt": "2026-03-25T10:05:00.000Z",
                "folders": [inbox(1, 1)],
                "folderStats": [{ "folder": "INBOX", "fetched": 1, "total": 1, "strategy": "incremental_window" }],
                "emails": [base(json!({ "isRead": true }))],
            })))
            .unwrap();

        let result = search(service, json!({ "folder": "INBOX", "limit": 10 }));
        let stored = result
            .emails
            .iter()
            .find(|email| email.id == "INBOX::40")
            .unwrap();
        assert!(stored.is_read, "flags-only sync should still update isRead");
        assert_eq!(
            stored.preview.as_deref(),
            Some("Attached is the quarterly report"),
            "preview must survive a flags-only re-sync"
        );

        // The FTS row must be rebuilt from the merged/persisted value, not the incoming row.
        let fts = search(
            service,
            json!({ "query": "quarterly report", "folder": "INBOX", "limit": 10 }),
        );
        assert!(
            fts.emails.iter().any(|email| email.id == "INBOX::40"),
            "full-text search must still find the message by body term after a flags-only re-sync"
        );
    });
}

#[test]
fn a_flags_only_re_sync_never_downgrades_has_attachments_stored_from_the_full_message() {
    with_service(|service, _| {
        let row = |extra: Value| {
            let mut base = json!({
                "messageId": "<doc@example.com>", "subject": "Contract",
                "from": [{ "address": "person@example.com" }],
                "date": "2026-03-25T09:00:00.000Z", "internalDate": "2026-03-25T09:00:00.000Z",
            });
            for (key, value) in extra.as_object().unwrap() {
                base[key] = value.clone();
            }
            mail("INBOX::41", "INBOX", 41, base)
        };
        let record = |email: Value, strategy: &str| {
            service
                .record_snapshot(&snapshot(json!({
                    "syncedAt": "2026-03-25T10:00:00.000Z",
                    "folders": [inbox(1, 1)],
                    "folderStats": [{ "folder": "INBOX", "fetched": 1, "total": 1, "strategy": strategy }],
                    "emails": [email],
                })))
                .unwrap();
        };
        record(
            row(json!({
                "hasAttachments": true,
                "attachments": [{ "id": "abc", "filename": "contract.pdf", "contentType": "application/pdf" }],
            })),
            "recent",
        );
        // A listing-only refresh of the same UID whose structure read found nothing.
        record(
            row(json!({ "isRead": true, "hasAttachments": false, "attachments": [] })),
            "incremental_window",
        );

        let stored = service.get_indexed_email("INBOX::41").unwrap().unwrap();
        assert!(stored.is_read, "the refresh still updates flags");
        assert!(
            stored.has_attachments,
            "hasAttachments must not be downgraded"
        );
        assert_eq!(
            stored.attachments[0].filename.as_deref(),
            Some("contract.pdf"),
            "the stored attachment list must survive an empty refresh"
        );
    });
}

#[test]
fn search_treats_a_query_of_only_fts5_keyword_hyphen_tokens_as_a_real_zero_match_search_not_a_dropped_query()
 {
    with_service(|service, _| {
        service
            .record_snapshot(&snapshot(json!({
                "syncedAt": "2026-03-25T10:00:00.000Z",
                "folders": [inbox(1, 0)],
                "folderStats": [{ "folder": "INBOX", "fetched": 1, "total": 1, "strategy": "recent" }],
                "emails": [mail("INBOX::30", "INBOX", 30, json!({
                    "messageId": "<a@example.com>", "subject": "Not an update",
                    "from": [{ "address": "person@example.com" }],
                    "date": "2026-03-25T09:00:00.000Z", "internalDate": "2026-03-25T09:00:00.000Z",
                    "preview": "Nothing relevant here",
                }))],
            })))
            .unwrap();

        let result = search(service, json!({ "query": "NOT AND -foo", "limit": 10 }));
        assert_eq!(result.total, 0);
        assert_eq!(result.warnings, None);
    });
}

#[test]
fn search_matches_a_multi_word_query_whose_words_are_present_but_out_of_order_or_non_adjacent() {
    with_service(|service, _| {
        service
            .record_snapshot(&snapshot(json!({
                "syncedAt": "2026-03-25T10:00:00.000Z",
                "folders": [inbox(1, 0)],
                "folderStats": [{ "folder": "INBOX", "fetched": 1, "total": 1, "strategy": "recent" }],
                "emails": [mail("INBOX::1", "INBOX", 1, json!({
                    "messageId": "<a@example.com>", "subject": "Reminder",
                    "from": [{ "address": "billing@example.com" }],
                    "date": "2026-03-25T09:00:00.000Z", "internalDate": "2026-03-25T09:00:00.000Z",
                    "preview": "payment for the invoice is overdue",
                }))],
            })))
            .unwrap();

        let out_of_order = search(service, json!({ "query": "invoice payment", "limit": 10 }));
        assert_eq!(
            out_of_order.total, 1,
            "words present but out of order/non-adjacent must still match"
        );
        assert_eq!(out_of_order.emails[0].id, "INBOX::1");

        let adjacent = search(service, json!({ "query": "payment for", "limit": 10 }));
        assert_eq!(
            adjacent.total, 1,
            "the previously-working adjacent-phrase case must still match (no regression)"
        );

        let no_match = search(service, json!({ "query": "invoice zebra", "limit": 10 }));
        assert_eq!(
            no_match.total, 0,
            "a term that genuinely isn't present must still exclude the message"
        );
    });
}

#[test]
fn search_treats_fts5_keyword_and_leading_hyphen_terms_as_literal_words_instead_of_dropping_them() {
    with_service(|service, _| {
        service
            .record_snapshot(&snapshot(json!({
                "syncedAt": "2026-03-25T10:00:00.000Z",
                "folders": [inbox(2, 0)],
                "folderStats": [{ "folder": "INBOX", "fetched": 2, "total": 2, "strategy": "recent" }],
                "emails": [
                    mail("INBOX::31", "INBOX", 31, json!({
                        "messageId": "<b@example.com>", "subject": "AND gate schematics",
                        "from": [{ "address": "person@example.com" }],
                        "date": "2026-03-25T09:00:00.000Z", "internalDate": "2026-03-25T09:00:00.000Z",
                        "preview": "Diagram attached",
                    })),
                    mail("INBOX::32", "INBOX", 32, json!({
                        "messageId": "<c@example.com>", "subject": "Unrelated gate schematics",
                        "from": [{ "address": "person@example.com" }],
                        "date": "2026-03-25T08:00:00.000Z", "internalDate": "2026-03-25T08:00:00.000Z",
                        "preview": "Nothing relevant here",
                    })),
                ],
            })))
            .unwrap();

        // The literal "AND" must be required too, matching only INBOX::31.
        let result = search(
            service,
            json!({ "query": "AND gate schematics", "limit": 10 }),
        );
        assert_eq!(result.total, 1);
        assert_eq!(result.emails[0].id, "INBOX::31");
    });
}

#[test]
fn document_threads_groups_invoice_and_calendar_heavy_messages() {
    with_service(|service, _| {
        service
            .record_snapshot(&snapshot(json!({
                "syncedAt": "2026-03-25T10:00:00.000Z",
                "folders": [inbox(2, 1)],
                "folderStats": [{ "folder": "INBOX", "fetched": 2, "total": 2, "strategy": "recent" }],
                "emails": [
                    mail("INBOX::31", "INBOX", 31, json!({
                        "messageId": "<invoice@example.com>", "subject": "Invoice package",
                        "from": [{ "address": "billing@example.com" }],
                        "date": "2026-03-25T09:00:00.000Z", "internalDate": "2026-03-25T09:00:00.000Z",
                        "preview": "Invoice attached", "hasAttachments": true,
                        "attachments": [{ "filename": "invoice.pdf", "contentType": "application/pdf", "kind": "document" }],
                    })),
                    mail("INBOX::32", "INBOX", 32, json!({
                        "messageId": "<invite@example.com>", "subject": "Board meeting invite",
                        "from": [{ "address": "assistant@example.com" }],
                        "date": "2026-03-25T09:30:00.000Z", "internalDate": "2026-03-25T09:30:00.000Z",
                        "preview": "Calendar invite attached", "hasAttachments": true,
                        "attachments": [{ "filename": "invite.ics", "contentType": "text/calendar", "kind": "calendar", "isCalendarInvite": true }],
                    })),
                ],
            })))
            .unwrap();

        let by = |category| {
            service
                .find_document_threads(&DocumentQuery {
                    category: Some(category),
                    limit: Some(10),
                    ..DocumentQuery::default()
                })
                .unwrap()
        };
        let invoices = by(DocumentCategory::Invoice);
        let calendars = by(DocumentCategory::Calendar);

        assert_eq!(invoices["total"], 1);
        assert_eq!(
            invoices["threads"][0]["documents"][0]["filename"],
            "invoice.pdf"
        );
        assert_eq!(calendars["total"], 1);
        assert_eq!(
            calendars["threads"][0]["documents"][0]["filename"],
            "invite.ics"
        );
    });
}

#[test]
fn meeting_prep_filters_threads_by_domain_and_exposes_latest_inbound_context() {
    with_service(|service, _| {
        service
            .record_snapshot(&snapshot(json!({
                "syncedAt": "2026-03-25T10:00:00.000Z",
                "folders": [inbox(2, 1)],
                "folderStats": [{ "folder": "INBOX", "fetched": 2, "total": 2, "strategy": "recent" }],
                "emails": [
                    mail("INBOX::41", "INBOX", 41, json!({
                        "messageId": "<root@partner.com>", "subject": "Partner kickoff",
                        "from": [{ "address": "alice@partner.com" }],
                        "date": "2026-03-25T08:00:00.000Z", "internalDate": "2026-03-25T08:00:00.000Z",
                        "preview": "Can we meet tomorrow?",
                    })),
                    mail("INBOX::42", "INBOX", 42, json!({
                        "messageId": "<reply@partner.com>", "inReplyTo": "<root@partner.com>",
                        "references": ["<root@partner.com>"], "subject": "Re: Partner kickoff",
                        "from": [{ "address": "owner@example.com" }], "to": [{ "address": "alice@partner.com" }],
                        "date": "2026-03-25T09:00:00.000Z", "internalDate": "2026-03-25T09:00:00.000Z",
                        "isRead": true, "flags": ["\\Seen"], "preview": "Tomorrow works for me.",
                    })),
                ],
            })))
            .unwrap();

        let prep = service
            .get_meeting_prep(&MeetingPrepQuery {
                domain: Some("partner.com".into()),
                limit: Some(10),
                ..MeetingPrepQuery::default()
            })
            .unwrap();
        assert_eq!(prep["totalThreads"], 1);
        assert_eq!(prep["latestInbound"][0]["emailId"], "INBOX::41");
    });
}

#[test]
fn get_threads_and_get_thread_by_id_find_a_thread_beyond_the_default_snapshot_limit_capped_snapshot()
 {
    with_service(|service, _| {
        let total = 5001u32;
        let start = local_millis("2026-01-01T00:00:00");
        // uid 1 is the single oldest message, so it is the one excluded past DEFAULT_SNAPSHOT_LIMIT (5000) rows.
        let emails: Vec<Value> = (1..=total)
            .map(|uid| {
                let oldest = uid == 1;
                mail(&format!("INBOX::{uid}"), "INBOX", uid, json!({
                    "messageId": format!("<msg-{uid}@example.com>"),
                    "threadId": if oldest { "old-thread-1".to_owned() } else { format!("thread-{uid}") },
                    "subject": if oldest { "oldneedle archival report".to_owned() } else { format!("Routine update {uid}") },
                    "date": format!("2026-01-01T00:{:02}:00.000Z", uid % 60),
                    "internalDate": iso(start + i64::from(uid) * 1000),
                    "isRead": true,
                    "preview": if oldest { "Contains oldneedle for search regression coverage" } else { "Body" },
                }))
            })
            .collect();

        service
            .record_snapshot(&snapshot(json!({
                "syncedAt": "2026-09-08T00:00:00.000Z",
                "folders": [inbox(total as usize, 0)],
                "folderStats": [{ "folder": "INBOX", "fetched": total, "total": total, "strategy": "full" }],
                "emails": emails,
            })))
            .unwrap();

        // Sanity: plain search() (SQL-direct) already finds the old message.
        let found = search(service, json!({ "query": "oldneedle", "limit": 10 }));
        assert_eq!(
            found.total, 1,
            "search() should find the message beyond the 5000-message cap"
        );
        assert_eq!(found.emails[0].id, "INBOX::1");

        let page = service.get_threads(&threads_matching("oldneedle")).unwrap();
        assert_eq!(
            page.total, 1,
            "getThreads() should find the thread beyond the 5000-message cap"
        );
        assert_eq!(page.threads[0]["id"], "imap:old-thread-1");

        let detail = service.get_thread_by_id("imap:old-thread-1").unwrap();
        assert_eq!(detail.messages.len(), 1);
        assert_eq!(detail.messages[0].primary_email_id, "INBOX::1");
    });
}
