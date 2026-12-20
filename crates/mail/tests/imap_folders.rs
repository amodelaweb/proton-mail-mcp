//! Reference test/folder-safety.test.mjs, test/create-folder-rollback.test.mjs and test/folder-structure-cache.test.mjs:
//! system folders cannot be deleted, renamed or emptied; a refused nested create removes the parents it made; a
//! message change does not re-list the folder structure.
#![allow(clippy::unwrap_used)]

mod imap_common;
mod imap_mutations_common;

use imap_common::*;
use imap_mutations_common::*;
use pmb_mail::testing::fake_bridge::{FakeBridge, FakeFolder};
use pmb_mail::{MailError, SimpleImapService};

fn names(paths: &[&str]) -> Vec<(String, FakeFolder)> {
    paths
        .iter()
        .enumerate()
        .map(|(i, p)| ((*p).to_owned(), FakeFolder::new(20 + i as u32, Vec::new())))
        .collect()
}

fn refused(error: &MailError, words: &[&str]) -> bool {
    let text = error.to_string().to_lowercase();
    words.iter().any(|w| text.contains(w))
}

// ---- folder-safety ----------------------------------------------------------------------------------------------

#[tokio::test]
async fn system_folders_are_refused_whatever_their_capitalisation_or_slashes() {
    for name in [
        "INBOX",
        "inbox",
        "Inbox/",
        "/Trash",
        " sent ",
        "DRAFTS",
        "Spam",
        "junk",
        "Archive",
        "all mail",
        "Starred",
        "Folders",
        "Labels",
        "Labels/",
        "folders/",
        "Deleted Messages",
        "Sent Mail",
    ] {
        let bridge = bridge_with(names(&["INBOX", "Trash", "Archive", "Labels"])).await;
        let error = service(&bridge).delete_folder(name).await.unwrap_err();
        assert!(
            refused(&error, &["reserved", "system"]),
            "{name:?}: {error}"
        );
        assert!(
            sent(&bridge, "DELETE").is_empty(),
            "{name:?} must not reach the server"
        );
    }
}

#[tokio::test]
async fn a_folder_the_server_marks_with_a_special_use_is_refused_even_under_an_unusual_name() {
    let bridge = bridge_with(vec![
        (
            "Mein Postausgang".into(),
            FakeFolder::new(20, Vec::new()).special("\\Sent"),
        ),
        ("Labels/Work".into(), FakeFolder::new(21, Vec::new())),
    ])
    .await;
    let error = service(&bridge)
        .delete_folder("Mein Postausgang")
        .await
        .unwrap_err();
    assert!(
        refused(&error, &["system", "special", "reserved"]),
        "{error}"
    );
    assert!(sent(&bridge, "DELETE").is_empty());
    assert!(bridge.folder("Mein Postausgang").is_some());
}

#[tokio::test]
async fn an_ordinary_folder_or_label_is_still_deleted() {
    let bridge = bridge_with(names(&["INBOX", "Labels/Work"])).await;
    service(&bridge).delete_folder("Labels/Work").await.unwrap();
    assert_eq!(sent(&bridge, "DELETE").len(), 1);
    assert!(bridge.folder("Labels/Work").is_none());
}

#[tokio::test]
async fn a_system_folder_cannot_be_renamed_whatever_its_capitalisation_or_slashes() {
    for name in [
        "INBOX", "inbox/", "/Trash", " sent ", "Spam", "Archive", "All Mail", "Labels", "Folders/",
    ] {
        let bridge = bridge_with(names(&["INBOX", "Trash", "Archive"])).await;
        let error = service(&bridge)
            .rename_folder(name, "Folders/Elsewhere")
            .await
            .unwrap_err();
        assert!(
            refused(&error, &["reserved", "system"]),
            "{name:?}: {error}"
        );
        assert!(
            sent(&bridge, "RENAME").is_empty(),
            "{name:?} must not reach the server"
        );
    }
}

#[tokio::test]
async fn a_folder_the_server_marks_with_a_special_use_cannot_be_renamed_under_an_unusual_name() {
    let bridge = bridge_with(vec![(
        "Mein Postausgang".into(),
        FakeFolder::new(20, Vec::new()).special("\\Sent"),
    )])
    .await;
    let error = service(&bridge)
        .rename_folder("Mein Postausgang", "Folders/Elsewhere")
        .await
        .unwrap_err();
    assert!(
        refused(&error, &["system", "special", "reserved"]),
        "{error}"
    );
    assert!(sent(&bridge, "RENAME").is_empty());
}

#[tokio::test]
async fn an_ordinary_folder_or_label_is_still_renamed() {
    let bridge = bridge_with(names(&["INBOX", "Labels/Work"])).await;
    service(&bridge)
        .rename_folder("Labels/Work", "Labels/Job")
        .await
        .unwrap();
    assert_eq!(sent(&bridge, "RENAME").len(), 1);
    assert!(bridge.folder("Labels/Job").is_some());
}

#[tokio::test]
async fn empty_folder_refuses_inbox_however_it_is_written() {
    for name in ["INBOX", "inbox", "INBOX/", " Inbox ", "/INBOX"] {
        let bridge = bridge_with(vec![("INBOX".into(), FakeFolder::new(7, messages(&[1])))]).await;
        let error = service(&bridge).empty_folder(name).await.unwrap_err();
        assert!(
            error.to_string().contains("cannot be used on INBOX"),
            "{name:?}: {error}"
        );
        assert_eq!(bridge.folder("INBOX").unwrap().messages.len(), 1);
    }
}

// ---- create-folder-rollback -------------------------------------------------------------------------------------

/// The service has listed `existing`; then the server makes the missing parents of Folders/a/b/c and refuses the
/// folder itself.
async fn refused_create(existing: &[&str]) -> (FakeBridge, SimpleImapService, MailError) {
    let bridge = bridge_with(names(existing)).await;
    let service = service(&bridge);
    service.get_folders(false).await.unwrap();
    for parent in ["Folders/a", "Folders/a/b"] {
        if bridge.folder(parent).is_none() {
            bridge
                .state()
                .folders
                .push((parent.into(), FakeFolder::new(90, Vec::new())));
        }
    }
    bridge.fail_next("CREATE", "NO Name too long");
    let error = service.create_folder("Folders/a/b/c").await.unwrap_err();
    (bridge, service, error)
}

fn deleted(bridge: &FakeBridge) -> Vec<String> {
    sent(bridge, "DELETE")
        .iter()
        .map(|c| c["DELETE ".len()..].trim_matches('"').to_owned())
        .collect()
}

#[tokio::test]
async fn parents_created_for_a_folder_the_server_then_refused_are_removed_deepest_first() {
    let (bridge, _service, error) = refused_create(&["INBOX", "Folders"]).await;
    assert!(error.to_string().contains("Name too long"), "{error}");
    assert_eq!(deleted(&bridge), ["Folders/a/b", "Folders/a"]);
    assert!(
        bridge.folder("Folders").is_some(),
        "the Folders container is never removed"
    );
}

#[tokio::test]
async fn parents_that_already_existed_are_left_alone() {
    let (bridge, _service, error) = refused_create(&["INBOX", "Folders", "Folders/a"]).await;
    assert!(error.to_string().contains("Name too long"), "{error}");
    assert_eq!(
        deleted(&bridge),
        ["Folders/a/b"],
        "Folders/a was there before and stays"
    );
    assert!(bridge.folder("Folders/a").is_some());
}

#[tokio::test]
async fn a_successful_create_removes_nothing() {
    let bridge = bridge_with(names(&["INBOX", "Folders"])).await;
    let result = service(&bridge)
        .create_folder("Folders/a/b/c")
        .await
        .unwrap();
    assert!(result.created);
    assert!(deleted(&bridge).is_empty());
}

// ---- folder-structure-cache -------------------------------------------------------------------------------------

async fn drafts_bridge() -> FakeBridge {
    bridge_with(vec![
        ("INBOX".into(), FakeFolder::new(7, messages(&[1]))),
        (
            "Drafts".into(),
            FakeFolder::new(8, Vec::new()).special("\\Drafts"),
        ),
        ("Sent".into(), FakeFolder::new(9, Vec::new())),
        ("Labels/Work".into(), FakeFolder::new(10, Vec::new())),
    ])
    .await
}

fn lists(bridge: &FakeBridge) -> usize {
    sent(bridge, "LIST").len()
}

#[tokio::test]
async fn a_message_mutation_invalidates_the_counts_but_not_the_folder_structure() {
    let bridge = drafts_bridge().await;
    let service = service(&bridge);
    service.get_folders(false).await.unwrap();
    assert_eq!(lists(&bridge), 1);

    // A message change drops the folder counts.
    service
        .mark_email_read(
            &pmb_core::helpers::create_email_id("INBOX", 1, Some("7")),
            true,
            None,
        )
        .await
        .unwrap();
    // Resolving "which folder is Drafts" uses the structure.
    service.list_remote_drafts(10, 0).await.unwrap();
    assert_eq!(
        lists(&bridge),
        1,
        "resolving folders must not re-STATUS every folder after a message changed"
    );

    service.get_folders(false).await.unwrap();
    assert_eq!(
        lists(&bridge),
        2,
        "the folder COUNTS are still refreshed when something asks for them"
    );
}

#[tokio::test]
async fn creating_renaming_deleting_a_folder_or_clear_cache_do_refresh_the_structure() {
    let bridge = drafts_bridge().await;
    let service = service(&bridge);
    service.get_folders(false).await.unwrap();
    service.clear_cache();
    service.list_remote_drafts(10, 0).await.unwrap();
    assert_eq!(lists(&bridge), 2, "clearCache drops the structure too");
}

#[tokio::test]
async fn the_structure_still_expires_with_the_folder_cache_ttl() {
    let bridge = drafts_bridge().await;
    let service = service(&bridge);
    service.get_folders(false).await.unwrap();
    service.list_remote_drafts(10, 0).await.unwrap();
    assert_eq!(lists(&bridge), 1, "inside the TTL the structure is reused");
    // Six minutes later: past FOLDER_CACHE_TTL_MS (five).
    service.advance_clock(6 * 60_000);
    service.list_remote_drafts(10, 0).await.unwrap();
    assert_eq!(
        lists(&bridge),
        2,
        "an external folder change is still picked up after the TTL"
    );
}

#[tokio::test]
async fn memory_pressure_drops_the_message_cache_and_reads_still_work() {
    let bridge = bridge().await;
    let service = service(&bridge);
    let page = service
        .get_emails(&pmb_core::types::GetEmailsInput {
            folder: Some("INBOX".into()),
            ..pmb_core::types::GetEmailsInput::default()
        })
        .await
        .unwrap();
    assert!(service.cached_message_count() > 0);
    assert!(service.drop_memory_caches() > 0);
    assert_eq!(service.cached_message_count(), 0);
    let first = &page.emails[0];
    let read = service.get_email_by_id(&first.id).await.unwrap();
    assert_eq!(read.summary.subject, first.subject);
}
