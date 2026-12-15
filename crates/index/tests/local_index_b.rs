//! Ported from test/local-index.test.mjs (second half): readers beyond the snapshot cap, automated senders,
//! thread identity round-trips, legacy id migration, schema migration, folder pruning, close and freshness.
#![allow(clippy::unwrap_used)]

mod common;

use common::{db_path, raw, service, snapshot, temp_dir};
use pmb_core::helpers::create_email_id;
use pmb_core::js::{iso_from_millis, now_iso, now_millis};
use pmb_core::types::{EmailSummary, SearchEmailsInput};
use pmb_index::{
    ActionableQuery, DigestQuery, DocumentCategory, DocumentQuery, FollowUpQuery,
    LocalIndexService, MeetingPrepQuery, ThreadsQuery,
};
use serde_json::{Value, json};

const DAY_MS: i64 = 24 * 60 * 60 * 1000;

fn inbox_folder(messages: usize, unseen: usize) -> Value {
    json!({
        "path": "INBOX", "name": "INBOX", "delimiter": "/", "specialUse": "\\Inbox",
        "listed": true, "subscribed": true, "flags": [], "messages": messages, "unseen": unseen,
    })
}

fn archive_folder() -> Value {
    json!({
        "path": "Archive", "name": "Archive", "delimiter": "/", "specialUse": "\\Archive",
        "listed": true, "subscribed": true, "flags": [], "messages": 1, "unseen": 0,
    })
}

/// A snapshot of INBOX alone holding `emails`, with a checkpoint of the given strategy.
fn inbox_snapshot(
    synced_at: &str,
    strategy: &str,
    unseen: usize,
    emails: Vec<Value>,
) -> pmb_index::SnapshotInput {
    let count = emails.len();
    snapshot(json!({
        "syncedAt": synced_at,
        "folders": [inbox_folder(count, unseen)],
        "folderStats": [{ "folder": "INBOX", "fetched": count, "total": count, "strategy": strategy }],
        "emails": emails,
    }))
}

fn search(service: &LocalIndexService, query: Option<&str>) -> Vec<EmailSummary> {
    let input: SearchEmailsInput =
        serde_json::from_value(json!({ "query": query, "folder": "INBOX", "limit": 10 })).unwrap();
    service.search(&input).unwrap().emails
}

fn ago(ms: i64) -> String {
    iso_from_millis(now_millis() - ms).unwrap()
}

#[test]
fn get_follow_up_candidates_get_actionable_threads_and_get_labels_find_count_beyond_the_default_snapshot_limit_capped_snapshot()
 {
    let dir = temp_dir();
    let service = service(dir.path());
    let total: i64 = 5001;
    let now = now_millis();
    let five_days_ago = iso_from_millis(now - 5 * DAY_MS).unwrap();
    let emails: Vec<Value> = (1..=total)
        .map(|uid| {
            let oldest = uid == 1;
            let date = if oldest { five_days_ago.clone() } else { iso_from_millis(now - (total - uid) * 1000).unwrap() };
            json!({
                "id": format!("INBOX::{uid}"), "folder": "INBOX", "uid": uid, "seq": uid,
                "messageId": format!("<msg-{uid}@example.com>"),
                "threadId": if oldest { "old-thread-1".to_owned() } else { format!("thread-{uid}") },
                "subject": if oldest { "Invoice for services rendered".to_owned() } else { format!("Routine update {uid}") },
                "from": [{ "address": if oldest { "vip@client.com" } else { "sender@example.com" } }],
                "to": [{ "address": "owner@example.com" }],
                "date": date, "internalDate": date, "isRead": !oldest,
                "preview": if oldest { "Please find the attached invoice" } else { "Body" },
                "hasAttachments": oldest,
                "attachments": if oldest {
                    json!([{ "filename": "invoice.pdf", "kind": "document", "contentType": "application/pdf" }])
                } else {
                    json!([])
                },
            })
        })
        .collect();
    service
        .record_snapshot(&inbox_snapshot(
            &iso_from_millis(now).unwrap(),
            "full",
            1,
            emails,
        ))
        .unwrap();

    let follow_ups = service
        .get_follow_up_candidates(&FollowUpQuery {
            min_age_hours: Some(24.0),
            ..FollowUpQuery::default()
        })
        .unwrap();
    assert_eq!(
        follow_ups["total"],
        json!(1),
        "getFollowUpCandidates() should find the stale thread beyond the 5000-message cap"
    );
    assert_eq!(follow_ups["threads"][0]["id"], json!("imap:old-thread-1"));

    let actionable = service
        .get_actionable_threads(&ActionableQuery {
            unread_only: Some(true),
            ..ActionableQuery::default()
        })
        .unwrap();
    assert_eq!(
        actionable.total, 1,
        "getActionableThreads() should find the unread thread beyond the 5000-message cap"
    );
    assert_eq!(actionable.threads[0]["id"], json!("imap:old-thread-1"));

    let digest = service
        .get_inbox_digest(&DigestQuery {
            min_age_hours: Some(24.0),
            ..DigestQuery::default()
        })
        .unwrap();
    assert_eq!(
        digest["counts"]["staleAwaitingYou"],
        json!(1),
        "getInboxDigest()'s staleAwaitingYou should count the stale thread beyond the cap"
    );
    assert_eq!(
        digest["staleAwaitingYou"][0]["id"],
        json!("imap:old-thread-1")
    );

    let documents = service
        .find_document_threads(&DocumentQuery {
            category: Some(DocumentCategory::Invoice),
            ..DocumentQuery::default()
        })
        .unwrap();
    assert_eq!(
        documents["total"],
        json!(1),
        "findDocumentThreads() should find the invoice thread beyond the 5000-message cap"
    );
    assert_eq!(documents["threads"][0]["id"], json!("imap:old-thread-1"));

    let meeting_prep = service
        .get_meeting_prep(&MeetingPrepQuery {
            domain: Some("client.com".into()),
            ..MeetingPrepQuery::default()
        })
        .unwrap();
    assert_eq!(
        meeting_prep["totalThreads"],
        json!(1),
        "getMeetingPrep() should find the VIP thread beyond the 5000-message cap"
    );

    let labels = service.get_labels(250).unwrap();
    let inbox = labels
        .iter()
        .find(|label| label.id == "folder:inbox")
        .expect("getLabels() should report an INBOX folder label");
    assert_eq!(
        inbox.message_count, 5001,
        "getLabels() should report the accurate INBOX message count, not capped at 5000"
    );
    service.close();
}

#[test]
fn get_follow_up_candidates_does_not_treat_one_way_automated_senders_as_pending_on_you() {
    let dir = temp_dir();
    let service = service(dir.path());
    let ten_days_ago = ago(10 * DAY_MS);
    let mail = |uid: u32, message_id: &str, thread: &str, subject: &str, from: &str| {
        json!({
            "id": format!("INBOX::{uid}"), "folder": "INBOX", "uid": uid, "seq": uid, "messageId": message_id,
            "threadId": thread, "subject": subject, "from": [{ "address": from }], "to": [{ "address": "owner@example.com" }],
            "date": ten_days_ago, "internalDate": ten_days_ago, "isRead": true, "preview": subject,
        })
    };
    let emails = vec![
        mail(
            1,
            "<auto-1@example.com>",
            "automated-thread",
            "Your auction has ended",
            "notifications@auctions.example.com",
        ),
        mail(
            2,
            "<human-1@example.com>",
            "human-thread",
            "Can you review this?",
            "colleague@example.com",
        ),
    ];
    service
        .record_snapshot(&inbox_snapshot(&now_iso(), "full", 0, emails))
        .unwrap();

    let follow_ups = service
        .get_follow_up_candidates(&FollowUpQuery {
            min_age_hours: Some(24.0),
            ..FollowUpQuery::default()
        })
        .unwrap();
    assert_eq!(
        follow_ups["total"],
        json!(1),
        "only the real human thread should be pending on you"
    );
    assert_eq!(follow_ups["threads"][0]["id"], json!("imap:human-thread"));
    service.close();
}

#[test]
fn get_sync_checkpoint_map_reads_sync_state_directly_without_touching_the_messages_table() {
    let dir = temp_dir();
    let service = service(dir.path());
    let date = "2026-09-08T00:00:00.000Z";
    service
        .record_snapshot(&inbox_snapshot(
            date,
            "full",
            0,
            vec![json!({
                "id": "INBOX::1", "folder": "INBOX", "uid": 1, "seq": 1, "messageId": "<msg-1@example.com>",
                "subject": "Hello", "from": [{ "address": "sender@example.com" }], "to": [{ "address": "owner@example.com" }],
                "date": date, "internalDate": date, "isRead": true, "preview": "Body",
            })],
        ))
        .unwrap();

    let before = service.get_sync_checkpoint_map().unwrap();
    assert_eq!(
        serde_json::to_value(&before["INBOX"]).unwrap()["strategy"],
        json!("full")
    );

    raw(dir.path())
        .execute_batch("DROP TABLE messages")
        .unwrap();

    let after = serde_json::to_value(&service.get_sync_checkpoint_map().unwrap()["INBOX"]).unwrap();
    assert_eq!(after["strategy"], json!("full"));
    assert_eq!(after["fetched"], json!(1));

    assert!(service.get_threads(&ThreadsQuery::default()).is_err());
    service.close();
}

fn reference_linked_thread_emails() -> Vec<Value> {
    vec![
        json!({
            "id": "INBOX::1", "folder": "INBOX", "uid": 1, "seq": 1, "messageId": "<root@example.com>",
            "subject": "Thread topic", "from": [{ "address": "alice@example.com" }], "to": [{ "address": "owner@example.com" }],
            "date": "2026-03-24T11:00:00.000Z", "internalDate": "2026-03-24T11:00:00.000Z", "preview": "First note",
        }),
        json!({
            "id": "INBOX::2", "folder": "INBOX", "uid": 2, "seq": 2, "messageId": "<reply@example.com>",
            "inReplyTo": "<root@example.com>", "references": ["<root@example.com>"],
            "subject": "Re: Thread topic", "from": [{ "address": "bob@example.com" }], "to": [{ "address": "owner@example.com" }],
            "date": "2026-03-24T11:05:00.000Z", "internalDate": "2026-03-24T11:05:00.000Z", "preview": "Reply from bob",
        }),
    ]
}

fn threads(query: Option<&str>, limit: usize) -> ThreadsQuery {
    ThreadsQuery {
        query: query.map(str::to_owned),
        limit: Some(limit),
        ..ThreadsQuery::default()
    }
}

fn primary_ids(service: &LocalIndexService, thread_id: &str) -> Vec<String> {
    let detail = service.get_thread_by_id(thread_id).unwrap();
    let mut ids: Vec<String> = detail
        .messages
        .iter()
        .map(|m| m.primary_email_id.clone())
        .collect();
    ids.sort();
    ids
}

#[test]
fn filtering_a_references_linked_thread_does_not_change_its_id_or_drop_messages_finding_1() {
    let dir = temp_dir();
    let service = service(dir.path());
    service
        .record_snapshot(&inbox_snapshot(
            "2026-03-24T12:00:00.000Z",
            "recent",
            2,
            reference_linked_thread_emails(),
        ))
        .unwrap();

    let unfiltered = service.get_threads(&threads(None, 10)).unwrap();
    assert_eq!(unfiltered.total, 1);
    assert_eq!(unfiltered.threads[0]["messageCount"], json!(2));
    let unfiltered_id = unfiltered.threads[0]["id"].clone();

    let filtered = service
        .get_threads(&threads(Some("bob@example.com"), 10))
        .unwrap();
    assert_eq!(filtered.total, 1);
    assert_eq!(
        filtered.threads[0]["id"], unfiltered_id,
        "filtering must not change the thread's id"
    );
    assert_eq!(
        filtered.threads[0]["messageCount"],
        json!(2),
        "filtering must not drop the thread's other messages"
    );

    assert_eq!(
        primary_ids(&service, filtered.threads[0]["id"].as_str().unwrap()),
        ["INBOX::1", "INBOX::2"]
    );
    service.close();
}

#[test]
fn get_thread_by_id_resolves_a_references_linked_thread_beyond_the_default_snapshot_limit_cap_finding_2()
 {
    let dir = temp_dir();
    let service = service(dir.path());
    // The reference builds internalDate with local-time `new Date(2026, m, d, ...)`; UTC keeps the same ordering.
    let mut emails = vec![
        json!({
            "id": "INBOX::old-root", "folder": "INBOX", "uid": 1, "seq": 1, "messageId": "<old-root@example.com>",
            "subject": "oldrefneedle report", "from": [{ "address": "alice@example.com" }], "to": [{ "address": "owner@example.com" }],
            "date": "2026-01-01T00:00:01.000Z", "internalDate": "2026-01-01T00:00:01.000Z", "isRead": true,
            "preview": "Contains oldrefneedle for regression coverage",
        }),
        json!({
            "id": "INBOX::old-reply", "folder": "INBOX", "uid": 2, "seq": 2, "messageId": "<old-reply@example.com>",
            "inReplyTo": "<old-root@example.com>", "references": ["<old-root@example.com>"],
            "subject": "Re: oldrefneedle report", "from": [{ "address": "bob@example.com" }], "to": [{ "address": "owner@example.com" }],
            "date": "2026-01-01T00:00:02.000Z", "internalDate": "2026-01-01T00:00:02.000Z", "isRead": true,
            "preview": "Reply to oldrefneedle",
        }),
    ];
    let feb_first_ms: i64 = 1_769_904_000_000; // 2026-02-01T00:00:00Z
    emails.extend((3..5003_i64).map(|uid| {
        json!({
            "id": format!("INBOX::{uid}"), "folder": "INBOX", "uid": uid, "seq": uid,
            "messageId": format!("<msg-{uid}@example.com>"), "threadId": format!("thread-{uid}"),
            "subject": format!("Routine update {uid}"), "from": [{ "address": "sender@example.com" }],
            "to": [{ "address": "owner@example.com" }],
            "date": format!("2026-02-01T00:{:02}:00.000Z", uid % 60),
            "internalDate": iso_from_millis(feb_first_ms + uid * 1000).unwrap(),
            "isRead": true, "preview": "Body",
        })
    }));
    service
        .record_snapshot(&inbox_snapshot(
            "2026-09-08T00:00:00.000Z",
            "full",
            0,
            emails,
        ))
        .unwrap();

    let result = service
        .get_threads(&threads(Some("oldrefneedle"), 10))
        .unwrap();
    assert_eq!(
        result.total, 1,
        "getThreads() should find the reference-linked thread beyond the cap"
    );
    assert_eq!(result.threads[0]["messageCount"], json!(2));

    assert_eq!(
        primary_ids(&service, result.threads[0]["id"].as_str().unwrap()),
        ["INBOX::old-reply", "INBOX::old-root"]
    );
    service.close();
}

#[test]
fn get_threads_and_get_thread_by_id_agree_on_thread_identity_for_a_mix_of_native_and_fallback_threads()
 {
    let dir = temp_dir();
    let service = service(dir.path());
    let mail = |id: &str,
                uid: u32,
                message_id: &str,
                thread: Option<&str>,
                subject: &str,
                from: &str,
                to: &str,
                time: &str,
                preview: &str| {
        let date = format!("2026-04-01T{time}:00.000Z");
        let mut value = json!({
            "id": id, "folder": "INBOX", "uid": uid, "seq": uid, "messageId": message_id, "subject": subject,
            "from": [{ "address": from }], "to": [{ "address": to }], "date": date, "internalDate": date,
            "isRead": true, "preview": preview,
        });
        if let Some(thread) = thread {
            value["threadId"] = json!(thread);
        }
        value
    };
    let mut emails = reference_linked_thread_emails();
    emails.extend([
        mail(
            "INBOX::native-1",
            101,
            "<native-a@example.com>",
            Some("native-thread"),
            "Native topic",
            "carol@example.com",
            "owner@example.com",
            "10:00",
            "Native first",
        ),
        mail(
            "INBOX::native-2",
            102,
            "<native-b@example.com>",
            Some("native-thread"),
            "Re: Native topic",
            "owner@example.com",
            "carol@example.com",
            "10:05",
            "Native second",
        ),
        mail(
            "INBOX::solo",
            103,
            "<solo@example.com>",
            None,
            "Standalone note",
            "dave@example.com",
            "owner@example.com",
            "10:10",
            "No relations",
        ),
    ]);
    service
        .record_snapshot(&inbox_snapshot(
            "2026-04-01T12:00:00.000Z",
            "full",
            0,
            emails,
        ))
        .unwrap();

    let unfiltered = service.get_threads(&threads(None, 50)).unwrap();
    assert_eq!(unfiltered.total, 3);
    let complete: std::collections::HashMap<String, Value> = unfiltered
        .threads
        .iter()
        .map(|t| {
            (
                t["id"].as_str().unwrap().to_owned(),
                t["messageCount"].clone(),
            )
        })
        .collect();

    let filtered = service
        .get_threads(&threads(Some("bob@example.com"), 50))
        .unwrap();
    assert_eq!(filtered.total, 1);

    for page in [&unfiltered, &filtered] {
        for thread in &page.threads {
            let id = thread["id"].as_str().unwrap();
            let detail = service.get_thread_by_id(id).unwrap();
            assert_eq!(
                Some(&json!(detail.summary.message_count)),
                complete.get(id),
                "getThreadById({id}) should return the same complete membership as the unfiltered view"
            );
        }
    }
    service.close();
}

fn uid_migration_snapshot(
    synced_at: &str,
    stats: Value,
    emails: Vec<Value>,
) -> pmb_index::SnapshotInput {
    snapshot(
        json!({ "syncedAt": synced_at, "folders": [inbox_folder(1, 1)], "folderStats": [stats], "emails": emails }),
    )
}

fn uid_migration_email(id: &str, is_read: bool, preview: Option<&str>) -> Value {
    json!({
        "id": id, "folder": "INBOX", "uid": 42, "seq": 42, "messageId": "<uid42@example.com>", "subject": "Migration test",
        "from": [{ "address": "person@example.com" }], "to": [{ "address": "owner@example.com" }],
        "date": "2026-04-05T09:00:00.000Z", "internalDate": "2026-04-05T09:00:00.000Z", "isRead": is_read, "preview": preview,
    })
}

fn refresh_stats() -> Value {
    json!({ "folder": "INBOX", "fetched": 1, "total": 1, "strategy": "incremental_window" })
}

fn insert_legacy_row(dir: &std::path::Path, email_id: &str, preview: &str) {
    raw(dir)
        .execute(
            "INSERT INTO messages (
              email_id, folder, uid, seq, references_json, subject, from_json, to_json, cc_json, bcc_json,
              reply_to_json, is_read, is_starred, flags_json, preview, has_attachments, attachments_json, labels_json
            ) VALUES (?1, ?2, ?3, ?4, '[]', ?5, '[]', '[]', '[]', '[]', '[]', ?6, 0, '[]', ?7, 0, '[]', '[]')",
            rusqlite::params![email_id, "INBOX", 42, 42, "Hello", 0, preview],
        )
        .unwrap();
}

fn uid42(service: &LocalIndexService, query: Option<&str>) -> Vec<EmailSummary> {
    search(service, query)
        .into_iter()
        .filter(|email| email.uid == 42)
        .collect()
}

#[test]
fn record_snapshot_reconciles_an_old_format_id_row_into_the_new_uidvalidity_embedding_id_for_the_same_physical_message()
 {
    let dir = temp_dir();
    let service = service(dir.path());
    let old_id = create_email_id("INBOX", 42, None);
    let new_id = create_email_id("INBOX", 42, Some("2000000002"));

    service
        .record_snapshot(&uid_migration_snapshot(
            "2026-04-05T10:00:00.000Z",
            json!({ "folder": "INBOX", "fetched": 1, "total": 1, "strategy": "recent" }),
            vec![uid_migration_email(
                &old_id,
                false,
                Some("body contains oldsecret"),
            )],
        ))
        .unwrap();
    assert_eq!(service.get_status().unwrap().stored_message_count, 1);

    let status = service
        .record_snapshot(&uid_migration_snapshot(
            "2026-04-05T10:05:00.000Z",
            refresh_stats(),
            vec![uid_migration_email(&new_id, true, None)],
        ))
        .unwrap();
    assert_eq!(
        status.stored_message_count, 1,
        "the id-format upgrade must not create a duplicate row"
    );

    let rows = uid42(&service, None);
    assert_eq!(
        rows.len(),
        1,
        "exactly one row should exist for this physical message"
    );
    assert_eq!(
        rows[0].id, new_id,
        "the surviving row should be keyed by the new-format id"
    );
    assert!(rows[0].is_read, "the metadata refresh must be reflected");
    assert_eq!(
        rows[0].preview.as_deref(),
        Some("body contains oldsecret"),
        "body content captured under the old id must not be lost by the migration"
    );

    let fts = search(&service, Some("oldsecret"));
    assert_eq!(
        fts.len(),
        1,
        "full-text search must return exactly one match, not two"
    );
    assert_eq!(
        fts[0].id, new_id,
        "full-text search must find the message under its new id"
    );
    service.close();
}

#[test]
fn record_snapshot_reconciles_an_old_2_field_pre_checksum_id_row_into_the_new_uidvalidity_embedding_id_for_the_same_physical_message()
 {
    let dir = temp_dir();
    let service = service(dir.path());
    let new_id = create_email_id("INBOX", 42, Some("2000000002"));

    service
        .record_snapshot(&uid_migration_snapshot(
            "2026-04-05T09:00:00.000Z",
            json!({ "folder": "INBOX", "fetched": 0, "total": 0, "strategy": "recent" }),
            vec![],
        ))
        .unwrap();
    insert_legacy_row(dir.path(), "INBOX::42", "body contains oldsecret");
    assert_eq!(service.get_status().unwrap().stored_message_count, 1);

    let status = service
        .record_snapshot(&uid_migration_snapshot(
            "2026-04-05T10:05:00.000Z",
            refresh_stats(),
            vec![uid_migration_email(&new_id, true, None)],
        ))
        .unwrap();
    assert_eq!(
        status.stored_message_count, 1,
        "the 2-field id-format upgrade must not create a duplicate row"
    );

    let rows = uid42(&service, None);
    assert_eq!(
        rows.len(),
        1,
        "exactly one row should exist for this physical message"
    );
    assert_eq!(
        rows[0].id, new_id,
        "the surviving row should be keyed by the new-format id"
    );
    assert!(rows[0].is_read, "the metadata refresh must be reflected");
    assert_eq!(
        rows[0].preview.as_deref(),
        Some("body contains oldsecret"),
        "body content captured under the old 2-field id must not be lost by the migration"
    );

    let fts = search(&service, Some("oldsecret"));
    assert_eq!(
        fts.len(),
        1,
        "full-text search must return exactly one match, not two"
    );
    assert_eq!(
        fts[0].id, new_id,
        "full-text search must find the message under its new id"
    );
    service.close();
}

#[test]
fn record_snapshot_converges_to_one_row_when_both_a_2_field_and_a_3_field_legacy_row_exist_for_the_same_physical_message()
 {
    let dir = temp_dir();
    let service = service(dir.path());
    let new_id = create_email_id("INBOX", 42, Some("2000000002"));

    service
        .record_snapshot(&uid_migration_snapshot(
            "2026-04-05T09:00:00.000Z",
            json!({ "folder": "INBOX", "fetched": 0, "total": 0, "strategy": "recent" }),
            vec![],
        ))
        .unwrap();
    insert_legacy_row(dir.path(), "INBOX::42", "oldest 2-field content");
    insert_legacy_row(
        dir.path(),
        &create_email_id("INBOX", 42, None),
        "3-field content",
    );
    assert_eq!(
        service.get_status().unwrap().stored_message_count,
        2,
        "sanity: both degenerate legacy rows exist before the fixing sync"
    );

    let status = service
        .record_snapshot(&uid_migration_snapshot(
            "2026-04-05T10:05:00.000Z",
            refresh_stats(),
            vec![uid_migration_email(&new_id, true, None)],
        ))
        .unwrap();
    assert_eq!(
        status.stored_message_count, 1,
        "both legacy rows must be reconciled away, converging to exactly one row"
    );

    let rows = uid42(&service, None);
    assert_eq!(
        rows.len(),
        1,
        "exactly one row should exist for this physical message"
    );
    assert_eq!(
        rows[0].id, new_id,
        "the surviving row should be keyed by the new-format id"
    );
    assert_eq!(
        rows[0].preview.as_deref(),
        Some("3-field content"),
        "the more-recent legacy format's content should win when both exist"
    );
    service.close();
}

#[test]
fn record_snapshot_does_not_merge_a_genuine_uidvalidity_change_that_reuses_a_uid_for_a_different_message()
 {
    let dir = temp_dir();
    let service = service(dir.path());
    let generation_one = create_email_id("INBOX", 42, Some("1000000001"));
    let generation_two = create_email_id("INBOX", 42, Some("2000000002"));
    let stats = |validity: &str| json!({ "folder": "INBOX", "fetched": 1, "total": 1, "strategy": "full", "uidValidity": validity, "rangeStartUid": 1, "rangeEndUid": 100 });

    service
        .record_snapshot(&uid_migration_snapshot(
            "2026-04-05T10:00:00.000Z",
            stats("1000000001"),
            vec![uid_migration_email(
                &generation_one,
                false,
                Some("generation one secret"),
            )],
        ))
        .unwrap();
    assert_eq!(service.get_status().unwrap().stored_message_count, 1);

    let status = service
        .record_snapshot(&uid_migration_snapshot(
            "2026-04-05T11:00:00.000Z",
            stats("2000000002"),
            vec![uid_migration_email(
                &generation_two,
                false,
                Some("generation two content"),
            )],
        ))
        .unwrap();
    assert_eq!(
        status.stored_message_count, 1,
        "the existing UIDVALIDITY-changed-folder cleanup should replace, not accumulate, rows"
    );

    let rows = uid42(&service, None);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, generation_two);
    assert_eq!(
        rows[0].preview.as_deref(),
        Some("generation two content"),
        "the new generation's content must not be contaminated by the old generation's"
    );

    assert_eq!(
        search(&service, Some("generation one secret")).len(),
        0,
        "the old generation's content must not still be searchable"
    );
    service.close();
}

#[test]
fn actionable_thread_pending_on_uses_the_stored_is_automated_header_verdict_over_the_sender_regex()
{
    let dir = temp_dir();
    let service = service(dir.path());
    let ten_days_ago = ago(10 * DAY_MS);
    let mail = |uid: u32,
                message_id: &str,
                thread: &str,
                subject: &str,
                from: &str,
                preview: &str,
                automated: Option<bool>| {
        let mut value = json!({
            "id": format!("INBOX::{uid}"), "folder": "INBOX", "uid": uid, "seq": uid, "messageId": message_id,
            "threadId": thread, "subject": subject, "from": [{ "address": from }], "to": [{ "address": "owner@example.com" }],
            "date": ten_days_ago, "internalDate": ten_days_ago, "isRead": true, "preview": preview,
        });
        if let Some(automated) = automated {
            value["isAutomated"] = json!(automated);
        }
        value
    };
    let emails = vec![
        mail(
            1,
            "<order@netart.pl>",
            "transactional-thread",
            "Potwierdzenie zamówienia",
            "domeny@netart.pl",
            "Order confirmation",
            Some(true),
        ),
        mail(
            2,
            "<human-noreply@example.com>",
            "human-noreply-thread",
            "Question about the invoice",
            "notification.team@example.com",
            "Could you confirm the amount?",
            Some(false),
        ),
        mail(
            3,
            "<legacy-noreply@example.com>",
            "legacy-noreply-thread",
            "Your parcel is on its way",
            "no-reply@courier.example.com",
            "Tracking update",
            None,
        ),
        mail(
            4,
            "<legacy-human@example.com>",
            "legacy-human-thread",
            "Can you review this?",
            "colleague@example.com",
            "Can you review this?",
            None,
        ),
    ];
    service
        .record_snapshot(&inbox_snapshot(&now_iso(), "full", 0, emails))
        .unwrap();

    let follow_ups = service
        .get_follow_up_candidates(&FollowUpQuery {
            min_age_hours: Some(24.0),
            limit: Some(10),
            ..FollowUpQuery::default()
        })
        .unwrap();
    let mut ids: Vec<&str> = follow_ups["threads"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap())
        .collect();
    ids.sort_unstable();
    assert_eq!(
        ids,
        ["imap:human-noreply-thread", "imap:legacy-human-thread"]
    );

    let recent = service.list_recent_messages(10).unwrap();
    let verdict = |id: &str| {
        recent
            .iter()
            .find(|m| m.summary.id == id)
            .unwrap()
            .summary
            .is_automated
    };
    assert_eq!(verdict("INBOX::1"), Some(true));
    assert_eq!(verdict("INBOX::2"), Some(false));
    assert_eq!(verdict("INBOX::3"), None);
    assert_eq!(verdict("INBOX::4"), None);
    service.close();
}

#[test]
fn opening_an_index_created_before_the_is_automated_column_migrates_in_place_and_reads_old_rows_as_undefined()
 {
    let dir = temp_dir();
    let legacy = rusqlite::Connection::open(db_path(dir.path())).unwrap();
    legacy
        .execute_batch(
            r#"
    CREATE TABLE metadata (key TEXT PRIMARY KEY, value TEXT NOT NULL);
    INSERT INTO metadata (key, value) VALUES ('schemaVersion', '3'), ('ownerEmail', 'owner@example.com');
    CREATE TABLE messages (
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
      labels_json TEXT NOT NULL
    );
    INSERT INTO messages (
      email_id, folder, uid, seq, message_id, thread_id, subject, from_json, to_json, cc_json, bcc_json, reply_to_json,
      date, internal_date, is_read, is_starred, flags_json, has_attachments, attachments_json, labels_json
    ) VALUES (
      'INBOX::1', 'INBOX', 1, 1, '<old@example.com>', 'old-thread', 'Old message',
      '[{"address":"colleague@example.com"}]', '[{"address":"owner@example.com"}]', '[]', '[]', '[]',
      '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z', 1, 0, '[]', 0, '[]', '[]'
    );
  "#,
        )
        .unwrap();
    drop(legacy);

    let service = service(dir.path());
    let recent = service.list_recent_messages(10).unwrap();
    assert_eq!(
        recent.len(),
        1,
        "pre-existing row must survive the migration"
    );
    assert_eq!(recent[0].summary.id, "INBOX::1");
    assert_eq!(recent[0].summary.is_automated, None);

    let db = rusqlite::Connection::open_with_flags(
        db_path(dir.path()),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let columns: Vec<String> = db
        .prepare("PRAGMA table_info(messages)")
        .unwrap()
        .query_map([], |row| row.get::<_, String>("name"))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(columns.iter().any(|c| c == "is_automated"));
    let value: Option<i64> = db
        .query_row(
            "SELECT is_automated FROM messages WHERE email_id = 'INBOX::1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(value, None);
    drop(db);
    service.close();
}

#[test]
fn delivered_to_round_trips_through_record_snapshot_and_is_preserved_on_a_flags_only_refresh() {
    let dir = temp_dir();
    let service = service(dir.path());
    let mail = |is_read: bool, delivered_to: Option<&str>| {
        json!({
            "id": "INBOX::1", "folder": "INBOX", "uid": 1, "seq": 1, "messageId": "<msg-1@example.com>", "subject": "Hello",
            "from": [{ "address": "colleague@example.com" }], "to": [{ "address": "owner@pm.me" }],
            "date": "2026-01-01T00:00:00.000Z", "internalDate": "2026-01-01T00:00:00.000Z", "isRead": is_read,
            "preview": "Body", "deliveredTo": delivered_to,
        })
    };
    let snap = |synced_at: &str, strategy: &str, email: Value| {
        snapshot(json!({
            "syncedAt": synced_at, "folders": [inbox_folder(1, 0)],
            "folderStats": [{ "folder": "INBOX", "fetched": 1, "total": 1, "strategy": strategy }], "emails": [email],
        }))
    };

    service
        .record_snapshot(&snap(
            "2026-01-01T00:00:00.000Z",
            "full",
            mail(true, Some("owner@pm.me")),
        ))
        .unwrap();
    let first = service.list_recent_messages(10).unwrap();
    assert_eq!(
        first[0].summary.delivered_to.as_deref(),
        Some("owner@pm.me")
    );

    service
        .record_snapshot(&snap(
            "2026-01-01T01:00:00.000Z",
            "incremental_window",
            mail(false, None),
        ))
        .unwrap();
    let refreshed = service.list_recent_messages(10).unwrap();
    assert!(
        !refreshed[0].summary.is_read,
        "the actual update (flag change) must still apply"
    );
    assert_eq!(
        refreshed[0].summary.delivered_to.as_deref(),
        Some("owner@pm.me"),
        "a flags-only refresh must not clobber the previously stored deliveredTo"
    );
    service.close();
}

fn archive_email() -> Value {
    json!({
        "id": "Archive::1", "folder": "Archive", "uid": 1, "seq": 1, "messageId": "<a@example.com>", "subject": "Old",
        "from": [{ "address": "alice@example.com" }], "to": [{ "address": "owner@example.com" }],
        "date": "2026-01-01T00:00:00.000Z", "internalDate": "2026-01-01T00:00:00.000Z", "isRead": true, "preview": "Old note",
    })
}

fn index_inbox_and_archive(service: &LocalIndexService) {
    service
        .record_snapshot(&snapshot(json!({
            "syncedAt": "2026-01-01T00:00:00.000Z",
            "folders": [inbox_folder(1, 0), archive_folder()],
            "folderListComplete": true,
            "folderStats": [{ "folder": "INBOX", "fetched": 0, "total": 1 }, { "folder": "Archive", "fetched": 1, "total": 1 }],
            "emails": [archive_email()],
        })))
        .unwrap();
}

fn has_folder(service: &LocalIndexService, path: &str) -> bool {
    service
        .get_status()
        .unwrap()
        .folders
        .iter()
        .any(|f| f.path == path)
}

fn has_messages_in(service: &LocalIndexService, folder: &str) -> bool {
    service
        .list_recent_messages(10)
        .unwrap()
        .iter()
        .any(|m| m.summary.folder == folder)
}

#[test]
fn record_snapshot_with_folder_list_complete_true_prunes_a_folder_removed_from_the_server_but_a_partial_list_never_does()
 {
    let dir = temp_dir();
    let service = service(dir.path());
    index_inbox_and_archive(&service);
    assert!(
        has_folder(&service, "Archive"),
        "Archive must be indexed after the first snapshot"
    );

    service
        .record_snapshot(&snapshot(json!({
            "syncedAt": "2026-01-01T00:05:00.000Z", "folders": [inbox_folder(1, 0)],
            "folderStats": [{ "folder": "INBOX", "fetched": 0, "total": 1 }], "emails": [],
        })))
        .unwrap();
    assert!(
        has_folder(&service, "Archive"),
        "a partial (folderListComplete unset) sync must not prune Archive"
    );

    service
        .record_snapshot(&snapshot(json!({
            "syncedAt": "2026-01-01T00:10:00.000Z", "folders": [inbox_folder(1, 0)], "folderListComplete": true,
            "folderStats": [{ "folder": "INBOX", "fetched": 0, "total": 1 }], "emails": [],
        })))
        .unwrap();
    assert!(
        !has_folder(&service, "Archive"),
        "Archive must be pruned once a complete folder list confirms it's gone"
    );
    assert!(
        !has_messages_in(&service, "Archive"),
        "Archive's messages must be pruned too"
    );
    service.close();
}

#[test]
fn record_snapshot_with_folder_list_complete_true_but_an_empty_folders_array_prunes_nothing() {
    let dir = temp_dir();
    let service = service(dir.path());
    index_inbox_and_archive(&service);
    assert!(
        has_folder(&service, "Archive"),
        "Archive must be indexed after the first snapshot"
    );

    service
        .record_snapshot(&snapshot(json!({
            "syncedAt": "2026-01-01T00:05:00.000Z", "folders": [], "folderListComplete": true, "folderStats": [], "emails": [],
        })))
        .unwrap();

    assert!(
        has_folder(&service, "INBOX"),
        "INBOX must survive an empty-but-complete folder list"
    );
    assert!(
        has_folder(&service, "Archive"),
        "Archive must survive an empty-but-complete folder list"
    );
    assert!(
        has_messages_in(&service, "Archive"),
        "Archive's messages must not be pruned by an empty folder list"
    );
    service.close();
}

#[test]
fn concurrent_record_snapshot_calls_are_serialized_not_interleaved() {
    let dir = temp_dir();
    let service = service(dir.path());
    let snap = |synced_at: &str, path: &str| {
        snapshot(json!({
            "syncedAt": synced_at,
            "folders": [{ "path": path, "name": path, "delimiter": "/", "specialUse": null, "listed": true, "subscribed": true, "flags": [], "messages": 0, "unseen": 0 }],
            "folderListComplete": true,
            "folderStats": [{ "folder": path, "fetched": 0, "total": 0 }],
            "emails": [],
        }))
    };
    let (a, b) = (
        snap("2026-01-01T00:00:00.000Z", "FolderX"),
        snap("2026-01-01T00:00:01.000Z", "FolderY"),
    );
    std::thread::scope(|scope| {
        let first = scope.spawn(|| service.record_snapshot(&a).unwrap());
        let second = scope.spawn(|| service.record_snapshot(&b).unwrap());
        first.join().unwrap();
        second.join().unwrap();
    });

    let mut paths: Vec<String> = service
        .get_status()
        .unwrap()
        .folders
        .into_iter()
        .map(|f| f.path)
        .collect();
    paths.sort();
    assert!(
        paths == ["FolderX"] || paths == ["FolderY"],
        "final folder set must match exactly one snapshot's outcome, got: {paths:?}"
    );
    service.close();
}

#[test]
fn close_releases_the_db_is_safe_to_call_twice_and_the_index_reopens_on_next_use() {
    let dir = temp_dir();
    let service = service(dir.path());
    service.get_status().unwrap();
    service.close();
    service.close();
    std::fs::remove_file(db_path(dir.path())).unwrap();
    service.get_status().unwrap();
    service.close();
}

fn freshness_email(message_id: &str, subject: &str, preview: &str) -> Value {
    json!({
        "id": "INBOX::1", "folder": "INBOX", "uid": 1, "seq": 1, "messageId": message_id, "subject": subject,
        "from": [{ "address": "a@example.com" }], "to": [{ "address": "owner@example.com" }],
        "date": "2026-03-25T09:00:00.000Z", "internalDate": "2026-03-25T09:00:00.000Z", "isRead": true, "preview": preview,
    })
}

#[test]
fn get_freshness_agrees_with_get_status_on_message_count_and_staleness_without_building_threads() {
    let dir = temp_dir();
    let service = service(dir.path());
    let empty = service.get_freshness().unwrap();
    assert_eq!(
        serde_json::to_value(&empty).unwrap(),
        json!({ "storedMessageCount": 0, "isStale": true })
    );

    service
        .record_snapshot(&inbox_snapshot(
            &now_iso(),
            "recent",
            0,
            vec![freshness_email("<f@example.com>", "Fresh", "hi")],
        ))
        .unwrap();
    let fresh = service.get_freshness().unwrap();
    let status = service.get_status().unwrap();
    assert_eq!(fresh.stored_message_count, status.stored_message_count);
    assert_eq!(fresh.is_stale, status.is_stale);
    assert!(!fresh.is_stale);
    service.close();
}

#[test]
fn get_freshness_exactly_at_the_stale_threshold_is_not_stale_one_minute_past_it_is() {
    let dir = temp_dir();
    let service = service(dir.path());
    let at = |minutes_ago: i64| {
        inbox_snapshot(
            &ago(minutes_ago * 60_000),
            "recent",
            0,
            vec![freshness_email("<b@example.com>", "S", "x")],
        )
    };
    service.record_snapshot(&at(60)).unwrap();
    assert!(
        !service.get_freshness().unwrap().is_stale,
        "60 minutes old is not stale"
    );
    service.record_snapshot(&at(61)).unwrap();
    assert!(
        service.get_freshness().unwrap().is_stale,
        "61 minutes old is stale"
    );
    service.close();
}
