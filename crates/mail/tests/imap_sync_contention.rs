//! A read issued while a sync is fetching from a slow Bridge is not queued behind that fetch.
#![allow(clippy::unwrap_used)]

mod imap_common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use imap_common::*;
use pmb_mail::simple_imap::SyncEmailsInput;
use pmb_mail::testing::fake_bridge::FakeFolder;

#[tokio::test(flavor = "multi_thread")]
async fn a_read_during_a_slow_sync_is_not_queued_behind_it() {
    let bridge = bridge_with(vec![(
        "INBOX".into(),
        FakeFolder::new(7, (1..=40).map(message).collect()),
    )])
    .await;
    let service = Arc::new(service(&bridge));
    service.get_folders(false).await.unwrap();
    service.connect_label_pool().await;
    let started = Instant::now();
    service.get_email_by_id("INBOX::40").await.unwrap();
    let baseline = started.elapsed();

    bridge.delay_next("UID FETCH 1:25 (UID FLAGS ENVELOPE", 6000);
    let sync = {
        let service = service.clone();
        tokio::spawn(async move {
            service
                .collect_emails_for_index(SyncEmailsInput {
                    folder: Some("INBOX".into()),
                    limit_per_folder: Some(100),
                    ..SyncEmailsInput::default()
                })
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    let started = Instant::now();
    service.get_email_by_id("INBOX::1").await.unwrap();
    let took = started.elapsed();
    eprintln!("read alone {baseline:?}, during a sync whose fetch takes 6 s {took:?}");
    assert!(
        !sync.is_finished(),
        "the read finished after the sync's fetch"
    );
    assert_eq!(sync.await.unwrap().unwrap().emails.len(), 40);
    assert!(
        took < baseline + Duration::from_millis(1500),
        "the read waited for the sync: {took:?} vs {baseline:?}"
    );
}

async fn ready_inbox() -> (
    pmb_mail::testing::fake_bridge::FakeBridge,
    Arc<pmb_mail::SimpleImapService>,
) {
    let bridge = bridge_with(vec![(
        "INBOX".into(),
        FakeFolder::new(7, (1..=40).map(message).collect()),
    )])
    .await;
    let service = Arc::new(service(&bridge));
    service.get_folders(false).await.unwrap();
    service.connect_label_pool().await;
    service.get_email_by_id("INBOX::40").await.unwrap();
    (bridge, service)
}

// Another call holds the main connection with a command Bridge answers 10 s late.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_does_not_wait_for_a_long_command_on_the_main_connection() {
    let (bridge, service) = ready_inbox().await;
    bridge.delay_next("UID FETCH 39 ", 10_000);
    let holder = {
        let service = service.clone();
        tokio::spawn(async move { service.get_email_by_id("INBOX::39").await })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    let started = Instant::now();
    service.get_email_by_id("INBOX::1").await.unwrap();
    let took = started.elapsed();
    eprintln!("a read behind a 10 s command: {took:?}");
    assert!(!holder.is_finished());
    assert!(took < Duration::from_millis(3000), "{took:?}");
    holder.await.unwrap().unwrap();
}

// A caller gave up on a command Bridge never answers (here: 60 s late): the next read does not inherit the wait.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_does_not_inherit_a_command_another_caller_gave_up_on() {
    let (bridge, service) = ready_inbox().await;
    bridge.delay_next("UID FETCH 39 ", 60_000);
    let abandoned = {
        let service = service.clone();
        tokio::spawn(async move { service.get_email_by_id("INBOX::39").await })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    abandoned.abort();
    let started = Instant::now();
    service.get_email_by_id("INBOX::1").await.unwrap();
    let took = started.elapsed();
    eprintln!("a read after an abandoned 60 s command: {took:?}");
    assert!(took < Duration::from_millis(5000), "{took:?}");
}

// Seven reads at once (an agent's parallel tool calls) during a sync whose fetch takes 6 s: all answered quickly.
#[tokio::test(flavor = "multi_thread")]
async fn seven_concurrent_reads_during_a_long_sync_all_succeed_quickly() {
    let (bridge, service) = ready_inbox().await;
    bridge.delay_next("UID FETCH 1:25 (UID FLAGS ENVELOPE", 6000);
    let sync = {
        let service = service.clone();
        tokio::spawn(async move {
            service
                .collect_emails_for_index(SyncEmailsInput {
                    folder: Some("INBOX".into()),
                    limit_per_folder: Some(100),
                    ..SyncEmailsInput::default()
                })
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    let started = Instant::now();
    let reads = (1..=7).map(|uid| {
        let service = service.clone();
        tokio::spawn(async move { service.get_email_by_id(&format!("INBOX::{uid}")).await })
    });
    for read in futures::future::join_all(reads).await {
        read.unwrap().unwrap();
    }
    let took = started.elapsed();
    eprintln!("7 concurrent reads during a 6 s sync fetch: {took:?}");
    assert!(
        !sync.is_finished(),
        "the reads finished after the sync's fetch"
    );
    assert!(took < Duration::from_millis(1500), "{took:?}");
    assert_eq!(sync.await.unwrap().unwrap().emails.len(), 40);
}

// A read's FETCH that Bridge never answers (here: 60 s late) is detected, its connection replaced, and the read
// answered on the fresh one; reads queued behind it are served meanwhile. None waits for the 30 s timeout.
#[tokio::test(flavor = "multi_thread")]
async fn a_hung_read_is_recovered_and_the_reads_waiting_behind_it_succeed() {
    let (bridge, service) = ready_inbox().await;
    bridge.delay_next("UID FETCH 39 ", 60_000);
    let started = Instant::now();
    let hung = {
        let service = service.clone();
        tokio::spawn(async move { service.get_email_by_id("INBOX::39").await })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    let waiting = (1..=7).map(|uid| {
        let service = service.clone();
        tokio::spawn(async move {
            let started = Instant::now();
            service
                .get_email_by_id(&format!("INBOX::{uid}"))
                .await
                .unwrap();
            started.elapsed()
        })
    });
    let slowest = futures::future::join_all(waiting)
        .await
        .into_iter()
        .map(Result::unwrap)
        .max()
        .unwrap();
    hung.await.unwrap().unwrap();
    let recovered = started.elapsed();
    eprintln!(
        "reads behind a hung FETCH: slowest {slowest:?}; the hung read recovered after {recovered:?}"
    );
    assert!(slowest < Duration::from_millis(5000), "{slowest:?}");
    assert!(recovered < Duration::from_millis(15_000), "{recovered:?}");
}

// Bridge drops the connection under a read: the read is made again on a fresh connection, and succeeds.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_whose_connection_drops_is_retried_once_transparently() {
    let (bridge, service) = ready_inbox().await;
    bridge.delay_next("UID FETCH 39 ", 2000);
    let read = {
        let service = service.clone();
        tokio::spawn(async move { service.get_email_by_id("INBOX::39").await })
    };
    tokio::time::sleep(Duration::from_millis(500)).await;
    bridge.drop_connections();
    let detail = read.await.unwrap().unwrap();
    assert_eq!(detail.summary.uid, 39);
}

// Background before interactive: a sync does not start its next fetch while a read is running.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_pauses_between_fetches_while_a_read_runs() {
    let (bridge, service) = ready_inbox().await;
    bridge.delay_next("UID FETCH 39 ", 2000);
    let read = {
        let service = service.clone();
        tokio::spawn(async move { service.get_email_by_id("INBOX::39").await })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    let sync = {
        let service = service.clone();
        tokio::spawn(async move {
            service
                .collect_emails_for_index(SyncEmailsInput {
                    folder: Some("INBOX".into()),
                    limit_per_folder: Some(100),
                    ..SyncEmailsInput::default()
                })
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(1000)).await;
    let window_fetches = || {
        bridge
            .commands()
            .iter()
            .filter(|c| c.starts_with("UID FETCH 1:25 ") || c.starts_with("UID FETCH 26:40 "))
            .count()
    };
    assert_eq!(window_fetches(), 0, "the sync fetched while a read ran");
    read.await.unwrap().unwrap();
    assert_eq!(sync.await.unwrap().unwrap().emails.len(), 40);
    assert_eq!(window_fetches(), 2);
}

// ---- every step of a read is bounded (ADR-030) ------------------------------------------------------------------------

/// A read must answer well inside a client's 60 s: one hung step (READ_HANG_MS, 10 s), then a connection of its own.
const READ_BOUND: Duration = Duration::from_secs(16);

async fn timed_read(service: &pmb_mail::SimpleImapService, id: &str) -> Duration {
    let started = Instant::now();
    let read = service.get_email_by_id(id).await;
    let took = started.elapsed();
    assert!(read.is_ok(), "{id}: {:?} after {took:?}", read.err());
    assert!(took < READ_BOUND, "{id} took {took:?}");
    took
}

#[tokio::test(flavor = "multi_thread")]
async fn a_read_whose_login_hangs_answers_on_a_connection_of_its_own() {
    let bridge = bridge_with(vec![(
        "INBOX".into(),
        FakeFolder::new(7, (1..=5).map(message).collect()),
    )])
    .await;
    let service = service(&bridge);
    // The first connection's LOGIN is answered 40 s late.
    bridge.delay_next("LOGIN", 40_000);
    timed_read(&service, "INBOX::5").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_read_whose_select_hangs_answers_on_a_connection_of_its_own() {
    let bridge = bridge_with(vec![
        (
            "INBOX".into(),
            FakeFolder::new(7, (1..=5).map(message).collect()),
        ),
        (
            "Archive".into(),
            FakeFolder::new(8, (1..=5).map(message).collect()),
        ),
    ])
    .await;
    let service = service(&bridge);
    service.get_folders(false).await.unwrap();
    service.get_email_by_id("INBOX::5").await.unwrap();
    bridge.delay_next("EXAMINE \"Archive\"", 40_000);
    timed_read(&service, "Archive::5").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_read_that_finds_every_connection_taken_answers_on_a_connection_of_its_own() {
    let (bridge, service) = ready_inbox().await;
    // Four searches hold the main connection and the three label connections for 40 s.
    for _ in 0..4 {
        bridge.delay_next("UID SEARCH", 40_000);
    }
    let searches: Vec<_> = (0..4)
        .map(|_| {
            let service = service.clone();
            tokio::spawn(async move {
                service
                    .search_emails(&pmb_core::types::SearchEmailsInput {
                        folder: Some("INBOX".into()),
                        subject: Some("x".into()),
                        ..pmb_core::types::SearchEmailsInput::default()
                    })
                    .await
            })
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(2_500)).await;
    timed_read(&service, "INBOX::39").await;
    for search in searches {
        search.abort();
    }
}

// ---- a slow view opens; a view id reads its real copy (ADR-032) -------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn a_read_from_all_mail_waits_for_bridge_s_slow_examine() {
    let bridge = bridge_with(vec![
        (
            "INBOX".into(),
            FakeFolder::new(7, (1..=5).map(message).collect()),
        ),
        (
            "All Mail".into(),
            FakeFolder::new(8, (1..=5).map(message).collect()),
        ),
    ])
    .await;
    let service = service(&bridge);
    service.get_folders(false).await.unwrap();
    // Bridge builds All Mail from every message of the account: about 17 s on a large one, every time.
    for _ in 0..2 {
        bridge.delay_next("EXAMINE \"All Mail\"", 17_000);
    }
    let started = Instant::now();
    let read = service.get_email_by_id("All Mail::5").await;
    assert!(
        read.is_ok(),
        "{:?} after {:?}",
        read.err(),
        started.elapsed()
    );
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "{:?}",
        started.elapsed()
    );
}
