//! Editing a draft's body and what update_draft answers (reference draft-body-edits handler tests,
//! draft-body-truncation, noop-draft-patch, the update_draft half of optional-clearable-string).
#![allow(clippy::unwrap_used)]

#[path = "sending_rig.rs"]
mod rig;

use pmb_core::types::DraftRecord;
use pmb_tools::drafts_support::{is_noop_draft_patch, truncate_draft_body_for_response};
use rig::{SendRig, runtime};
use serde_json::{Map, Value, json};

async fn rig() -> SendRig {
    SendRig::start(&["owner@example.com"], runtime()).await
}

async fn create(rig: &SendRig, args: Value) -> Value {
    let answer = rig.call("create_draft", args).await;
    assert!(!answer.error, "{}", answer.text);
    answer.json
}

async fn full_body(rig: &SendRig, id: &Value) -> String {
    rig.call("get_draft", json!({ "draftId": id })).await.json["body"]
        .as_str()
        .unwrap()
        .to_owned()
}

// draft-body-edits.test.mjs
#[tokio::test]
async fn body_edits_change_a_long_html_draft_with_a_tiny_request() {
    let rig = rig().await;
    let long_body = format!(
        "<p>Hi Thomas,</p>{}<p>Best,<br>Dawid</p>",
        "<p>We need a quotation for 20,000 copies, hardcover, thread-sewn.</p>".repeat(200)
    );
    let created = create(
        &rig,
        json!({ "to": "t@example.com", "subject": "Quotation", "body": long_body, "isHtml": true, "syncToRemote": false }),
    )
    .await;
    assert_eq!(
        created["bodyTruncated"], true,
        "the response does not echo a long body"
    );
    let edits = json!([
        { "find": "Hi Thomas,", "replace": "Hi Thomas and Laura," },
        { "find": "Best,<br>Dawid", "replace": "Kind regards,<br>Dawid" }
    ]);
    let updated = rig
        .call(
            "update_draft",
            json!({ "draftId": created["id"], "bodyEdits": edits, "syncToRemote": false }),
        )
        .await;
    assert!(!updated.error, "{}", updated.text);
    assert_eq!(updated.json["bodyEditsApplied"], 2);
    let body = full_body(&rig, &created["id"]).await;
    assert!(body.starts_with("<p>Hi Thomas and Laura,</p>"));
    assert!(body.ends_with("Kind regards,<br>Dawid</p>"));
    assert_eq!(
        body.len(),
        long_body.len() + " and Laura".len() + "Kind regards".len() - "Best".len()
    );
}

#[tokio::test]
async fn bad_body_edits_fail_cleanly_and_leave_the_draft_untouched() {
    let rig = rig().await;
    let created = create(
        &rig,
        json!({ "to": "t@example.com", "subject": "S", "body": "alpha beta beta", "syncToRemote": false }),
    )
    .await;
    let id = &created["id"];
    for (args, pattern) in [
        (
            json!({ "bodyEdits": [{ "find": "gamma", "replace": "x" }] }),
            r"bodyEdits\[0\].*not found",
        ),
        (
            json!({ "bodyEdits": [{ "find": "beta", "replace": "x" }] }),
            "appears 2 times",
        ),
        (
            json!({ "body": "new", "bodyEdits": [{ "find": "alpha", "replace": "x" }] }),
            "either body .* or bodyEdits",
        ),
        (json!({ "bodyEdits": [] }), "non-empty array"),
    ] {
        let mut args = args;
        args["draftId"] = id.clone();
        args["syncToRemote"] = json!(false);
        let answer = rig.call("update_draft", args).await;
        assert!(answer.error, "{}", answer.text);
        assert!(
            regex::Regex::new(pattern).unwrap().is_match(&answer.text),
            "{pattern}: {}",
            answer.text
        );
    }
    assert_eq!(full_body(&rig, id).await, "alpha beta beta");
    let all = rig
        .call(
            "update_draft",
            json!({ "draftId": id, "bodyEdits": [{ "find": "beta", "replace": "gamma", "all": true }], "syncToRemote": false }),
        )
        .await;
    assert_eq!(all.json["bodyEditsApplied"], 2, "{}", all.text);
    assert_eq!(full_body(&rig, id).await, "alpha gamma gamma");
}

// optional-clearable-string.test.mjs: an explicit "" clears body and replyTo; omitting them changes nothing.
#[tokio::test]
async fn update_draft_clears_body_and_reply_to_with_an_empty_string() {
    let rig = rig().await;
    let created = create(
        &rig,
        json!({ "to": "t@example.com", "subject": "S", "body": "text", "replyTo": "r@example.com", "syncToRemote": false }),
    )
    .await;
    let id = &created["id"];
    let kept = rig
        .call(
            "update_draft",
            json!({ "draftId": id, "subject": "S2", "syncToRemote": false }),
        )
        .await;
    assert_eq!(kept.json["body"], "text");
    assert_eq!(kept.json["replyTo"], "r@example.com");
    let cleared = rig
        .call(
            "update_draft",
            json!({ "draftId": id, "body": "", "replyTo": "  ", "syncToRemote": false }),
        )
        .await;
    assert!(!cleared.error, "{}", cleared.text);
    assert_eq!(cleared.json["body"], "");
    assert_eq!(cleared.json["replyTo"], "");
}

// draft-body-truncation.test.mjs
#[test]
fn a_short_body_is_left_alone() {
    let result = truncate_draft_body_for_response(json!({ "id": "d1", "body": "Short body." }));
    assert_eq!(result["body"], "Short body.");
    assert!(result.get("bodyTruncated").is_none() && result.get("bodyLength").is_none());
}

#[test]
fn a_long_body_is_cut_and_its_real_length_reported() {
    let result =
        truncate_draft_body_for_response(json!({ "id": "d1", "body": "x".repeat(200_000) }));
    assert!(result["body"].as_str().unwrap().len() < 200_000);
    assert_eq!(result["bodyTruncated"], true);
    assert_eq!(result["bodyLength"], 200_000);
}

#[test]
fn truncation_keeps_every_other_field() {
    let result = truncate_draft_body_for_response(
        json!({ "id": "d1", "subject": "Test", "body": "x".repeat(1000), "attachments": [] }),
    );
    assert_eq!(result["id"], "d1");
    assert_eq!(result["subject"], "Test");
    assert_eq!(result["attachments"], json!([]));
}

#[test]
fn truncation_counts_utf16_units_and_does_not_split_an_emoji() {
    let result =
        truncate_draft_body_for_response(json!({ "body": format!("a{}", "😀".repeat(400)) }));
    assert_eq!(result["bodyLength"], 801);
    let cut = result["body"].as_str().unwrap();
    assert!(cut.ends_with('…'));
    assert!(cut.chars().all(|c| c == 'a' || c == '😀' || c == '…'));
}

// noop-draft-patch.test.mjs
fn stored(extra: Value) -> DraftRecord {
    let mut value = json!({
        "id": "d1", "status": "draft", "mode": "compose", "createdAt": "2026-01-01T00:00:00.000Z",
        "updatedAt": "2026-01-01T00:00:00.000Z", "to": ["a@example.com"], "cc": [], "bcc": [], "subject": "Hi",
        "body": "text", "isHtml": false, "priority": "normal", "draftMessageId": "<d1@local>", "attachments": [],
        "notes": "n", "remoteSyncState": "local_only"
    });
    for (key, field) in extra.as_object().unwrap() {
        value[key] = field.clone();
    }
    serde_json::from_value(value).unwrap()
}

fn patch(value: Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}

#[test]
fn an_empty_patch_is_a_no_op() {
    assert!(is_noop_draft_patch(&stored(json!({})), &patch(json!({}))));
}

#[test]
fn restating_current_values_is_a_no_op() {
    assert!(is_noop_draft_patch(
        &stored(json!({})),
        &patch(
            json!({ "subject": "Hi", "to": ["a@example.com"], "isHtml": false, "priority": "normal" })
        )
    ));
}

#[test]
fn any_changed_field_is_not_a_no_op() {
    let draft = stored(json!({}));
    assert!(!is_noop_draft_patch(
        &draft,
        &patch(json!({ "subject": "Changed" }))
    ));
    assert!(!is_noop_draft_patch(
        &draft,
        &patch(json!({ "to": ["b@example.com"] }))
    ));
    assert!(!is_noop_draft_patch(
        &draft,
        &patch(json!({ "isHtml": true }))
    ));
}

#[test]
fn clearing_an_unset_string_is_a_no_op_clearing_a_set_one_is_not() {
    let draft = stored(json!({}));
    assert!(is_noop_draft_patch(
        &draft,
        &patch(json!({ "replyTo": "" }))
    ));
    assert!(!is_noop_draft_patch(&draft, &patch(json!({ "body": "" }))));
}

#[test]
fn the_no_op_check_ignores_the_sync_state() {
    assert!(is_noop_draft_patch(
        &stored(json!({ "remoteSyncState": "sync_failed" })),
        &patch(json!({ "subject": "Hi" }))
    ));
}

// noop-draft-patch.test.mjs, handler side: a no-op on a synced draft skips the IMAP resync.
#[tokio::test]
async fn a_no_op_update_of_a_synced_draft_does_not_touch_the_remote_copy() {
    let rig = rig().await;
    let created = create(
        &rig,
        json!({ "to": "t@example.com", "subject": "S", "body": "b" }),
    )
    .await;
    assert_eq!(created["remoteSync"]["ok"], true, "{created}");
    let appends = |rig: &SendRig| {
        rig.bridges[0]
            .commands()
            .iter()
            .filter(|c| c.contains("APPEND"))
            .count()
    };
    let before = appends(&rig);
    let same = rig
        .call(
            "update_draft",
            json!({ "draftId": created["id"], "subject": "S" }),
        )
        .await;
    assert_eq!(same.json["remoteSync"]["skipped"], true, "{}", same.text);
    assert_eq!(appends(&rig), before, "nothing uploaded again");
    let changed = rig
        .call(
            "update_draft",
            json!({ "draftId": created["id"], "subject": "S2" }),
        )
        .await;
    assert_eq!(changed.json["remoteSync"]["ok"], true, "{}", changed.text);
    assert_eq!(appends(&rig), before + 1);
}
