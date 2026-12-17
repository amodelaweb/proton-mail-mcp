//! Reference tests of searching and listing: simple-imap-sync.test.mjs (local-filter search), get-emails-desc-order,
//! search-folder-scope, search-label-scope and dedupe-same-message-id (their SimpleIMAPService parts), against the
//! fake Bridge. Attachments come from the rewriting front in `imap_rig` (the sources hold none).
#![allow(clippy::unwrap_used)]

mod imap_common;
mod imap_rig;

use std::collections::HashMap;

use imap_common::*;
use imap_rig::*;
use pmb_core::types::{GetEmailsInput, SearchEmailsInput, SortOrder};
use pmb_mail::simple_imap::{SEARCH_FILTER_BATCH_SIZE, SearchResult, is_virtual_mail_view};
use pmb_mail::testing::fake_bridge::{FakeFolder, FakeMessage, MessageOptions};

fn dated(uid: u32, date: chrono::DateTime<chrono::Utc>) -> FakeMessage {
    with(
        uid,
        MessageOptions {
            date: Some(date),
            ..MessageOptions::default()
        },
    )
}

fn uids(result: &SearchResult) -> Vec<u32> {
    result.emails.iter().map(|e| e.uid).collect()
}

fn search(folder: &str, limit: u32) -> SearchEmailsInput {
    SearchEmailsInput {
        folder: Some(folder.into()),
        limit: Some(limit),
        ..SearchEmailsInput::default()
    }
}

fn has_attachment(limit: u32) -> SearchEmailsInput {
    SearchEmailsInput {
        has_attachment: Some(true),
        ..search("INBOX", limit)
    }
}

fn files(pairs: &[(u32, &str)]) -> HashMap<u32, String> {
    pairs
        .iter()
        .map(|(uid, name)| (*uid, (*name).to_owned()))
        .collect()
}

/// The UID FETCHes after the first (the date pass over every candidate): the bounded detail batches.
fn detail_batches(rig: &Rig) -> Vec<usize> {
    uid_fetch_sets(&rig.bridge)
        .iter()
        .skip(1)
        .map(|s| set_size(s))
        .collect()
}

// ---- simple-imap-sync.test.mjs: local filters ---------------------------------------------------------------------

#[tokio::test]
async fn search_emails_has_attachment_true_limit_1_finds_an_older_genuine_match_instead_of_dropping_it_at_the_newest_n_cutoff()
 {
    let messages = || {
        inbox(vec![
            dated(1, utc(2026, 1, 1, 0, 0)),
            dated(2, utc(2026, 2, 1, 0, 0)),
        ])
    };
    let rig1 = rig(messages(), attachments(files(&[(1, "invoice.pdf")]))).await;
    let result = rig1
        .service
        .search_emails(&has_attachment(1))
        .await
        .unwrap();
    assert_eq!(
        uids(&result),
        [1],
        "the older message with a real attachment must be returned, not dropped"
    );

    let rig2 = rig(messages(), attachments(files(&[(1, "invoice.pdf")]))).await;
    assert_eq!(
        uids(
            &rig2
                .service
                .search_emails(&has_attachment(2))
                .await
                .unwrap()
        ),
        [1]
    );
}

#[tokio::test]
async fn search_emails_with_a_local_filter_scans_candidates_in_bounded_batches_newest_matching_first_without_fetching_everything_up_front()
 {
    let rig = rig(
        inbox((1..=6).map(|uid| dated(uid, jan(uid - 1))).collect()),
        attachments(files(&[(1, "invoice.pdf"), (4, "invoice.pdf")])),
    )
    .await;
    let result = rig.service.search_emails(&has_attachment(2)).await.unwrap();
    assert_eq!(
        uids(&result),
        [4, 1],
        "both genuine matches within limit must be found, newest-matching-first"
    );
    let expected = 2.max(SEARCH_FILTER_BATCH_SIZE);
    let batches = detail_batches(&rig);
    for size in &batches {
        assert!(
            *size <= expected,
            "batch fetched {size} uids, expected <= {expected}"
        );
    }
    assert!(
        !batches.contains(&6),
        "must never fetch the entire raw candidate set in a single batch"
    );
}

#[tokio::test]
async fn search_emails_has_more_total_matched_are_not_misleading_when_a_local_filter_is_present() {
    let rig = rig(
        inbox(vec![
            dated(1, utc(2026, 1, 1, 0, 0)),
            dated(2, utc(2026, 2, 1, 0, 0)),
        ]),
        attachments(files(&[(1, "invoice.pdf")])),
    )
    .await;
    let result = rig.service.search_emails(&has_attachment(1)).await.unwrap();
    assert_eq!(result.total_matched, 1);
    assert!(!result.has_more);
}

#[tokio::test]
async fn search_emails_has_attachment_true_limit_1_no_longer_issues_one_fetch_call_per_candidate_when_nothing_matches_200_candidates()
 {
    let rig = rig(
        inbox((1..=200).map(|uid| dated(uid, jan(uid))).collect()),
        no_rewrite(),
    )
    .await;
    let result = rig.service.search_emails(&has_attachment(1)).await.unwrap();
    assert!(result.emails.is_empty(), "nothing genuinely matches");
    let calls = uid_fetch_sets(&rig.bridge).len();
    assert!(
        calls < 201,
        "expected a bounded fetch call count, got {calls}"
    );
    assert!(
        calls <= 1 + 200usize.div_ceil(SEARCH_FILTER_BATCH_SIZE),
        "got {calls} fetch calls"
    );
}

#[tokio::test]
async fn search_emails_skips_the_detail_fetch_loop_entirely_when_bodystructure_already_rules_out_every_candidates_has_attachment()
 {
    let rig = rig(
        inbox((1..=200).map(|uid| dated(uid, jan(uid))).collect()),
        no_rewrite(),
    )
    .await;
    rig.service.search_emails(&has_attachment(1)).await.unwrap();
    assert!(
        detail_batches(&rig).is_empty(),
        "hasAttachment is fully resolvable from the header pass' BODYSTRUCTURE"
    );
    assert_eq!(uid_fetch_sets(&rig.bridge).len(), 1);
}

#[tokio::test]
async fn search_emails_local_filter_batch_size_is_decoupled_from_a_small_limit_for_filters_bodystructure_alone_cant_resolve_attachment_name()
 {
    let rig = rig(
        inbox((1..=121).map(|uid| dated(uid, jan(uid))).collect()),
        attachments(files(&[(1, "special-report.pdf")])),
    )
    .await;
    let result = rig
        .service
        .search_emails(&SearchEmailsInput {
            attachment_name: Some("special".into()),
            ..search("INBOX", 1)
        })
        .await
        .unwrap();
    assert_eq!(uids(&result), [1]);
    let batches = detail_batches(&rig);
    for size in &batches {
        assert!(
            *size <= SEARCH_FILTER_BATCH_SIZE,
            "batch fetched {size} uids"
        );
    }
    assert_eq!(batches.len(), 3);
}

// ---- get-emails-desc-order.test.mjs -------------------------------------------------------------------------------

/// 30 messages: the older 20 dated opposite to their UID (an imported batch), the newest 10 with it.
fn date_for_uid(uid: u32) -> chrono::DateTime<chrono::Utc> {
    if uid > 20 {
        utc(2026, 6, 1, 0, 0) + chrono::Duration::minutes(i64::from(uid))
    } else {
        utc(2025, 1, 1, 0, 0) + chrono::Duration::minutes(i64::from(100 - uid))
    }
}

async fn thirty() -> pmb_mail::testing::fake_bridge::FakeBridge {
    bridge_with(vec![(
        "INBOX".into(),
        FakeFolder::new(
            7,
            (1..=30).map(|uid| dated(uid, date_for_uid(uid))).collect(),
        ),
    )])
    .await
}

fn down(from: u32, to: u32) -> Vec<u32> {
    (to..=from).rev().collect()
}

fn page_uids(page: &pmb_mail::simple_imap::EmailPage) -> Vec<u32> {
    page.emails.iter().map(|e| e.uid).collect()
}

fn listing(limit: u32) -> GetEmailsInput {
    GetEmailsInput {
        folder: Some("INBOX".into()),
        limit: Some(limit),
        ..GetEmailsInput::default()
    }
}

#[tokio::test]
async fn get_emails_default_desc_returns_each_page_in_strictly_descending_uid_order() {
    let bridge = thirty().await;
    let service = service(&bridge);
    let page1 = service
        .get_emails(&GetEmailsInput {
            offset: Some(0),
            ..listing(15)
        })
        .await
        .unwrap();
    let page2 = service
        .get_emails(&GetEmailsInput {
            offset: Some(15),
            ..listing(15)
        })
        .await
        .unwrap();
    assert_eq!(page_uids(&page1), down(30, 16));
    assert_eq!(page_uids(&page2), down(15, 1));
}

#[tokio::test]
async fn get_emails_sort_by_uid_desc_before_uid_pages_continue_the_same_uid_descending_sequence() {
    let bridge = thirty().await;
    let service = service(&bridge);
    let first = service
        .get_emails(&GetEmailsInput {
            sort_by_uid: Some(SortOrder::Desc),
            ..listing(10)
        })
        .await
        .unwrap();
    let cursor = first.emails.last().unwrap().uid;
    let next = service
        .get_emails(&GetEmailsInput {
            sort_by_uid: Some(SortOrder::Desc),
            before_uid: Some(cursor),
            ..listing(10)
        })
        .await
        .unwrap();
    assert_eq!(page_uids(&first), down(30, 21));
    assert_eq!(page_uids(&next), down(20, 11));
}

#[tokio::test]
async fn get_emails_with_before_uid_1_the_oldest_messages_cursor_returns_nothing_and_never_asks_for_the_range_1_0()
 {
    let bridge = thirty().await;
    let service = service(&bridge);
    // The reference also tried -5; a UID cursor is unsigned here.
    for before_uid in [1, 0] {
        let page = service
            .get_emails(&GetEmailsInput {
                sort_by_uid: Some(SortOrder::Desc),
                before_uid: Some(before_uid),
                ..listing(10)
            })
            .await
            .unwrap();
        assert!(page.emails.is_empty(), "beforeUid {before_uid}");
    }
    assert!(
        bridge
            .commands()
            .iter()
            .all(|c| !c.contains("1:0") && !c.contains("1:-1")),
        "{:?}",
        bridge.commands()
    );
}

// ---- search-folder-scope.test.mjs ---------------------------------------------------------------------------------

fn scope_folders() -> Vec<(String, FakeFolder)> {
    let folder = |name: &str, special: Option<&str>| {
        let f = FakeFolder::new(7, Vec::new());
        (name.to_owned(), special.map_or(f.clone(), |s| f.special(s)))
    };
    vec![
        folder("INBOX", Some("\\Inbox")),
        folder("Sent", Some("\\Sent")),
        folder("Drafts", Some("\\Drafts")),
        folder("Archive", Some("\\Archive")),
        folder("Spam", Some("\\Junk")),
        folder("Trash", Some("\\Trash")),
        folder("All Mail", None),
        folder("Starred", None),
        folder("Folders/Work", None),
        folder("Labels/gmail", None),
        folder("Labels/Newsletters", None),
        // The fake Bridge lists a folder's special-use as a LIST flag: the way to give it \Noselect.
        folder("Folders", Some("\\Noselect")),
    ]
}

#[test]
fn is_virtual_mail_view_flags_all_mail_labels_and_starred_but_no_real_folder() {
    for path in ["All Mail", "Starred", "Labels/x"] {
        assert!(is_virtual_mail_view(path, None), "{path}");
    }
    let real = [
        ("INBOX", Some("\\Inbox")),
        ("Sent", Some("\\Sent")),
        ("Drafts", Some("\\Drafts")),
        ("Archive", Some("\\Archive")),
        ("Spam", Some("\\Junk")),
        ("Trash", Some("\\Trash")),
        ("Folders/Work", None),
        ("Folders", None),
    ];
    for (path, special) in real {
        assert!(!is_virtual_mail_view(path, special), "{path}");
    }
}

async fn scope(input: SearchEmailsInput) -> Vec<String> {
    let bridge = bridge_with(scope_folders()).await;
    service(&bridge)
        .search_emails(&input)
        .await
        .unwrap()
        .folders
}

#[tokio::test]
async fn a_search_without_folder_covers_every_real_folder_and_none_of_the_duplicating_views() {
    let folders = scope(SearchEmailsInput {
        query: Some("x".into()),
        ..SearchEmailsInput::default()
    })
    .await;
    assert_eq!(
        folders,
        [
            "INBOX",
            "Sent",
            "Drafts",
            "Archive",
            "Spam",
            "Trash",
            "Folders/Work"
        ]
    );
}

#[tokio::test]
async fn an_explicit_folder_is_honored_as_is_including_a_view() {
    let explicit = |folder: &str| SearchEmailsInput {
        folder: Some(folder.into()),
        ..SearchEmailsInput::default()
    };
    assert_eq!(scope(explicit("All Mail")).await, ["All Mail"]);
    assert_eq!(
        scope(explicit("Labels/gmail,INBOX")).await,
        ["Labels/gmail", "INBOX"]
    );
}

#[tokio::test]
async fn label_and_mailbox_role_searches_keep_the_full_folder_set_labels_are_only_visible_in_labels()
 {
    let everything = [
        "INBOX",
        "Sent",
        "Drafts",
        "Archive",
        "Spam",
        "Trash",
        "All Mail",
        "Starred",
        "Folders/Work",
        "Labels/gmail",
        "Labels/Newsletters",
    ];
    let role = scope(SearchEmailsInput {
        mailbox_role: Some("Starred".into()),
        ..SearchEmailsInput::default()
    })
    .await;
    assert_eq!(role, everything);
    // A label naming a folder is searched there alone (search-label-scope): the full set is what a label search gets
    // when no folder is the label, on a server without Labels/ folders.
    let bridge = bridge_with(
        scope_folders()
            .into_iter()
            .filter(|(p, _)| !p.starts_with("Labels/"))
            .collect(),
    )
    .await;
    let label = service(&bridge)
        .search_emails(&SearchEmailsInput {
            label: Some("gmail".into()),
            ..SearchEmailsInput::default()
        })
        .await
        .unwrap();
    let without_labels: Vec<&str> = everything
        .iter()
        .copied()
        .filter(|p| !p.starts_with("Labels/"))
        .collect();
    assert_eq!(label.folders, without_labels);
}

// ---- search-label-scope.test.mjs ----------------------------------------------------------------------------------

fn label_folders(contents: &[(&str, Vec<FakeMessage>)]) -> Vec<(String, FakeFolder)> {
    [
        "INBOX",
        "Sent",
        "Archive",
        "Labels/Newsletters",
        "Labels/Work",
        "Folders/Work",
        "All Mail",
    ]
    .iter()
    .enumerate()
    .map(|(i, path)| {
        let messages = contents
            .iter()
            .find(|(name, _)| name == path)
            .map(|(_, m)| m.clone())
            .unwrap_or_default();
        ((*path).to_owned(), FakeFolder::new(10 + i as u32, messages))
    })
    .collect()
}

fn by_label(label: &str) -> SearchEmailsInput {
    SearchEmailsInput {
        label: Some(label.into()),
        limit: Some(5),
        ..SearchEmailsInput::default()
    }
}

#[tokio::test]
async fn a_label_that_names_a_folder_searches_only_that_folder_and_matches_by_the_bare_name() {
    let bridge = bridge_with(label_folders(&[
        (
            "Labels/Newsletters",
            vec![
                dated(1, utc(2026, 1, 1, 0, 0)),
                dated(2, utc(2026, 2, 1, 0, 0)),
            ],
        ),
        ("INBOX", vec![dated(9, utc(2026, 3, 1, 0, 0))]),
    ]))
    .await;
    let found = service(&bridge)
        .search_emails(&by_label("newsletters"))
        .await
        .unwrap();
    assert_eq!(found.folders, ["Labels/Newsletters"]);
    assert_eq!(
        opened(&bridge),
        ["Labels/Newsletters"],
        "no other folder is opened"
    );
    assert_eq!(found.emails.len(), 2);
    assert_eq!(
        found.total_matched, 2,
        "exact count, as for an explicit folder"
    );
    assert!(!found.has_more);
}

#[tokio::test]
async fn a_label_matching_both_labels_x_and_folders_x_searches_both() {
    let bridge = bridge_with(label_folders(&[])).await;
    let found = service(&bridge)
        .search_emails(&by_label("Work"))
        .await
        .unwrap();
    assert_eq!(found.folders, ["Labels/Work", "Folders/Work"]);
}

#[tokio::test]
async fn on_bridge_an_unknown_label_matches_nothing_without_opening_any_folder() {
    let bridge = bridge_with(label_folders(&[(
        "INBOX",
        vec![dated(1, utc(2026, 1, 1, 0, 0))],
    )]))
    .await;
    let found = service(&bridge)
        .search_emails(&by_label("Newsltters"))
        .await
        .unwrap();
    assert!(found.folders.is_empty());
    assert!(
        opened(&bridge).is_empty(),
        "no 25 s scan to arrive at an empty result"
    );
    assert!(found.emails.is_empty());
    assert_eq!(found.total_matched, 0);
    assert!(!found.has_more);
}

#[tokio::test]
async fn on_a_server_without_labels_folders_an_unknown_label_still_scans_labels_may_come_from_x_gm_labels()
 {
    let bridge = bridge_with(
        ["INBOX", "Sent", "Archive"]
            .iter()
            .map(|p| ((*p).to_owned(), FakeFolder::new(7, Vec::new())))
            .collect(),
    )
    .await;
    let found = service(&bridge)
        .search_emails(&by_label("DoesNotExist"))
        .await
        .unwrap();
    assert_eq!(found.folders, ["INBOX", "Sent", "Archive"]);
}

#[tokio::test]
async fn an_explicit_folder_or_no_label_leaves_the_scope_to_the_old_logic() {
    let bridge = bridge_with(label_folders(&[])).await;
    let service = service(&bridge);
    let explicit = service
        .search_emails(&SearchEmailsInput {
            folder: Some("INBOX".into()),
            ..by_label("Newsletters")
        })
        .await
        .unwrap();
    assert_eq!(explicit.folders, ["INBOX"]);
    let no_label = service
        .search_emails(&SearchEmailsInput {
            query: Some("x".into()),
            ..SearchEmailsInput::default()
        })
        .await
        .unwrap();
    assert_eq!(
        no_label.folders,
        ["INBOX", "Sent", "Archive", "Folders/Work"]
    );
}

#[tokio::test]
async fn label_combined_with_another_local_only_filter_still_applies_both() {
    let bridge = bridge_with(label_folders(&[(
        "Labels/Newsletters",
        vec![
            dated(1, utc(2026, 1, 1, 0, 0)),
            dated(2, utc(2026, 2, 1, 0, 0)),
        ],
    )]))
    .await;
    let found = service(&bridge)
        .search_emails(&SearchEmailsInput {
            has_attachment: Some(true),
            ..by_label("Newsletters")
        })
        .await
        .unwrap();
    assert_eq!(opened(&bridge), ["Labels/Newsletters"]);
    assert!(
        found.emails.is_empty(),
        "the attachment filter still runs (fake messages have none)"
    );
}

// ---- dedupe-same-message-id.test.mjs ------------------------------------------------------------------------------

fn copy(uid: u32, date: chrono::DateTime<chrono::Utc>, message_id: &str) -> FakeMessage {
    mail_with_id(uid, "a@b.c", "s", "body", date, message_id)
}

#[tokio::test]
async fn search_emails_returns_both_same_folder_messages_sharing_a_message_id_and_total_matched_matches()
 {
    let bridge = bridge_with(vec![(
        "INBOX".into(),
        FakeFolder::new(
            1,
            vec![
                copy(1, utc(2026, 9, 30, 10, 0), "<dup@x>"),
                copy(2, utc(2026, 9, 29, 10, 0), "<dup@x>"),
            ],
        ),
    )])
    .await;
    let result = service(&bridge)
        .search_emails(&search("INBOX", 50))
        .await
        .unwrap();
    assert_eq!(uids(&result), [1, 2]);
    assert_eq!(result.total_matched, 2);
    assert!(!result.has_more);
}

#[tokio::test]
async fn search_emails_does_not_count_a_cross_folder_copy_it_collapsed_so_has_more_is_false() {
    let bridge = bridge_with(vec![
        (
            "INBOX".into(),
            FakeFolder::new(1, vec![copy(1, utc(2026, 9, 30, 10, 0), "<a@x>")]),
        ),
        (
            "Labels/news".into(),
            FakeFolder::new(2, vec![copy(9, utc(2026, 9, 30, 10, 0), "<a@x>")]),
        ),
    ])
    .await;
    // The reference stubbed the scope to both folders; a search without folder leaves label views out, so both are
    // named.
    let result = service(&bridge)
        .search_emails(&search("INBOX,Labels/news", 50))
        .await
        .unwrap();
    assert_eq!(result.emails.len(), 1);
    assert_eq!(result.total_matched, 1);
    assert!(!result.has_more);
}

// ---- all-folders search: parallel lanes and a time budget (ADR-026) -----------------------------------------------

fn subject_search(subject: &str) -> SearchEmailsInput {
    SearchEmailsInput {
        subject: Some(subject.into()),
        ..SearchEmailsInput::default()
    }
}

fn titled(uid: u32, subject: &str) -> FakeMessage {
    with(
        uid,
        MessageOptions {
            subject: Some(subject.into()),
            ..MessageOptions::default()
        },
    )
}

#[tokio::test]
async fn an_all_folders_search_that_outlasts_its_budget_answers_with_what_it_found_marked_incomplete()
 {
    let bridge = bridge_with(vec![
        (
            "INBOX".into(),
            FakeFolder::new(1, vec![titled(1, "hit inbox")]).special("\\Inbox"),
        ),
        (
            "Archive".into(),
            FakeFolder::new(2, vec![titled(2, "hit archive")]).special("\\Archive"),
        ),
        (
            "Slow".into(),
            FakeFolder::new(3, vec![titled(3, "hit slow")]),
        ),
    ])
    .await;
    bridge.delay_next("EXAMINE \"Slow\"", 8_000);
    let mut service = service(&bridge);
    service.set_search_budget(std::time::Duration::from_millis(2_500));
    let started = std::time::Instant::now();
    let result = service.search_emails(&subject_search("hit")).await.unwrap();
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    let mut subjects: Vec<&str> = result.emails.iter().map(|e| e.subject.as_str()).collect();
    subjects.sort_unstable();
    assert_eq!(subjects, ["hit archive", "hit inbox"]);
    assert!(result.incomplete);
    assert_eq!(result.folders_not_searched, Some(1));
    assert!(result.has_more);
    assert!(result.all_folders);
    assert_eq!(result.folders, ["INBOX", "Archive", "Slow"]);
    let json = serde_json::to_value(&result).unwrap();
    assert_eq!(json["foldersNotSearched"], 1);
}

#[tokio::test]
async fn an_explicit_folder_search_is_not_cut_by_the_all_folders_budget() {
    let bridge = bridge_with(vec![
        (
            "INBOX".into(),
            FakeFolder::new(1, Vec::new()).special("\\Inbox"),
        ),
        (
            "Slow".into(),
            FakeFolder::new(3, vec![titled(3, "hit slow")]),
        ),
    ])
    .await;
    bridge.delay_next("EXAMINE \"Slow\"", 1_500);
    let mut service = service(&bridge);
    service.set_search_budget(std::time::Duration::from_millis(500));
    let result = service
        .search_emails(&SearchEmailsInput {
            folder: Some("Slow".into()),
            ..subject_search("hit")
        })
        .await
        .unwrap();
    assert_eq!(result.emails.len(), 1);
    assert!(!result.incomplete && !result.all_folders);
    let json = serde_json::to_value(&result).unwrap();
    assert!(json.get("incomplete").is_none() && json.get("foldersNotSearched").is_none());
}

#[tokio::test]
async fn concurrent_all_folders_searches_share_the_read_connections_instead_of_queueing_whole() {
    let folders: Vec<(String, FakeFolder)> = (0..4u32)
        .map(|i| {
            let name = if i == 0 {
                "INBOX".to_owned()
            } else {
                format!("F{i}")
            };
            (
                name,
                FakeFolder::new(i + 1, vec![titled(i + 1, &format!("hit {i}"))]),
            )
        })
        .collect();
    let bridge = bridge_with(folders).await;
    // Every folder's SEARCH of both calls is slow: one after another they would take 8 x 800 ms.
    for _ in 0..8 {
        bridge.delay_next("UID SEARCH", 800);
    }
    let service = service(&bridge);
    let input = subject_search("hit");
    let started = std::time::Instant::now();
    let (first, second) =
        tokio::join!(service.search_emails(&input), service.search_emails(&input));
    let took = started.elapsed();
    for result in [first.unwrap(), second.unwrap()] {
        assert_eq!(result.emails.len(), 4);
        assert!(!result.incomplete);
    }
    assert!(took < std::time::Duration::from_millis(5_000), "{took:?}");
    // The main connection and the label pool: no more.
    assert!(bridge.logins() <= 4, "{}", bridge.logins());
}

/// A search the budget cut leaves its SEARCH unanswered on the connection. Whatever takes that connection next (a
/// LIST, another search, a write) waits READ_SETTLE_MS for it at most, then works on a fresh connection, instead of
/// waiting for Bridge to finish the abandoned search (up to the 300 s socket timeout).
#[tokio::test]
async fn a_search_cut_by_the_budget_does_not_hold_up_the_calls_after_it() {
    let bridge = bridge_with(vec![(
        "INBOX".into(),
        FakeFolder::new(1, vec![titled(1, "hit inbox")]).special("\\Inbox"),
    )])
    .await;
    bridge.delay_next("UID SEARCH", 600_000);
    let mut service = service(&bridge);
    service.set_search_budget(std::time::Duration::from_millis(500));
    let cut = service.search_emails(&subject_search("hit")).await.unwrap();
    assert!(cut.incomplete);

    let within = std::time::Duration::from_secs(5);
    let started = std::time::Instant::now();
    let folders = tokio::time::timeout(within, service.get_folders(true))
        .await
        .expect("get_folders waited for the abandoned SEARCH")
        .unwrap();
    assert!(folders.iter().any(|f| f.path == "INBOX"));
    let again = tokio::time::timeout(within, service.search_emails(&subject_search("hit")))
        .await
        .expect("the next search waited for the abandoned SEARCH")
        .unwrap();
    assert_eq!(again.emails.len(), 1);
    let id = again.emails[0].id.clone();
    tokio::time::timeout(within, service.mark_email_read(&id, true, None))
        .await
        .expect("a write waited for the abandoned SEARCH")
        .unwrap();
    assert!(bridge.folder("INBOX").unwrap().messages[0].has_flag("\\Seen"));
    assert!(started.elapsed() < within, "{:?}", started.elapsed());
}
