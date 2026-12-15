//! Reference test/idle-lifecycle.test.mjs and test/idle-yields-lock.test.mjs, against the fake Bridge.
//!
//! Not ported: "disconnect() forgets only the client it closed": `disconnect` takes the connection lock, so no
//! other call can install a connection while it logs out. "the IDLE listeners are removed again": there are no
//! listeners; the equivalent (a failed IDLE leaves the service usable) is below.
#![allow(clippy::unwrap_used)]

mod imap_common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use imap_common::*;
use pmb_mail::testing::fake_bridge::{FakeBridge, MessageOptions};

fn shared(bridge: &FakeBridge) -> Arc<pmb_mail::SimpleImapService> {
    Arc::new(service(bridge))
}

fn new_mail(uid: u32) -> pmb_mail::testing::fake_bridge::FakeMessage {
    with(
        uid,
        MessageOptions {
            subject: Some(format!("New {uid}")),
            ..Default::default()
        },
    )
}

#[tokio::test]
async fn a_change_during_idle_is_reported_as_an_exists_event() {
    let bridge = bridge().await;
    let service = shared(&bridge);
    let waiting = {
        let service = service.clone();
        tokio::spawn(async move {
            service
                .wait_for_mailbox_changes(Some("INBOX"), Some(5_000))
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    bridge.add_message("INBOX", new_mail(4));
    let result = waiting.await.unwrap().unwrap();
    assert!(result.changed);
    assert_eq!(result.events[0]["type"], "exists");
    assert_eq!(result.events[0]["count"], 4);
    assert!(bridge.commands().contains(&"IDLE".to_owned()));
    let status = service.get_idle_status();
    assert_eq!(status["lastIdleEventCount"], 1);
    // The connection is reused afterwards.
    service.ping().await.unwrap();
    assert_eq!(bridge.logins(), 1);
}

#[tokio::test]
async fn an_idle_without_changes_lasts_its_timeout() {
    let bridge = bridge().await;
    let service = service(&bridge);
    let started = Instant::now();
    let result = service
        .wait_for_mailbox_changes(Some("INBOX"), Some(1_000))
        .await
        .unwrap();
    assert!(!result.changed);
    assert_eq!(result.timeout_ms, 1_000);
    assert!(
        started.elapsed() >= Duration::from_millis(900),
        "{:?}",
        started.elapsed()
    );
    // Ended at its own 1 s timeout, not by the hard deadline at 1 s + 5 s; the rest is margin for a busy machine.
    assert!(started.elapsed() < Duration::from_millis(5_900));
}

#[tokio::test]
async fn a_failed_connection_does_not_leave_the_folder_marked_as_watched() {
    let bridge = bridge().await;
    bridge.fail_next("LOGIN", "NO [UNAVAILABLE] Bridge is starting");
    let service = shared(&bridge);
    let error = service
        .wait_for_mailbox_changes(Some("INBOX"), Some(1_000))
        .await
        .unwrap_err();
    assert!(error.message.contains("Authentication failed"), "{error:?}");
    let second = {
        let service = service.clone();
        tokio::spawn(async move {
            service
                .wait_for_mailbox_changes(Some("INBOX"), Some(3_000))
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    bridge.add_message("INBOX", new_mail(4));
    let second = second.await.unwrap().unwrap();
    assert!(
        second.changed,
        "the second call really watches instead of returning at once"
    );
}

#[tokio::test]
async fn a_caller_that_arrives_while_idle_is_active_waits_for_a_change_instead_of_answering_none() {
    let bridge = bridge().await;
    let service = shared(&bridge);
    let background = {
        let service = service.clone();
        tokio::spawn(async move {
            // Short cycles, as the background watcher runs them.
            for _ in 0..20 {
                let result = service
                    .wait_for_mailbox_changes(Some("INBOX"), Some(1_000))
                    .await
                    .unwrap();
                if result.changed {
                    return;
                }
            }
        })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    let started = Instant::now();
    let waiter = {
        let service = service.clone();
        tokio::spawn(async move {
            service
                .wait_for_mailbox_changes(Some("INBOX"), Some(5_000))
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(1_400)).await;
    bridge.add_message("INBOX", new_mail(4));
    let waiter = waiter.await.unwrap().unwrap();
    assert!(waiter.changed);
    assert_eq!(waiter.timeout_ms, 5_000, "the waiter's own timeout");
    assert_eq!(waiter.events[0]["count"], 4);
    assert!(
        started.elapsed() >= Duration::from_millis(1_300),
        "it waited for the cycle that saw the change"
    );
    background.await.unwrap();
    // Only one IDLE ran at a time: one connection, one login.
    assert_eq!(bridge.logins(), 1);
}

#[tokio::test]
async fn a_waiter_whose_own_timeout_passes_with_no_change_answers_no_changes_at_that_time() {
    let bridge = bridge().await;
    let service = shared(&bridge);
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let watcher = {
        let (service, stop) = (service.clone(), stop.clone());
        tokio::spawn(async move {
            while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                service
                    .wait_for_mailbox_changes(Some("INBOX"), Some(1_000))
                    .await
                    .unwrap();
            }
        })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    let started = Instant::now();
    let result = service
        .wait_for_mailbox_changes(Some("INBOX"), Some(1_000))
        .await
        .unwrap();
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(!result.changed);
    let waited = started.elapsed();
    assert!(
        waited >= Duration::from_millis(900),
        "answered after {waited:?}, expected about its 1000 ms timeout"
    );
    watcher.await.unwrap();
}

#[tokio::test]
async fn an_idle_on_a_folder_that_cannot_be_opened_fails_and_leaves_the_service_usable() {
    let bridge = bridge().await;
    let service = service(&bridge);
    let error = service
        .wait_for_mailbox_changes(Some("Folders/Gone"), Some(1_000))
        .await
        .unwrap_err();
    assert_eq!(
        error.response_text.as_deref(),
        Some("Mailbox does not exist")
    );
    service.ping().await.unwrap();
    let started = Instant::now();
    service
        .wait_for_mailbox_changes(Some("INBOX"), Some(1_000))
        .await
        .unwrap();
    assert!(
        started.elapsed() >= Duration::from_millis(900),
        "a later IDLE still blocks"
    );
}

#[tokio::test]
async fn an_operation_waiting_for_the_connection_does_not_sit_behind_a_30_s_idle() {
    let bridge = bridge().await;
    let service = shared(&bridge);
    let idle = {
        let service = service.clone();
        tokio::spawn(async move {
            service
                .wait_for_mailbox_changes(Some("INBOX"), Some(30_000))
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    let logins = bridge.logins();
    let started = Instant::now();
    let stats = service.get_folder_stats(Some("Sent")).await.unwrap();
    let waited = started.elapsed();
    assert_eq!(stats.total, 1);
    // Far under the 30 s idle period, with margin for a busy machine; the IDLE was ended gracefully, not given up
    // on with its connection after 3 s.
    assert!(
        waited < Duration::from_secs(15),
        "operation waited {waited:?}; it must not wait out the idle period"
    );
    assert_eq!(bridge.logins(), logins, "the connection was dropped");
    let result = idle.await.unwrap().unwrap();
    assert!(!result.changed);
    assert!(bridge.commands().contains(&"IDLE".to_owned()));
}

#[tokio::test]
async fn many_operations_in_a_row_each_get_the_connection_promptly_while_a_watcher_keeps_re_entering_idle()
 {
    let bridge = bridge().await;
    let service = shared(&bridge);
    let watching = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let watcher = {
        let (service, watching) = (service.clone(), watching.clone());
        tokio::spawn(async move {
            while watching.load(std::sync::atomic::Ordering::SeqCst) {
                service
                    .wait_for_mailbox_changes(Some("INBOX"), Some(30_000))
                    .await
                    .unwrap();
            }
        })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    let logins = bridge.logins();
    let started = Instant::now();
    for folder in [
        "INBOX",
        "Sent",
        "Folders/Geek",
        "INBOX",
        "Sent",
        "Folders/Geek",
        "INBOX",
    ] {
        service.get_folder_stats(Some(folder)).await.unwrap();
    }
    let total = started.elapsed();
    // Each IDLE was ended gracefully, not given up on with its connection after 3 s.
    assert_eq!(bridge.logins(), logins, "a connection was dropped");
    watching.store(false, std::sync::atomic::Ordering::SeqCst);
    // An operation makes the pending IDLE end, so the watcher loop can finish.
    service.ping().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), watcher)
        .await
        .unwrap()
        .unwrap();
    // Far under one 30 s idle period, with margin for a busy machine.
    assert!(
        total < Duration::from_secs(15),
        "7 folder switches took {total:?}"
    );
}

#[tokio::test]
async fn without_any_idle_running_operations_leave_no_waiter_behind() {
    let bridge = bridge().await;
    let service = service(&bridge);
    service.get_folder_stats(Some("INBOX")).await.unwrap();
    assert!(
        service
            .get_folder_stats(Some("Folders/Gone"))
            .await
            .is_err()
    );
    // A waiter count left behind would make the next IDLE yield at once.
    let started = Instant::now();
    service
        .wait_for_mailbox_changes(Some("INBOX"), Some(1_000))
        .await
        .unwrap();
    assert!(started.elapsed() >= Duration::from_millis(900));
}
