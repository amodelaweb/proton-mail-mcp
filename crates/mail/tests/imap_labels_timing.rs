//! ADR-015 timings on the fake Bridge, with some commands answered late as a busy Bridge does. One test running the
//! cases in turn, so no other test competes for the machine while they are timed; connections are opened before
//! timing (a debug build's TLS handshake is slow, and not what is measured). The late answers are long, so the gap
//! between "concurrent" and "serial" leaves seconds of margin for a busy machine.
#![allow(clippy::unwrap_used)]

mod imap_common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use imap_common::*;
use pmb_mail::SimpleImapService;
use pmb_mail::testing::fake_bridge::{FakeBridge, FakeFolder};

fn slow(bridge: &FakeBridge, prefix: &str, times: usize, ms: u64) {
    for _ in 0..times {
        bridge.delay_next(prefix, ms);
    }
}

fn count_where(bridge: &FakeBridge, wanted: impl Fn(&str) -> bool) -> usize {
    bridge.commands().iter().filter(|c| wanted(c)).count()
}

async fn labels(service: &SimpleImapService, id: &str) -> Vec<String> {
    service.get_email_by_id(id).await.unwrap().summary.labels
}

async fn ready(bridge: &FakeBridge) -> Arc<SimpleImapService> {
    let service = Arc::new(service(bridge));
    service.get_folders(false).await.unwrap();
    service.connect_label_pool().await;
    service
}

/// INBOX with messages 1 and 1200, Labels/Big holding 1..=1200, Labels/Small holding 1.
async fn big_label() -> FakeBridge {
    bridge_with(vec![
        (
            "INBOX".into(),
            FakeFolder::new(7, vec![message(1), message(1200)]),
        ),
        (
            "Labels/Big".into(),
            FakeFolder::new(20, (1..=1200).map(message).collect()),
        ),
        ("Labels/Small".into(), FakeFolder::new(21, vec![message(1)])),
    ])
    .await
}

async fn a_cold_list_of_many_folders_spreads_its_status_over_the_connections() {
    let folders = (0..64)
        .map(|i| (format!("Folders/F{i:02}"), FakeFolder::new(100 + i, vec![])))
        .collect();
    let bridge = bridge_with(folders).await;
    let service = service(&bridge);
    service.connect().await.unwrap();
    service.connect_label_pool().await;
    slow(&bridge, "STATUS", 64, 200);
    let started = Instant::now();
    assert_eq!(service.get_folders(true).await.unwrap().len(), 64);
    let took = started.elapsed();
    eprintln!("64 STATUS at 200 ms each: {took:?} (serial: 12.8 s)");
    assert_eq!(
        bridge.logins(),
        4,
        "the main connection and the three others"
    );
    assert!(took < Duration::from_millis(8000), "{took:?}");
}

async fn a_cold_read_answers_within_its_budget_and_says_its_labels_are_incomplete() {
    let mut folders = vec![("INBOX".to_string(), FakeFolder::new(7, vec![message(1)]))];
    folders.extend((0..12).map(|i| {
        (
            format!("Labels/L{i:02}"),
            FakeFolder::new(200 + i, vec![message(1)]),
        )
    }));
    let bridge = bridge_with(folders).await;
    let service = ready(&bridge).await;
    slow(&bridge, "EXAMINE \"LABELS/", 12, 800);
    // A read waits for label folders only within its budget, and says when it had no time for some.
    let started = Instant::now();
    let cold = service.get_email_by_id("INBOX::1").await.unwrap();
    let cold_took = started.elapsed();
    assert!(cold.summary.labels.len() < 12, "{:?}", cold.summary.labels);
    assert_eq!(cold.labels_complete, Some(false));
    assert!(cold_took < Duration::from_millis(2000), "{cold_took:?}");
    // The folders cut off finish on their connections; later reads catch up, each as quick, and once every folder
    // was checked the answer is whole and says nothing more.
    let caught_up = Instant::now();
    let warm = loop {
        let started = Instant::now();
        let detail = service.get_email_by_id("INBOX::1").await.unwrap();
        let took = started.elapsed();
        assert!(took < Duration::from_millis(2000), "{took:?}");
        if detail.labels_complete.is_none() {
            break took;
        }
        assert!(caught_up.elapsed() < Duration::from_secs(20));
    };
    assert_eq!(labels(&service, "INBOX::1").await.len(), 12);
    eprintln!(
        "12 label folders, EXAMINE at 800 ms: cold {cold_took:?} (serial: 9.6 s), complete after {:?}, warm {warm:?}",
        caught_up.elapsed()
    );
}

async fn a_read_during_an_unfinished_fill_is_answered_by_search_without_waiting_for_it() {
    let bridge = big_label().await;
    let service = ready(&bridge).await;
    // The background's first two batches take four seconds each.
    slow(&bridge, "UID FETCH 1200,", 1, 4000);
    slow(&bridge, "UID FETCH 1000,", 1, 4000);
    service.start_label_warmup();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let started = Instant::now();
    assert_eq!(
        labels(&service, "INBOX::1").await,
        ["Labels/Big", "Labels/Small"]
    );
    let took = started.elapsed();
    eprintln!("a read during a slow background fill: {took:?}");
    assert!(
        took < Duration::from_millis(2000),
        "the read waited for the fill: {took:?}"
    );
    assert!(count_where(&bridge, |c| c.starts_with("UID SEARCH HEADER MESSAGE-ID")) >= 1);
}

async fn the_warm_up_never_delays_a_concurrent_read() {
    let quiet = big_label().await;
    let alone = ready(&quiet).await;
    let started = Instant::now();
    labels(&alone, "INBOX::1").await;
    let baseline = started.elapsed();

    let bridge = big_label().await;
    let service = ready(&bridge).await;
    // Each background batch takes 1.2 s, so the fill is still going while the reads run.
    for batch in ["1200,", "1000,", "800,", "600,", "400,", "200,"] {
        bridge.delay_next(&format!("UID FETCH {batch}"), 1200);
    }
    service.start_label_warmup();
    // Its own connection is open and the fill under way before reads are timed.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let mut slowest = Duration::ZERO;
    for _ in 0..5 {
        let started = Instant::now();
        assert_eq!(
            labels(&service, "INBOX::1").await,
            ["Labels/Big", "Labels/Small"]
        );
        slowest = slowest.max(started.elapsed());
    }
    eprintln!("read alone {baseline:?}, slowest read during the warm-up {slowest:?}");
    assert!(
        slowest < baseline * 3 + Duration::from_millis(600),
        "{slowest:?} vs {baseline:?}"
    );
}

async fn enrichment_fetches_never_delay_a_read() {
    let bridge = big_label().await;
    let service = ready(&bridge).await;
    let started = Instant::now();
    labels(&service, "INBOX::1").await;
    let baseline = started.elapsed();
    // An enrichment fetch of sources that Bridge answers six seconds late.
    bridge.delay_next("UID FETCH 1,1200 (UID BODY.PEEK[])", 6000);
    let background = {
        let service = service.clone();
        tokio::spawn(async move { service.fetch_sources("INBOX", &[1, 1200], 1 << 20).await })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    let started = Instant::now();
    assert_eq!(labels(&service, "INBOX::1200").await, ["Labels/Big"]);
    let took = started.elapsed();
    eprintln!("a read alone {baseline:?}, during a slow enrichment fetch {took:?}");
    assert!(
        took < Duration::from_millis(3000),
        "the read waited for the fetch: {took:?}"
    );
    assert_eq!(background.await.unwrap().unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn label_lookups_stay_fast_on_a_slow_bridge() {
    a_cold_list_of_many_folders_spreads_its_status_over_the_connections().await;
    a_cold_read_answers_within_its_budget_and_says_its_labels_are_incomplete().await;
    a_read_during_an_unfinished_fill_is_answered_by_search_without_waiting_for_it().await;
    the_warm_up_never_delays_a_concurrent_read().await;
    enrichment_fetches_never_delay_a_read().await;
}
