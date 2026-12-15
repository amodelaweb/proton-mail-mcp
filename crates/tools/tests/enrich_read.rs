//! Reading a message records its metadata (ADR-011, ADR-012) off the response path: search_mail then finds it by
//! link role and header, before any background enrichment ran.
#![allow(clippy::unwrap_used)]

mod common;

use std::time::Duration;

use common::{Rig, account, bridge, call, config, inbox, message, runtime};
use pmb_mail::testing::fake_bridge::{MessageOptions, create_message};
use pmb_services::enrich::METADATA_VERSION;
use pmb_tools::Dispatcher;
use serde_json::{Value, json};

fn ids(value: &Value) -> Vec<String> {
    value["emails"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn reading_a_message_records_its_metadata_for_search() {
    let confirm = create_message(
        1,
        MessageOptions {
            subject: Some("Confirm your account".into()),
            from: Some("shop@example.com".into()),
            html: Some(
                "<p>Welcome!</p><p><a href=\"https://shop.example.com/confirm?t=1\">Confirm my account</a></p>"
                    .into(),
            ),
            headers: vec![(
                "List-Unsubscribe".into(),
                "<https://shop.example.com/unsub>".into(),
            )],
            ..MessageOptions::default()
        },
    );
    let rig = Rig::start(vec![(
        "owner@example.com",
        inbox(vec![confirm, message(2, "Lunch", "bob@example.com")]),
    )])
    .await;
    let all = rig.call("search_mail", json!({})).await;
    assert!(!all.error, "{}", all.text);
    let id = ids(&all.json.unwrap())
        .into_iter()
        .find(|id| id.split("::").nth(2) == Some("1"))
        .unwrap();
    let by_role = || async {
        let found = rig
            .call("search_mail", json!({ "linkRole": "confirm" }))
            .await;
        assert!(!found.error, "{}", found.text);
        ids(&found.json.unwrap())
    };
    assert!(by_role().await.is_empty(), "nothing recorded before a read");

    let read = rig.call("get_email_by_id", json!({ "emailId": id })).await;
    assert!(!read.error, "{}", read.text);
    let index = rig.dispatcher.context().accounts.primary().index.clone();
    for _ in 0..100 {
        if index.metadata_version(&id).unwrap().is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // Partial: the background run completes it from the raw source.
    assert_eq!(index.metadata_version(&id).unwrap(), Some(0));
    assert_eq!(by_role().await, std::slice::from_ref(&id));
    let by_header = rig
        .call(
            "search_mail",
            json!({ "headers": [{ "name": "List-Unsubscribe", "value": "shop.example.com" }] }),
        )
        .await;
    assert!(!by_header.error, "{}", by_header.text);
    assert_eq!(ids(&by_header.json.unwrap()), [id]);
}

#[tokio::test]
async fn a_read_never_replaces_metadata_already_enriched_at_the_current_version() {
    let rig = Rig::start(vec![(
        "owner@example.com",
        inbox(vec![message(1, "Lunch", "bob@example.com")]),
    )])
    .await;
    let all = rig.call("search_mail", json!({})).await;
    let id = ids(&all.json.unwrap()).remove(0);
    let index = rig.dispatcher.context().accounts.primary().index.clone();
    let enriched = pmb_index::MessageMetadata {
        clean_text: Some("from the background run".into()),
        ..pmb_index::MessageMetadata::default()
    };
    let version = pmb_services::enrich::METADATA_VERSION;
    assert!(
        index
            .record_metadata_version(&id, &enriched, version)
            .unwrap()
    );
    let read = rig.call("get_email_by_id", json!({ "emailId": id })).await;
    assert!(!read.error, "{}", read.text);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(index.metadata_version(&id).unwrap(), Some(version));
    assert_eq!(index.get_message_metadata(&id).unwrap(), Some(enriched));
}

/// Through the account manager's own wiring: a scheduled sync of the bundle enriches in the background, and
/// search_mail then finds by entity, link role and header.
#[tokio::test]
async fn a_bundle_sync_enriches_through_the_account_manager_wiring() {
    let order = create_message(
        1,
        MessageOptions {
            subject: Some("Your order".into()),
            from: Some("shop@example.com".into()),
            html: Some(
                "<p>Thanks for your order #A12345.</p>\
                 <p><a href=\"https://shop.example.com/track?id=1\">Track your package</a></p>"
                    .into(),
            ),
            headers: vec![("List-Id".into(), "Shop <deals.shop.example.com>".into())],
            ..MessageOptions::default()
        },
    );
    let bridge = bridge(
        "owner@example.com",
        inbox(vec![order, message(2, "Lunch", "bob@example.com")]),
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
    let metadata = || async {
        call(&dispatcher, "get_index_status", json!({}))
            .await
            .json
            .unwrap()["metadata"]
            .clone()
    };
    assert_eq!(
        metadata().await,
        json!({ "version": METADATA_VERSION, "enriched": 0, "total": 0, "pending": 0 })
    );

    // A scheduled run takes the sync lease; the after-sync task wired by the account manager then enriches.
    let status = bundle.background_sync.run_now("interval").await;
    assert_eq!(status.last_error, None);
    let mut coverage = (0, 0);
    for _ in 0..200 {
        coverage = bundle.index.metadata_coverage(METADATA_VERSION).unwrap();
        if coverage.1 > 0 && coverage.0 == coverage.1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(coverage, (2, 2));
    assert_eq!(
        metadata().await,
        json!({ "version": METADATA_VERSION, "enriched": 2, "total": 2, "pending": 0 })
    );

    let find = |args: Value| {
        let dispatcher = &dispatcher;
        async move {
            let found = call(dispatcher, "search_mail", args).await;
            assert!(!found.error, "{}", found.text);
            ids(&found.json.unwrap())
                .iter()
                .map(|id| id.split("::").nth(2).unwrap().to_owned())
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(find(json!({ "linkRole": "trackPackage" })).await, ["1"]);
    assert_eq!(
        find(json!({ "entities": [{ "kind": "orderNumber", "value": "A12345" }] })).await,
        ["1"]
    );
    assert_eq!(
        find(json!({ "headers": [{ "name": "List-Id", "value": "deals.shop.example.com" }] }))
            .await,
        ["1"]
    );
    bundle.background_sync.stop();
}
