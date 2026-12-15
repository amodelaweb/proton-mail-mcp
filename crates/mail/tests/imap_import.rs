//! Reference test/import-email.test.mjs (the service parts): the Date header becomes the internal date, a failed
//! "already imported?" check imports nothing, and a message already there is not imported twice.
#![allow(clippy::unwrap_used)]

mod imap_common;
mod imap_mutations_common;

use chrono::{DateTime, Utc};
use imap_common::*;
use imap_mutations_common::*;
use pmb_mail::simple_imap::ImportInput;
use pmb_mail::testing::fake_bridge::FakeBridge;

fn raw(headers: &[&str]) -> Vec<u8> {
    format!("{}\r\n\r\nBody\r\n", headers.join("\r\n")).into_bytes()
}

fn import(raw: Vec<u8>) -> ImportInput {
    ImportInput {
        raw,
        target_folder: Some("Archive".into()),
        ..ImportInput::default()
    }
}

fn appended_dates(bridge: &FakeBridge) -> Vec<DateTime<Utc>> {
    bridge
        .folder("Archive")
        .unwrap()
        .messages
        .iter()
        .map(|m| m.internal_date)
        .collect()
}

#[tokio::test]
async fn an_imported_message_keeps_the_date_of_its_date_header_as_its_internal_date() {
    let bridge = inbox_bridge(100, Vec::new()).await;
    service(&bridge)
        .import_email(&import(raw(&[
            "Message-ID: <a@x.example>",
            "Date: Tue, 05 Feb 2019 10:30:00 +0000",
            "From: a@x.example",
            "Subject: old",
        ])))
        .await
        .unwrap();
    let dates = appended_dates(&bridge);
    assert_eq!(dates.len(), 1);
    assert_eq!(dates[0].to_rfc3339(), "2019-02-05T10:30:00+00:00");
}

#[tokio::test]
async fn a_message_with_no_usable_date_or_one_dated_in_the_future_is_stamped_with_the_import_time()
{
    for date in [
        None,
        Some("Date: not a date"),
        Some("Date: Mon, 01 Jan 2093 00:00:00 +0000"),
    ] {
        let bridge = inbox_bridge(100, Vec::new()).await;
        let mut headers = vec!["Message-ID: <b@x.example>"];
        headers.extend(date);
        headers.extend(["From: a@x.example", "Subject: s"]);
        let before = Utc::now().timestamp_millis();
        service(&bridge)
            .import_email(&import(raw(&headers)))
            .await
            .unwrap();
        let stamped = appended_dates(&bridge)[0].timestamp_millis();
        assert!(
            stamped >= before - 1000 && stamped <= Utc::now().timestamp_millis() + 1000,
            "{date:?}: {stamped}"
        );
    }
}

#[tokio::test]
async fn an_explicit_internal_date_wins_over_the_date_header() {
    let bridge = inbox_bridge(100, Vec::new()).await;
    service(&bridge)
        .import_email(&ImportInput {
            internal_date: Some("2020-01-01T00:00:00Z".parse().unwrap()),
            ..import(raw(&[
                "Message-ID: <c@x.example>",
                "Date: Tue, 05 Feb 2019 10:30:00 +0000",
                "Subject: s",
            ]))
        })
        .await
        .unwrap();
    assert_eq!(
        appended_dates(&bridge)[0].to_rfc3339(),
        "2020-01-01T00:00:00+00:00"
    );
}

#[tokio::test]
async fn if_the_already_imported_check_fails_nothing_is_imported_and_the_error_is_raised() {
    let bridge = inbox_bridge(100, Vec::new()).await;
    bridge.fail_next("UID SEARCH", "NO search failed");
    let error = service(&bridge)
        .import_email(&import(raw(&["Message-ID: <d@x.example>", "Subject: s"])))
        .await
        .unwrap_err();
    // imapflow and this port raise a NO as "Command failed", the server's words in responseText.
    assert!(
        error
            .response_text
            .as_deref()
            .unwrap_or_default()
            .contains("search failed"),
        "{error:?}"
    );
    assert!(
        sent(&bridge, "APPEND").is_empty(),
        "a retry must not be able to create a duplicate"
    );
}

#[tokio::test]
async fn a_message_that_is_already_there_is_not_imported_again() {
    let bridge = inbox_bridge(100, Vec::new()).await;
    bridge
        .state()
        .folder_mut("Archive")
        .unwrap()
        .messages
        .push(message(42));
    let result = service(&bridge)
        .import_email(&import(raw(&[
            "Message-ID: <m42@fake.bridge>",
            "Subject: s",
        ])))
        .await
        .unwrap();
    assert_eq!(result.already_exists, Some(true));
    assert!(sent(&bridge, "APPEND").is_empty());
    assert_eq!(bridge.folder("Archive").unwrap().messages.len(), 1);
}
