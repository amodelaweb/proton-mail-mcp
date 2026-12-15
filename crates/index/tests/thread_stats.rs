//! Ported from test/thread-stats.test.mjs: follow-ups, the digest's stale section, thread lookups, meeting prep and
//! document search take the thread of every message from the whole index and rank threads from compact per-thread
//! stats. A thread whose root is old but which has a recent reply is not stale, and every write must show up on the
//! next call.
#![allow(clippy::unwrap_used)]

mod common;

use common::{service, snapshot, temp_dir};
use pmb_core::js::{iso_from_millis, now_iso, now_millis};
use pmb_core::types::SearchEmailsInput;
use pmb_index::{
    DigestQuery, DocumentQuery, FollowUpQuery, IndexError, LocalIndexService, MeetingPrepQuery,
    PendingFilter, SnapshotInput, ThreadsQuery,
};
use serde_json::{Value, json};

const HOUR: i64 = 60 * 60 * 1000;
const DAY: i64 = 24 * HOUR;

fn ago(ms: i64) -> String {
    iso_from_millis(now_millis() - ms).unwrap()
}

fn mail(
    uid: u32,
    subject: &str,
    message_id: &str,
    in_reply_to: Option<&str>,
    from: &str,
    when: &str,
) -> Value {
    let to = if from == "owner@example.com" {
        "ann@example.com"
    } else {
        "owner@example.com"
    };
    let mut value = json!({
        "id": format!("INBOX::{uid}"), "folder": "INBOX", "uid": uid, "seq": uid,
        "messageId": format!("<{message_id}@example.com>"), "subject": subject,
        "from": [{ "name": from, "address": from }], "to": [{ "address": to }],
        "date": when, "internalDate": when, "isRead": true, "preview": "",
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
        "syncedAt": now_iso(),
        "folders": [{ "path": "INBOX", "name": "INBOX", "delimiter": "/", "specialUse": "\\Inbox", "listed": true,
            "subscribed": true, "flags": [], "messages": 9, "unseen": 0 }],
        "folderStats": [{ "folder": "INBOX", "fetched": count, "total": count, "strategy": "recent" }],
        "emails": emails,
    }))
}

fn dataset() -> Vec<Value> {
    vec![
        // A: old root, recent reply from someone else: the thread is not stale.
        mail(1, "Contract", "a1", None, "ann@example.com", &ago(10 * DAY)),
        mail(
            2,
            "Re: Contract",
            "a2",
            Some("a1"),
            "bob@example.com",
            &ago(2 * HOUR),
        ),
        // B: old root, nobody answered: waiting on the owner.
        mail(
            3,
            "Invoice question",
            "b1",
            None,
            "ann@example.com",
            &ago(9 * DAY),
        ),
        // C: the owner answered long ago: waiting on them.
        mail(4, "Offer", "c1", None, "ann@example.com", &ago(12 * DAY)),
        mail(
            5,
            "Re: Offer",
            "c2",
            Some("c1"),
            "owner@example.com",
            &ago(11 * DAY),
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

fn subjects(result: &Value) -> Vec<String> {
    let mut subjects: Vec<String> = result["threads"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["subject"].as_str().unwrap().to_owned())
        .collect();
    subjects.sort();
    subjects
}

fn follow_ups(
    pending_on: PendingFilter,
    limit: Option<usize>,
    offset: Option<i64>,
) -> FollowUpQuery {
    FollowUpQuery {
        pending_on: Some(pending_on),
        min_age_hours: Some(24.0),
        limit,
        offset,
    }
}

#[test]
fn follow_ups_a_thread_with_a_recent_reply_is_not_stale_an_unanswered_old_one_is() {
    with_index(dataset(), |service| {
        let you = service
            .get_follow_up_candidates(&follow_ups(PendingFilter::You, None, None))
            .unwrap();
        assert_eq!(subjects(&you), ["Invoice question"]);
        assert_eq!(you["total"], 1);
        let them = service
            .get_follow_up_candidates(&follow_ups(PendingFilter::Them, None, None))
            .unwrap();
        assert_eq!(subjects(&them), ["Offer"]);
        assert_eq!(them["threads"][0]["suggestedAction"], "follow_up");
        assert_eq!(you["threads"][0]["suggestedAction"], "reply");
    });
}

#[test]
fn follow_ups_paging_walks_the_ranked_list_and_a_new_reply_removes_a_thread_on_the_next_call() {
    with_index(dataset(), |service| {
        let any = service
            .get_follow_up_candidates(&follow_ups(PendingFilter::Any, Some(1), None))
            .unwrap();
        assert_eq!(any["total"], 2);
        assert_eq!(any["hasMore"], true);
        let second = service
            .get_follow_up_candidates(&follow_ups(PendingFilter::Any, Some(1), Some(1)))
            .unwrap();
        assert_ne!(second["threads"][0]["id"], any["threads"][0]["id"]);
        service
            .record_snapshot(&snap(vec![mail(
                6,
                "Re: Invoice question",
                "b2",
                Some("b1"),
                "owner@example.com",
                &ago(60 * 1000),
            )]))
            .unwrap();
        let after = service
            .get_follow_up_candidates(&follow_ups(PendingFilter::Any, None, None))
            .unwrap();
        assert_eq!(subjects(&after), ["Offer"]);
    });
}

#[test]
fn digest_the_stale_section_counts_and_lists_only_threads_waiting_on_the_owner() {
    with_index(dataset(), |service| {
        let digest = service
            .get_inbox_digest(&DigestQuery {
                limit: Some(10),
                min_age_hours: Some(24.0),
            })
            .unwrap();
        assert_eq!(digest["counts"]["staleAwaitingYou"], 1);
        let stale: Vec<&str> = digest["staleAwaitingYou"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["subject"].as_str().unwrap())
            .collect();
        assert_eq!(stale, ["Invoice question"]);
    });
}

#[test]
fn get_thread_by_id_and_a_thread_search_by_id_agree_with_the_thread_list() {
    with_index(dataset(), |service| {
        let page = service
            .get_threads(&ThreadsQuery {
                limit: Some(50),
                ..ThreadsQuery::default()
            })
            .unwrap();
        for thread in &page.threads {
            let id = thread["id"].as_str().unwrap();
            let detail = service.get_thread_by_id(id).unwrap();
            assert_eq!(json!(detail.summary.message_count), thread["messageCount"]);
            let found = service
                .search(&SearchEmailsInput {
                    thread_id: Some(id.into()),
                    limit: Some(50),
                    ..SearchEmailsInput::default()
                })
                .unwrap();
            assert_eq!(json!(found.total), thread["messageCount"]);
        }
        let missing = service
            .get_thread_by_id("ref:<nope@example.com>")
            .unwrap_err();
        assert!(matches!(missing, IndexError::ThreadNotFound(_)));
        assert!(
            missing.to_string().contains("Thread not found"),
            "{missing}"
        );
    });
}

#[test]
fn meeting_prep_and_document_search_see_whole_threads() {
    let mut emails = dataset();
    emails[1]["hasAttachments"] = json!(true);
    emails[1]["attachments"] = json!([{ "id": "1", "filename": "contract.pdf", "contentType": "application/pdf", "size": 10, "kind": "document" }]);
    with_index(emails, |service| {
        let prep = service
            .get_meeting_prep(&MeetingPrepQuery {
                person: Some("ann@example.com".into()),
                limit: Some(10),
                ..MeetingPrepQuery::default()
            })
            .unwrap();
        assert!(
            prep["threads"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["subject"] == "Contract" && t["messageCount"] == 2)
        );
        let docs = service
            .find_document_threads(&DocumentQuery {
                query: Some("contract".into()),
                limit: Some(10),
                ..DocumentQuery::default()
            })
            .unwrap();
        assert!(
            docs["threads"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["messageCount"] == 2)
        );
    });
}
