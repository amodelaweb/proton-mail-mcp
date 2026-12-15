//! The actions.ts helpers other tools build on: keeping a draft in step with the Drafts folder (one remote copy,
//! updated in place, removed on clear), previews, reply targets.
#![allow(clippy::unwrap_used)]

mod common;

use common::{Rig, inbox, message};
use pmb_core::helpers::create_email_id;
use pmb_core::types::{EmailAction, RemoteSyncState};
use pmb_mail::testing::fake_bridge::FakeFolder;
use pmb_services::draft_store::{CreateDraftInput, DraftPatch};
use pmb_tools::actions::{
    clear_remote_draft, pick_reply_target_from_thread, preview_email_action, sync_draft_to_remote,
};
use serde_json::json;

fn folders() -> Vec<(String, FakeFolder)> {
    let mut list = inbox(vec![message(1, "Hello", "a@x.com")]);
    list.push((
        "Drafts".into(),
        FakeFolder::new(5, Vec::new()).special("\\Drafts"),
    ));
    list
}

fn drafts_on_server(rig: &Rig) -> Vec<String> {
    rig.bridges[0]
        .folder("Drafts")
        .unwrap()
        .messages
        .iter()
        .map(|m| m.subject.clone())
        .collect()
}

#[tokio::test]
async fn a_draft_is_kept_as_one_remote_copy_and_removed_on_clear() {
    let rig = Rig::start(vec![("owner@example.com", folders())]).await;
    let bundle = rig.dispatcher.context().accounts.primary().clone();
    let draft = bundle
        .drafts
        .create_draft(CreateDraftInput {
            to: vec!["b@x.com".into()],
            subject: "First".into(),
            body: "Body".into(),
            ..CreateDraftInput::default()
        })
        .unwrap();

    let synced = sync_draft_to_remote(&bundle.drafts, &bundle.smtp, &bundle.imap, &draft)
        .await
        .unwrap();
    assert!(synced.remote_sync.ok, "{:?}", synced.remote_sync);
    assert!(synced.remote_sync.email_id.is_some());
    assert_eq!(synced.draft.remote_sync_state, RemoteSyncState::Synced);
    assert_eq!(drafts_on_server(&rig), ["First"]);

    // An edit synced again replaces the copy, even when the caller still holds the old record: the sync re-reads it.
    bundle
        .drafts
        .update_draft(
            &draft.id,
            DraftPatch {
                subject: Some("Second".into()),
                ..DraftPatch::default()
            },
        )
        .unwrap();
    let again = sync_draft_to_remote(&bundle.drafts, &bundle.smtp, &bundle.imap, &draft)
        .await
        .unwrap();
    assert!(again.remote_sync.ok, "{:?}", again.remote_sync);
    assert_eq!(drafts_on_server(&rig), ["Second"]);
    let value = serde_json::to_value(&again).unwrap();
    assert_eq!(value["remoteSync"]["ok"], true);
    assert!(value["remoteSync"].get("message").is_none());

    let cleared = clear_remote_draft(&bundle.drafts, &bundle.imap, &again.draft)
        .await
        .unwrap();
    assert!(cleared.remote_delete.unwrap().ok);
    assert_eq!(cleared.draft.remote_sync_state, RemoteSyncState::LocalOnly);
    assert!(cleared.draft.remote_draft.is_none());
    assert!(drafts_on_server(&rig).is_empty());

    // Nothing remote: nothing to do.
    let nothing = clear_remote_draft(&bundle.drafts, &bundle.imap, &cleared.draft)
        .await
        .unwrap();
    assert!(nothing.remote_delete.is_none());
}

#[tokio::test]
async fn a_failed_upload_is_recorded_on_the_draft_not_thrown() {
    let rig = Rig::start(vec![("owner@example.com", folders())]).await;
    let bundle = rig.dispatcher.context().accounts.primary().clone();
    let draft = bundle
        .drafts
        .create_draft(CreateDraftInput {
            to: vec!["b@x.com".into()],
            subject: "Lost".into(),
            body: "Body".into(),
            ..CreateDraftInput::default()
        })
        .unwrap();
    rig.bridges[0].close();
    let outcome = sync_draft_to_remote(&bundle.drafts, &bundle.smtp, &bundle.imap, &draft)
        .await
        .unwrap();
    assert!(!outcome.remote_sync.ok);
    let message = outcome.remote_sync.message.unwrap();
    assert_eq!(outcome.draft.remote_sync_state, RemoteSyncState::SyncFailed);
    assert_eq!(
        outcome.draft.remote_sync_error.as_deref(),
        Some(message.as_str())
    );
}

#[tokio::test]
async fn a_preview_names_the_destination_without_acting() {
    let rig = Rig::start(vec![("owner@example.com", folders())]).await;
    let bundle = rig.dispatcher.context().accounts.primary().clone();
    let id = create_email_id("INBOX", 1, Some("1"));
    for (action, target, expected) in [
        (EmailAction::Archive, None, "Archive"),
        (EmailAction::Trash, None, "Trash"),
        (EmailAction::Restore, None, "INBOX"),
        (EmailAction::Restore, Some("Folders/x"), "Folders/x"),
        (EmailAction::Move, None, "INBOX"),
        (EmailAction::Delete, None, "(expunged)"),
        (EmailAction::Star, None, "INBOX"),
    ] {
        let preview = preview_email_action(&bundle.imap, &id, action, target)
            .await
            .unwrap();
        assert_eq!(preview["targetFolder"], expected, "{action:?}");
        assert_eq!(preview["previewOnly"], true);
        assert_eq!(preview["currentFolder"], "INBOX");
        assert_eq!(preview["subject"], "Hello");
        assert_eq!(preview["isRead"], false);
    }
    assert!(
        rig.commands(0, &["UID STORE", "UID MOVE", "UID EXPUNGE"])
            .is_empty()
    );
}

#[tokio::test]
async fn the_reply_target_is_the_latest_inbound_message_when_asked() {
    let rig = Rig::start(vec![(
        "owner@example.com",
        inbox(vec![message(1, "Plan", "a@x.com")]),
    )])
    .await;
    let threads = rig.call("get_threads", json!({})).await.json.unwrap();
    let thread_id = threads["threads"][0]["id"].as_str().unwrap().to_owned();
    let bundle = rig.dispatcher.context().accounts.primary().clone();
    let mut thread = bundle.index.get_thread_by_id(&thread_id).unwrap();
    let mut own = thread.messages[0].clone();
    own.summary.from =
        vec![serde_json::from_value(json!({ "address": "owner@example.com" })).unwrap()];
    own.summary.folder = "Sent".into();
    own.primary_email_id = "sent-id".into();
    thread.messages.push(own);

    let inbound = pick_reply_target_from_thread(&thread, "owner@example.com", true).unwrap();
    assert_eq!(
        inbound.primary_email_id,
        thread.messages[0].primary_email_id
    );
    let latest = pick_reply_target_from_thread(&thread, "owner@example.com", false).unwrap();
    assert_eq!(latest.primary_email_id, "sent-id");
    thread.messages.clear();
    assert!(pick_reply_target_from_thread(&thread, "owner@example.com", true).is_none());
}
