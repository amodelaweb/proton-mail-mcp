//! Background enrichment records a PDF attachment's page count, through the account manager's wiring: search_mail
//! then finds the message by page range. Page counts are read in the extraction worker, which re-executes this
//! binary, so it has its own `main` (harness = false), as attachments_extract does.
#![allow(clippy::unwrap_used)]

mod common;
#[path = "../../mail/tests/extract_fixtures/mod.rs"]
mod extract_fixtures;

use std::time::Duration;

use base64::Engine;
use chrono::{TimeZone, Utc};
use common::{account, bridge, call, config, inbox, runtime};
use extract_fixtures::build_pdf;
use pmb_mail::testing::fake_bridge::{FakeMessage, message_from_source};
use pmb_services::enrich::METADATA_VERSION;
use pmb_tools::Dispatcher;
use serde_json::json;

fn with_pdf(uid: u32, pages: &[&str]) -> FakeMessage {
    let encoded = base64::engine::general_purpose::STANDARD.encode(build_pdf(pages, false));
    let source = format!(
        "From: Alice <alice@example.com>\r\nTo: owner@example.com\r\nSubject: Fees {uid}\r\nDate: Tue, 24 Mar 2026 10:0{uid}:00 +0000\r\nMessage-ID: <m{uid}@example.com>\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"b\"\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\nAttached.\r\n--b\r\nContent-Type: application/pdf; name=\"fees.pdf\"\r\nContent-Disposition: attachment; filename=\"fees.pdf\"\r\nContent-Transfer-Encoding: base64\r\n\r\n{encoded}\r\n--b--\r\n"
    );
    message_from_source(
        uid,
        source.as_bytes(),
        Vec::new(),
        Utc.with_ymd_and_hms(2026, 3, 24, 10, uid, 0).unwrap(),
    )
}

fn uids(answer: &common::Answer) -> Vec<String> {
    assert!(!answer.error, "{}", answer.text);
    answer.json.as_ref().unwrap()["emails"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            e["id"]
                .as_str()
                .unwrap()
                .split("::")
                .nth(2)
                .unwrap()
                .to_owned()
        })
        .collect::<Vec<_>>()
}

async fn enrichment_records_pdf_page_counts() {
    let bridge = bridge(
        "owner@example.com",
        inbox(vec![
            with_pdf(1, &["One", "Two", "Three"]),
            with_pdf(2, &["Only"]),
        ]),
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mut config = config(
        vec![account(
            "owner@example.com",
            bridge.port,
            &dir.path().display().to_string(),
        )],
        runtime(),
    );
    config.auto_sync = true;
    let dispatcher = Dispatcher::new(config).unwrap();
    let bundle = dispatcher.context().accounts.primary().clone();
    assert_eq!(
        bundle.background_sync.run_now("interval").await.last_error,
        None
    );
    for _ in 0..400 {
        if bundle.index.metadata_coverage(METADATA_VERSION).unwrap() == (2, 2) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        bundle.index.metadata_coverage(METADATA_VERSION).unwrap(),
        (2, 2)
    );
    let found = call(
        &dispatcher,
        "search_mail",
        json!({ "attachmentMinPages": 2 }),
    )
    .await;
    assert_eq!(uids(&found), ["1"]);
    let found = call(
        &dispatcher,
        "search_mail",
        json!({ "attachmentMaxPages": 1 }),
    )
    .await;
    assert_eq!(uids(&found), ["2"]);
    bundle.background_sync.stop();
}

fn main() {
    // A child started as the extraction worker runs its one job and exits here, never reaching the test.
    pmb_extract::worker::run_worker_if_requested();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(enrichment_records_pdf_page_counts());
    println!(
        "test enrichment_records_pdf_page_counts ... ok\n\ntest result: ok. 1 passed; 0 failed"
    );
}
