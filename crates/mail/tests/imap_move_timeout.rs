//! A MOVE that outlasts its bound is checked before the answer: Bridge often finishes it late (a large folder the
//! index is catching up on), so the tool says moved or not moved, and "unknown" only when the check itself fails.
#![allow(clippy::unwrap_used)]

mod imap_common;

use std::time::{Duration, Instant};

use imap_common::*;
use pmb_core::helpers::create_email_id;
use pmb_mail::simple_imap::{BulkInput, ThreadInput};
use pmb_mail::testing::fake_bridge::{FakeBridge, FakeFolder};

const SOURCE: &str = "Folders/Promo/Other";
const UID: u32 = 60259;

async fn promo_bridge() -> FakeBridge {
    bridge_with(vec![
        ("INBOX".into(), FakeFolder::new(7, vec![message(1)])),
        (
            SOURCE.into(),
            FakeFolder::new(122_158_288, vec![message(UID)]),
        ),
    ])
    .await
}

fn source_id() -> String {
    create_email_id(SOURCE, UID, Some("122158288"))
}

fn in_source(bridge: &FakeBridge) -> bool {
    bridge.folder(SOURCE).unwrap().message(UID).is_some()
}

/// The answer came from the check after the timeout, not from the MOVE's own late reply.
fn checked(bridge: &FakeBridge) -> bool {
    bridge
        .commands()
        .iter()
        .any(|c| c.contains("UID SEARCH UID "))
}

/// The service with a MOVE bound short enough to outlast in a test.
fn impatient(bridge: &FakeBridge) -> pmb_mail::SimpleImapService {
    let mut service = service(bridge);
    service.set_move_timeout(Duration::from_millis(300));
    service
}

#[tokio::test]
async fn a_move_answered_after_its_timeout_that_the_server_completed_reports_success() {
    let bridge = promo_bridge().await;
    bridge.delay_next("UID MOVE", 1_000);
    let moved = impatient(&bridge)
        .move_email(&source_id(), "INBOX", None)
        .await
        .unwrap();
    assert!(checked(&bridge));
    assert!(!in_source(&bridge));
    let target_uid = moved.target_uid.unwrap();
    let copy = bridge.folder("INBOX").unwrap();
    assert_eq!(
        copy.message(target_uid).unwrap().message_id,
        format!("<m{UID}@fake.bridge>")
    );
    assert_eq!(
        moved.target_email_id.as_deref(),
        Some(create_email_id("INBOX", target_uid, Some("7")).as_str())
    );
}

#[tokio::test]
async fn a_move_that_timed_out_and_did_not_happen_reports_not_moved() {
    let bridge = promo_bridge().await;
    bridge.delay_next("UID MOVE", 60_000);
    let started = Instant::now();
    let error = impatient(&bridge)
        .move_email(&source_id(), "INBOX", None)
        .await
        .unwrap_err();
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
    assert!(in_source(&bridge));
    assert!(
        error
            .message
            .contains("it was not moved: it is still in Folders/Promo/Other"),
        "{error}"
    );
    assert!(!error.message.contains("unknown"), "{error}");
}

#[tokio::test]
async fn a_move_whose_check_fails_keeps_the_outcome_unknown() {
    let bridge = promo_bridge().await;
    bridge.delay_next("UID MOVE", 60_000);
    bridge.fail_next("UID SEARCH", "NO search broke");
    let error = impatient(&bridge)
        .move_email(&source_id(), "INBOX", None)
        .await
        .unwrap_err();
    assert!(error.message.contains("The outcome is unknown"), "{error}");
    assert!(error.message.contains("checking failed"), "{error}");
}

#[tokio::test]
async fn archive_trash_and_restore_share_the_check() {
    let bridge = bridge_with(vec![
        (
            "INBOX".into(),
            FakeFolder::new(7, Vec::new()).special("\\Inbox"),
        ),
        (
            SOURCE.into(),
            FakeFolder::new(122_158_288, vec![message(UID)]),
        ),
    ])
    .await;
    bridge.delay_next("UID MOVE", 1_000);
    let moved = impatient(&bridge)
        .restore_email(&source_id(), None, None)
        .await
        .unwrap();
    assert!(checked(&bridge));
    assert_eq!(moved.target_folder, "INBOX");
    assert!(moved.target_email_id.is_some());
    assert!(!in_source(&bridge));
}

#[tokio::test]
async fn a_bulk_move_answered_after_its_timeout_reports_each_message_as_it_ended() {
    let bridge = bridge_with(vec![
        ("INBOX".into(), FakeFolder::new(7, Vec::new())),
        (
            SOURCE.into(),
            FakeFolder::new(5, vec![message(1), message(2)]),
        ),
    ])
    .await;
    bridge.delay_next("UID MOVE", 1_000);
    let result = impatient(&bridge)
        .bulk_move(&BulkInput {
            folder: Some(SOURCE.into()),
            resolved_uids: Some(vec![1, 2]),
            target_folder: "INBOX".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(checked(&bridge));
    assert_eq!((result.succeeded, result.failed), (2, 0), "{result:?}");
    assert!(result.results.iter().all(|e| e.target_email_id.is_some()));
}

#[tokio::test]
async fn a_bulk_move_that_timed_out_and_did_not_happen_reports_each_not_moved() {
    let bridge = bridge_with(vec![
        ("INBOX".into(), FakeFolder::new(7, Vec::new())),
        (
            SOURCE.into(),
            FakeFolder::new(5, vec![message(1), message(2)]),
        ),
    ])
    .await;
    bridge.delay_next("UID MOVE", 60_000);
    let result = impatient(&bridge)
        .bulk_move(&BulkInput {
            folder: Some(SOURCE.into()),
            resolved_uids: Some(vec![1, 2]),
            target_folder: "INBOX".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!((result.succeeded, result.failed), (0, 2), "{result:?}");
    assert!(
        result
            .results
            .iter()
            .all(|e| e.error.as_deref().unwrap().contains("was not moved")),
        "{result:?}"
    );
}

#[tokio::test]
async fn a_thread_move_answered_after_its_timeout_counts_the_message_moved() {
    let bridge = promo_bridge().await;
    bridge.delay_next("UID MOVE", 1_000);
    let result = impatient(&bridge)
        .move_thread(&ThreadInput {
            message_id: format!("<m{UID}@fake.bridge>"),
            destination: "INBOX".into(),
            across_folders: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(checked(&bridge));
    assert_eq!((result.moved, result.not_moved), (1, 0), "{result:?}");
    assert!(!in_source(&bridge));
}
