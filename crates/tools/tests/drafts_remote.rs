//! Draft copies in the Bridge's Drafts folder (create, update, sync_draft_to_remote, list_remote_drafts, delete,
//! send) and create_thread_reply_draft, against the fake Bridge.
#![allow(clippy::unwrap_used)]

#[path = "sending_rig.rs"]
mod rig;

use rig::{SendRig, Spec, mailbox, message, runtime};
use serde_json::json;

fn drafts_folder(rig: &SendRig) -> Vec<String> {
    rig.bridges[0]
        .folder("Drafts")
        .unwrap()
        .messages
        .iter()
        .filter(|m| !m.has_flag("\\Deleted"))
        .map(|m| m.subject.clone())
        .collect()
}

#[tokio::test]
async fn a_draft_has_one_remote_copy_that_follows_its_edits_and_goes_away_with_it() {
    let rig = SendRig::start(&["owner@example.com"], runtime()).await;
    let created = rig
        .call(
            "create_draft",
            json!({ "to": "t@example.com", "subject": "First", "body": "b" }),
        )
        .await;
    assert_eq!(created.json["remoteSync"]["ok"], true, "{}", created.text);
    assert_eq!(created.json["remoteSyncState"], "synced");
    assert_eq!(drafts_folder(&rig), ["First"]);
    let id = created.json["id"].clone();

    let updated = rig
        .call(
            "update_draft",
            json!({ "draftId": id, "subject": "Second" }),
        )
        .await;
    assert_eq!(updated.json["remoteSync"]["ok"], true, "{}", updated.text);
    assert_eq!(
        drafts_folder(&rig),
        ["Second"],
        "the copy is replaced, not duplicated"
    );

    let synced = rig
        .call("sync_draft_to_remote", json!({ "draftId": id }))
        .await;
    assert_eq!(synced.json["remoteSync"]["ok"], true, "{}", synced.text);
    assert_eq!(drafts_folder(&rig), ["Second"]);

    let remote = rig.call("list_remote_drafts", json!({})).await;
    assert!(!remote.error, "{}", remote.text);
    assert_eq!(remote.json["emails"][0]["subject"], "Second");

    let deleted = rig
        .call("delete_draft", json!({ "draftId": id, "confirmed": true }))
        .await;
    assert_eq!(deleted.json["removed"], true, "{}", deleted.text);
    assert_eq!(deleted.json["remoteDelete"]["ok"], true);
    assert!(drafts_folder(&rig).is_empty());
}

#[tokio::test]
async fn sending_a_draft_removes_its_remote_copy() {
    let rig = SendRig::start(&["owner@example.com"], runtime()).await;
    let created = rig
        .call(
            "create_draft",
            json!({ "to": "t@example.com", "subject": "Out", "body": "b" }),
        )
        .await;
    assert_eq!(drafts_folder(&rig), ["Out"]);
    let sent = rig
        .call(
            "send_draft",
            json!({ "draftId": created.json["id"], "confirmed": true }),
        )
        .await;
    assert!(!sent.error, "{}", sent.text);
    assert_eq!(sent.json["remoteDelete"]["ok"], true, "{}", sent.text);
    assert!(drafts_folder(&rig).is_empty());
    assert_eq!(rig.sent(0).len(), 1);
}

#[tokio::test]
async fn without_remote_draft_sync_the_draft_stays_local_and_says_why() {
    let mut no_sync = runtime();
    no_sync.allow_remote_draft_sync = false;
    let rig = SendRig::start(&["owner@example.com"], no_sync).await;
    let created = rig
        .call(
            "create_draft",
            json!({ "to": "t@example.com", "subject": "Local", "body": "b" }),
        )
        .await;
    assert_eq!(
        created.json["remoteSync"]["skipped"], true,
        "{}",
        created.text
    );
    assert_eq!(
        created.json["remoteSync"]["message"],
        "Remote draft sync is disabled by the current runtime policy."
    );
    assert!(drafts_folder(&rig).is_empty());
    let synced = rig
        .call(
            "sync_draft_to_remote",
            json!({ "draftId": created.json["id"] }),
        )
        .await;
    assert!(
        synced.error && synced.text.contains("Remote draft sync is disabled"),
        "{}",
        synced.text
    );
}

#[tokio::test]
async fn a_thread_reply_draft_answers_the_latest_inbound_message() {
    let rig = SendRig::build(
        vec![Spec::new(
            "owner@example.com",
            mailbox(vec![message(1, "Plans", "ann@example.com")]),
        )],
        runtime(),
    )
    .await;
    let threads = rig.call("get_threads", json!({ "syncBefore": true })).await;
    let thread_id = threads.json["threads"][0]["id"].clone();
    assert!(thread_id.is_string(), "{}", threads.text);
    let draft = rig
        .call(
            "create_thread_reply_draft",
            json!({ "threadId": thread_id, "body": "Sounds good", "syncToRemote": false }),
        )
        .await;
    assert!(!draft.error, "{}", draft.text);
    assert_eq!(draft.json["to"], json!(["ann@example.com"]));
    assert_eq!(draft.json["subject"], "Re: Plans");
    assert_eq!(draft.json["inReplyTo"], "<m1@fake.bridge>");
    assert_eq!(draft.json["threadId"], thread_id);
    assert!(
        draft.json["body"]
            .as_str()
            .unwrap()
            .starts_with("Sounds good")
    );
    let unknown = rig
        .call(
            "create_thread_reply_draft",
            json!({ "threadId": "nope", "body": "x", "syncToRemote": false }),
        )
        .await;
    assert!(unknown.error, "{}", unknown.text);
}
