//! Ported from test/reply-reminders.test.mjs (the LocalIndexService part): getRepliesSince finds the answers a reply
//! reminder waits for.
#![allow(clippy::unwrap_used)]

mod common;

use common::{service, snapshot, temp_dir};
use pmb_core::js::{iso_from_millis, now_iso, now_millis};
use serde_json::{Value, json};

const DAY: f64 = 24.0 * 3600.0 * 1000.0;

#[allow(clippy::cast_possible_truncation)]
fn iso(offset_ms: f64) -> String {
    iso_from_millis(now_millis() + offset_ms as i64).unwrap()
}

fn mail(uid: u32, subject: &str, from: &str, when: &str, extra: Value) -> Value {
    let to = if from == "owner@example.com" {
        "ann@example.com"
    } else {
        "owner@example.com"
    };
    let mut value = json!({
        "id": format!("INBOX::{uid}"), "folder": "INBOX", "uid": uid, "seq": uid, "messageId": format!("<m{uid}@example.com>"),
        "subject": subject, "from": [{ "name": from, "address": from }], "to": [{ "address": to }],
        "date": when, "internalDate": when, "isRead": true, "preview": "",
    });
    for (k, v) in extra.as_object().unwrap() {
        value[k] = v.clone();
    }
    value
}

#[test]
fn get_replies_since_returns_only_newer_messages_from_other_people_in_the_same_thread() {
    let dir = temp_dir();
    let index = service(dir.path());
    let emails = vec![
        mail(
            1,
            "Proposal",
            "owner@example.com",
            &iso(-5.0 * DAY),
            json!({}),
        ),
        mail(
            2,
            "Re: Proposal",
            "ann@example.com",
            &iso(-4.5 * DAY),
            json!({ "inReplyTo": "<m1@example.com>", "references": ["<m1@example.com>"] }),
        ),
        mail(
            3,
            "Re: Proposal",
            "owner@example.com",
            &iso(-DAY),
            json!({ "inReplyTo": "<m2@example.com>", "references": ["<m1@example.com>", "<m2@example.com>"] }),
        ),
        mail(
            4,
            "Re: Proposal",
            "bob@example.com",
            &iso(-0.5 * DAY),
            json!({ "inReplyTo": "<m3@example.com>", "references": ["<m1@example.com>", "<m3@example.com>"] }),
        ),
        mail(
            5,
            "Unrelated",
            "ann@example.com",
            &iso(-0.1 * DAY),
            json!({}),
        ),
    ];
    let count = emails.len();
    index
        .record_snapshot(&snapshot(json!({
            "syncedAt": now_iso(),
            "folders": [{ "path": "INBOX", "name": "INBOX", "delimiter": "/", "specialUse": "\\Inbox", "listed": true,
                "subscribed": true, "flags": [], "messages": 3, "unseen": 0 }],
            "folderStats": [{ "folder": "INBOX", "fetched": count, "total": count, "strategy": "recent" }],
            "emails": emails,
        })))
        .unwrap();
    let own = vec!["owner@example.com".to_owned()];
    let uids = |message_id: &str, since: f64, only_from: Option<&[String]>| {
        let mut uids: Vec<u32> = index
            .get_replies_since(message_id, &iso(since), &own, only_from)
            .unwrap()
            .iter()
            .map(|e| e.uid)
            .collect();
        uids.sort_unstable();
        uids
    };
    assert_eq!(uids("<m1@example.com>", -3.0 * DAY, None), [4]);
    assert_eq!(uids("<m1@example.com>", -6.0 * DAY, None), [2, 4]);
    assert!(
        index
            .get_replies_since("<nope@example.com>", &iso(-6.0 * DAY), &own, None)
            .unwrap()
            .is_empty()
    );
    assert!(
        index
            .get_replies_since("", &iso(-6.0 * DAY), &own, None)
            .unwrap()
            .is_empty()
    );
    // Naming who is expected to answer: a stranger's message, forged into the thread, does not settle it.
    let ann = vec!["ann@example.com".to_owned()];
    assert_eq!(uids("<m1@example.com>", -6.0 * DAY, Some(&ann)), [2]);
    assert!(uids("<m1@example.com>", -3.0 * DAY, Some(&ann)).is_empty());
    index.close();
}
