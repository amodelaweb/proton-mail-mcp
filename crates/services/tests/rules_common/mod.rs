//! Helpers shared by the rules, sieve and autoresponder tests.
#![allow(dead_code)]

use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use pmb_core::types::{
    EmailAddress, EmailSummary, ProtonConnectionConfig, ProtonMailConfig, ProtonRuntimeConfig,
};

/// Runs a future whose awaits never really wait (the test deps answer at once).
pub fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(value) = future.as_mut().poll(&mut cx) {
            return value;
        }
    }
}

pub fn config(dir: &std::path::Path) -> ProtonMailConfig {
    let connection: ProtonConnectionConfig = serde_json::from_value(
        serde_json::json!({ "host": "127.0.0.1", "port": 9, "secure": false, "username": "owner@example.com" }),
    )
    .unwrap();
    ProtonMailConfig {
        smtp: connection.clone(),
        imap: connection,
        data_dir: dir.to_string_lossy().into_owned(),
        debug: false,
        cache_enabled: true,
        analytics_enabled: true,
        auto_sync: false,
        sync_interval: 5,
        runtime: ProtonRuntimeConfig::default(),
        accounts: Vec::new(),
    }
}

pub fn ms(iso: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(iso)
        .unwrap()
        .timestamp_millis()
}

pub fn iso(ms: i64) -> String {
    pmb_core::js::iso_from_millis(ms).unwrap()
}

pub fn addr(address: &str) -> EmailAddress {
    EmailAddress {
        address: Some(address.into()),
        ..EmailAddress::default()
    }
}

pub fn named(address: &str, name: &str) -> EmailAddress {
    EmailAddress {
        address: Some(address.into()),
        name: Some(name.into()),
    }
}

/// A message from alice@example.com to owner@example.com, from a person, at `at`.
pub fn mail(id: &str, at: &str) -> EmailSummary {
    EmailSummary {
        id: id.into(),
        folder: "INBOX".into(),
        uid: 1,
        seq: 1,
        message_id: Some(format!("<{id}@x>")),
        subject: "Hello".into(),
        references: Some(Vec::new()),
        from: vec![named("alice@example.com", "Alice")],
        to: vec![addr("owner@example.com")],
        date: Some(at.into()),
        internal_date: Some(at.into()),
        is_automated: Some(false),
        ..EmailSummary::default()
    }
}
