//! Reference non-ascii-search, count-messages-local-filters and count-messages-non-ascii tests (their
//! SimpleIMAPService parts) against the fake Bridge. The fake Bridge's envelope carries no display name, so a sender's
//! name in those tests lives in its address here; attachments come from the rewriting front in `imap_rig`.
#![allow(clippy::unwrap_used)]

mod imap_common;
mod imap_rig;

use std::collections::HashMap;

use imap_rig::*;
use pmb_core::types::SearchEmailsInput;
use pmb_mail::testing::fake_bridge::{FakeFolder, FakeMessage};

fn in_inbox() -> SearchEmailsInput {
    SearchEmailsInput {
        folder: Some("INBOX".into()),
        ..SearchEmailsInput::default()
    }
}

fn from(value: &str) -> SearchEmailsInput {
    SearchEmailsInput {
        from: Some(value.into()),
        ..in_inbox()
    }
}

fn subject(value: &str) -> SearchEmailsInput {
    SearchEmailsInput {
        subject: Some(value.into()),
        ..in_inbox()
    }
}

fn query(value: &str) -> SearchEmailsInput {
    SearchEmailsInput {
        query: Some(value.into()),
        ..in_inbox()
    }
}

fn limit(input: SearchEmailsInput, limit: u32) -> SearchEmailsInput {
    SearchEmailsInput {
        limit: Some(limit),
        ..input
    }
}

fn all_ascii(rig: &Rig) -> bool {
    rig.bridge.commands().iter().all(|c| c.is_ascii())
}

fn searches(rig: &Rig) -> Vec<String> {
    commands_starting(&rig.bridge, "UID SEARCH")
}

// ---- non-ascii-search.test.mjs ------------------------------------------------------------------------------------

async fn non_ascii_rig(bodies: Option<[&str; 3]>) -> Rig {
    let body = |i: usize| bodies.map_or("x", |b| b[i]);
    rig(
        inbox(vec![
            mail(
                1,
                "Pelcová Dita <pelcova.dita@pbtisk.cz>",
                "Quote request",
                body(0),
                utc(2026, 9, 30, 10, 0),
            ),
            mail(
                2,
                "Anna <anna@opolgraf.com.pl>",
                "Re: Wycena książki dla dzieci",
                body(1),
                utc(2026, 9, 29, 10, 0),
            ),
            // In the ASCII narrowing ("Pelcov") but not a match for "Pelcová".
            mail(
                3,
                "Pelcov Someone <pelcov.someone@other.test>",
                "Unrelated",
                body(2),
                utc(2026, 9, 28, 10, 0),
            ),
        ]),
        no_rewrite(),
    )
    .await
}

fn uids(result: &pmb_mail::simple_imap::SearchResult) -> Vec<u32> {
    result.emails.iter().map(|e| e.uid).collect()
}

#[tokio::test]
async fn search_emails_finds_a_sender_by_a_name_with_an_accent_which_bridge_alone_cannot() {
    let rig = non_ascii_rig(None).await;
    let result = rig.service.search_emails(&from("Pelcová")).await.unwrap();
    assert_eq!(
        uids(&result),
        [1],
        "uid 3 is in the narrowed superset but fails the local check"
    );
    assert!(
        searches(&rig)[0].contains("FROM Pelcov"),
        "{:?}",
        searches(&rig)
    );
    assert!(
        all_ascii(&rig),
        "Bridge is only ever sent the ASCII narrowing"
    );
}

#[tokio::test]
async fn search_emails_finds_a_subject_with_non_ascii_letters_and_still_works_when_the_narrowing_is_empty()
 {
    let rig = non_ascii_rig(None).await;
    assert_eq!(
        uids(
            &rig.service
                .search_emails(&subject("książki"))
                .await
                .unwrap()
        ),
        [2]
    );
    assert!(
        rig.service
            .search_emails(&subject("żż"))
            .await
            .unwrap()
            .emails
            .is_empty(),
        "dropped criterion: scans candidates, verifies, finds none"
    );
    assert!(all_ascii(&rig));
}

#[tokio::test]
async fn search_emails_with_an_ascii_only_criterion_does_not_take_the_local_path() {
    let rig = non_ascii_rig(None).await;
    let result = rig.service.search_emails(&from("anna")).await.unwrap();
    assert_eq!(uids(&result), [2]);
    assert!(
        searches(&rig)[0].contains("FROM anna"),
        "{:?}",
        searches(&rig)
    );
}

#[tokio::test]
async fn a_non_ascii_free_text_query_is_verified_against_the_message_body() {
    let rig = non_ascii_rig(Some(["nothing", "Die Prägung ist teuer.", "nothing"])).await;
    let result = rig.service.search_emails(&query("Prägung")).await.unwrap();
    assert_eq!(uids(&result), [2]);
    assert!(all_ascii(&rig));
}

// ---- count-messages-local-filters.test.mjs ------------------------------------------------------------------------

/// uids 1 and 3 carry f.pdf.
async fn local_rig() -> Rig {
    let senders = [
        "a@cognition.ai",
        "b@cognition.ai",
        "c@not-cognition.com",
        "d@example.org",
        "e@example.org",
    ];
    let messages = senders
        .iter()
        .zip(1u32..)
        .map(|(sender, uid)| mail(uid, sender, &format!("M{uid}"), "x", jan(uid)))
        .collect();
    let files: HashMap<u32, String> = [(1, "f.pdf".into()), (3, "f.pdf".into())].into();
    rig(inbox(messages), attachments(files)).await
}

async fn count(rig: &Rig, input: SearchEmailsInput) -> u64 {
    rig.service.count_messages(&input).await.unwrap().count
}

fn attachment(value: bool) -> SearchEmailsInput {
    SearchEmailsInput {
        has_attachment: Some(value),
        ..in_inbox()
    }
}

fn domain(value: &str) -> SearchEmailsInput {
    SearchEmailsInput {
        sender_domain: Some(value.into()),
        ..in_inbox()
    }
}

#[tokio::test]
async fn count_messages_without_local_only_filters_still_returns_the_imap_search_count() {
    assert_eq!(count(&local_rig().await, in_inbox()).await, 5);
}

#[tokio::test]
async fn count_messages_applies_has_attachment() {
    let rig = local_rig().await;
    assert_eq!(count(&rig, attachment(true)).await, 2);
    assert_eq!(count(&rig, attachment(false)).await, 3);
}

#[tokio::test]
async fn count_messages_applies_sender_domain() {
    let rig = local_rig().await;
    assert_eq!(count(&rig, domain("not-cognition.com")).await, 1);
    assert_eq!(count(&rig, domain("cognition.ai")).await, 2);
}

#[tokio::test]
async fn count_messages_combines_local_only_filters() {
    let rig = local_rig().await;
    let both = SearchEmailsInput {
        has_attachment: Some(true),
        ..domain("cognition.ai")
    };
    assert_eq!(count(&rig, both).await, 1);
}

#[tokio::test]
async fn count_messages_agrees_with_search_emails_for_the_same_local_only_filters() {
    let rig = local_rig().await;
    for filters in [attachment(true), domain("not-cognition.com")] {
        let searched = rig
            .service
            .search_emails(&limit(filters.clone(), 50))
            .await
            .unwrap();
        assert_eq!(
            count(&rig, filters.clone()).await,
            searched.emails.len() as u64,
            "{filters:?}"
        );
    }
}

#[tokio::test]
async fn count_messages_applies_attachment_name_and_mailbox_role_too() {
    let rig = local_rig().await;
    let name = |n: &str| SearchEmailsInput {
        attachment_name: Some(n.into()),
        ..in_inbox()
    };
    let role = |r: &str| SearchEmailsInput {
        mailbox_role: Some(r.into()),
        ..in_inbox()
    };
    assert_eq!(count(&rig, name("f.pdf")).await, 2);
    assert_eq!(count(&rig, name("nothing-like-this")).await, 0);
    assert_eq!(count(&rig, role("inbox")).await, 5);
    assert_eq!(count(&rig, role("trash")).await, 0);
}

// ---- count-messages-non-ascii.test.mjs ----------------------------------------------------------------------------

fn czech_mail() -> Vec<FakeMessage> {
    [
        ("Jana Pelcová <pelcova@firma.cz>", "Faktura", "Dobrý den"),
        // "JAN PELCOVA": upper case, no accent.
        ("JAN PELCOVA <jan.pelcova@other.cz>", "Faktura", "ahoj"),
        ("Ann <ann@example.com>", "Nowe książki w ofercie", "lista"),
        (
            "Bob <bob@example.com>",
            "Ksiazki stare",
            "Rücksendung bestätigt",
        ),
        ("Eve <eve@example.com>", "Hello", "nothing"),
        ("Herr Mueller <mueller@firma.de>", "Angebot", "Guten Tag"),
    ]
    .iter()
    .zip(1u32..)
    .map(|((sender, subject, body), uid)| mail(uid, sender, subject, body, jan(uid)))
    .collect()
}

async fn czech_rig() -> Rig {
    rig(inbox(czech_mail()), no_rewrite()).await
}

#[tokio::test]
async fn count_messages_finds_a_non_ascii_sender_ignoring_accents_and_case() {
    let rig = czech_rig().await;
    let result = rig.service.count_messages(&from("Pelcová")).await.unwrap();
    assert_eq!(result.count, 2);
    assert_eq!(result.approximate, None);
    assert!(all_ascii(&rig), "no non-ASCII value may be sent to Bridge");
}

#[tokio::test]
async fn count_messages_folds_letters_unicode_does_not_decompose() {
    assert_eq!(count(&czech_rig().await, subject("książki")).await, 2);
}

#[tokio::test]
async fn count_messages_matches_a_non_ascii_free_text_query_against_the_body() {
    assert_eq!(count(&czech_rig().await, query("Rücksendung")).await, 1);
}

#[tokio::test]
async fn count_messages_combines_a_non_ascii_value_with_a_local_only_filter() {
    let input = SearchEmailsInput {
        sender_domain: Some("firma.cz".into()),
        ..from("Pelcová")
    };
    assert_eq!(count(&czech_rig().await, input).await, 1);
}

#[tokio::test]
async fn count_messages_agrees_with_search_emails_for_non_ascii_values() {
    let rig = czech_rig().await;
    for filters in [from("Pelcová"), subject("książki"), query("Rücksendung")] {
        let searched = rig
            .service
            .search_emails(&limit(filters.clone(), 50))
            .await
            .unwrap();
        assert_eq!(
            count(&rig, filters.clone()).await,
            searched.emails.len() as u64,
            "{filters:?}"
        );
    }
}

#[tokio::test]
async fn count_messages_says_so_when_only_the_newest_candidates_were_checked() {
    let many = (1..=600)
        .map(|uid| {
            mail(
                uid,
                &format!("Jana Pelcová <pelcova{uid}@firma.cz>"),
                "x",
                "y",
                jan(uid),
            )
        })
        .collect();
    let rig = rig(inbox(many), no_rewrite()).await;
    let result = rig.service.count_messages(&from("Pelcová")).await.unwrap();
    assert_eq!(result.approximate, Some(true));
    assert_eq!(result.count, 500);
}

#[tokio::test]
async fn an_ascii_only_count_still_comes_straight_from_search_with_no_fetch() {
    let rig = czech_rig().await;
    let result = rig.service.count_messages(&from("ann")).await.unwrap();
    assert_eq!(result.count, 1);
    assert_eq!(rig.proxy.fetched(), 0);
    assert_eq!(result.approximate, None);
}

#[tokio::test]
async fn a_query_with_an_umlaut_also_matches_the_spelled_out_form_in_both_count_messages_and_search_emails()
 {
    let rig = czech_rig().await;
    assert_eq!(count(&rig, from("Müller")).await, 1);
    let searched = rig
        .service
        .search_emails(&limit(from("Müller"), 50))
        .await
        .unwrap();
    assert_eq!(uids(&searched), [6]);
}

#[tokio::test]
async fn a_plain_ascii_query_is_sent_to_bridge_exactly_as_typed_no_widening_to_umlaut_spellings() {
    let rig = czech_rig().await;
    rig.service.count_messages(&from("Mueller")).await.unwrap();
    assert!(
        searches(&rig).iter().any(|q| q.contains("FROM Mueller")),
        "{:?}",
        searches(&rig)
    );
    assert_eq!(
        rig.proxy.fetched(),
        0,
        "an ASCII query still needs no local verification"
    );
}

#[tokio::test]
async fn when_more_than_500_candidates_match_count_checks_the_newest_by_date_like_search_emails_not_the_highest_uids()
 {
    // uids 1-100 are the newest mail and the only real matches; uids 101-600 are older and only share the narrowing.
    let matching = (1..=100).map(|uid| {
        let date = utc(2026, 6, 1, 0, 0) + chrono::Duration::minutes(i64::from(uid));
        mail(
            uid,
            &format!("Jana Pelcová <pelcova{uid}@firma.cz>"),
            "x",
            "y",
            date,
        )
    });
    let others = (101..=600).map(|uid| {
        let date = utc(2025, 1, 1, 0, 0) + chrono::Duration::minutes(i64::from(uid));
        mail(
            uid,
            &format!("Pelcovx Other <pelcovx{uid}@firma.cz>"),
            "x",
            "y",
            date,
        )
    });
    let rig = rig(inbox(matching.chain(others).collect()), no_rewrite()).await;
    let counted = rig.service.count_messages(&from("Pelcová")).await.unwrap();
    let searched = rig
        .service
        .search_emails(&limit(from("Pelcová"), 500))
        .await
        .unwrap();
    assert_eq!(searched.emails.len(), 100);
    assert_eq!(
        counted.count, 100,
        "the same 100 messages search_emails finds"
    );
    assert_eq!(counted.approximate, Some(true));
}

#[tokio::test]
async fn count_messages_with_a_label_that_is_a_folder_counts_that_folder_as_search_emails_does() {
    let folders = vec![
        (
            "INBOX".to_owned(),
            FakeFolder::new(1, vec![mail(1, "a@x.com", "inbox mail", "", jan(1))]),
        ),
        (
            "Labels/Newsletters".to_owned(),
            FakeFolder::new(
                2,
                vec![
                    mail(1, "n@x.com", "news one", "", jan(1)),
                    mail(2, "n@x.com", "news two", "", jan(2)),
                ],
            ),
        ),
    ];
    let rig = rig(folders, no_rewrite()).await;
    let label = |l: &str| SearchEmailsInput {
        label: Some(l.into()),
        ..SearchEmailsInput::default()
    };
    assert_eq!(count(&rig, label("Newsletters")).await, 2);
    let searched = rig
        .service
        .search_emails(&limit(label("Newsletters"), 50))
        .await
        .unwrap();
    assert_eq!(searched.emails.len(), 2);
    assert_eq!(count(&rig, label("NoSuchLabel")).await, 0);
}

#[tokio::test]
async fn a_broad_ascii_count_with_a_local_only_filter_is_capped_too_and_says_so() {
    let many: Vec<FakeMessage> = (1..=5200)
        .map(|uid| {
            mail(
                uid,
                &format!("s{uid}@example.com"),
                "x",
                "y",
                jan(uid % 300),
            )
        })
        .collect();
    let files: HashMap<u32, String> = (1..=5200).map(|uid| (uid, "f.pdf".to_owned())).collect();
    let rig = rig(inbox(many), attachments(files)).await;
    let result = rig.service.count_messages(&attachment(true)).await.unwrap();
    assert_eq!(result.count, 5000);
    assert_eq!(result.approximate, Some(true));
    assert!(
        rig.proxy.fetched() < 5200 * 2,
        "fetched {} messages",
        rig.proxy.fetched()
    );
}

#[tokio::test]
async fn a_local_only_count_under_the_cap_stays_exact() {
    let some: Vec<FakeMessage> = (1..=300)
        .map(|uid| mail(uid, &format!("s{uid}@example.com"), "x", "y", jan(uid)))
        .collect();
    // The reference's i % 2 over 0-based i: every even uid has the attachment.
    let files: HashMap<u32, String> = (1..=300)
        .filter(|uid| uid % 2 == 0)
        .map(|uid| (uid, "f.pdf".to_owned()))
        .collect();
    let rig = rig(inbox(some), attachments(files)).await;
    let result = rig.service.count_messages(&attachment(true)).await.unwrap();
    assert_eq!(result.count, 150);
    assert_eq!(result.approximate, None);
}
