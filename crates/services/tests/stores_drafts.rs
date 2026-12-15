//! Ported from draft-store, draft-body-edits, json-store-read-errors, own-record-lookup, account-identity and
//! crash-and-multiprocess (.test.mjs): the parts that exercise DraftStoreService.
#![cfg(unix)]
#![allow(clippy::unwrap_used)]

mod stores_common;

use std::sync::{Arc, Barrier, Mutex, mpsc};
use std::thread;
use std::time::Duration;

use pmb_core::types::{DraftSendResult, DraftStatus, RemoteDraftRef, RemoteSyncState};
use pmb_services::draft_store::{
    CreateDraftInput, DraftPatch, DraftStoreService, draft_sync_fingerprint,
};
use serde_json::{Value, json};
use stores_common::*;

fn input(subject: &str, body: &str, to: &str) -> CreateDraftInput {
    CreateDraftInput {
        subject: subject.into(),
        body: body.into(),
        to: vec![to.into()],
        ..CreateDraftInput::default()
    }
}

fn subject(text: &str) -> DraftPatch {
    DraftPatch {
        subject: Some(text.into()),
        ..DraftPatch::default()
    }
}

fn sent(message_id: &str) -> DraftSendResult {
    DraftSendResult {
        message_id: Some(message_id.into()),
        accepted: vec!["a@example.com".into()],
        rejected: vec![],
        response: "250 OK".into(),
    }
}

fn remote_ref() -> RemoteDraftRef {
    RemoteDraftRef {
        folder: "Drafts".into(),
        uid: None,
        email_id: Some("Drafts::1".into()),
        message_id: None,
        synced_at: pmb_core::js::now_iso(),
        stale_draft_cleanup_error: None,
    }
}

#[test]
fn two_instances_on_one_data_dir_do_not_lose_each_others_writes() {
    let dir = tempfile::tempdir().unwrap();
    let config = owner(dir.path());
    thread::scope(|scope| {
        for (name, to) in [("from-a", "a@example.com"), ("from-b", "b@example.com")] {
            let config = config.clone();
            scope.spawn(move || {
                DraftStoreService::new(&config)
                    .create_draft(input(name, "b", to))
                    .unwrap()
            });
        }
    });
    let mut subjects: Vec<String> = DraftStoreService::new(&config)
        .list_drafts(false)
        .unwrap()
        .into_iter()
        .map(|d| d.subject)
        .collect();
    subjects.sort();
    assert_eq!(subjects, ["from-a", "from-b"]);
}

#[test]
fn concurrent_draft_creation_is_serialized() {
    let dir = tempfile::tempdir().unwrap();
    let store = DraftStoreService::new(&owner(dir.path()));
    thread::scope(|scope| {
        for index in 0..10 {
            let store = &store;
            scope.spawn(move || {
                store
                    .create_draft(input(
                        &format!("Draft {index}"),
                        &format!("Body {index}"),
                        &format!("recipient-{index}@example.com"),
                    ))
                    .unwrap()
            });
        }
    });
    let drafts = store.list_drafts(false).unwrap();
    assert_eq!(drafts.len(), 10);
    let ids: std::collections::HashSet<_> = drafts.iter().map(|d| d.id.clone()).collect();
    assert_eq!(ids.len(), 10);
}

#[test]
fn an_old_sent_draft_is_pruned_on_the_next_write_but_recent_and_active_ones_stay() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("drafts.json");
    let store = DraftStoreService::new(&owner(dir.path()));
    let old_sent = store
        .create_draft(input("old-sent", "b", "a@example.com"))
        .unwrap();
    store
        .mark_sent(&old_sent.id, sent("<old@example.com>"))
        .unwrap();
    let recent_sent = store
        .create_draft(input("recent-sent", "b", "a@example.com"))
        .unwrap();
    store
        .mark_sent(&recent_sent.id, sent("<recent@example.com>"))
        .unwrap();
    let active = store
        .create_draft(input("active", "b", "a@example.com"))
        .unwrap();

    let mut raw: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let old = chrono::Utc::now() - chrono::Duration::days(31);
    raw["drafts"][&old_sent.id]["sentAt"] = json!(pmb_core::js::iso_string(old));
    std::fs::write(&path, serde_json::to_string_pretty(&raw).unwrap()).unwrap();

    store
        .update_draft(&active.id, subject("active-updated"))
        .unwrap();
    let mut ids: Vec<String> = store
        .list_drafts(true)
        .unwrap()
        .into_iter()
        .map(|d| d.id)
        .collect();
    ids.sort();
    let mut expected = vec![active.id, recent_sent.id];
    expected.sort();
    assert_eq!(ids, expected);
}

#[test]
fn update_drops_synced_state_on_a_local_edit_but_keeps_the_remote_ref() {
    let dir = tempfile::tempdir().unwrap();
    let store = DraftStoreService::new(&owner(dir.path()));
    let draft = store
        .create_draft(input("Before", "b", "a@example.com"))
        .unwrap();
    store
        .mark_remote_synced(&draft.id, remote_ref(), None)
        .unwrap();
    assert_eq!(
        store.get_draft(&draft.id).unwrap().remote_sync_state,
        RemoteSyncState::Synced
    );
    let edited = store.update_draft(&draft.id, subject("After")).unwrap();
    assert_eq!(edited.remote_sync_state, RemoteSyncState::LocalOnly);
    assert_eq!(
        edited.remote_draft.unwrap().email_id.as_deref(),
        Some("Drafts::1")
    );
}

#[test]
fn update_leaves_sync_failed_as_sync_failed() {
    let dir = tempfile::tempdir().unwrap();
    let store = DraftStoreService::new(&owner(dir.path()));
    let draft = store
        .create_draft(input("S", "b", "a@example.com"))
        .unwrap();
    store.mark_remote_sync_error(&draft.id, "boom").unwrap();
    let edited = store.update_draft(&draft.id, subject("S2")).unwrap();
    assert_eq!(edited.remote_sync_state, RemoteSyncState::SyncFailed);
}

#[test]
fn mark_remote_synced_does_not_mark_a_newer_local_edit_as_synced() {
    let dir = tempfile::tempdir().unwrap();
    let store = DraftStoreService::new(&owner(dir.path()));
    let draft = store
        .create_draft(input("Version A", "b", "a@example.com"))
        .unwrap();
    let fingerprint_a = draft_sync_fingerprint(&store.get_draft(&draft.id).unwrap());
    store.update_draft(&draft.id, subject("Version B")).unwrap();
    let result = store
        .mark_remote_synced(&draft.id, remote_ref(), Some(&fingerprint_a))
        .unwrap();
    assert_eq!(result.subject, "Version B");
    assert_eq!(result.remote_sync_state, RemoteSyncState::LocalOnly);
    assert_eq!(
        result.remote_draft.unwrap().email_id.as_deref(),
        Some("Drafts::1")
    );
}

#[test]
fn mark_remote_synced_marks_a_current_upload_and_downgrades_a_stale_late_finish() {
    let dir = tempfile::tempdir().unwrap();
    let store = DraftStoreService::new(&owner(dir.path()));
    let draft = store
        .create_draft(input("A", "b", "a@example.com"))
        .unwrap();
    let fp_a = draft_sync_fingerprint(&store.get_draft(&draft.id).unwrap());
    store.update_draft(&draft.id, subject("B")).unwrap();
    let fp_b = draft_sync_fingerprint(&store.get_draft(&draft.id).unwrap());
    let state = |fp: &str| {
        store
            .mark_remote_synced(&draft.id, remote_ref(), Some(fp))
            .unwrap()
            .remote_sync_state
    };
    assert_eq!(state(&fp_b), RemoteSyncState::Synced);
    assert_eq!(state(&fp_a), RemoteSyncState::LocalOnly);
}

#[test]
fn a_draft_being_sent_cannot_be_edited_until_the_send_fails() {
    let dir = tempfile::tempdir().unwrap();
    let store = DraftStoreService::new(&owner(dir.path()));
    let draft = store
        .create_draft(input("A", "b", "a@example.com"))
        .unwrap();
    store.claim_for_sending(&draft.id).unwrap();
    let error = store
        .update_draft(&draft.id, subject("B"))
        .unwrap_err()
        .to_string();
    assert!(error.contains("being sent"), "{error}");
    assert_eq!(store.get_draft(&draft.id).unwrap().subject, "A");
    let again = store.claim_for_sending(&draft.id).unwrap_err().to_string();
    assert_eq!(
        again,
        format!("Draft {} is not sendable (status: sending)", draft.id)
    );
    store.revert_sending(&draft.id).unwrap();
    assert_eq!(
        store.update_draft(&draft.id, subject("B")).unwrap().subject,
        "B"
    );
}

#[test]
fn draft_sync_lock_serializes_one_draft_and_lets_different_drafts_overlap() {
    let dir = tempfile::tempdir().unwrap();
    let store = DraftStoreService::new(&owner(dir.path()));
    let events = Mutex::new(Vec::new());
    let start = Barrier::new(2);
    thread::scope(|scope| {
        for (label, ms) in [("a", 300), ("b", 1)] {
            let (store, events, start) = (&store, &events, &start);
            scope.spawn(move || {
                if label == "b" {
                    start.wait();
                    thread::sleep(Duration::from_millis(50));
                }
                store
                    .with_draft_sync_lock("d1", || {
                        if label == "a" {
                            start.wait();
                        }
                        events.lock().unwrap().push(format!("{label}:start"));
                        thread::sleep(Duration::from_millis(ms));
                        events.lock().unwrap().push(format!("{label}:end"));
                        Ok(())
                    })
                    .unwrap();
            });
        }
    });
    assert_eq!(
        *events.lock().unwrap(),
        ["a:start", "a:end", "b:start", "b:end"]
    );

    // d1's job only finishes once d2's job has started: deadlocks (and fails) if one draft blocks another.
    let (started_tx, started_rx) = mpsc::channel();
    thread::scope(|scope| {
        let store = &store;
        let first = scope.spawn(move || {
            store.with_draft_sync_lock("d1", || {
                started_rx
                    .recv_timeout(Duration::from_secs(3))
                    .map_err(|_| pmb_services::ServiceError::message("d2 was blocked by d1"))
            })
        });
        thread::sleep(Duration::from_millis(50));
        store
            .with_draft_sync_lock("d2", || {
                started_tx.send(()).unwrap();
                Ok(())
            })
            .unwrap();
        first.join().unwrap().unwrap();
    });
}

#[test]
fn two_syncs_of_the_same_draft_at_once_produce_one_remote_copy() {
    // crash-and-multiprocess: the sync that comes second sees the remote ref the first one stored.
    let dir = tempfile::tempdir().unwrap();
    let config = owner(dir.path());
    let draft = DraftStoreService::new(&config)
        .create_draft(input("S", "b", "x@example.com"))
        .unwrap();
    let log = Arc::new(Mutex::new(Vec::new()));
    thread::scope(|scope| {
        for tag in ["p1", "p2"] {
            let (config, log, id) = (config.clone(), log.clone(), draft.id.clone());
            scope.spawn(move || {
                let store = DraftStoreService::new(&config);
                store
                    .with_draft_sync_lock(&id, || {
                        let current = store.get_draft(&id)?;
                        let kind = if current.remote_draft.is_some() {
                            "update"
                        } else {
                            "append"
                        };
                        log.lock().unwrap().push(format!("{tag}:{kind}:start"));
                        thread::sleep(Duration::from_millis(100));
                        store.mark_remote_synced(&id, remote_ref(), None)?;
                        log.lock().unwrap().push(format!("{tag}:{kind}:end"));
                        Ok(())
                    })
                    .unwrap();
            });
        }
    });
    let lines = log.lock().unwrap().clone();
    assert_eq!(
        lines.iter().filter(|l| l.contains(":append:start")).count(),
        1,
        "{lines:?}"
    );
    assert_eq!(lines.len(), 4);
    assert!(lines[0].ends_with(":start") && lines[1].ends_with(":end"));
    assert!(lines[2].ends_with(":start") && lines[3].ends_with(":end"));
}

#[test]
fn an_unreadable_drafts_json_is_an_error_not_an_empty_store() {
    let dir = tempfile::tempdir().unwrap();
    let store = DraftStoreService::new(&owner(dir.path()));
    std::fs::create_dir(dir.path().join("drafts.json")).unwrap();
    assert!(store.list_drafts(false).is_err());
    assert!(
        store
            .create_draft(input("s", "b", "a@example.com"))
            .is_err()
    );
}

#[test]
fn a_file_that_cannot_be_read_is_an_error_and_is_left_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("drafts.json");
    let valid = r#"{"version":1,"drafts":{}}"#;
    std::fs::write(&path, valid).unwrap();
    if !make_unreadable(&path) {
        return; // needs a non-root user
    }
    let error = DraftStoreService::new(&owner(dir.path()))
        .list_drafts(false)
        .unwrap_err();
    make_readable(&path);
    assert!(is_permission_denied(&error), "{error:?}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), valid);
    assert!(!files(dir.path()).iter().any(|f| f.contains(".corrupt")));
}

#[test]
fn invalid_json_is_backed_up_and_a_second_corruption_keeps_the_first_backup() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("drafts.json");
    std::fs::write(&path, "{first").unwrap();
    assert!(
        DraftStoreService::new(&owner(dir.path()))
            .list_drafts(false)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("drafts.json.corrupt")).unwrap(),
        "{first"
    );
    std::fs::write(&path, "{second").unwrap();
    DraftStoreService::new(&owner(dir.path()))
        .list_drafts(false)
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.path().join("drafts.json.corrupt")).unwrap(),
        "{first"
    );
    let extra: Vec<String> = files(dir.path())
        .into_iter()
        .filter(|f| f.starts_with("drafts.json.corrupt-"))
        .collect();
    assert_eq!(extra.len(), 1);
    assert_eq!(
        std::fs::read_to_string(dir.path().join(&extra[0])).unwrap(),
        "{second"
    );
}

#[test]
fn a_missing_file_is_an_empty_store() {
    let dir = tempfile::tempdir().unwrap();
    assert!(
        DraftStoreService::new(&owner(dir.path()))
            .list_drafts(false)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_sent_draft_cannot_be_edited_afterwards() {
    let dir = tempfile::tempdir().unwrap();
    let store = DraftStoreService::new(&owner(dir.path()));
    let draft = store
        .create_draft(input("s", "original", "a@example.com"))
        .unwrap();
    store.claim_for_sending(&draft.id).unwrap();
    let marked = store.mark_sent(&draft.id, sent("<m@example.com>")).unwrap();
    assert_eq!(marked.status, DraftStatus::Sent);
    assert_eq!(marked.sent_at.as_deref(), Some(marked.updated_at.as_str()));
    let patch = DraftPatch {
        body: Some("edited after send".into()),
        ..DraftPatch::default()
    };
    let error = store
        .update_draft(&draft.id, patch)
        .unwrap_err()
        .to_string();
    assert!(error.contains("already been sent"), "{error}");
    assert_eq!(store.get_draft(&draft.id).unwrap().body, "original");
}

#[test]
fn concurrent_body_edits_of_different_fragments_both_land() {
    let dir = tempfile::tempdir().unwrap();
    let store = DraftStoreService::new(&owner(dir.path()));
    let draft = store
        .create_draft(input(
            "S",
            "First sentence. Second sentence. Third sentence.",
            "a@example.com",
        ))
        .unwrap();
    let edit = |find: &str, replace: &str| DraftPatch {
        body_edits: Some(json!([{ "find": find, "replace": replace }])),
        ..DraftPatch::default()
    };
    thread::scope(|scope| {
        for (find, replace) in [("First", "1st"), ("Third", "3rd")] {
            let (store, id, patch) = (&store, &draft.id, edit(find, replace));
            scope.spawn(move || store.update_draft(id, patch).unwrap());
        }
    });
    let expected = "1st sentence. Second sentence. 3rd sentence.";
    assert_eq!(store.get_draft(&draft.id).unwrap().body, expected);
    let error = store
        .update_draft(&draft.id, edit("First", "x"))
        .unwrap_err()
        .to_string();
    assert!(error.contains("not found"), "{error}");
    assert_eq!(store.get_draft(&draft.id).unwrap().body, expected);
}

#[test]
fn an_inherited_name_is_not_a_draft() {
    let dir = tempfile::tempdir().unwrap();
    let store = DraftStoreService::new(&config(dir.path(), "o@example.com"));
    let draft = store
        .create_draft(input("s", "b", "x@example.com"))
        .unwrap();
    assert_eq!(store.get_draft(&draft.id).unwrap().subject, "s");
    for key in [
        "constructor",
        "__proto__",
        "toString",
        "hasOwnProperty",
        "valueOf",
    ] {
        let error = store.get_draft(key).unwrap_err().to_string();
        assert_eq!(error, format!("Draft not found for id {key}"));
    }
}

#[test]
fn clear_refuses_a_mismatched_account_and_keeps_its_drafts() {
    let dir = tempfile::tempdir().unwrap();
    let drafts_a = DraftStoreService::new(&config(dir.path(), "accountA@example.com"));
    drafts_a
        .create_draft(CreateDraftInput {
            subject: "account A's private draft".into(),
            body: "test body".into(),
            ..CreateDraftInput::default()
        })
        .unwrap();
    let path = dir.path().join("drafts.json");
    assert!(path.exists());
    let error = DraftStoreService::new(&config(dir.path(), "accountB@example.com"))
        .clear()
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("accounta@example.com") && error.contains("accountb@example.com"),
        "{error}"
    );
    assert!(path.exists());
    let drafts = drafts_a.list_drafts(false).unwrap();
    assert_eq!(drafts.len(), 1);
    assert_eq!(drafts[0].subject, "account A's private draft");
}

#[test]
fn clear_succeeds_for_the_matching_account() {
    let dir = tempfile::tempdir().unwrap();
    let drafts = DraftStoreService::new(&config(dir.path(), "accountA@example.com"));
    drafts
        .create_draft(input("will be cleared", "test body", "a@example.com"))
        .unwrap();
    let path = dir.path().join("drafts.json");
    assert!(path.exists());
    assert!(drafts.clear().unwrap().removed);
    assert!(!path.exists());
    assert!(!drafts.clear().unwrap().removed);
}

#[test]
fn a_store_written_by_the_reference_reads_and_keeps_its_layout() {
    // A record missing fields the reference fills on load, and a top-level key this version does not know.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("drafts.json");
    std::fs::write(
        &path,
        r#"{"version":1,"updatedAt":"2026-01-01T00:00:00.000Z","drafts":{"d1":{"id":"d1","status":"draft","mode":"reply","createdAt":"2026-01-01T00:00:00.000Z","updatedAt":"2026-01-01T00:00:00.000Z","subject":"Hi","body":"b","isHtml":false,"futureField":7}},"extra":true}"#,
    )
    .unwrap();
    let store = DraftStoreService::new(&owner(dir.path()));
    let draft = store.get_draft("d1").unwrap();
    assert!(
        draft.draft_message_id.starts_with("<draft-")
            && draft.draft_message_id.ends_with("@example.com>")
    );
    assert_eq!(draft.remote_sync_state, RemoteSyncState::LocalOnly);
    assert!(draft.to.is_empty() && draft.attachments.is_empty());
    store
        .create_draft(input("new", "b", "a@example.com"))
        .unwrap();
    let raw: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let keys: Vec<&String> = raw.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["version", "updatedAt", "drafts", "extra"]);
    assert_eq!(raw["drafts"]["d1"]["futureField"], 7);
    assert_eq!(raw["drafts"]["d1"]["mode"], "reply");
}
