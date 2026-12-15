//! Reference test/imap-status-guards.test.mjs and test/imap-fetchone-guards.test.mjs: a STATUS that produces no data
//! falls back to the selected mailbox (or "unverifiable"), and a permanent delete of a UID that is not there is
//! refused before anything is expunged. "STATUS produced nothing" is a tagged OK with no untagged STATUS line.
#![allow(clippy::unwrap_used)]

mod imap_common;
mod imap_mutations_common;

use imap_common::*;
use imap_mutations_common::*;
use pmb_core::helpers::create_email_id;
use pmb_mail::simple_imap::FolderStats;
use pmb_mail::testing::fake_bridge::{FakeFolder, MessageOptions};

fn status_says_nothing(bridge: &pmb_mail::testing::fake_bridge::FakeBridge) {
    bridge.fail_next("STATUS", "OK STATUS completed");
}

#[tokio::test]
async fn get_folder_stats_falls_back_to_the_selected_mailbox_when_status_returns_false() {
    // 7 messages, the highest UID 41: UIDNEXT 42.
    let bridge = bridge_with(vec![(
        "INBOX".into(),
        FakeFolder::new(114_504_891, messages(&[1, 2, 3, 4, 5, 6, 41])),
    )])
    .await;
    status_says_nothing(&bridge);
    let stats = service(&bridge)
        .get_folder_stats(Some("INBOX"))
        .await
        .unwrap();
    assert_eq!(
        stats,
        FolderStats {
            folder: "INBOX".into(),
            total: 7,
            unseen: 0,
            uid_next: Some(42),
            uid_validity: Some("114504891".into()),
        }
    );
}

#[tokio::test]
async fn get_folder_stats_prefers_status_values_when_status_answers() {
    let read = |uid| {
        with(
            uid,
            MessageOptions {
                flags: seen(),
                ..Default::default()
            },
        )
    };
    let mut inbox: Vec<_> = (1..=7).map(read).collect();
    inbox.extend([message(8), message(49)]);
    let bridge = bridge_with(vec![("INBOX".into(), FakeFolder::new(5, inbox))]).await;
    let stats = service(&bridge)
        .get_folder_stats(Some("INBOX"))
        .await
        .unwrap();
    assert_eq!(
        stats,
        FolderStats {
            folder: "INBOX".into(),
            total: 9,
            unseen: 2,
            uid_next: Some(50),
            uid_validity: Some("5".into()),
        }
    );
    assert!(!sent(&bridge, "STATUS").is_empty());
}

#[tokio::test]
async fn get_mailbox_uid_validity_returns_undefined_unverifiable_not_blocking_when_status_returns_false()
 {
    let bridge = bridge_with(vec![("Archive".into(), FakeFolder::new(77, Vec::new()))]).await;
    let service = service(&bridge);
    status_says_nothing(&bridge);
    assert_eq!(
        service.get_mailbox_uid_validity("Archive").await.unwrap(),
        None
    );
    assert_eq!(
        service
            .get_mailbox_uid_validity("Archive")
            .await
            .unwrap()
            .as_deref(),
        Some("77")
    );
}

#[tokio::test]
async fn delete_email_does_not_delete_when_fetch_one_returns_false_no_such_message() {
    let bridge = inbox_bridge(114_504_891, messages(&[1])).await;
    let error = service(&bridge)
        .delete_email(&create_email_id("INBOX", 999, Some("114504891")), None)
        .await
        .unwrap_err();
    assert!(
        error.to_string().to_lowercase().contains("not found"),
        "{error}"
    );
    assert!(
        sent(&bridge, "UID STORE").is_empty() && sent(&bridge, "UID EXPUNGE").is_empty(),
        "no EXPUNGE may be issued against a message that is not there"
    );
}

#[tokio::test]
async fn delete_email_still_deletes_a_message_fetch_one_finds() {
    let bridge = inbox_bridge(114_504_891, messages(&[999])).await;
    let result = service(&bridge)
        .delete_email(&create_email_id("INBOX", 999, Some("114504891")), None)
        .await
        .unwrap();
    assert!(result.deleted);
    assert!(!has(&bridge, "INBOX", 999));
}
