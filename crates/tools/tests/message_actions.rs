//! The message action tools against fake Bridges (reference test/batch-email-action-limit, bulk-expected-count,
//! flag-tool-action-policy, move-to-trash-policy, audit-restore, multi-account-bulk, prefixed-target-id,
//! dry-run-confirmation delete part, argument-coercion tool parts, uid-validity bulk_delete mix, tool-errors bulk
//! routing parts).
#![allow(clippy::unwrap_used)]

mod common;

use common::{Rig, inbox, message, runtime};
use pmb_core::helpers::create_email_id;
use pmb_core::types::{EmailAction, ProtonRuntimeConfig};
use pmb_mail::testing::fake_bridge::{FakeFolder, MessageOptions, create_message};
use serde_json::{Value, json};

const OWNER: &str = "owner@example.com";
const WORK: &str = "work@example.com";

fn allowing(actions: &[EmailAction]) -> ProtonRuntimeConfig {
    ProtonRuntimeConfig {
        allowed_actions: actions.to_vec(),
        ..runtime()
    }
}

fn id(folder: &str, uid: u32, validity: u32) -> String {
    create_email_id(folder, uid, Some(&validity.to_string()))
}

fn unread(uid: u32) -> pmb_mail::testing::fake_bridge::FakeMessage {
    create_message(uid, MessageOptions::default())
}

/// INBOX (validity 7) with 1-3 unread and 4 read, an Archive and a Trash.
fn counted() -> Vec<(String, FakeFolder)> {
    let mut read = unread(4);
    read.flags.push("\\Seen".into());
    vec![
        (
            "INBOX".into(),
            FakeFolder::new(7, vec![unread(1), unread(2), unread(3), read]),
        ),
        ("Archive".into(), FakeFolder::new(8, Vec::new())),
        (
            "Trash".into(),
            FakeFolder::new(9, Vec::new()).special("\\Trash"),
        ),
    ]
}

/// Folders whose role is not in their name, ordinary folders named like a role, and the usual roles.
fn roles() -> Vec<(String, FakeFolder)> {
    let one = || vec![message(1, "One", "a@x.com")];
    vec![
        ("INBOX".into(), FakeFolder::new(1, one()).special("\\Inbox")),
        (
            "Papierkorb".into(),
            FakeFolder::new(2, one()).special("\\Trash"),
        ),
        (
            "Archiv".into(),
            FakeFolder::new(3, one()).special("\\Archive"),
        ),
        (
            "Spamowe".into(),
            FakeFolder::new(4, one()).special("\\Junk"),
        ),
        ("Folders/Trash".into(), FakeFolder::new(5, one())),
        ("Folders/Receipts".into(), FakeFolder::new(6, Vec::new())),
        ("Folders/Hidden".into(), FakeFolder::new(7, Vec::new())),
        ("Sent".into(), FakeFolder::new(8, one()).special("\\Sent")),
    ]
}

fn uids(rig: &Rig, account: usize, folder: &str) -> Vec<u32> {
    let mut uids: Vec<u32> = rig.bridges[account]
        .folder(folder)
        .map(|f| f.messages.iter().map(|m| m.uid).collect())
        .unwrap_or_default();
    uids.sort_unstable();
    uids
}

fn count(rig: &Rig, account: usize, folder: &str) -> usize {
    rig.bridges[account]
        .folder(folder)
        .map_or(0, |f| f.messages.len())
}

fn flagged(rig: &Rig) -> usize {
    rig.bridges[0]
        .folder("INBOX")
        .unwrap()
        .messages
        .iter()
        .filter(|m| m.has_flag("\\Flagged"))
        .count()
}

/// Commands that change a mailbox.
fn writes(rig: &Rig, account: usize) -> Vec<String> {
    rig.commands(
        account,
        &[
            "UID MOVE",
            "UID STORE",
            "UID COPY",
            "UID EXPUNGE",
            "EXPUNGE",
            "APPEND",
        ],
    )
}

// ---- batch-email-action-limit ------------------------------------------------------------------------------------

#[tokio::test]
async fn batch_email_action_refuses_more_ids_than_the_limit_before_any_change() {
    let rig = Rig::start(vec![(OWNER, counted())]).await;
    let many: Vec<String> = (1..=501).map(|uid| id("INBOX", uid, 7)).collect();
    let answer = rig
        .call(
            "batch_email_action",
            json!({ "emailIds": many, "action": "mark_read" }),
        )
        .await;
    assert!(
        answer.error && answer.text.contains("exceeds limit 500"),
        "{}",
        answer.text
    );
    let three: Vec<String> = (1..=3).map(|uid| id("INBOX", uid, 7)).collect();
    let answer = rig
        .call(
            "batch_email_action",
            json!({ "emailIds": three, "action": "mark_read", "maxBatchSize": 2 }),
        )
        .await;
    assert!(
        answer.error && answer.text.contains("Batch size 3 exceeds limit 2"),
        "{}",
        answer.text
    );
    assert!(writes(&rig, 0).is_empty());

    let answer = rig
        .call(
            "batch_email_action",
            json!({ "emailIds": three, "action": "mark_read" }),
        )
        .await;
    assert!(!answer.error, "{}", answer.text);
    let body = answer.json.unwrap();
    assert_eq!(
        (body["total"].clone(), body["succeeded"].clone()),
        (json!(3), json!(3))
    );
    let ids: Vec<&str> = body["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["emailId"].as_str().unwrap())
        .collect();
    assert_eq!(ids, three.iter().map(String::as_str).collect::<Vec<_>>());
    assert!(body.get("notAttempted").is_none());
    let read = rig.bridges[0].folder("INBOX").unwrap();
    assert!(read.messages.iter().all(|m| m.has_flag("\\Seen")));
}

async fn thread_rig() -> (Rig, String) {
    let first = message(1, "Plan", "a@x.com");
    let reply = create_message(
        2,
        MessageOptions {
            subject: Some("Re: Plan".into()),
            from: Some("b@x.com".into()),
            headers: vec![
                ("In-Reply-To".into(), first.message_id.clone()),
                ("References".into(), first.message_id.clone()),
            ],
            ..MessageOptions::default()
        },
    );
    let rig = Rig::start(vec![(OWNER, inbox(vec![first, reply]))]).await;
    let threads = rig.call("get_threads", json!({})).await.json.unwrap();
    let thread = threads["threads"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["messageCount"] == 2)
        .unwrap_or_else(|| panic!("no two-message thread: {threads}"))
        .clone();
    (rig, thread["id"].as_str().unwrap().to_owned())
}

#[tokio::test]
async fn apply_thread_action_honours_the_batch_limit_and_runs_within_it() {
    let (rig, thread_id) = thread_rig().await;
    let refused = rig
        .call(
            "apply_thread_action",
            json!({ "threadId": thread_id, "action": "star", "maxBatchSize": 1 }),
        )
        .await;
    assert!(
        refused.error && refused.text.contains("Batch size 2 exceeds limit 1"),
        "{}",
        refused.text
    );
    assert!(writes(&rig, 0).is_empty());

    let preview = rig
        .call(
            "apply_thread_action",
            json!({ "threadId": thread_id, "action": "move", "targetFolder": "Trash", "dryRun": true }),
        )
        .await;
    assert!(!preview.error, "{}", preview.text);
    let body = preview.json.unwrap();
    assert_eq!(body["threadId"], thread_id.as_str());
    assert_eq!(body["dryRun"], true);
    assert_eq!(body["results"][0]["result"]["previewOnly"], true);
    assert_eq!(body["results"][0]["result"]["targetFolder"], "Trash");
    assert!(writes(&rig, 0).is_empty(), "a preview changes nothing");

    let done = rig
        .call(
            "apply_thread_action",
            json!({ "threadId": thread_id, "action": "star" }),
        )
        .await;
    assert!(!done.error, "{}", done.text);
    let body = done.json.unwrap();
    assert_eq!(
        (body["total"].clone(), body["succeeded"].clone()),
        (json!(2), json!(2))
    );
    assert_eq!(body["unreadOnly"], false);
    assert_eq!(flagged(&rig), 2);
    // The thread is cited first.
    assert!(
        done.raw["content"][1]["uri"]
            .as_str()
            .unwrap()
            .contains("thread")
    );
}

// ---- bulk-expected-count -----------------------------------------------------------------------------------------

fn bulk_extra(tool: &str) -> Value {
    match tool {
        "bulk_move" => json!({ "targetFolder": "Archive" }),
        "bulk_delete" => json!({ "permanent": true }),
        _ => json!({ "flagsToAdd": ["\\Flagged"] }),
    }
}

fn bulk_args(tool: &str, extra: Value) -> Value {
    let mut args = json!({ "folder": "INBOX", "match": { "isRead": false } });
    for source in [bulk_extra(tool), extra] {
        for (key, value) in source.as_object().unwrap() {
            args[key] = value.clone();
        }
    }
    args
}

#[tokio::test]
async fn a_wrong_expected_count_is_refused_and_the_mailbox_is_unchanged() {
    for tool in ["bulk_move", "bulk_delete", "bulk_update_flags"] {
        let rig = Rig::start(vec![(OWNER, counted())]).await;
        let answer = rig
            .call(tool, bulk_args(tool, json!({ "expectedCount": 2 })))
            .await;
        assert!(answer.error, "{tool}");
        assert!(
            answer
                .text
                .contains("matched 3 messages (0 not found), expected 2; nothing was changed. Run dryRun again."),
            "{tool}: {}",
            answer.text
        );
        assert_eq!(uids(&rig, 0, "INBOX"), vec![1, 2, 3, 4]);
        assert_eq!(flagged(&rig), 0);

        // An invalid count is refused the same way.
        for bad in [json!(-1), json!(1.5), json!("3"), json!(true), json!({})] {
            let answer = rig
                .call(tool, bulk_args(tool, json!({ "expectedCount": bad })))
                .await;
            assert!(
                answer.error
                    && answer
                        .text
                        .contains("expectedCount must be a non-negative integer"),
                "{tool} {bad}: {}",
                answer.text
            );
        }
        // A dry run with a wrong count reports the total.
        let preview = rig
            .call(
                tool,
                bulk_args(tool, json!({ "expectedCount": 99, "dryRun": true })),
            )
            .await;
        assert!(!preview.error, "{}", preview.text);
        assert_eq!(preview.json.unwrap()["total"], 3);
        assert_eq!(uids(&rig, 0, "INBOX"), vec![1, 2, 3, 4]);
    }
}

#[tokio::test]
async fn a_matching_or_absent_expected_count_runs() {
    for tool in ["bulk_move", "bulk_delete", "bulk_update_flags"] {
        for extra in [json!({ "expectedCount": 3 }), json!({})] {
            let rig = Rig::start(vec![(OWNER, counted())]).await;
            let answer = rig.call(tool, bulk_args(tool, extra)).await;
            assert!(!answer.error, "{tool}: {}", answer.text);
            if tool == "bulk_update_flags" {
                assert_eq!(flagged(&rig), 3);
            } else {
                assert_eq!(uids(&rig, 0, "INBOX"), vec![4]);
            }
        }
    }
}

#[tokio::test]
async fn bulk_update_labels_checks_the_expected_count_too() {
    let rig = Rig::start(vec![(OWNER, counted())]).await;
    let args = |extra: Value| {
        let mut args = json!({ "folder": "INBOX", "match": { "isRead": false }, "labelsToAdd": ["Labels/Work"] });
        for (key, value) in extra.as_object().unwrap() {
            args[key] = value.clone();
        }
        args
    };
    let wrong = rig
        .call("bulk_update_labels", args(json!({ "expectedCount": 0 })))
        .await;
    assert!(
        wrong
            .text
            .contains("matched 3 messages (0 not found), expected 0; nothing was changed"),
        "{}",
        wrong.text
    );
    let bad = rig
        .call("bulk_update_labels", args(json!({ "expectedCount": -2 })))
        .await;
    assert!(bad.text.contains("non-negative integer"), "{}", bad.text);
    let preview = rig
        .call(
            "bulk_update_labels",
            args(json!({ "expectedCount": 99, "dryRun": true })),
        )
        .await;
    assert_eq!(preview.json.unwrap()["total"], 3);
    assert_eq!(uids(&rig, 0, "INBOX"), vec![1, 2, 3, 4]);
    assert!(writes(&rig, 0).is_empty());
}

#[tokio::test]
async fn expected_count_counts_resolved_and_not_found_ids() {
    let rig = Rig::start(vec![(OWNER, counted())]).await;
    let two = vec![id("INBOX", 1, 7), id("INBOX", 2, 7)];
    let answer = rig
        .call(
            "bulk_move",
            json!({ "emailIds": two, "targetFolder": "Archive", "expectedCount": 5 }),
        )
        .await;
    assert!(
        answer
            .text
            .contains("matched 2 messages (0 not found), expected 5; nothing was changed"),
        "{}",
        answer.text
    );

    let ids = vec![id("INBOX", 1, 7), id("INBOX", 2, 7), "garbage".to_owned()];
    let preview = rig
        .call(
            "bulk_move",
            json!({ "emailIds": ids, "targetFolder": "Archive", "dryRun": true }),
        )
        .await
        .json
        .unwrap();
    assert_eq!(
        (preview["total"].clone(), preview["notFound"].clone()),
        (json!(3), json!(1))
    );
    let wrong = rig
        .call(
            "bulk_move",
            json!({ "emailIds": ids, "targetFolder": "Archive", "expectedCount": 2 }),
        )
        .await;
    assert!(
        wrong
            .text
            .contains("matched 3 messages (1 not found), expected 2; nothing was changed"),
        "{}",
        wrong.text
    );
    assert_eq!(uids(&rig, 0, "INBOX"), vec![1, 2, 3, 4]);
    let done = rig
        .call(
            "bulk_move",
            json!({ "emailIds": ids, "targetFolder": "Archive", "expectedCount": preview["total"] }),
        )
        .await;
    assert!(!done.error, "{}", done.text);
    assert_eq!(uids(&rig, 0, "INBOX"), vec![3, 4]);
    let body = done.json.unwrap();
    assert_eq!(body["notFound"], 1);
    assert_eq!(body["results"][2]["emailId"], "garbage");
    assert_eq!(
        body["results"][2]["error"],
        "Email ID could not be resolved to a UID."
    );
    assert!(body["undoId"].as_str().unwrap().starts_with("undo-"));
}

// ---- flag-tool-action-policy -------------------------------------------------------------------------------------

#[tokio::test]
async fn raw_flag_changes_go_through_the_named_action_policy() {
    let strict = ProtonRuntimeConfig {
        confirm_destructive: true,
        ..allowing(&[EmailAction::MarkRead])
    };
    let rig = Rig::start_with(vec![(OWNER, counted())], strict.clone()).await;
    let one = id("INBOX", 1, 7);
    for (tool, args) in [
        (
            "update_message_flags",
            json!({ "emailId": one, "flagsToAdd": ["\\Deleted"], "confirmed": true }),
        ),
        (
            "bulk_update_flags",
            json!({ "emailIds": [one], "flagsToAdd": ["\\Flagged"] }),
        ),
        (
            "flag_thread",
            json!({ "messageId": "<a@b>", "flagsToAdd": ["\\Deleted"], "confirmed": true }),
        ),
    ] {
        let answer = rig.call(tool, args).await;
        assert!(
            answer.error
                && answer
                    .text
                    .contains("disabled by the current runtime policy"),
            "{tool}: {}",
            answer.text
        );
    }
    // \Answered has no named action, \Seen is allowed: the call reaches the mailbox.
    let answer = rig
        .call(
            "update_message_flags",
            json!({ "emailId": one, "flagsToAdd": ["\\Seen", "\\Answered"] }),
        )
        .await;
    assert!(!answer.error, "{}", answer.text);
    assert!(
        rig.bridges[0]
            .folder("INBOX")
            .unwrap()
            .message(1)
            .unwrap()
            .has_flag("\\Answered")
    );

    let rig = Rig::start_with(
        vec![(OWNER, counted())],
        ProtonRuntimeConfig {
            allowed_actions: vec![EmailAction::Delete],
            ..strict
        },
    )
    .await;
    let answer = rig
        .call(
            "update_message_flags",
            json!({ "emailId": one, "flagsToAdd": ["\\Deleted"] }),
        )
        .await;
    assert!(
        answer.error && answer.text.contains("Confirmation required"),
        "{}",
        answer.text
    );
    assert!(writes(&rig, 0).is_empty());
}

// ---- dry-run-confirmation (delete part) ----------------------------------------------------------------------------

#[tokio::test]
async fn a_tool_without_a_dry_run_is_not_unlocked_by_passing_dry_run() {
    let rig = Rig::start_with(
        vec![(OWNER, counted())],
        ProtonRuntimeConfig {
            confirm_destructive: true,
            ..runtime()
        },
    )
    .await;
    let answer = rig
        .call(
            "delete_email",
            json!({ "emailId": "INBOX::1", "dryRun": true }),
        )
        .await;
    assert!(
        answer.error && answer.text.contains("Confirmation required"),
        "{}",
        answer.text
    );
    assert!(
        answer
            .text
            .contains("Permanently delete INBOX::1 (cannot be recovered)")
    );
    // batch and bulk previews do not need it.
    let preview = rig
        .call(
            "batch_email_action",
            json!({ "emailIds": [id("INBOX", 1, 7)], "action": "delete", "dryRun": true }),
        )
        .await;
    assert!(!preview.error, "{}", preview.text);
    assert_eq!(
        preview.json.unwrap()["results"][0]["result"]["targetFolder"],
        "(expunged)"
    );
    assert_eq!(uids(&rig, 0, "INBOX"), vec![1, 2, 3, 4]);
}

// ---- move-to-trash-policy and audit-restore -------------------------------------------------------------------------

#[tokio::test]
async fn moving_into_trash_needs_the_trash_action() {
    let rig = Rig::start_with(vec![(OWNER, roles())], allowing(&[EmailAction::Move])).await;
    let (_, thread_id) = {
        let threads = rig.call("get_threads", json!({})).await.json.unwrap();
        ((), threads["threads"][0]["id"].as_str().unwrap().to_owned())
    };
    let one = id("INBOX", 1, 1);
    for (tool, args) in [
        (
            "move_email",
            json!({ "emailId": one, "targetFolder": "Trash" }),
        ),
        (
            "move_email",
            json!({ "emailId": one, "targetFolder": " trash/ " }),
        ),
        (
            "move_email",
            json!({ "emailId": one, "targetFolder": "Papierkorb" }),
        ),
        (
            "move_email",
            json!({ "emailId": one, "targetFolder": "/Trash" }),
        ),
        (
            "move_email",
            json!({ "emailId": one, "targetFolder": "INBOX.Trash" }),
        ),
        (
            "bulk_move",
            json!({ "emailIds": [one], "targetFolder": "Trash" }),
        ),
        (
            "move_thread",
            json!({ "messageId": "<m1@fake.bridge>", "destination": "Trash" }),
        ),
        (
            "batch_email_action",
            json!({ "emailIds": [one], "action": "move", "targetFolder": "Trash" }),
        ),
        (
            "apply_thread_action",
            json!({ "threadId": thread_id, "action": "move", "targetFolder": "Papierkorb" }),
        ),
    ] {
        let answer = rig.call(tool, args.clone()).await;
        assert!(
            answer.error && answer.text.contains("Mailbox action trash is disabled"),
            "{tool} {args}: {}",
            answer.text
        );
    }
    assert!(writes(&rig, 0).is_empty(), "nothing was moved");

    for target in ["Folders/Trash", "Folders/Receipts"] {
        let source = rig.bridges[0].folder("INBOX").unwrap().messages[0].uid;
        let answer = rig
            .call(
                "move_email",
                json!({ "emailId": id("INBOX", source, 1), "targetFolder": target }),
            )
            .await;
        assert!(!answer.error, "{target}: {}", answer.text);
        rig.bridges[0].add_message("INBOX", message(source + 10, "Again", "a@x.com"));
    }
    assert_eq!(count(&rig, 0, "Folders/Receipts"), 1);

    let rig = Rig::start_with(
        vec![(OWNER, roles())],
        allowing(&[EmailAction::Move, EmailAction::Trash]),
    )
    .await;
    let answer = rig
        .call(
            "move_email",
            json!({ "emailId": one, "targetFolder": "Papierkorb" }),
        )
        .await;
    assert!(!answer.error, "{}", answer.text);
    assert_eq!(count(&rig, 0, "Papierkorb"), 2);
}

#[tokio::test]
async fn restoring_into_trash_is_trashing() {
    let rig = Rig::start_with(vec![(OWNER, roles())], allowing(&[EmailAction::Restore])).await;
    let from_trash = id("Papierkorb", 1, 2);
    for (tool, args) in [
        (
            "restore_email",
            json!({ "emailId": from_trash, "targetFolder": "Trash" }),
        ),
        (
            "restore_email",
            json!({ "emailId": from_trash, "targetFolder": "/trash/" }),
        ),
        (
            "batch_email_action",
            json!({ "emailIds": [from_trash], "action": "restore", "targetFolder": "Papierkorb" }),
        ),
    ] {
        let answer = rig.call(tool, args).await;
        assert!(
            answer.error && answer.text.contains("Mailbox action trash is disabled"),
            "{tool}: {}",
            answer.text
        );
    }
    let answer = rig
        .call(
            "restore_email",
            json!({ "emailId": from_trash, "targetFolder": "Folders/Receipts" }),
        )
        .await;
    assert!(!answer.error, "{}", answer.text);
    assert_eq!(count(&rig, 0, "Folders/Receipts"), 1);
    let body = answer.json.unwrap();
    assert_eq!(body["targetFolder"], "Folders/Receipts");
    assert!(
        answer.raw["content"][1]["title"]
            .as_str()
            .unwrap()
            .starts_with("Restored email ")
    );
}

#[tokio::test]
async fn restore_from_a_role_folder_needs_only_restore_and_from_elsewhere_needs_move() {
    let rig = Rig::start_with(vec![(OWNER, roles())], allowing(&[EmailAction::Restore])).await;
    for (folder, validity) in [("Papierkorb", 2), ("Spamowe", 4), ("Archiv", 3)] {
        let answer = rig
            .call(
                "restore_email",
                json!({ "emailId": id(folder, 1, validity) }),
            )
            .await;
        assert!(!answer.error, "{folder}: {}", answer.text);
    }
    assert_eq!(count(&rig, 0, "INBOX"), 4);

    for (tool, args) in [
        (
            "restore_email",
            json!({ "emailId": id("INBOX", 1, 1), "targetFolder": "Folders/Hidden" }),
        ),
        ("restore_email", json!({ "emailId": id("Sent", 1, 8) })),
        (
            "restore_email",
            json!({ "emailId": id("Folders/Trash", 1, 5), "targetFolder": "INBOX" }),
        ),
        (
            "batch_email_action",
            json!({ "emailIds": [id("Papierkorb", 9, 2), id("INBOX", 1, 1)], "action": "restore", "targetFolder": "Folders/Hidden" }),
        ),
    ] {
        let answer = rig.call(tool, args.clone()).await;
        assert!(
            answer.error && answer.text.contains("Mailbox action move is disabled"),
            "{tool} {args}: {}",
            answer.text
        );
    }
    assert_eq!(count(&rig, 0, "Folders/Hidden"), 0);

    let rig = Rig::start_with(
        vec![(OWNER, roles())],
        allowing(&[EmailAction::Restore, EmailAction::Move]),
    )
    .await;
    let answer = rig
        .call("restore_email", json!({ "emailId": id("Sent", 1, 8) }))
        .await;
    assert!(!answer.error, "{}", answer.text);
}

#[tokio::test]
async fn moving_into_archive_needs_the_archive_action() {
    let rig = Rig::start_with(
        vec![(OWNER, roles())],
        allowing(&[EmailAction::Move, EmailAction::Restore]),
    )
    .await;
    let one = id("INBOX", 1, 1);
    for (tool, args) in [
        (
            "move_email",
            json!({ "emailId": one, "targetFolder": "Archive" }),
        ),
        (
            "move_email",
            json!({ "emailId": one, "targetFolder": " /archiv/ " }),
        ),
        (
            "bulk_move",
            json!({ "emailIds": [one], "targetFolder": "Archiv" }),
        ),
        (
            "move_thread",
            json!({ "messageId": "<m1@fake.bridge>", "destination": "Archive" }),
        ),
        (
            "batch_email_action",
            json!({ "emailIds": [one], "action": "move", "targetFolder": "Archiv" }),
        ),
        (
            "restore_email",
            json!({ "emailId": id("Papierkorb", 1, 2), "targetFolder": "Archive" }),
        ),
    ] {
        let answer = rig.call(tool, args.clone()).await;
        assert!(
            answer.error && answer.text.contains("Mailbox action archive is disabled"),
            "{tool} {args}: {}",
            answer.text
        );
    }
    assert!(writes(&rig, 0).is_empty());

    let rig = Rig::start_with(
        vec![(OWNER, roles())],
        allowing(&[EmailAction::Move, EmailAction::Archive]),
    )
    .await;
    let answer = rig
        .call(
            "move_email",
            json!({ "emailId": one, "targetFolder": "Archiv" }),
        )
        .await;
    assert!(!answer.error, "{}", answer.text);
}

#[tokio::test]
async fn an_unreadable_folder_list_refuses_what_it_cannot_judge() {
    // Nothing listens on the account's port: the folder list cannot be read.
    let rig = Rig::start_with(vec![(OWNER, roles())], allowing(&[EmailAction::Move])).await;
    rig.bridges[0].close();
    let answer = rig
        .call(
            "move_email",
            json!({ "emailId": id("INBOX", 1, 1), "targetFolder": "Folders/Receipts" }),
        )
        .await;
    assert!(answer.error);
    assert!(
        answer
            .text
            .contains("Cannot tell whether Folders/Receipts is the Trash folder"),
        "{}",
        answer.text
    );

    let rig = Rig::start_with(
        vec![(OWNER, roles())],
        allowing(&[EmailAction::Move, EmailAction::Trash]),
    )
    .await;
    rig.bridges[0].close();
    let answer = rig
        .call(
            "move_email",
            json!({ "emailId": id("INBOX", 1, 1), "targetFolder": "Folders/Hidden" }),
        )
        .await;
    assert!(
        answer
            .text
            .contains("Cannot tell whether Folders/Hidden is the Archive folder"),
        "{}",
        answer.text
    );

    let rig = Rig::start_with(
        vec![(OWNER, roles())],
        allowing(&[EmailAction::Move, EmailAction::Trash, EmailAction::Archive]),
    )
    .await;
    rig.bridges[0].close();
    let answer = rig
        .call(
            "move_email",
            json!({ "emailId": id("INBOX", 1, 1), "targetFolder": "Folders/Receipts" }),
        )
        .await;
    assert!(
        !answer.text.contains("Cannot tell whether"),
        "{}",
        answer.text
    );

    let rig = Rig::start_with(vec![(OWNER, roles())], allowing(&[EmailAction::Restore])).await;
    rig.bridges[0].close();
    let answer = rig
        .call(
            "restore_email",
            json!({ "emailId": id("Papierkorb", 1, 2) }),
        )
        .await;
    assert!(
        answer.text.contains("Mailbox action move is disabled"),
        "{}",
        answer.text
    );
}

// ---- multi-account routing (multi-account-bulk, prefixed-target-id, tool-errors) -----------------------------------

#[tokio::test]
async fn a_mixed_bulk_delete_runs_each_account_on_its_own_mailbox() {
    let rig = Rig::start(vec![(OWNER, counted()), (WORK, counted())]).await;
    let slug = rig.slug(1);
    let ids = vec![
        id("INBOX", 1, 7),
        format!("{slug}::{}", id("INBOX", 2, 7)),
        id("INBOX", 3, 7),
        format!("{slug}::{}", id("INBOX", 3, 7)),
    ];
    let answer = rig
        .call(
            "bulk_delete",
            json!({ "emailIds": ids, "permanent": true, "confirmed": true }),
        )
        .await;
    assert!(!answer.error, "{}", answer.text);
    let body = answer.json.unwrap();
    assert_eq!(
        (
            body["total"].clone(),
            body["succeeded"].clone(),
            body["failed"].clone()
        ),
        (json!(4), json!(4), json!(0))
    );
    let mut reported: Vec<String> = body["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["emailId"].as_str().unwrap().to_owned())
        .collect();
    reported.sort();
    let mut expected = ids.clone();
    expected.sort();
    assert_eq!(reported, expected);
    assert_eq!(uids(&rig, 0, "INBOX"), vec![2, 4]);
    assert_eq!(uids(&rig, 1, "INBOX"), vec![1, 4]);
    // One journal per account: both undo summaries are listed.
    assert_eq!(body["undo"].as_array().unwrap().len(), 2);
    assert!(
        body["undo"][1]["undoId"]
            .as_str()
            .unwrap()
            .starts_with(&format!("{slug}::undo-"))
    );
}

#[tokio::test]
async fn every_tool_that_names_a_message_answers_with_the_account_prefix_once() {
    let rig = Rig::start(vec![(OWNER, counted()), (WORK, counted())]).await;
    let slug = rig.slug(1);
    let prefixed = |uid: u32| format!("{slug}::{}", id("INBOX", uid, 7));
    for (tool, uid, extra) in [
        ("trash_email", 1, json!({})),
        ("move_email", 2, json!({ "targetFolder": "Archive" })),
        ("archive_email", 3, json!({})),
        ("mark_email_read", 4, json!({})),
        ("star_email", 4, json!({})),
        ("delete_email", 4, json!({ "confirmed": true })),
    ] {
        let mut args = json!({ "emailId": prefixed(uid) });
        for (key, value) in extra.as_object().unwrap() {
            args[key] = value.clone();
        }
        let answer = rig.call(tool, args).await;
        assert!(!answer.error, "{tool}: {}", answer.text);
        let body = answer.json.unwrap();
        let mut named = 0;
        for key in ["emailId", "sourceEmailId", "targetEmailId"] {
            if let Some(value) = body[key].as_str() {
                named += 1;
                assert!(
                    value.starts_with(&format!("{slug}::")),
                    "{tool}.{key}: {value}"
                );
                assert!(
                    !value.contains(&format!("{slug}::{slug}::")),
                    "{tool}.{key}: {value}"
                );
            }
        }
        assert!(named > 0, "{tool} names a message");
    }
    assert_eq!(count(&rig, 1, "Trash"), 1);
    assert_eq!(count(&rig, 1, "Archive"), 2);
    assert_eq!(
        count(&rig, 0, "INBOX"),
        4,
        "the primary account is untouched"
    );
}

#[tokio::test]
async fn bulk_calls_find_the_folder_and_account_from_ids_or_arguments() {
    let mut folders = counted();
    folders.push((
        "Sent".into(),
        FakeFolder::new(11, vec![unread(1)]).special("\\Sent"),
    ));
    let rig = Rig::start(vec![(OWNER, folders.clone()), (WORK, folders)]).await;
    let slug = rig.slug(1);
    let status = |rig: &Rig, account: usize| rig.commands(account, &["STATUS"]);

    // Ids without a folder are looked up in the folder they come from.
    let archived = id("Archive", 7, 8);
    for (tool, extra) in [
        ("bulk_update_flags", json!({ "flagsToAdd": ["\\Seen"] })),
        ("bulk_move", json!({ "targetFolder": "Trash" })),
        ("bulk_delete", json!({})),
        ("bulk_update_labels", json!({ "labelsToAdd": ["X"] })),
    ] {
        let mut args = json!({ "emailIds": [archived], "dryRun": true });
        for (key, value) in extra.as_object().unwrap() {
            args[key] = value.clone();
        }
        let before = status(&rig, 0).len();
        let answer = rig.call(tool, args).await;
        assert!(!answer.error, "{tool}: {}", answer.text);
        assert!(
            status(&rig, 0)[before..]
                .iter()
                .any(|c| c.contains("Archive")),
            "{tool}"
        );
    }
    let mixed = rig
        .call(
            "bulk_update_flags",
            json!({ "emailIds": [archived, id("INBOX", 1, 7)], "flagsToAdd": ["\\Seen"] }),
        )
        .await;
    assert!(
        mixed.error && mixed.text.contains("different folders"),
        "{}",
        mixed.text
    );
    // Two accounts, two folders, one each: fine.
    let two = rig
        .call(
            "bulk_update_flags",
            json!({ "emailIds": [id("Sent", 1, 11), format!("{slug}::{archived}")], "flagsToAdd": ["\\Seen"], "dryRun": true }),
        )
        .await;
    assert!(!two.error, "{}", two.text);

    // A match works in the account it is told to: by argument, by prefixed folder, else the primary.
    let flags = json!(["\\Seen"]);
    for (args, account) in [
        (json!({ "folder": "Sent", "account": WORK }), 1),
        (json!({ "folder": format!("{slug}::Sent") }), 1),
        (json!({ "folder": "Sent" }), 0),
    ] {
        let mut args = args;
        args["match"] = json!({ "from": "alice@example.com" });
        args["flagsToAdd"] = flags.clone();
        args["dryRun"] = json!(true);
        let before = [status(&rig, 0).len(), status(&rig, 1).len()];
        let answer = rig.call("bulk_update_flags", args.clone()).await;
        assert!(!answer.error, "{args}: {}", answer.text);
        assert_eq!(answer.json.unwrap()["total"], 1);
        assert!(
            status(&rig, account)[before[account]..]
                .iter()
                .any(|c| c.contains("Sent")),
            "{args}"
        );
        assert_eq!(
            status(&rig, 1 - account).len(),
            before[1 - account],
            "{args}: the other account is not asked"
        );
    }
    let clash = rig
        .call(
            "bulk_update_flags",
            json!({ "match": { "from": "a@b.c" }, "folder": format!("{slug}::Sent"), "account": OWNER, "flagsToAdd": ["\\Seen"], "dryRun": true }),
        )
        .await;
    assert!(clash.error, "{}", clash.text);
}

// ---- argument coercion and failures ------------------------------------------------------------------------------

#[tokio::test]
async fn string_booleans_are_read_and_junk_is_refused() {
    let rig = Rig::start(vec![(OWNER, counted())]).await;
    let four = id("INBOX", 4, 7);
    let answer = rig
        .call(
            "mark_email_read",
            json!({ "emailId": four, "isRead": "false" }),
        )
        .await;
    assert!(!answer.error, "{}", answer.text);
    assert!(
        !rig.bridges[0]
            .folder("INBOX")
            .unwrap()
            .message(4)
            .unwrap()
            .has_flag("\\Seen")
    );
    let junk = rig
        .call(
            "mark_email_read",
            json!({ "emailId": four, "isRead": "perhaps" }),
        )
        .await;
    assert!(
        junk.error && junk.text.to_lowercase().contains("true or false"),
        "{}",
        junk.text
    );

    let one = id("INBOX", 1, 7);
    let seen = |rig: &Rig| {
        rig.bridges[0]
            .folder("INBOX")
            .unwrap()
            .message(1)
            .unwrap()
            .has_flag("\\Seen")
    };
    for dry_run in [json!("true"), json!(true)] {
        rig.call(
            "batch_email_action",
            json!({ "emailIds": [one], "action": "mark_read", "dryRun": dry_run }),
        )
        .await;
        assert!(!seen(&rig));
    }
    rig.call(
        "batch_email_action",
        json!({ "emailIds": [one], "action": "mark_read", "dryRun": "false" }),
    )
    .await;
    assert!(seen(&rig));
}

#[tokio::test]
async fn an_empty_or_misspelled_match_is_refused_and_touches_nothing() {
    let rig = Rig::start(vec![(OWNER, counted())]).await;
    for (tool, base) in [
        ("bulk_delete", json!({})),
        ("bulk_move", json!({ "targetFolder": "Archive" })),
    ] {
        for match_ in [
            json!({}),
            json!({ "sender": "a@b.c" }),
            json!({ "from": "" }),
        ] {
            let mut args = base.clone();
            args["folder"] = json!("INBOX");
            args["match"] = match_.clone();
            let answer = rig.call(tool, args).await;
            let text = answer.text.to_lowercase();
            assert!(
                answer.error
                    && (text.contains("match")
                        || text.contains("filter")
                        || text.contains("at least one")),
                "{tool} {match_}: {}",
                answer.text
            );
        }
    }
    assert!(
        rig.commands(0, &["UID SEARCH", "SEARCH"]).is_empty(),
        "the mailbox is not searched"
    );
    for (args, message) in [
        (json!({ "folder": "INBOX" }), "Provide emailIds or match."),
        (
            json!({ "emailIds": [], "targetFolder": "Archive" }),
            "emailIds must contain at least one email id.",
        ),
        (
            json!({ "emailIds": ["x"], "match": { "isRead": false } }),
            "Provide emailIds OR match, not both.",
        ),
    ] {
        let answer = rig.call("bulk_move", args).await;
        assert!(
            answer.error && answer.text.contains(message),
            "{}",
            answer.text
        );
    }
}

#[tokio::test]
async fn continue_on_error_false_names_the_ids_it_never_tried() {
    let rig = Rig::start(vec![(OWNER, counted())]).await;
    // Ids of messages that are not there fail one by one.
    let ids: Vec<String> = (11..=13).map(|uid| id("INBOX", uid, 7)).collect();
    let body = rig
        .call(
            "batch_email_action",
            json!({ "emailIds": ids, "action": "mark_read", "continueOnError": false }),
        )
        .await
        .json
        .unwrap();
    assert_eq!(body["failed"], 1);
    assert_eq!(body["total"], 1);
    assert_eq!(body["notAttempted"], json!(ids[1..]));

    let body = rig
        .call(
            "batch_email_action",
            json!({ "emailIds": ids, "action": "mark_read" }),
        )
        .await
        .json
        .unwrap();
    assert_eq!(body["failed"], 3);
    assert!(body.get("notAttempted").is_none());
}

#[tokio::test]
async fn bulk_delete_excludes_a_stale_generation_id_and_deletes_the_valid_one() {
    let rig = Rig::start(vec![(OWNER, counted())]).await;
    let stale = id("INBOX", 1, 6);
    let valid = id("INBOX", 2, 7);
    let body = rig
        .call(
            "bulk_delete",
            json!({ "emailIds": [stale, valid], "permanent": true }),
        )
        .await
        .json
        .unwrap();
    assert_eq!(
        (body["succeeded"].clone(), body["notFound"].clone()),
        (json!(1), json!(1))
    );
    let entry = body["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["emailId"] == stale.as_str())
        .unwrap();
    assert!(
        entry["error"]
            .as_str()
            .unwrap()
            .contains("before the mailbox changed")
    );
    assert_eq!(uids(&rig, 0, "INBOX"), vec![1, 3, 4]);
}

#[tokio::test]
async fn move_email_to_a_missing_folder_fails_and_moves_nothing() {
    let rig = Rig::start(vec![(OWNER, counted())]).await;
    let answer = rig
        .call(
            "move_email",
            json!({ "emailId": id("INBOX", 1, 7), "targetFolder": "Folders/Nope" }),
        )
        .await;
    // The reference maps a TRYCREATE/NONEXISTENT message to "Target folder ... does not exist"; the server's
    // "Command failed" text carries neither, there and here, so the server's error comes through.
    assert!(
        answer.error && answer.text.contains("Mailbox does not exist"),
        "{}",
        answer.text
    );
    assert_eq!(uids(&rig, 0, "INBOX"), vec![1, 2, 3, 4]);
    assert!(pmb_tools::actions::is_missing_target_folder_error(
        "NO [TRYCREATE] no such mailbox"
    ));
    assert!(pmb_tools::actions::is_missing_target_folder_error(
        "[nonexistent]"
    ));
    assert!(!pmb_tools::actions::is_missing_target_folder_error(
        "Command failed"
    ));
}

#[tokio::test]
async fn labels_flags_and_threads_reach_the_mailbox() {
    let mut folders = counted();
    folders.push(("Labels/Work".into(), FakeFolder::new(12, Vec::new())));
    let rig = Rig::start(vec![(OWNER, folders)]).await;
    let one = id("INBOX", 1, 7);
    let none = rig
        .call("update_message_labels", json!({ "emailId": one }))
        .await;
    assert!(
        none.text
            .contains("Provide at least one label in labelsToAdd or labelsToRemove.")
    );
    let labelled = rig
        .call(
            "update_message_labels",
            json!({ "emailId": one, "labelsToAdd": ["Labels/Work"] }),
        )
        .await;
    assert!(!labelled.error, "{}", labelled.text);
    assert_eq!(count(&rig, 0, "Labels/Work"), 1);
    assert_eq!(labelled.raw["content"][1]["name"], one.as_str());

    let none = rig
        .call("update_message_flags", json!({ "emailId": one }))
        .await;
    assert!(
        none.text
            .contains("Provide at least one flag in flagsToAdd or flagsToRemove.")
    );

    let flagged_thread = rig
        .call(
            "flag_thread",
            json!({ "messageId": "<m2@fake.bridge>", "flagsToAdd": ["\\Flagged"] }),
        )
        .await;
    assert!(!flagged_thread.error, "{}", flagged_thread.text);
    assert_eq!(flagged(&rig), 1);
    let moved = rig
        .call(
            "move_thread",
            json!({ "messageId": "<m3@fake.bridge>", "destination": "Archive" }),
        )
        .await;
    assert!(!moved.error, "{}", moved.text);
    assert_eq!(count(&rig, 0, "Archive"), 1);
    let trashed = rig
        .call("delete_thread", json!({ "messageId": "<m4@fake.bridge>" }))
        .await;
    assert!(!trashed.error, "{}", trashed.text);
    assert_eq!(count(&rig, 0, "Trash"), 1);
}
