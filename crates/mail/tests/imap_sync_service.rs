//! Reference test/simple-imap-sync.test.mjs, its service tests: the reference swapped in a fake imapflow client;
//! here the same situation is made on the fake Bridge (a UID that does not exist, a server without UIDPLUS, ...).
#![allow(clippy::unwrap_used)]

mod imap_common;
mod imap_rig;

use imap_common::*;
use imap_rig::*;
use pmb_core::types::{GetEmailsInput, SearchEmailsInput, SortOrder};
use pmb_mail::SimpleImapService;
use pmb_mail::simple_imap::{BulkInput, SaveAttachmentsInput, ThreadInput, attachment_dir_name};
use pmb_mail::testing::fake_bridge::{
    FakeBridge, FakeBridgeOptions, FakeFolder, Mode, message_from_source,
};
use serde_json::json;

fn not_found(message: &str) -> bool {
    message.to_lowercase().contains("not found")
}

/// INBOX with uids 10 and 20 (and 42), an Archive, a Trash and a label folder.
fn folders() -> Vec<(String, FakeFolder)> {
    vec![
        (
            "INBOX".into(),
            FakeFolder::new(7, vec![message(10), message(20), message(42)]),
        ),
        (
            "Archive".into(),
            FakeFolder::new(8, Vec::new()).special("\\Archive"),
        ),
        (
            "Trash".into(),
            FakeFolder::new(9, Vec::new()).special("\\Trash"),
        ),
        ("Labels/X".into(), FakeFolder::new(10, Vec::new())),
    ]
}

async fn start(folders: Vec<(String, FakeFolder)>, uidplus: bool) -> FakeBridge {
    FakeBridge::start(FakeBridgeOptions {
        folders,
        mode: Mode::StartTls,
        certificate: Some(CERTIFICATE.clone()),
        uidplus,
        ..FakeBridgeOptions::default()
    })
    .await
}

fn ids(ids: &[&str]) -> Option<Vec<String>> {
    Some(ids.iter().map(|s| (*s).to_owned()).collect())
}

#[tokio::test]
async fn get_email_by_id_resolves_real_proton_labels_instead_of_always_reporting_an_empty_array() {
    let source = "From: alice@example.com\r\nTo: owner@example.com\r\nSubject: Test\r\nMessage-ID: <abc@example.com>\r\n\r\nHello\r\n";
    let copy =
        |uid: u32| message_from_source(uid, source.as_bytes(), seen(), utc(2026, 3, 1, 0, 0));
    let bridge = bridge_with(vec![
        (
            "INBOX".into(),
            FakeFolder::new(7, vec![copy(1)]).special("\\Inbox"),
        ),
        (
            "Labels/mcptest-label".into(),
            FakeFolder::new(8, vec![copy(7)]),
        ),
        (
            "Labels/other-label".into(),
            FakeFolder::new(9, vec![message(1)]),
        ),
    ])
    .await;
    let detail = service(&bridge).get_email_by_id("INBOX::1").await.unwrap();
    assert_eq!(detail.summary.labels, ["Labels/mcptest-label"]);
}

#[tokio::test]
async fn delete_thread_permanent_false_errors_instead_of_silently_permanent_deleting_when_trash_cant_be_resolved()
 {
    let source =
        "From: alice@example.com\r\nSubject: T\r\nMessage-ID: <msg-1@example.com>\r\n\r\nHello\r\n";
    let bridge = bridge_with(vec![(
        "INBOX".into(),
        FakeFolder::new(
            7,
            vec![message_from_source(
                42,
                source.as_bytes(),
                Vec::new(),
                utc(2026, 3, 1, 0, 0),
            )],
        ),
    )])
    .await;
    let error = service(&bridge)
        .delete_thread(&ThreadInput {
            message_id: "<msg-1@example.com>".into(),
            permanent: false,
            ..ThreadInput::default()
        })
        .await
        .unwrap_err();
    assert!(
        error
            .message
            .to_lowercase()
            .contains("unable to find target folder"),
        "{error:?}"
    );
    assert!(
        bridge
            .commands()
            .iter()
            .all(|c| !c.starts_with("UID STORE") && !c.starts_with("UID MOVE")),
        "no delete or move ever happened: {:?}",
        bridge.commands()
    );
    assert!(bridge.folder("INBOX").unwrap().message(42).is_some());
}

#[tokio::test]
async fn mark_email_read_throws_instead_of_silently_reporting_success_for_a_uid_that_doesnt_exist()
{
    let bridge = start(folders(), true).await;
    let error = service(&bridge)
        .mark_email_read("INBOX::999999", true, None)
        .await
        .unwrap_err();
    assert!(not_found(&error.message), "{error:?}");
}

#[tokio::test]
async fn move_email_throws_instead_of_silently_reporting_success_for_a_uid_that_doesnt_exist_uidplus_server()
 {
    let bridge = start(folders(), true).await;
    let error = service(&bridge)
        .move_email("INBOX::999999", "Archive", None)
        .await
        .unwrap_err();
    assert!(not_found(&error.message), "{error:?}");
}

#[tokio::test]
async fn move_email_does_not_falsely_fail_on_a_server_without_uidplus_even_though_uid_map_is_unavailable()
 {
    let bridge = start(folders(), false).await;
    let result = service(&bridge)
        .move_email("INBOX::42", "Archive", None)
        .await
        .unwrap();
    assert_eq!(result.target_uid, None);
    assert!(bridge.folder("INBOX").unwrap().message(42).is_none());
}

#[tokio::test]
async fn bulk_update_flags_reports_failure_for_a_uid_absent_from_the_mailbox_instead_of_defaulting_to_success()
 {
    let bridge = start(folders(), true).await;
    let result = service(&bridge)
        .bulk_update_flags(&BulkInput {
            email_ids: ids(&["INBOX::10", "INBOX::999"]),
            flags_to_add: vec!["\\Flagged".into()],
            ..BulkInput::default()
        })
        .await
        .unwrap();
    assert_eq!(result.succeeded, 1);
    assert_eq!(result.failed, 1);
    let ok = result.results.iter().find(|r| r.uid == 10).unwrap();
    let bad = result.results.iter().find(|r| r.uid == 999).unwrap();
    assert!(ok.ok);
    assert!(!bad.ok);
    assert!(not_found(bad.error.as_deref().unwrap_or("")), "{bad:?}");
}

#[tokio::test]
async fn bulk_match_based_ops_resolve_uids_exactly_once_not_once_for_preview_and_again_for_the_real_run()
 {
    let bridge = bridge_with(vec![(
        "INBOX".into(),
        FakeFolder::new(
            7,
            vec![with(
                1,
                pmb_mail::testing::fake_bridge::MessageOptions {
                    subject: Some("test one".into()),
                    ..Default::default()
                },
            )],
        ),
    )])
    .await;
    let service = service(&bridge);
    let matcher = json!({ "subject": "test" });
    let uids = service
        .resolve_uids_for_bulk_op("INBOX", None, Some(&matcher), None)
        .await
        .unwrap();
    assert_eq!(uids, [1]);
    let max_batch_size = 1;
    assert!(
        uids.len() <= max_batch_size,
        "single resolved set must pass the batch-size check"
    );
    let searches = || commands_starting(&bridge, "UID SEARCH").len();
    let searches_after_resolve = searches();

    // New mail matching the criteria arrives between the resolution and the run.
    bridge.add_message(
        "INBOX",
        with(
            2,
            pmb_mail::testing::fake_bridge::MessageOptions {
                subject: Some("test two".into()),
                ..Default::default()
            },
        ),
    );
    let run = |dry_run: bool| BulkInput {
        match_: Some(matcher.clone()),
        folder: Some("INBOX".into()),
        flags_to_add: vec!["\\Flagged".into()],
        resolved_uids: Some(uids.clone()),
        dry_run,
        ..BulkInput::default()
    };
    let preview = service.bulk_update_flags(&run(true)).await.unwrap();
    assert_eq!(preview.total, 1);
    assert_eq!(
        searches(),
        searches_after_resolve,
        "dryRun preview must not trigger a second resolution"
    );

    let result = service.bulk_update_flags(&run(false)).await.unwrap();
    assert_eq!(
        searches(),
        searches_after_resolve,
        "the real run must reuse the single earlier resolution, not re-resolve match"
    );
    assert_eq!(result.total, 1);
    assert_eq!(result.succeeded, 1);
    let inbox = bridge.folder("INBOX").unwrap();
    assert!(inbox.message(1).unwrap().has_flag("\\Flagged"));
    assert!(
        !inbox.message(2).unwrap().has_flag("\\Flagged"),
        "only the single resolved UID must be mutated, never the larger second set"
    );
}

#[tokio::test]
async fn bulk_delete_and_bulk_update_labels_accept_resolved_uids_and_skip_re_resolving_match() {
    let bridge = start(folders(), true).await;
    let service = service(&bridge);
    let matcher = json!({ "subject": "Mail 10" });
    let uids = service
        .resolve_uids_for_bulk_op("INBOX", None, Some(&matcher), None)
        .await
        .unwrap();
    assert_eq!(uids, [10]);
    // A second message that would match a fresh resolution of a looser match.
    let run = |dry_run: bool| BulkInput {
        match_: Some(json!({ "subject": "Mail" })),
        folder: Some("INBOX".into()),
        permanent: true,
        resolved_uids: Some(uids.clone()),
        dry_run,
        ..BulkInput::default()
    };
    let preview = service.bulk_delete(&run(true)).await.unwrap();
    assert_eq!(preview.total, 1);
    let result = service.bulk_delete(&run(false)).await.unwrap();
    assert_eq!(result.succeeded, 1);
    let inbox = bridge.folder("INBOX").unwrap();
    assert!(inbox.message(10).is_none());
    assert!(
        inbox.message(20).is_some() && inbox.message(42).is_some(),
        "bulkDelete must not re-resolve match when resolvedUids is provided"
    );

    let labels = service
        .bulk_update_labels(&BulkInput {
            match_: Some(json!({ "subject": "Mail" })),
            folder: Some("INBOX".into()),
            labels_to_add: vec!["Labels/X".into()],
            resolved_uids: Some(vec![20]),
            ..BulkInput::default()
        })
        .await
        .unwrap();
    assert_eq!(labels.total, 1);
    assert_eq!(
        bridge.folder("Labels/X").unwrap().messages.len(),
        1,
        "only the resolved UID is labelled"
    );
}

#[tokio::test]
async fn update_message_labels_throws_instead_of_silently_reporting_a_label_added_to_a_nonexistent_message()
 {
    let bridge = start(folders(), true).await;
    let error = service(&bridge)
        .update_message_labels("INBOX::999999", &["Labels/X".into()], &[], None)
        .await
        .unwrap_err();
    assert!(not_found(&error.message), "{error:?}");
    assert!(bridge.folder("Labels/X").unwrap().messages.is_empty());
}

#[tokio::test]
async fn delete_email_throws_instead_of_silently_reporting_deleted_true_for_a_uid_that_doesnt_exist()
 {
    let bridge = start(folders(), true).await;
    let error = service(&bridge)
        .delete_email("INBOX::999999", None)
        .await
        .unwrap_err();
    assert!(not_found(&error.message), "{error:?}");
    assert!(
        commands_starting(&bridge, "UID EXPUNGE").is_empty()
            && commands_starting(&bridge, "EXPUNGE").is_empty()
    );
}

#[tokio::test]
async fn delete_email_still_deletes_a_genuinely_existing_message() {
    let bridge = start(folders(), true).await;
    let result = service(&bridge)
        .delete_email("INBOX::42", None)
        .await
        .unwrap();
    assert!(result.deleted);
    let inbox = bridge.folder("INBOX").unwrap();
    assert!(inbox.message(42).is_none());
    assert!(inbox.message(10).is_some() && inbox.message(20).is_some());
    assert!(
        commands_starting(&bridge, "UID STORE")
            .iter()
            .all(|c| c.split_whitespace().nth(2) == Some("42")),
        "{:?}",
        bridge.commands()
    );
}

#[tokio::test]
async fn bulk_move_reports_per_uid_failure_for_a_uid_that_doesnt_exist_uidplus_server_instead_of_marking_everything_ok()
 {
    let bridge = start(folders(), true).await;
    let result = service(&bridge)
        .bulk_move(&BulkInput {
            email_ids: ids(&["INBOX::10", "INBOX::999"]),
            target_folder: "Archive".into(),
            ..BulkInput::default()
        })
        .await
        .unwrap();
    assert_eq!(result.succeeded, 1);
    assert_eq!(result.failed, 1);
    assert!(result.results.iter().find(|r| r.uid == 10).unwrap().ok);
    let bad = result.results.iter().find(|r| r.uid == 999).unwrap();
    assert!(!bad.ok);
    assert!(not_found(bad.error.as_deref().unwrap_or("")), "{bad:?}");
}

#[tokio::test]
async fn bulk_move_does_not_falsely_fail_on_a_server_without_uidplus_even_though_uid_map_is_unavailable()
 {
    let bridge = start(folders(), false).await;
    let result = service(&bridge)
        .bulk_move(&BulkInput {
            email_ids: ids(&["INBOX::10", "INBOX::20"]),
            target_folder: "Archive".into(),
            ..BulkInput::default()
        })
        .await
        .unwrap();
    assert_eq!(result.succeeded, 2);
    assert_eq!(result.failed, 0);
}

#[tokio::test]
async fn bulk_delete_permanent_reports_failure_for_a_uid_that_doesnt_exist_instead_of_marking_everything_ok()
 {
    let bridge = start(folders(), true).await;
    let result = service(&bridge)
        .bulk_delete(&BulkInput {
            email_ids: ids(&["INBOX::10", "INBOX::999"]),
            permanent: true,
            ..BulkInput::default()
        })
        .await
        .unwrap();
    assert_eq!(result.succeeded, 1);
    assert_eq!(result.failed, 1);
    assert!(result.results.iter().find(|r| r.uid == 10).unwrap().ok);
    let bad = result.results.iter().find(|r| r.uid == 999).unwrap();
    assert!(!bad.ok);
    assert!(not_found(bad.error.as_deref().unwrap_or("")), "{bad:?}");
}

#[tokio::test]
async fn bulk_delete_to_trash_reports_failure_for_a_uid_that_doesnt_exist_uidplus_server() {
    let bridge = start(folders(), true).await;
    let result = service(&bridge)
        .bulk_delete(&BulkInput {
            email_ids: ids(&["INBOX::10", "INBOX::999"]),
            permanent: false,
            ..BulkInput::default()
        })
        .await
        .unwrap();
    assert_eq!(result.succeeded, 1);
    assert_eq!(result.failed, 1);
    let bad = result.results.iter().find(|r| r.uid == 999).unwrap();
    assert!(!bad.ok);
    assert!(not_found(bad.error.as_deref().unwrap_or("")), "{bad:?}");
    assert_eq!(bridge.folder("Trash").unwrap().messages.len(), 1);
}

#[tokio::test]
async fn get_emails_sort_by_uid_asc_paginates_forward_from_the_oldest_message_not_backward_from_the_newest_window()
 {
    let bridge = bridge_with(vec![(
        "INBOX".into(),
        FakeFolder::new(7, (1..=100).map(message).collect()),
    )])
    .await;
    let service = service(&bridge);
    let page = |offset: u32| GetEmailsInput {
        folder: Some("INBOX".into()),
        limit: Some(10),
        offset: Some(offset),
        sort_by_uid: Some(SortOrder::Asc),
        ..GetEmailsInput::default()
    };
    let page1 = service.get_emails(&page(0)).await.unwrap();
    let page2 = service.get_emails(&page(10)).await.unwrap();
    let uids =
        |p: &pmb_mail::simple_imap::EmailPage| p.emails.iter().map(|e| e.uid).collect::<Vec<_>>();
    assert_eq!(
        uids(&page1),
        (1..=10).collect::<Vec<_>>(),
        "page one must be the oldest 10 messages"
    );
    assert_eq!(
        uids(&page2),
        (11..=20).collect::<Vec<_>>(),
        "page two must continue forward, not repeat/regress toward the newest end"
    );
    let ranges: Vec<String> = commands_starting(&bridge, "FETCH ")
        .iter()
        .map(|c| c.split_whitespace().nth(1).unwrap().to_owned())
        .collect();
    assert_eq!(ranges, ["1:10", "11:20"]);
}

fn same_name_attachments(message_id: &str, contents: &[&str]) -> Vec<u8> {
    use base64::Engine;
    let boundary = "REGRESSION-BOUNDARY";
    let mut lines = vec![
        "From: alice@example.com".to_owned(),
        "To: owner@example.com".into(),
        "Subject: Test".into(),
        format!("Message-ID: {message_id}"),
        "MIME-Version: 1.0".into(),
        format!("Content-Type: multipart/mixed; boundary=\"{boundary}\""),
        String::new(),
        format!("--{boundary}"),
        "Content-Type: text/plain".into(),
        String::new(),
        "Body text".into(),
        String::new(),
    ];
    for content in contents {
        lines.extend([
            format!("--{boundary}"),
            "Content-Type: text/plain; name=\"report.txt\"".into(),
            "Content-Disposition: attachment; filename=\"report.txt\"".into(),
            "Content-Transfer-Encoding: base64".into(),
            String::new(),
            base64::engine::general_purpose::STANDARD.encode(content),
            String::new(),
        ]);
    }
    lines.extend([format!("--{boundary}--"), String::new()]);
    lines.join("\r\n").into_bytes()
}

async fn save_all(source: Vec<u8>, data_dir: &str) -> Vec<String> {
    let bridge = bridge_with(vec![(
        "INBOX".into(),
        FakeFolder::new(
            7,
            vec![message_from_source(
                1,
                &source,
                seen(),
                utc(2026, 3, 1, 0, 0),
            )],
        )
        .special("\\Inbox"),
    )])
    .await;
    let service: SimpleImapService = service_with(&bridge, runtime(), data_dir);
    let result = service
        .save_attachments(&SaveAttachmentsInput {
            email_id: "INBOX::1".into(),
            ..SaveAttachmentsInput::default()
        })
        .await
        .unwrap();
    result
        .saved
        .into_iter()
        .map(|s| s.output_path.unwrap())
        .collect()
}

#[tokio::test]
async fn save_attachments_does_not_silently_overwrite_two_same_named_attachments_saved_in_one_call_no_output_path()
 {
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().to_str().unwrap();
    let paths = save_all(
        same_name_attachments("<batch@example.com>", &["FIRST", "SECOND"]),
        data_dir,
    )
    .await;
    assert_eq!(paths.len(), 2);
    assert_ne!(paths[0], paths[1]);
    let folder = dir
        .path()
        .join("attachments")
        .join(attachment_dir_name("INBOX::1"));
    for path in &paths {
        assert!(path.starts_with(folder.to_str().unwrap()), "{path}");
    }
    let mut contents: Vec<String> = paths
        .iter()
        .map(|p| std::fs::read_to_string(p).unwrap())
        .collect();
    contents.sort();
    assert_eq!(contents, ["FIRST", "SECOND"]);
}

#[tokio::test]
async fn save_attachments_does_not_silently_overwrite_a_file_left_over_from_a_prior_save_no_output_path()
 {
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().to_str().unwrap();
    let first = save_all(
        same_name_attachments("<prior@example.com>", &["ORIGINAL"]),
        data_dir,
    )
    .await;
    assert_eq!(first.len(), 1);
    assert_eq!(std::fs::read_to_string(&first[0]).unwrap(), "ORIGINAL");
    let second = save_all(
        same_name_attachments("<prior@example.com>", &["NEWER"]),
        data_dir,
    )
    .await;
    assert_eq!(second.len(), 1);
    assert_ne!(second[0], first[0]);
    assert_eq!(std::fs::read_to_string(&first[0]).unwrap(), "ORIGINAL");
    assert_eq!(std::fs::read_to_string(&second[0]).unwrap(), "NEWER");
}

#[tokio::test]
async fn resolve_folders_prefers_an_exact_match_folder_name_over_splitting_on_comma() {
    let bridge = bridge_with(vec![
        (
            "INBOX".into(),
            FakeFolder::new(7, Vec::new()).special("\\Inbox"),
        ),
        (
            "Sent".into(),
            FakeFolder::new(8, Vec::new()).special("\\Sent"),
        ),
        (
            "Labels/Client A, Inc.".into(),
            FakeFolder::new(9, vec![message(1)]),
        ),
    ])
    .await;
    let service = service(&bridge);
    let search = |folder: &str| SearchEmailsInput {
        folder: Some(folder.into()),
        ..SearchEmailsInput::default()
    };
    let exact = service
        .search_emails(&search("Labels/Client A, Inc."))
        .await
        .unwrap();
    assert_eq!(
        exact.folders,
        ["Labels/Client A, Inc."],
        "a folder name that itself contains a comma must resolve as one folder when it exists"
    );
    assert_eq!(exact.emails.len(), 1);
    let multi = service.search_emails(&search("INBOX,Sent")).await.unwrap();
    assert_eq!(multi.folders, ["INBOX", "Sent"]);
}
