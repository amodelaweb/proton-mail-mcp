//! Reference test/bulk-safety.test.mjs: a bulk `match` with nothing to match on is refused instead of matching the
//! whole folder, string values are read, and a folder recreated between listing and changing is not touched.
#![allow(clippy::unwrap_used)]

mod imap_common;
mod imap_mutations_common;

use imap_common::*;
use imap_mutations_common::*;
use pmb_mail::testing::fake_bridge::{FakeFolder, MessageOptions};
use serde_json::json;

fn from(uid: u32, address: &str) -> pmb_mail::testing::fake_bridge::FakeMessage {
    with(
        uid,
        MessageOptions {
            from: Some(address.into()),
            ..Default::default()
        },
    )
}

#[tokio::test]
async fn a_match_with_nothing_to_match_on_is_refused_instead_of_matching_the_whole_folder() {
    for raw in [
        json!({}),
        json!({ "sender": "boss@x.com" }),
        json!({ "from": "" }),
        json!({ "from": null, "isRead": null }),
        json!({ "frm": "a@b.c" }),
    ] {
        let bridge = inbox_bridge(100, messages(&[1, 2, 3, 4, 5])).await;
        let error = service(&bridge)
            .resolve_uids_for_bulk_op("INBOX", None, Some(&raw), None)
            .await
            .unwrap_err();
        assert!(error.is_invalid_argument(), "{raw}: {error}");
        assert!(
            sent(&bridge, "UID SEARCH").is_empty(),
            "no search may run for {raw}"
        );
    }
}

#[tokio::test]
async fn an_unknown_match_field_is_named_in_the_error_with_the_valid_ones() {
    let bridge = inbox_bridge(100, messages(&[1])).await;
    let error = service(&bridge)
        .resolve_uids_for_bulk_op(
            "INBOX",
            None,
            Some(&json!({ "from": "a@b.c", "sender": "x" })),
            None,
        )
        .await
        .unwrap_err();
    let text = error.to_string();
    let sender = text.find("sender").unwrap();
    let from = text[sender..].find("from").unwrap() + sender;
    assert!(text[from..].contains("subject"), "{text}");
}

#[tokio::test]
async fn match_values_given_as_strings_are_read_not_ignored() {
    let bridge = inbox_bridge(100, messages(&[1])).await;
    service(&bridge)
        .resolve_uids_for_bulk_op(
            "INBOX",
            None,
            Some(&json!({ "isRead": "false", "sizeLarger": "1000", "from": " boss@x.com " })),
            None,
        )
        .await
        .unwrap();
    let searches = sent(&bridge, "UID SEARCH");
    assert_eq!(searches.len(), 1, "{searches:?}");
    let search = &searches[0];
    assert!(search.contains("UNSEEN"), "{search}");
    assert!(search.contains("LARGER 1000"), "{search}");
    assert!(search.contains("FROM boss@x.com"), "{search}");
}

#[tokio::test]
async fn a_normal_match_still_resolves() {
    let bridge = inbox_bridge(
        100,
        vec![
            from(1, "a@y.com"),
            from(7, "boss@x.com"),
            from(8, "c@y.com"),
            from(9, "boss@x.com"),
        ],
    )
    .await;
    let uids = service(&bridge)
        .resolve_uids_for_bulk_op("INBOX", None, Some(&json!({ "from": "boss@x.com" })), None)
        .await
        .unwrap();
    assert_eq!(uids, [7, 9]);
    assert!(sent(&bridge, "UID SEARCH")[0].contains("boss@x.com"));
}

#[tokio::test]
async fn empty_folder_deletes_nothing_if_the_folder_was_recreated_between_listing_and_deleting() {
    let bridge = bridge_with(vec![(
        "Trash".into(),
        FakeFolder::new(100, messages(&[1, 2, 3])),
    )])
    .await;
    let service = slow_service(&bridge, 300);
    let (result, recreated) = recreate_during(
        &bridge,
        |c| c.starts_with("UID SEARCH"),
        "Trash",
        200,
        service.empty_folder("Trash"),
    )
    .await;
    assert!(recreated);
    let error = result.unwrap_err().to_string().to_lowercase();
    assert!(
        error.contains("uidvalidity") || error.contains("changed") || error.contains("recreated"),
        "{error}"
    );
    assert!(sent(&bridge, "UID STORE").is_empty() && sent(&bridge, "UID EXPUNGE").is_empty());
    assert_eq!(bridge.folder("Trash").unwrap().messages.len(), 3);
}

#[tokio::test]
async fn empty_folder_still_empties_a_folder_whose_generation_did_not_change() {
    let bridge = bridge_with(vec![(
        "Trash".into(),
        FakeFolder::new(100, messages(&[1, 2, 3])),
    )])
    .await;
    let result = service(&bridge).empty_folder("Trash").await.unwrap();
    assert_eq!((result.folder.as_str(), result.deleted), ("Trash", 3));
    assert!(bridge.folder("Trash").unwrap().messages.is_empty());
}

#[tokio::test]
async fn a_match_resolved_under_one_folder_generation_is_refused_if_the_folder_is_now_another() {
    let bridge = inbox_bridge(200, vec![from(1, "a@b.c"), from(2, "a@b.c")]).await;
    let error = service(&bridge)
        .resolve_uids_for_bulk_op(
            "INBOX",
            None,
            Some(&json!({ "from": "a@b.c" })),
            Some("100"),
        )
        .await
        .unwrap_err()
        .to_string()
        .to_lowercase();
    assert!(
        error.contains("uidvalidity") || error.contains("changed") || error.contains("recreated"),
        "{error}"
    );
}
