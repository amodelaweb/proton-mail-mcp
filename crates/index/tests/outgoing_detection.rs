//! Ported from test/outgoing-detection.test.mjs (the LocalIndexService part): a reply sent from owner+work@... or
//! from an alias must count as the owner's, so threads the owner already answered are pending on them.
#![allow(clippy::unwrap_used)]

mod common;

use common::{service, snapshot, temp_dir};
use pmb_index::{ActionableQuery, PendingFilter};
use serde_json::{Value, json};

fn mail(
    uid: u32,
    folder: &str,
    from: &str,
    subject: &str,
    date: &str,
    in_reply_to: Option<&str>,
) -> Value {
    let mut value = json!({
        "id": format!("{folder}::{uid}"), "folder": folder, "uid": uid, "seq": uid, "messageId": format!("<m{uid}@x.example>"),
        "subject": subject, "from": [{ "address": from }], "to": [{ "address": "owner@example.com" }],
        "date": date, "internalDate": date, "isRead": true, "preview": "p",
    });
    if let Some(parent) = in_reply_to {
        value["inReplyTo"] = json!(parent);
    }
    value
}

#[test]
fn threads_the_owner_already_answered_are_pending_on_them_however_the_reply_was_sent() {
    let dir = temp_dir();
    let service = service(dir.path());
    let cases = [
        ("owner@example.com", "direct"),
        ("Owner@Example.com", "capitals"),
        ("owner+work@example.com", "plus tag"),
        ("alias@pm.me", "alias"),
    ];
    let emails: Vec<Value> = cases
        .iter()
        .enumerate()
        .flat_map(|(index, (address, label))| {
            let base = u32::try_from(index).unwrap() * 2;
            let day = index + 1;
            vec![
                mail(
                    base + 1,
                    "INBOX",
                    "them@other.example",
                    &format!("Thread {label}"),
                    &format!("2026-03-0{day}T09:00:00.000Z"),
                    None,
                ),
                mail(
                    base + 2,
                    "Sent",
                    address,
                    &format!("Re: Thread {label}"),
                    &format!("2026-03-0{day}T10:00:00.000Z"),
                    Some(&format!("<m{}@x.example>", base + 1)),
                ),
            ]
        })
        .collect();
    let folder = |path: &str, special_use: &str| {
        json!({ "path": path, "name": path, "delimiter": "/", "specialUse": special_use, "listed": true, "subscribed": true,
            "flags": [], "messages": 4, "unseen": 0 })
    };
    service
        .record_snapshot(&snapshot(json!({
            "syncedAt": "2026-03-10T10:00:00.000Z",
            "folders": [folder("INBOX", "\\Inbox"), folder("Sent", "\\Sent")],
            "folderStats": [
                { "folder": "INBOX", "fetched": 4, "total": 4, "strategy": "recent" },
                { "folder": "Sent", "fetched": 4, "total": 4, "strategy": "recent" },
            ],
            "emails": emails,
        })))
        .unwrap();
    let result = service
        .get_actionable_threads(&ActionableQuery {
            limit: Some(20),
            unread_only: Some(false),
            pending_on: Some(PendingFilter::Any),
            ..ActionableQuery::default()
        })
        .unwrap();
    let subjects: Vec<&Value> = result.threads.iter().map(|t| &t["subject"]).collect();
    assert_eq!(result.threads.len(), 4, "{subjects:?}");
    for thread in &result.threads {
        assert_eq!(
            thread["pendingOn"], "them",
            "{} was answered by the owner",
            thread["subject"]
        );
    }
    service.close();
}
