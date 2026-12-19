//! A folder whose history floor an earlier reconcile re-walk raised is covered again once its rows are all there
//! (ADR-031); one whose history is really unfinished keeps its floor.
#![allow(clippy::unwrap_used)]

mod common;

use common::{raw, service, snapshot, temp_dir};
use serde_json::{Value, json};

fn mail(folder: &str, uid: u32) -> Value {
    json!({
        "id": format!("{folder}::{uid}"), "folder": folder, "uid": uid, "seq": uid,
        "messageId": format!("<{folder}{uid}@example.com>"), "subject": format!("Subject {uid}"),
        "from": [{ "address": "a@example.com" }], "to": [{ "address": "owner@example.com" }],
        "date": "2026-03-25T09:00:00.000Z", "internalDate": "2026-03-25T09:00:00.000Z", "preview": "hello",
    })
}

fn folder(path: &str) -> Value {
    json!({ "path": path, "name": path, "delimiter": "/", "listed": true, "subscribed": true, "flags": [], "messages": 10 })
}

#[test]
fn a_reset_floor_over_a_fully_indexed_folder_is_healed_and_an_unfinished_one_is_not() {
    let dir = temp_dir();
    let first = service(dir.path());
    // Both folders report 10 messages; "Bulk" has all 10 rows, "Half" only 5. Both floors were raised to 6.
    let mut emails: Vec<Value> = (1..=10).map(|uid| mail("Bulk", uid)).collect();
    emails.extend((6..=10).map(|uid| mail("Half", uid)));
    let stat = |path: &str| {
        json!({ "folder": path, "fetched": 10, "total": 10, "strategy": "full", "uidNext": 11, "highestUid": 10,
                "backfilledToUid": 6, "lastFullSyncAt": "2026-03-25T10:00:00.000Z" })
    };
    first
        .record_snapshot(&snapshot(json!({
            "syncedAt": "2026-03-25T10:00:00.000Z",
            "folders": [folder("Bulk"), folder("Half")],
            "folderStats": [stat("Bulk"), stat("Half")],
            "emails": emails,
        })))
        .unwrap();
    first.close();
    // As a database from before the reconcile cursor.
    let db = raw(dir.path());
    db.execute_batch("ALTER TABLE sync_state DROP COLUMN reconcile_resume_uid")
        .unwrap();
    drop(db);

    let reopened = service(dir.path());
    let checkpoints = reopened.get_sync_checkpoint_map().unwrap();
    assert_eq!(checkpoints["Bulk"].backfilled_to_uid, Some(1));
    assert!(checkpoints["Bulk"].history_complete());
    assert_eq!(checkpoints["Half"].backfilled_to_uid, Some(6));
    assert!(!checkpoints["Half"].history_complete());
    reopened.close();
}
