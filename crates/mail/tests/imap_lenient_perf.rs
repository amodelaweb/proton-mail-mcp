//! The lenient stream (`simple_imap::lenient`) must cost about what reading Bridge's bytes directly costs: a FETCH of
//! a 20 MB message source and a search that FETCHes 5,000 envelopes, timed with and without it on the fake Bridge.
//! Its own binary: the bypass switch is process-wide.
#![allow(clippy::unwrap_used)]

mod imap_common;

use std::time::{Duration, Instant};

use imap_common::*;
use pmb_core::types::SearchEmailsInput;
use pmb_mail::testing::fake_bridge::{FakeBridge, FakeFolder, MessageOptions};
use pmb_mail::testing::set_lenient_bypass;

const RUNS: usize = 3;

/// The fastest of `RUNS` runs of `run`, each on a fresh connection.
async fn fastest<F, Fut>(bridge: &FakeBridge, run: F) -> Duration
where
    F: Fn(pmb_mail::SimpleImapService) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let mut best = Duration::MAX;
    for _ in 0..RUNS {
        let service = service(bridge);
        let start = Instant::now();
        run(service).await;
        best = best.min(start.elapsed());
    }
    best
}

/// The lenient stream's time over the direct baseline's.
async fn ratio<F, Fut>(name: &str, bridge: &FakeBridge, run: F) -> f64
where
    F: Fn(pmb_mail::SimpleImapService) -> Fut + Copy,
    Fut: std::future::Future<Output = ()>,
{
    set_lenient_bypass(true);
    let baseline = fastest(bridge, run).await;
    set_lenient_bypass(false);
    let lenient = fastest(bridge, run).await;
    let ratio = lenient.as_secs_f64() / baseline.as_secs_f64();
    eprintln!("{name}: direct {baseline:?}, lenient {lenient:?}, ratio {ratio:.2}");
    ratio
}

#[tokio::test(flavor = "multi_thread")]
async fn the_lenient_stream_costs_about_what_reading_directly_costs() {
    let line = "a quoted \"\\q\" line of body text, 64 bytes long............\r\n";
    let big = with(
        1,
        MessageOptions {
            body: Some(line.repeat(20 * 1024 * 1024 / line.len())),
            ..MessageOptions::default()
        },
    );
    let big_bridge = bridge_with(vec![("INBOX".into(), FakeFolder::new(7, vec![big]))]).await;
    let source = ratio("20 MB source", &big_bridge, |service| async move {
        let detail = service.get_email_by_id("INBOX::1").await.unwrap();
        assert!(detail.text.unwrap().len() > 20_000_000);
    })
    .await;

    let messages = (1..=5000)
        .map(|uid| {
            let mut message = with(
                uid,
                MessageOptions {
                    subject: Some(format!("Mail {uid} about a")),
                    ..MessageOptions::default()
                },
            );
            // Valid escapes, so the direct baseline parses them too; the lenient stream still rewrites each one.
            message.envelope_from_name = Some(r#""Al \"x\" \\ ®""#.into());
            message
        })
        .collect();
    let many_bridge = bridge_with(vec![("INBOX".into(), FakeFolder::new(7, messages))]).await;
    let envelopes = ratio("5,000 envelopes", &many_bridge, |service| async move {
        let result = service
            .search_emails(&SearchEmailsInput {
                query: Some("a".into()),
                folder: Some("INBOX".into()),
                limit: Some(5),
                ..SearchEmailsInput::default()
            })
            .await
            .unwrap();
        assert_eq!(result.emails.len(), 5);
    })
    .await;
    assert!(
        many_bridge
            .commands()
            .iter()
            .any(|c| c.starts_with("UID FETCH 1:5000 ") && c.contains("ENVELOPE")),
        "the search FETCHes every candidate's envelope"
    );

    // Generous: timing on a shared machine is noisy, and the failure this guards against was 10x and more.
    assert!(source < 2.0, "20 MB source: {source:.2}x the direct read");
    assert!(
        envelopes < 2.0,
        "5,000 envelopes: {envelopes:.2}x the direct read"
    );
}
