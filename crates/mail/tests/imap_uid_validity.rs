//! Reference test/uid-validity.test.mjs: an email id minted under one UIDVALIDITY generation never resolves against
//! another generation's message with the same UID. The reference swapped in a fake imapflow client; here the fake
//! Bridge plays the mailbox and a recreated folder is a changed UIDVALIDITY on the server.
#![allow(clippy::unwrap_used)]

mod imap_common;
mod imap_mutations_common;

use imap_common::*;
use imap_mutations_common::*;
use pmb_core::helpers::{create_email_id, parse_email_id};
use pmb_mail::simple_imap::{BulkInput, ThreadInput};
use pmb_mail::testing::fake_bridge::MessageOptions;
use serde_json::json;

const OLD: &str = "1000000001";
const NEW: &str = "2000000002";
const OLD_N: u32 = 1_000_000_001;
const NEW_N: u32 = 2_000_000_002;

fn id(uid: u32, validity: Option<&str>) -> String {
    create_email_id("INBOX", uid, validity)
}

fn ids(list: &[String]) -> Option<Vec<String>> {
    Some(list.to_vec())
}

fn subject(uid: u32, subject: &str) -> pmb_mail::testing::fake_bridge::FakeMessage {
    with(
        uid,
        MessageOptions {
            subject: Some(subject.into()),
            body: Some("Hi".into()),
            ..Default::default()
        },
    )
}

#[tokio::test]
async fn delete_email_a_stale_generation_id_uid_reused_after_a_uidvalidity_change_is_rejected_not_silently_resolved_against_the_wrong_message()
 {
    let stale = id(42, Some(OLD));
    let bridge = inbox_bridge(NEW_N, vec![subject(42, "new message")]).await;
    let parsed = parse_email_id(&stale).unwrap();
    let error = service(&bridge)
        .delete_email(&stale, parsed.uid_validity.as_deref())
        .await
        .unwrap_err();
    assert!(is_stale(&error), "{error}");
    assert!(has(&bridge, "INBOX", 42));
}

#[tokio::test]
async fn delete_email_an_id_minted_under_the_current_uidvalidity_still_works_exactly_as_before() {
    let bridge = inbox_bridge(NEW_N, vec![subject(42, "hi")]).await;
    let current = id(42, Some(NEW));
    let parsed = parse_email_id(&current).unwrap();
    let result = service(&bridge)
        .delete_email(&current, parsed.uid_validity.as_deref())
        .await
        .unwrap();
    assert!(result.deleted);
    assert!(!has(&bridge, "INBOX", 42));
}

#[tokio::test]
async fn delete_email_an_old_format_id_no_embedded_uidvalidity_still_works_unverifiable_not_blocked()
 {
    let bridge = inbox_bridge(NEW_N, vec![subject(42, "hi")]).await;
    let legacy = id(42, None);
    let parsed = parse_email_id(&legacy).unwrap();
    assert_eq!(parsed.uid_validity, None);
    let result = service(&bridge)
        .delete_email(&legacy, parsed.uid_validity.as_deref())
        .await
        .unwrap();
    assert!(result.deleted);
}

#[tokio::test]
async fn mark_email_read_an_old_format_id_still_works() {
    let bridge = inbox_bridge(NEW_N, vec![subject(42, "hi")]).await;
    let legacy = id(42, None);
    let result = service(&bridge)
        .mark_email_read(&legacy, true, None)
        .await
        .unwrap();
    assert!(result.is_read);
    assert!(result.not_applied.is_empty());
}

#[tokio::test]
async fn update_message_flags_an_old_format_id_still_works() {
    let bridge = inbox_bridge(NEW_N, vec![subject(42, "hi")]).await;
    let legacy = id(42, None);
    let result = service(&bridge)
        .update_message_flags(&legacy, &["\\Flagged".into()], &[], None)
        .await
        .unwrap();
    assert!(result.not_applied.is_empty());
}

#[tokio::test]
async fn update_message_labels_an_old_format_id_still_works() {
    let bridge = inbox_bridge(NEW_N, vec![subject(42, "hi")]).await;
    let legacy = id(42, None);
    let result = service(&bridge)
        .update_message_labels(&legacy, &["Labels/Work".into()], &[], None)
        .await
        .unwrap();
    assert_eq!(result.added, ["Labels/Work"]);
    assert!(result.not_found.is_empty());
}

#[tokio::test]
async fn bulk_delete_a_batch_mixing_a_stale_generation_id_and_a_valid_one_excludes_the_stale_one_and_still_deletes_the_valid_one()
 {
    let bridge = inbox_bridge(
        NEW_N,
        vec![
            subject(42, "new message occupying reused uid 42"),
            subject(43, "a genuinely current message"),
        ],
    )
    .await;
    let service = service(&bridge);
    let batch = [id(42, Some(OLD)), id(43, Some(NEW))];
    let mut uids = service
        .resolve_uids_for_bulk_op("INBOX", Some(&batch), None, None)
        .await
        .unwrap();
    uids.sort_unstable();
    assert_eq!(uids, [43]);

    let result = service
        .bulk_delete(&BulkInput {
            email_ids: ids(&batch),
            folder: Some("INBOX".into()),
            permanent: true,
            resolved_uids: Some(uids),
            ..BulkInput::default()
        })
        .await
        .unwrap();
    assert_eq!(result.succeeded, 1);
    assert!(result.results.iter().any(|r| r.uid == 43 && r.ok));
    assert!(has(&bridge, "INBOX", 42));
    assert!(!has(&bridge, "INBOX", 43));
}

#[tokio::test]
async fn resolve_uids_for_bulk_op_an_email_ids_batch_using_the_current_generation_resolves_exactly_as_before()
 {
    let bridge = inbox_bridge(NEW_N, messages(&[1, 2, 3])).await;
    let batch: Vec<String> = [1, 2, 3].iter().map(|uid| id(*uid, Some(NEW))).collect();
    let mut uids = service(&bridge)
        .resolve_uids_for_bulk_op("INBOX", Some(&batch), None, None)
        .await
        .unwrap();
    uids.sort_unstable();
    assert_eq!(uids, [1, 2, 3]);
}

#[tokio::test]
async fn resolve_uids_for_bulk_op_old_format_ids_no_embedded_uidvalidity_still_resolve_unverifiable_not_blocked()
 {
    let bridge = inbox_bridge(NEW_N, messages(&[1, 2])).await;
    let batch: Vec<String> = [1, 2].iter().map(|uid| id(*uid, None)).collect();
    let mut uids = service(&bridge)
        .resolve_uids_for_bulk_op("INBOX", Some(&batch), None, None)
        .await
        .unwrap();
    uids.sort_unstable();
    assert_eq!(uids, [1, 2]);
}

// The id's own embedded uidValidity protects a caller that passes no uidValidity (the CLI's calling shape).

#[tokio::test]
async fn delete_email_called_with_no_second_argument_still_rejects_a_stale_generation_id() {
    let bridge = inbox_bridge(NEW_N, vec![subject(42, "new message")]).await;
    let error = service(&bridge)
        .delete_email(&id(42, Some(OLD)), None)
        .await
        .unwrap_err();
    assert!(is_stale(&error), "{error}");
    assert!(has(&bridge, "INBOX", 42));
}

#[tokio::test]
async fn move_email_called_with_no_uidvalidity_argument_still_rejects_a_stale_generation_id() {
    let bridge = inbox_bridge(NEW_N, vec![subject(42, "new message")]).await;
    let error = service(&bridge)
        .move_email(&id(42, Some(OLD)), "Archive", None)
        .await
        .unwrap_err();
    assert!(is_stale(&error), "{error}");
    assert!(has(&bridge, "INBOX", 42));
}

#[tokio::test]
async fn mark_email_read_called_with_no_uidvalidity_argument_still_rejects_a_stale_generation_id() {
    let bridge = inbox_bridge(NEW_N, vec![subject(42, "new message")]).await;
    let error = service(&bridge)
        .mark_email_read(&id(42, Some(OLD)), true, None)
        .await
        .unwrap_err();
    assert!(is_stale(&error), "{error}");
}

#[tokio::test]
async fn update_message_flags_called_with_no_uidvalidity_argument_still_rejects_a_stale_generation_id()
 {
    let bridge = inbox_bridge(NEW_N, vec![subject(42, "new message")]).await;
    let error = service(&bridge)
        .update_message_flags(&id(42, Some(OLD)), &["\\Flagged".into()], &[], None)
        .await
        .unwrap_err();
    assert!(is_stale(&error), "{error}");
}

#[tokio::test]
async fn delete_email_an_explicit_uidvalidity_override_when_supplied_is_still_respected() {
    let legacy = id(42, None);
    let bridge = inbox_bridge(NEW_N, vec![subject(42, "hi")]).await;
    let service = service(&bridge);
    let error = service.delete_email(&legacy, Some(OLD)).await.unwrap_err();
    assert!(is_stale(&error), "{error}");
    assert!(has(&bridge, "INBOX", 42));
    let result = service.delete_email(&legacy, Some(NEW)).await.unwrap();
    assert!(result.deleted);
}

// get_email_by_id enforces the same check: a stale id must not return another message's content.

#[tokio::test]
async fn get_email_by_id_a_stale_generation_id_must_throw_not_silently_return_a_different_messages_content()
 {
    let bridge = inbox_bridge(NEW_N, vec![subject(42, "A different message")]).await;
    let error = service(&bridge)
        .get_email_by_id(&id(42, Some(OLD)))
        .await
        .unwrap_err();
    assert!(is_stale(&error), "{error}");
}

#[tokio::test]
async fn get_email_by_id_an_id_minted_under_the_current_uidvalidity_still_works_exactly_as_before()
{
    let bridge = inbox_bridge(NEW_N, vec![subject(42, "Current message")]).await;
    let detail = service(&bridge)
        .get_email_by_id(&id(42, Some(NEW)))
        .await
        .unwrap();
    assert_eq!(detail.summary.subject, "Current message");
}

#[tokio::test]
async fn get_email_by_id_an_old_format_id_no_embedded_uidvalidity_still_works_with_no_new_error() {
    let bridge = inbox_bridge(NEW_N, vec![subject(42, "Legacy message")]).await;
    let detail = service(&bridge)
        .get_email_by_id(&id(42, None))
        .await
        .unwrap();
    assert_eq!(detail.summary.subject, "Legacy message");
}

// The generation the UIDs were resolved under is re-checked inside the lock of the change itself.

#[tokio::test]
async fn bulk_delete_mailbox_generation_changes_between_resolution_and_the_mutations_lock_the_whole_batch_is_rejected_nothing_is_deleted()
 {
    let bridge = inbox_bridge(OLD_N, vec![subject(42, "msg")]).await;
    let service = service(&bridge);
    let email_id = id(42, Some(OLD));
    let uids = service
        .resolve_uids_for_bulk_op(
            "INBOX",
            Some(std::slice::from_ref(&email_id)),
            None,
            Some(OLD),
        )
        .await
        .unwrap();
    assert_eq!(uids, [42]);

    set_validity(&bridge, "INBOX", NEW_N);
    let result = service
        .bulk_delete(&BulkInput {
            email_ids: Some(vec![email_id]),
            folder: Some("INBOX".into()),
            permanent: true,
            resolved_uids: Some(uids),
            uid_validity: Some(OLD.into()),
            ..BulkInput::default()
        })
        .await
        .unwrap();
    assert_eq!(result.succeeded, 0);
    assert_eq!(result.failed, 1);
    assert!(
        result.results[0]
            .error
            .as_deref()
            .unwrap()
            .contains("entire resolved batch")
    );
    assert!(sent(&bridge, "UID STORE").is_empty() && sent(&bridge, "UID EXPUNGE").is_empty());
    assert!(has(&bridge, "INBOX", 42));
}

#[tokio::test]
async fn bulk_delete_resolution_and_execution_under_the_same_generation_batch_succeeds_exactly_as_before()
 {
    let bridge = inbox_bridge(NEW_N, vec![subject(42, "msg")]).await;
    let service = service(&bridge);
    let email_id = id(42, Some(NEW));
    let uids = service
        .resolve_uids_for_bulk_op(
            "INBOX",
            Some(std::slice::from_ref(&email_id)),
            None,
            Some(NEW),
        )
        .await
        .unwrap();
    let result = service
        .bulk_delete(&BulkInput {
            email_ids: Some(vec![email_id]),
            folder: Some("INBOX".into()),
            permanent: true,
            resolved_uids: Some(uids),
            uid_validity: Some(NEW.into()),
            ..BulkInput::default()
        })
        .await
        .unwrap();
    assert_eq!(result.succeeded, 1);
    assert_eq!(result.failed, 0);
    assert!(!has(&bridge, "INBOX", 42));
}

#[tokio::test]
async fn bulk_update_flags_mailbox_generation_changes_between_resolution_and_the_mutations_lock_the_whole_batch_is_rejected_no_flags_are_touched()
 {
    let bridge = inbox_bridge(OLD_N, vec![subject(42, "msg")]).await;
    let service = service(&bridge);
    let email_id = id(42, Some(OLD));
    let uids = service
        .resolve_uids_for_bulk_op(
            "INBOX",
            Some(std::slice::from_ref(&email_id)),
            None,
            Some(OLD),
        )
        .await
        .unwrap();
    assert_eq!(uids, [42]);

    set_validity(&bridge, "INBOX", NEW_N);
    let result = service
        .bulk_update_flags(&BulkInput {
            email_ids: Some(vec![email_id]),
            folder: Some("INBOX".into()),
            flags_to_add: vec!["\\Flagged".into()],
            resolved_uids: Some(uids),
            uid_validity: Some(OLD.into()),
            ..BulkInput::default()
        })
        .await
        .unwrap();
    assert_eq!(result.succeeded, 0);
    assert_eq!(result.failed, 1);
    assert!(
        result.results[0]
            .error
            .as_deref()
            .unwrap()
            .contains("entire resolved batch")
    );
    assert!(sent(&bridge, "UID STORE").is_empty());
    assert!(
        !bridge
            .folder("INBOX")
            .unwrap()
            .message(42)
            .unwrap()
            .has_flag("\\Flagged")
    );
}

#[tokio::test]
async fn bulk_update_flags_resolution_and_execution_under_the_same_generation_batch_succeeds_exactly_as_before()
 {
    let bridge = inbox_bridge(NEW_N, vec![subject(42, "msg")]).await;
    let service = service(&bridge);
    let email_id = id(42, Some(NEW));
    let uids = service
        .resolve_uids_for_bulk_op(
            "INBOX",
            Some(std::slice::from_ref(&email_id)),
            None,
            Some(NEW),
        )
        .await
        .unwrap();
    let result = service
        .bulk_update_flags(&BulkInput {
            email_ids: Some(vec![email_id]),
            folder: Some("INBOX".into()),
            flags_to_add: vec!["\\Flagged".into()],
            resolved_uids: Some(uids),
            uid_validity: Some(NEW.into()),
            ..BulkInput::default()
        })
        .await
        .unwrap();
    assert_eq!(result.succeeded, 1);
    assert_eq!(result.failed, 0);
}

#[tokio::test]
async fn bulk_update_labels_mailbox_generation_changes_between_resolution_and_the_mutations_lock_the_whole_batch_is_rejected_no_labels_are_touched()
 {
    let bridge = inbox_bridge(OLD_N, vec![subject(42, "msg")]).await;
    let service = service(&bridge);
    let email_id = id(42, Some(OLD));
    let uids = service
        .resolve_uids_for_bulk_op(
            "INBOX",
            Some(std::slice::from_ref(&email_id)),
            None,
            Some(OLD),
        )
        .await
        .unwrap();
    assert_eq!(uids, [42]);

    set_validity(&bridge, "INBOX", NEW_N);
    let result = service
        .bulk_update_labels(&BulkInput {
            email_ids: Some(vec![email_id]),
            folder: Some("INBOX".into()),
            labels_to_add: vec!["Labels/Work".into()],
            resolved_uids: Some(uids),
            uid_validity: Some(OLD.into()),
            ..BulkInput::default()
        })
        .await
        .unwrap();
    assert_eq!(result.succeeded, 0);
    assert_eq!(result.failed, 1);
    assert!(
        result.results[0]
            .error
            .as_deref()
            .unwrap()
            .contains("entire resolved batch")
    );
    assert!(sent(&bridge, "UID COPY").is_empty());
    assert!(bridge.folder("Labels/Work").unwrap().messages.is_empty());
}

#[tokio::test]
async fn bulk_update_labels_resolution_and_execution_under_the_same_generation_batch_succeeds_exactly_as_before()
 {
    let bridge = inbox_bridge(NEW_N, vec![subject(42, "msg")]).await;
    let service = service(&bridge);
    let email_id = id(42, Some(NEW));
    let uids = service
        .resolve_uids_for_bulk_op(
            "INBOX",
            Some(std::slice::from_ref(&email_id)),
            None,
            Some(NEW),
        )
        .await
        .unwrap();
    let result = service
        .bulk_update_labels(&BulkInput {
            email_ids: Some(vec![email_id]),
            folder: Some("INBOX".into()),
            labels_to_add: vec!["Labels/Work".into()],
            resolved_uids: Some(uids),
            uid_validity: Some(NEW.into()),
            ..BulkInput::default()
        })
        .await
        .unwrap();
    assert_eq!(result.succeeded, 1);
    assert_eq!(result.failed, 0);
}

// export_email goes through the same check.

#[tokio::test]
async fn export_email_a_stale_generation_id_must_throw_not_silently_write_a_different_messages_content()
 {
    let bridge = inbox_bridge(NEW_N, vec![subject(42, "A different message")]).await;
    let dir = tempfile::tempdir().unwrap();
    let service = service_with(&bridge, runtime(), dir.path().to_str().unwrap());
    let error = service
        .export_email(&id(42, Some(OLD)), None)
        .await
        .unwrap_err();
    assert!(is_stale(&error), "{error}");
}

#[tokio::test]
async fn export_email_an_id_minted_under_the_current_uidvalidity_still_works_exactly_as_before() {
    let bridge = inbox_bridge(NEW_N, vec![subject(42, "Current message")]).await;
    let dir = tempfile::tempdir().unwrap();
    let service = service_with(&bridge, runtime(), dir.path().to_str().unwrap());
    let current = id(42, Some(NEW));
    let result = service.export_email(&current, None).await.unwrap();
    assert_eq!(result.email_id, current);
}

#[tokio::test]
async fn export_email_an_old_format_id_no_embedded_uidvalidity_still_works_with_no_new_error() {
    let bridge = inbox_bridge(NEW_N, vec![subject(42, "Legacy message")]).await;
    let dir = tempfile::tempdir().unwrap();
    let service = service_with(&bridge, runtime(), dir.path().to_str().unwrap());
    let legacy = id(42, None);
    let result = service.export_email(&legacy, None).await.unwrap();
    assert_eq!(result.email_id, legacy);
}

// bulk_move carries the same resolvedUids / uidValidity pattern.

#[tokio::test]
async fn bulk_move_resolved_uids_locks_the_mutation_to_the_exactly_once_resolved_set_even_if_a_fresh_resolution_would_now_return_more()
 {
    let from = |uid| {
        with(
            uid,
            MessageOptions {
                from: Some("someone@example.com".into()),
                ..Default::default()
            },
        )
    };
    let bridge = inbox_bridge(NEW_N, (1..=5).map(from).collect()).await;
    let service = service(&bridge);
    // A fresh resolution of the match now returns all five.
    let mut fresh = service
        .resolve_uids_for_bulk_op(
            "INBOX",
            None,
            Some(&json!({ "from": "someone@example.com" })),
            None,
        )
        .await
        .unwrap();
    fresh.sort_unstable();
    assert_eq!(fresh, [1, 2, 3, 4, 5]);

    let result = service
        .bulk_move(&BulkInput {
            match_: Some(json!({ "from": "someone@example.com" })),
            folder: Some("INBOX".into()),
            target_folder: "Archive".into(),
            resolved_uids: Some(vec![1]),
            uid_validity: Some(NEW.into()),
            ..BulkInput::default()
        })
        .await
        .unwrap();
    assert_eq!(result.total, 1);
    assert_eq!(result.succeeded, 1);
    let moves = sent(&bridge, "UID MOVE");
    assert_eq!(moves.len(), 1, "{moves:?}");
    assert!(moves[0].starts_with("UID MOVE 1 "), "{moves:?}");
    assert_eq!(bridge.folder("INBOX").unwrap().messages.len(), 4);
}

#[tokio::test]
async fn bulk_move_mailbox_generation_changes_between_resolution_and_the_mutations_lock_the_whole_batch_is_rejected_nothing_is_moved()
 {
    let bridge = inbox_bridge(OLD_N, vec![subject(42, "msg")]).await;
    let service = service(&bridge);
    let email_id = id(42, Some(OLD));
    let uids = service
        .resolve_uids_for_bulk_op(
            "INBOX",
            Some(std::slice::from_ref(&email_id)),
            None,
            Some(OLD),
        )
        .await
        .unwrap();
    assert_eq!(uids, [42]);

    set_validity(&bridge, "INBOX", NEW_N);
    let result = service
        .bulk_move(&BulkInput {
            email_ids: Some(vec![email_id]),
            folder: Some("INBOX".into()),
            target_folder: "Archive".into(),
            resolved_uids: Some(uids),
            uid_validity: Some(OLD.into()),
            ..BulkInput::default()
        })
        .await
        .unwrap();
    assert_eq!(result.succeeded, 0);
    assert_eq!(result.failed, 1);
    assert!(
        result.results[0]
            .error
            .as_deref()
            .unwrap()
            .contains("entire resolved batch")
    );
    assert!(sent(&bridge, "UID MOVE").is_empty());
    assert!(has(&bridge, "INBOX", 42));
}

#[tokio::test]
async fn bulk_move_resolution_and_execution_under_the_same_generation_batch_succeeds_exactly_as_before()
 {
    let bridge = inbox_bridge(NEW_N, vec![subject(42, "msg")]).await;
    let service = service(&bridge);
    let email_id = id(42, Some(NEW));
    let uids = service
        .resolve_uids_for_bulk_op(
            "INBOX",
            Some(std::slice::from_ref(&email_id)),
            None,
            Some(NEW),
        )
        .await
        .unwrap();
    let result = service
        .bulk_move(&BulkInput {
            email_ids: Some(vec![email_id]),
            folder: Some("INBOX".into()),
            target_folder: "Archive".into(),
            resolved_uids: Some(uids),
            uid_validity: Some(NEW.into()),
            ..BulkInput::default()
        })
        .await
        .unwrap();
    assert_eq!(result.succeeded, 1);
    assert_eq!(result.failed, 0);
}

// move_thread re-checks each match's own generation before moving it.

#[tokio::test]
async fn move_thread_mailbox_generation_changes_between_resolution_and_the_mutations_lock_the_match_is_rejected_nothing_is_moved()
 {
    let bridge = inbox_bridge(OLD_N, vec![message(42)]).await;
    // The gap between operations leaves room to recreate the folder after the thread's last search.
    let service = slow_service(&bridge, 300);
    let input = ThreadInput {
        message_id: "<m42@fake.bridge>".into(),
        destination: "Archive".into(),
        ..ThreadInput::default()
    };
    let (result, recreated) = recreate_during(
        &bridge,
        |c| c.contains("REFERENCES"),
        "INBOX",
        NEW_N,
        service.move_thread(&input),
    )
    .await;
    assert!(recreated);
    let result = result.unwrap();
    assert_eq!(result.moved, 0);
    assert_eq!(result.not_moved, 1);
    assert!(sent(&bridge, "UID MOVE").is_empty());
    assert!(has(&bridge, "INBOX", 42));
}

#[tokio::test]
async fn move_thread_resolution_and_execution_under_the_same_generation_the_match_succeeds_exactly_as_before()
 {
    let bridge = inbox_bridge(NEW_N, vec![message(42)]).await;
    let result = service(&bridge)
        .move_thread(&ThreadInput {
            message_id: "<m42@fake.bridge>".into(),
            destination: "Archive".into(),
            ..ThreadInput::default()
        })
        .await
        .unwrap();
    assert_eq!(result.moved, 1);
    assert_eq!(result.not_moved, 0);
    assert_eq!(sent(&bridge, "UID MOVE").len(), 1);
}
