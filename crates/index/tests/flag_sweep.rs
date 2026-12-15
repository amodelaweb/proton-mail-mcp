//! Ported from test/flag-sweep.test.mjs (the LocalIndexService parts): a flag sweep fixes the read state of old mail
//! and drops mail the server no longer has; the status shows how much of each synced folder is indexed.
#![allow(clippy::unwrap_used)]

mod common;

use common::{service, snapshot, temp_dir};
use pmb_core::types::{IndexHistoryEntry, SearchEmailsInput};
use serde_json::{Value, json};

fn mail(uid: u32, flags: &[&str]) -> Value {
    json!({
        "id": format!("INBOX::{uid}"), "folder": "INBOX", "uid": uid, "seq": uid, "messageId": format!("<{uid}@x>"),
        "subject": format!("Mail {uid}"), "from": [{ "address": "a@example.com" }], "to": [{ "address": "owner@example.com" }],
        "date": "2026-03-24T11:00:00.000Z", "internalDate": "2026-03-24T11:00:00.000Z",
        "isRead": flags.contains(&"\\Seen"), "isStarred": flags.contains(&"\\Flagged"), "flags": flags, "preview": "p",
    })
}

#[test]
fn a_flag_sweep_fixes_read_state_of_old_mail_and_drops_mail_the_server_no_longer_has() {
    let dir = temp_dir();
    let index = service(dir.path());
    index
        .record_snapshot(&snapshot(json!({
            "syncedAt": "2026-03-24T12:00:00.000Z", "folders": [],
            "folderStats": [{ "folder": "INBOX", "fetched": 3, "total": 3 }],
            "emails": [mail(1, &[]), mail(2, &[]), mail(3, &["\\Seen"])],
        })))
        .unwrap();
    let unread = SearchEmailsInput {
        is_read: Some(false),
        limit: Some(10),
        ..SearchEmailsInput::default()
    };
    assert_eq!(index.search(&unread).unwrap().emails.len(), 2);
    // On the server: 1 was read meanwhile, 2 was deleted, 3 is now starred and unread.
    index
        .record_snapshot(&snapshot(json!({
            "syncedAt": "2026-03-24T12:10:00.000Z", "folders": [], "emails": [],
            "folderStats": [{ "folder": "INBOX", "fetched": 0, "total": 3, "flagSweep": { "present": [1, 3], "unseen": [3], "flagged": [3] } }],
        })))
        .unwrap();
    let mut all = index
        .search(&SearchEmailsInput {
            limit: Some(10),
            ..SearchEmailsInput::default()
        })
        .unwrap()
        .emails;
    all.sort_by_key(|m| m.uid);
    assert_eq!(
        all.iter()
            .map(|m| (m.uid, m.is_read, m.is_starred))
            .collect::<Vec<_>>(),
        [(1, true, false), (3, false, true)]
    );
    assert_eq!(all[1].flags, ["\\Flagged"]);
    index.close();
}

#[test]
fn index_status_shows_how_much_of_each_synced_folder_is_indexed() {
    let dir = temp_dir();
    let index = service(dir.path());
    index
        .record_snapshot(&snapshot(json!({
            "syncedAt": "2026-03-24T12:00:00.000Z", "folders": [],
            "folderStats": [{ "folder": "INBOX", "fetched": 2, "total": 8, "backfilledToUid": 5 }],
            "emails": [mail(7, &[]), mail(8, &[])],
        })))
        .unwrap();
    let status = index.get_status().unwrap();
    assert_eq!(
        status.history,
        [IndexHistoryEntry {
            folder: "INBOX".into(),
            indexed_messages: 2,
            server_messages: Some(8),
            percent: Some(25.0),
            history_complete: false,
        }]
    );
    index
        .record_snapshot(&snapshot(json!({
            "syncedAt": "2026-03-24T12:05:00.000Z", "folders": [], "emails": [],
            "folderStats": [{ "folder": "Empty", "strategy": "empty", "fetched": 0, "total": 0, "folderObservedEmpty": true }],
        })))
        .unwrap();
    let history = index.get_status().unwrap().history;
    let empty = history
        .iter()
        .find(|entry| entry.folder == "Empty")
        .unwrap();
    assert!(
        empty.history_complete,
        "a folder with no messages is complete"
    );
    index.close();
}
