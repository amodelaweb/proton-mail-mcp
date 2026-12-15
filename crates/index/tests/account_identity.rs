//! Ported from test/account-identity.test.mjs (the LocalIndexService.clear() tests): clearing the index of a data
//! directory that belongs to another account is refused and deletes nothing.
#![allow(clippy::unwrap_used)]

mod common;

use common::{config_for, db_path, snapshot, temp_dir};
use pmb_core::types::SearchEmailsInput;
use pmb_index::LocalIndexService;
use serde_json::json;

fn service_for(dir: &std::path::Path, user: &str) -> LocalIndexService {
    LocalIndexService::new(config_for(dir, user))
}

fn empty_commit(service: &LocalIndexService) {
    service
        .record_snapshot(&snapshot(json!({ "syncedAt": "2026-03-24T12:00:00.000Z", "folders": [], "emails": [], "folderStats": [] })))
        .unwrap();
}

#[test]
fn local_index_service_clear_refuses_a_mismatched_account_and_does_not_delete_another_accounts_index_p1()
 {
    let dir = temp_dir();
    let service_a = service_for(dir.path(), "accountA@example.com");
    service_a
        .record_snapshot(&snapshot(json!({
            "syncedAt": "2026-03-24T12:00:00.000Z",
            "folders": [{ "path": "INBOX", "name": "INBOX", "delimiter": "/", "specialUse": "\\Inbox", "listed": true,
                "subscribed": true, "flags": [], "messages": 1, "unseen": 1 }],
            "emails": [{
                "id": "INBOX::1", "uid": 1, "seq": 1, "folder": "INBOX", "messageId": "<m1@example.com>",
                "subject": "account A's only copy of this data", "from": [{ "address": "someone@example.com" }],
                "to": [{ "address": "accountA@example.com" }], "date": "2026-03-24T12:00:00.000Z",
                "internalDate": "2026-03-24T12:00:00.000Z", "isRead": false, "preview": "account A's only copy of this data",
            }],
            "folderStats": [{ "folder": "INBOX", "fetched": 1, "total": 1 }],
        })))
        .unwrap();

    let db = db_path(dir.path());
    assert!(
        db.exists(),
        "sanity check: account A's index file exists on disk"
    );

    // A fresh instance for account B, with clear() as the very first call: it must still refuse, not delete because
    // nothing else ran the identity check yet.
    let service_b = service_for(dir.path(), "accountB@example.com");
    let message = service_b.clear().unwrap_err().to_string();
    assert!(message.contains("accounta@example.com"), "{message}");
    assert!(message.contains("accountb@example.com"), "{message}");

    // The whole point: account A's index must still be there.
    assert!(db.exists(), "account A's index must NOT have been deleted");
    let results = service_a
        .search(&SearchEmailsInput {
            query: Some("only copy".into()),
            ..SearchEmailsInput::default()
        })
        .unwrap();
    assert_eq!(
        results.emails.len(),
        1,
        "account A's data must still be readable and intact"
    );
    service_a.close();
}

#[test]
fn local_index_service_clear_still_succeeds_for_the_matching_account() {
    let dir = temp_dir();
    let service_a = service_for(dir.path(), "accountA@example.com");
    empty_commit(&service_a);
    let db = db_path(dir.path());
    assert!(db.exists(), "sanity check: index file exists before clear");
    let result = service_a.clear().unwrap();
    assert!(result.removed);
    assert!(
        !db.exists(),
        "index file should be gone after a same-account clear()"
    );
}

#[test]
fn local_index_service_clear_also_deletes_the_semantic_sidecar_which_is_derived_from_mail() {
    let dir = temp_dir();
    let service_a = service_for(dir.path(), "accountA@example.com");
    empty_commit(&service_a);
    let sidecar = dir.path().join("mail-embeddings.bin");
    std::fs::write(&sidecar, "vectors").unwrap();
    service_a.clear().unwrap();
    assert!(
        !sidecar.exists(),
        "mail-embeddings.bin should be gone after clear()"
    );
}
