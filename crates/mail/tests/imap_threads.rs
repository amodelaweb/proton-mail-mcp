//! Reference test/thread-operations.test.mjs: move_thread / delete_thread / flag_thread report what failed, honour
//! maxBatchSize, and refuse a Message-ID that is not one. A thread here is real mail: uid 1 is the root
//! (`<m1@fake.bridge>`), the others reference it; a failing message is a server NO for its own UID,
//! which imapflow and this port report as "Command failed" (the reference stubs threw their own text).
#![allow(clippy::unwrap_used)]

mod imap_common;
mod imap_mutations_common;

use imap_common::*;
use imap_mutations_common::*;
use pmb_mail::simple_imap::ThreadInput;
use pmb_mail::testing::fake_bridge::{FakeBridge, FakeMessage, MessageOptions};

const ROOT: &str = "<m1@fake.bridge>";

fn thread(uids: &[u32]) -> Vec<FakeMessage> {
    uids.iter()
        .map(|uid| match uid {
            1 => message(1),
            _ => with(
                *uid,
                MessageOptions {
                    headers: vec![("References".into(), ROOT.into())],
                    ..Default::default()
                },
            ),
        })
        .collect()
}

async fn thread_bridge(uids: &[u32]) -> FakeBridge {
    inbox_bridge(100, thread(uids)).await
}

fn input() -> ThreadInput {
    ThreadInput {
        message_id: ROOT.into(),
        ..ThreadInput::default()
    }
}

#[tokio::test]
async fn delete_thread_reports_the_messages_it_could_not_delete_not_only_the_count_it_deleted() {
    let bridge = thread_bridge(&[1, 2, 3, 4]).await;
    bridge.fail_next("UID STORE 2 ", "NO cannot delete 2");
    bridge.fail_next("UID STORE 4 ", "NO cannot delete 4");
    let result = service(&bridge)
        .delete_thread(&ThreadInput {
            permanent: true,
            ..input()
        })
        .await
        .unwrap();
    assert_eq!(result.deleted, 2);
    assert_eq!(result.not_deleted, 2);
    let errors = result.errors.unwrap();
    // imapflow (and this port) report a NO as "Command failed"; the entry names the message it is about.
    assert_eq!(
        errors,
        ["INBOX uid 2: Command failed", "INBOX uid 4: Command failed"]
    );
}

#[tokio::test]
async fn flag_thread_reports_the_messages_it_could_not_flag() {
    let bridge = thread_bridge(&[1, 2, 3]).await;
    bridge.fail_next("UID STORE 3 ", "NO cannot flag 3");
    let result = service(&bridge)
        .flag_thread(&ThreadInput {
            flags_to_add: vec!["\\Seen".into()],
            ..input()
        })
        .await
        .unwrap();
    assert_eq!(result.affected, 2);
    assert_eq!(result.not_affected, 1);
    let errors = result.errors.unwrap();
    assert_eq!(errors, ["INBOX uid 3: Command failed"]);
}

#[tokio::test]
async fn move_thread_reports_why_a_message_was_not_moved() {
    let bridge = thread_bridge(&[1, 2]).await;
    bridge.fail_next("UID MOVE 1 ", "NO cannot move 1");
    let result = service(&bridge)
        .move_thread(&ThreadInput {
            destination: "Archive".into(),
            ..input()
        })
        .await
        .unwrap();
    assert_eq!(result.moved, 1);
    assert_eq!(result.not_moved, 1);
    let errors = result.errors.unwrap();
    assert_eq!(errors, ["INBOX uid 1: Command failed"]);
}

#[tokio::test]
async fn a_thread_bigger_than_max_batch_size_is_refused_before_anything_is_touched_by_all_three_operations()
 {
    for method in ["move_thread", "delete_thread", "flag_thread"] {
        let bridge = thread_bridge(&[1, 2, 3, 4, 5]).await;
        let service = service(&bridge);
        let input = ThreadInput {
            max_batch_size: Some(3),
            destination: "Archive".into(),
            flags_to_add: vec!["\\Seen".into()],
            ..input()
        };
        let error = match method {
            "move_thread" => service.move_thread(&input).await.map(drop),
            "delete_thread" => service.delete_thread(&input).await.map(drop),
            _ => service.flag_thread(&input).await.map(drop),
        }
        .unwrap_err()
        .to_string()
        .to_lowercase();
        let ordered = error
            .find('5')
            .and_then(|five| error[five..].find("exceeds").map(|e| e + five))
            .is_some_and(|exceeds| error[exceeds..].contains('3'));
        assert!(
            ordered || error.contains("exceeds") && error.contains("limit"),
            "{method}: {error}"
        );
        for command in ["UID MOVE", "UID STORE", "UID EXPUNGE"] {
            assert!(
                sent(&bridge, command).is_empty(),
                "{method} acted although the batch was too big"
            );
        }
        assert_eq!(bridge.folder("INBOX").unwrap().messages.len(), 5);
    }
}

#[tokio::test]
async fn a_dry_run_does_not_enforce_the_limit_but_still_reports_how_many_messages_the_thread_has() {
    let bridge = thread_bridge(&[1, 2, 3, 4, 5]).await;
    let result = service(&bridge)
        .delete_thread(&ThreadInput {
            max_batch_size: Some(3),
            dry_run: true,
            ..input()
        })
        .await
        .unwrap();
    assert_eq!(result.deleted, 5);
    assert!(result.dry_run);
}

#[tokio::test]
async fn a_message_id_that_is_not_one_is_refused_without_searching_the_mailbox() {
    let long = format!("{}@y.example", "x".repeat(1000));
    for bad in [
        "@",
        "",
        "  ",
        "ab",
        "<>",
        "<@>",
        "no-at-sign",
        "a b@c",
        "<a@b",
        long.as_str(),
    ] {
        let bridge = thread_bridge(&[1]).await;
        let error = service(&bridge)
            .move_thread(&ThreadInput {
                message_id: bad.into(),
                destination: "Archive".into(),
                dry_run: true,
                ..ThreadInput::default()
            })
            .await
            .unwrap_err();
        assert!(
            error.is_invalid_argument(),
            "{:?}: {error}",
            &bad[..bad.len().min(20)]
        );
        assert!(sent(&bridge, "UID SEARCH").is_empty());
    }
}

#[tokio::test]
async fn a_real_message_id_is_accepted_with_or_without_the_angle_brackets() {
    for good in [
        "<CAF=abc123@mail.gmail.com>",
        "abc.def@mail.example",
        "<20260101.123@host.example>",
    ] {
        let bridge = thread_bridge(&[1]).await;
        let result = service(&bridge)
            .move_thread(&ThreadInput {
                message_id: good.into(),
                destination: "Archive".into(),
                dry_run: true,
                ..ThreadInput::default()
            })
            .await
            .unwrap();
        assert_eq!(result.moved, 0, "{good}");
        assert!(!sent(&bridge, "UID SEARCH").is_empty(), "{good}");
    }
}
