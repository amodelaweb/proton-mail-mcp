//! Undo of bulk operations (reference test/undo-journal, the bulk_move / bulk_update_flags / bulk_delete parts):
//! the journal a real bulk call writes, and `undo_journal` putting back only what happened, checked on the fake
//! Bridge's mailbox. apply_rules, list_plans and undo_plan's own argument checks belong to the rules and triage tools.
#![allow(clippy::unwrap_used)]

mod common;

use common::{Rig, account, config, runtime};
use pmb_core::helpers::create_email_id;
use pmb_core::types::{EmailAction, ProtonRuntimeConfig};
use pmb_mail::testing::fake_bridge::{FakeFolder, FakeMessage, MessageOptions, create_message};
use pmb_services::undo_journal::{JournalItem, JournalStatus, UndoTool};
use pmb_tools::undo::undo_journal;
use pmb_tools::{Bundle, Dispatcher};
use serde_json::{Value, json};

const OWNER: &str = "owner@example.com";

fn mail(uid: u32, subject: &str, flags: &[&str]) -> FakeMessage {
    create_message(
        uid,
        MessageOptions {
            subject: Some(subject.into()),
            flags: flags.iter().map(|f| (*f).to_owned()).collect(),
            ..MessageOptions::default()
        },
    )
}

fn folders() -> Vec<(String, FakeFolder)> {
    vec![
        (
            "INBOX".into(),
            FakeFolder::new(
                1,
                vec![
                    mail(1, "One", &[]),
                    mail(2, "Two", &["\\Flagged"]),
                    mail(3, "Three", &[]),
                    mail(4, "Four", &["\\Seen"]),
                ],
            ),
        ),
        ("Folders/Geek".into(), FakeFolder::new(2, Vec::new())),
        (
            "Archive".into(),
            FakeFolder::new(3, Vec::new()).special("\\Archive"),
        ),
        (
            "Trash".into(),
            FakeFolder::new(4, Vec::new()).special("\\Trash"),
        ),
    ]
}

async fn rig() -> Rig {
    Rig::start(vec![(OWNER, folders())]).await
}

fn bundle(dispatcher: &Dispatcher) -> Bundle {
    dispatcher.context().accounts.primary().clone()
}

fn id(folder: &str, uid: u32, validity: u32) -> String {
    create_email_id(folder, uid, Some(&validity.to_string()))
}

fn subjects(rig: &Rig, folder: &str) -> Vec<String> {
    let mut list: Vec<String> = rig.bridges[0]
        .folder(folder)
        .unwrap()
        .messages
        .iter()
        .map(|m| m.subject.clone())
        .collect();
    list.sort();
    list
}

fn flags_of(rig: &Rig, subject: &str) -> Vec<String> {
    let inbox = rig.bridges[0].folder("INBOX").unwrap();
    let mut flags = inbox
        .messages
        .iter()
        .find(|m| m.subject == subject)
        .unwrap()
        .flags
        .clone();
    flags.sort();
    flags
}

async fn bulk(rig: &Rig, tool: &str, args: Value) -> Value {
    let answer = rig.call(tool, args).await;
    assert!(!answer.error, "{tool}: {}", answer.text);
    answer.json.unwrap()
}

#[tokio::test]
async fn bulk_move_returns_an_undo_id_and_undo_puts_the_messages_back() {
    let rig = rig().await;
    let moved = bulk(
        &rig,
        "bulk_move",
        json!({ "emailIds": [id("INBOX", 1, 1), id("INBOX", 3, 1)], "targetFolder": "Archive" }),
    )
    .await;
    assert_eq!(moved["succeeded"], 2);
    let undo_id = moved["undoId"].as_str().unwrap().to_owned();
    assert!(
        undo_id.len() == 13
            && undo_id.starts_with("undo-")
            && undo_id[5..].chars().all(|c| c.is_ascii_hexdigit()),
        "{undo_id}"
    );
    assert!(moved["undoExpiresAt"].as_str().is_some());
    assert!(
        moved["results"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["targetEmailId"].as_str().unwrap().contains("Archive"))
    );
    assert_eq!(subjects(&rig, "INBOX"), ["Four", "Two"]);
    assert_eq!(subjects(&rig, "Archive"), ["One", "Three"]);

    let bundle = bundle(&rig.dispatcher);
    let back = undo_journal(&bundle, &undo_id, false).await.unwrap();
    assert_eq!(back.undone, 2);
    assert!(back.failed.is_empty());
    assert_eq!(back.status, JournalStatus::Undone);
    assert_eq!(subjects(&rig, "INBOX"), ["Four", "One", "Three", "Two"]);
    assert!(subjects(&rig, "Archive").is_empty());
    assert_eq!(flags_of(&rig, "Two"), ["\\Flagged"]);

    let again = undo_journal(&bundle, &undo_id, false).await.unwrap_err();
    assert!(again.to_string().contains("already undone"), "{again}");
}

#[tokio::test]
async fn a_message_that_moved_again_is_found_by_its_message_id() {
    let rig = rig().await;
    let moved = bulk(
        &rig,
        "bulk_move",
        json!({ "folder": "INBOX", "match": { "isRead": false }, "targetFolder": "Archive" }),
    )
    .await;
    assert_eq!(moved["succeeded"], 3);
    // Something gave the archived copies new UIDs: the recorded ids are stale.
    for message in &mut rig.bridges[0]
        .state()
        .folder_mut("Archive")
        .unwrap()
        .messages
    {
        message.uid += 100;
    }
    let back = undo_journal(
        &bundle(&rig.dispatcher),
        moved["undoId"].as_str().unwrap(),
        false,
    )
    .await
    .unwrap();
    assert_eq!(back.undone, 3, "{back:?}");
    assert_eq!(subjects(&rig, "INBOX"), ["Four", "One", "Three", "Two"]);
}

#[tokio::test]
async fn a_message_id_that_two_messages_share_is_not_guessed() {
    let rig = rig().await;
    let moved = bulk(
        &rig,
        "bulk_move",
        json!({ "emailIds": [id("INBOX", 1, 1)], "targetFolder": "Archive" }),
    )
    .await;
    {
        let mut state = rig.bridges[0].state();
        let archive = state.folder_mut("Archive").unwrap();
        archive.messages[0].uid += 100;
        let mut twin = archive.messages[0].clone();
        twin.uid += 1;
        twin.flags.clear();
        archive.messages.push(twin);
    }
    let back = undo_journal(
        &bundle(&rig.dispatcher),
        moved["undoId"].as_str().unwrap(),
        false,
    )
    .await
    .unwrap();
    assert_eq!(back.undone, 0);
    assert!(
        back.failed[0].error.contains("carry the same Message-ID"),
        "{back:?}"
    );
    assert_eq!(subjects(&rig, "INBOX"), ["Four", "Three", "Two"]);
}

#[tokio::test]
async fn bulk_update_flags_undo_restores_only_what_the_call_changed() {
    let rig = rig().await;
    let ids: Vec<String> = (1..=4).map(|uid| id("INBOX", uid, 1)).collect();
    let changed = bulk(
        &rig,
        "bulk_update_flags",
        json!({ "emailIds": ids, "flagsToAdd": ["\\Flagged"], "flagsToRemove": ["\\Seen"] }),
    )
    .await;
    assert_eq!(changed["succeeded"], 4);
    assert_eq!(flags_of(&rig, "One"), ["\\Flagged"]);
    assert_eq!(flags_of(&rig, "Four"), ["\\Flagged"]);

    let back = undo_journal(
        &bundle(&rig.dispatcher),
        changed["undoId"].as_str().unwrap(),
        false,
    )
    .await
    .unwrap();
    assert_eq!(back.undone, 3, "Two had nothing changed");
    assert_eq!(back.status, JournalStatus::Undone);
    assert!(flags_of(&rig, "One").is_empty());
    assert_eq!(flags_of(&rig, "Two"), ["\\Flagged"]);
    assert!(flags_of(&rig, "Three").is_empty());
    assert_eq!(flags_of(&rig, "Four"), ["\\Seen"]);
}

#[tokio::test]
async fn a_partly_failed_operation_journals_what_was_done_and_a_partial_undo_can_be_retried() {
    let rig = rig().await;
    let moved = bulk(
        &rig,
        "bulk_move",
        json!({ "emailIds": [id("INBOX", 1, 1), id("INBOX", 2, 1), id("INBOX", 999, 1)], "targetFolder": "Archive" }),
    )
    .await;
    assert_eq!(
        (moved["succeeded"].clone(), moved["failed"].clone()),
        (json!(2), json!(1))
    );
    let bundle = bundle(&rig.dispatcher);
    let journals = bundle.undo_journal.list().unwrap();
    assert_eq!(
        journals[0].items.len(),
        2,
        "the message that was never there is not journaled"
    );

    rig.bridges[0]
        .state()
        .folder_mut("Archive")
        .unwrap()
        .messages
        .retain(|m| m.subject != "One");
    let undo_id = moved["undoId"].as_str().unwrap();
    let partial = undo_journal(&bundle, undo_id, false).await.unwrap();
    assert_eq!(partial.undone, 1);
    assert_eq!(partial.failed.len(), 1);
    let error = partial.failed[0].error.to_lowercase();
    assert!(
        error.contains("no longer in archive") || error.contains("not found"),
        "{error}"
    );
    assert_eq!(partial.status, JournalStatus::Done);
    assert_eq!(subjects(&rig, "INBOX"), ["Four", "Three", "Two"]);

    let again = undo_journal(&bundle, undo_id, false).await.unwrap();
    assert_eq!(again.undone, 0);
    assert_eq!(again.failed.len(), 1);
}

#[tokio::test]
async fn undo_obeys_the_current_runtime_policy_and_can_be_retried() {
    let rig = rig().await;
    let moved = bulk(
        &rig,
        "bulk_move",
        json!({ "emailIds": [id("INBOX", 1, 1)], "targetFolder": "Archive" }),
    )
    .await;
    let undo_id = moved["undoId"].as_str().unwrap();
    // The same account and data directory, under another policy.
    let under = |runtime: ProtonRuntimeConfig| {
        let dir = rig.dirs[0].path().display().to_string();
        Dispatcher::new(config(
            vec![account(OWNER, rig.bridges[0].port, &dir)],
            runtime,
        ))
        .unwrap()
    };
    let archive_only = under(ProtonRuntimeConfig {
        allowed_actions: vec![EmailAction::Archive],
        ..runtime()
    });
    let refused = undo_journal(&bundle(&archive_only), undo_id, false)
        .await
        .unwrap();
    assert_eq!(refused.undone, 0);
    assert!(
        refused.failed[0]
            .error
            .contains("disabled by the current runtime policy")
    );
    assert_eq!(subjects(&rig, "Archive"), ["One"]);

    let read_only = under(ProtonRuntimeConfig {
        allowed_actions: vec![EmailAction::Move],
        read_only: true,
        ..runtime()
    });
    let refused = undo_journal(&bundle(&read_only), undo_id, false)
        .await
        .unwrap();
    assert!(refused.failed[0].error.contains("read-only"), "{refused:?}");

    let move_only = under(ProtonRuntimeConfig {
        allowed_actions: vec![EmailAction::Move],
        ..runtime()
    });
    assert_eq!(
        undo_journal(&bundle(&move_only), undo_id, false)
            .await
            .unwrap()
            .undone,
        1
    );
    assert!(subjects(&rig, "Archive").is_empty());
}

#[tokio::test]
async fn a_permanent_delete_is_journaled_as_irreversible() {
    let rig = rig().await;
    let deleted = bulk(
        &rig,
        "bulk_delete",
        json!({ "emailIds": [id("INBOX", 3, 1)], "permanent": true }),
    )
    .await;
    assert_eq!(deleted["succeeded"], 1);
    assert!(deleted["undoId"].as_str().is_some());
    assert!(
        deleted["undoNote"]
            .as_str()
            .unwrap()
            .contains("cannot be undone")
    );
    assert_eq!(subjects(&rig, "INBOX"), ["Four", "One", "Two"]);
    let refused = undo_journal(
        &bundle(&rig.dispatcher),
        deleted["undoId"].as_str().unwrap(),
        false,
    )
    .await
    .unwrap_err();
    assert!(
        refused
            .to_string()
            .contains("cannot be undone: permanently deleted"),
        "{refused}"
    );
    assert!(subjects(&rig, "Trash").is_empty());

    // A delete to Trash keeps no journal: Trash itself is the way back.
    let trashed = bulk(
        &rig,
        "bulk_delete",
        json!({ "emailIds": [id("INBOX", 1, 1)] }),
    )
    .await;
    assert!(trashed.get("undoId").is_none());
    assert_eq!(subjects(&rig, "Trash"), ["One"]);
}

#[tokio::test]
async fn a_dry_run_writes_no_journal() {
    let rig = rig().await;
    let preview = bulk(
        &rig,
        "bulk_move",
        json!({ "emailIds": [id("INBOX", 1, 1)], "targetFolder": "Archive", "dryRun": true }),
    )
    .await;
    assert!(preview.get("undoId").is_none());
    assert!(
        bundle(&rig.dispatcher)
            .undo_journal
            .list()
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn an_expired_or_unfinished_journal_is_refused() {
    let rig = rig().await;
    let moved = bulk(
        &rig,
        "bulk_move",
        json!({ "emailIds": [id("INBOX", 1, 1)], "targetFolder": "Archive" }),
    )
    .await;
    let file = rig.dirs[0].path().join("undo-journals.json");
    let mut state: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    let old = chrono::Utc::now() - chrono::Duration::days(8);
    state["journals"][0]["createdAt"] = json!(pmb_core::js::iso_string(old));
    std::fs::write(&file, state.to_string()).unwrap();
    let bundle = bundle(&rig.dispatcher);
    let expired = undo_journal(&bundle, moved["undoId"].as_str().unwrap(), false)
        .await
        .unwrap_err();
    assert!(expired.to_string().contains("expired"), "{expired}");
    assert_eq!(subjects(&rig, "Archive"), ["One"]);

    let pending = bundle
        .undo_journal
        .begin(
            UndoTool::BulkMove,
            vec![JournalItem {
                email_id: id("INBOX", 3, 1),
                folder: "INBOX".into(),
                ..JournalItem::default()
            }],
            None,
            chrono::Utc::now(),
        )
        .unwrap();
    let unfinished = undo_journal(&bundle, &pending.id, false).await.unwrap_err();
    assert!(
        unfinished.to_string().contains("never finished"),
        "{unfinished}"
    );
    let unknown = undo_journal(&bundle, "undo-00000000", false)
        .await
        .unwrap_err();
    assert!(unknown.to_string().contains("No undo journal"), "{unknown}");
}
