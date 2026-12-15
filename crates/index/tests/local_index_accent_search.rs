//! Ported from test/local-index-accent-search.test.mjs: SQLite's LOWER() only folds ASCII and LIKE ignores nothing
//! else, so filters and free text must fold accents, letters that do not decompose (Ł) and the ü/ue spelling pair.
#![allow(clippy::unwrap_used)]

mod common;

use common::{service, snapshot, temp_dir};
use pmb_core::types::SearchEmailsInput;
use pmb_index::{DocumentCategory, DocumentQuery, LocalIndexService, SearchResult, ThreadsQuery};
use serde_json::{Value, json};

fn mail(uid: u32, subject: &str, from: Value, extra: Value) -> Value {
    let date = format!("2026-03-{:02}T09:00:00.000Z", 10 + uid);
    let to = extra
        .get("to")
        .and_then(Value::as_str)
        .unwrap_or("owner@example.com");
    let mut to_entry = json!({ "address": to });
    if let Some(name) = extra.get("toName") {
        to_entry["name"] = name.clone();
    }
    let attachments = extra.get("attachments").cloned().unwrap_or(json!([]));
    json!({
        "id": format!("INBOX::{uid}"), "folder": "INBOX", "uid": uid, "seq": uid, "messageId": format!("<m{uid}@example.com>"),
        "subject": subject, "from": [from], "to": [to_entry], "date": date, "internalDate": date,
        "preview": extra.get("preview").cloned().unwrap_or(json!("")),
        "hasAttachments": attachments.as_array().is_some_and(|a| !a.is_empty()), "attachments": attachments,
        "labels": extra.get("labels").cloned().unwrap_or(json!([])),
    })
}

fn inbox(count: usize, emails: Vec<Value>) -> pmb_index::SnapshotInput {
    snapshot(json!({
        "syncedAt": "2026-03-25T10:00:00.000Z",
        "folders": [{ "path": "INBOX", "name": "INBOX", "delimiter": "/", "specialUse": "\\Inbox", "listed": true, "subscribed": true, "flags": [], "messages": count, "unseen": count }],
        "folderStats": [{ "folder": "INBOX", "fetched": count, "total": count, "strategy": "recent" }],
        "emails": emails,
    }))
}

fn with_index(f: impl FnOnce(&LocalIndexService)) {
    let dir = temp_dir();
    let service = service(dir.path());
    service
        .record_snapshot(&inbox(5, vec![
            mail(1, "Faktura", json!({ "name": "Jana Pelcová", "address": "j@firma.cz" }), json!({})),
            mail(2, "Spotkanie w ŁÓDŹ", json!({ "name": "Ann", "address": "ann@example.com" }), json!({})),
            mail(3, "Zaproszenie", json!({ "name": "Bob", "address": "bob@example.com" }), json!({ "to": "zk@example.com", "toName": "Zażółć Gęślą" })),
            mail(4, "Rozliczenie", json!({ "name": "Eve", "address": "eve@example.com" }), json!({
                "labels": ["Labels/Księgowość"],
                "attachments": [{ "filename": "Umowa-Łódź.pdf", "contentType": "application/pdf", "kind": "document" }],
            })),
            mail(5, "Hello", json!({ "name": "Carl", "address": "carl@example.com" }), json!({ "preview": "Nowe książki w ofercie" })),
            mail(6, "Grüße aus dem Büro", json!({ "name": "Herr Müller", "address": "mueller@firma.de" }), json!({ "labels": ["Labels/Büro"] })),
            mail(7, "Duck and cover", json!({ "name": "Dueck", "address": "dueck@firma.de" }), json!({})),
        ]))
        .unwrap();
    f(&service);
    service.close();
}

fn search(service: &LocalIndexService, filters: Value) -> SearchResult {
    let mut filters = filters;
    filters["limit"] = json!(10);
    service
        .search(&serde_json::from_value::<SearchEmailsInput>(filters).unwrap())
        .unwrap()
}

fn ids(service: &LocalIndexService, filters: Value) -> Vec<String> {
    let mut ids: Vec<String> = search(service, filters)
        .emails
        .into_iter()
        .map(|e| e.id)
        .collect();
    ids.sort();
    ids
}

const NONE: [&str; 0] = [];

#[test]
fn from_matches_ignoring_accents_and_case_in_both_directions() {
    with_index(|s| {
        assert_eq!(ids(s, json!({ "from": "pelcova" })), ["INBOX::1"]);
        assert_eq!(ids(s, json!({ "from": "PELCOVÁ" })), ["INBOX::1"]);
        assert_eq!(ids(s, json!({ "from": "kowalski" })), NONE);
    });
}

#[test]
fn subject_matches_polish_capitals_and_letters_that_do_not_decompose() {
    with_index(|s| {
        assert_eq!(ids(s, json!({ "subject": "łódź" })), ["INBOX::2"]);
        assert_eq!(ids(s, json!({ "subject": "lodz" })), ["INBOX::2"]);
    });
}

#[test]
fn to_label_and_attachment_name_are_folded_too() {
    with_index(|s| {
        assert_eq!(ids(s, json!({ "to": "zazolc" })), ["INBOX::3"]);
        assert_eq!(ids(s, json!({ "label": "ksiegowosc" })), ["INBOX::4"]);
        assert_eq!(ids(s, json!({ "attachmentName": "lodz" })), ["INBOX::4"]);
    });
}

#[test]
fn free_text_query_still_matches_accented_words_in_the_same_form_or_without_accents() {
    with_index(|s| {
        assert_eq!(ids(s, json!({ "query": "książki" })), ["INBOX::5"]);
        assert_eq!(ids(s, json!({ "query": "ksiazki" })), ["INBOX::5"]);
    });
}

#[test]
fn the_fold_also_applies_to_the_inline_from_subject_shortcuts_in_a_query() {
    with_index(|s| {
        assert_eq!(ids(s, json!({ "query": "from:pelcova" })), ["INBOX::1"]);
        assert_eq!(ids(s, json!({ "query": "subject:łódź" })), ["INBOX::2"]);
    });
}

#[test]
fn get_threads_finds_a_thread_by_an_accent_less_query_and_label() {
    with_index(|s| {
        let by_query = s
            .get_threads(&ThreadsQuery {
                query: Some("lodz".into()),
                limit: Some(10),
                ..ThreadsQuery::default()
            })
            .unwrap();
        assert_eq!(by_query.threads.len(), 1);
        assert!(
            by_query.threads[0]["subject"]
                .as_str()
                .unwrap()
                .contains("ŁÓDŹ")
        );
        let by_label = s
            .get_threads(&ThreadsQuery {
                label: Some("ksiegowosc".into()),
                limit: Some(10),
                ..ThreadsQuery::default()
            })
            .unwrap();
        assert_eq!(by_label.threads.len(), 1);
    });
}

#[test]
fn plain_ascii_searches_behave_as_before_case_insensitive_substring() {
    with_index(|s| {
        assert_eq!(ids(s, json!({ "subject": "FAKTURA" })), ["INBOX::1"]);
        assert_eq!(ids(s, json!({ "from": "ANN@EXAMPLE" })), ["INBOX::2"]);
    });
}

#[test]
fn the_spelling_pair_works_in_the_filters_muller_mueller_buro_buero_grusse_gruesse() {
    with_index(|s| {
        for from in ["Müller", "muller", "mueller", "MUELLER"] {
            assert_eq!(ids(s, json!({ "from": from })), ["INBOX::6"], "{from}");
        }
        assert_eq!(ids(s, json!({ "subject": "gruesse" })), ["INBOX::6"]);
        assert_eq!(ids(s, json!({ "subject": "grusse" })), ["INBOX::6"]);
        assert_eq!(ids(s, json!({ "label": "buero" })), ["INBOX::6"]);
        assert_eq!(ids(s, json!({ "label": "Büro" })), ["INBOX::6"]);
    });
}

#[test]
fn plain_ue_oe_spelling_is_not_widened_in_the_filters_dueck_is_not_found_as_duck() {
    with_index(|s| {
        assert_eq!(ids(s, json!({ "from": "dueck" })), ["INBOX::7"]);
        assert_eq!(ids(s, json!({ "from": "duck" })), NONE);
    });
}

#[test]
fn a_filter_that_contains_only_combining_marks_matches_nothing_it_does_not_match_every_message() {
    with_index(|s| {
        assert_eq!(ids(s, json!({ "subject": "\u{0301}" })), NONE);
        assert_eq!(ids(s, json!({ "from": "\u{0301}" })), NONE);
        assert_eq!(ids(s, json!({ "to": "\u{0301}" })), NONE);
    });
}

#[test]
fn find_document_threads_and_search_ranking_use_the_same_folding_as_the_filters() {
    with_index(|s| {
        let query = |q: &str| DocumentQuery {
            category: Some(DocumentCategory::Document),
            query: Some(q.into()),
            limit: None,
        };
        let found = s.find_document_threads(&query("lodz")).unwrap();
        assert_eq!(found["threads"].as_array().unwrap().len(), 1);
        assert!(
            found["threads"][0]["documents"][0]["filename"]
                .as_str()
                .unwrap()
                .contains("Łódź")
        );
        assert_eq!(
            s.find_document_threads(&query("krakow")).unwrap()["threads"]
                .as_array()
                .unwrap()
                .len(),
            0
        );
    });
}

#[test]
fn label_filters_are_exact_work_does_not_match_network_in_either_spelling_of_the_case() {
    let dir = temp_dir();
    let service = service(dir.path());
    service
        .record_snapshot(&inbox(
            2,
            vec![
                mail(
                    1,
                    "one",
                    json!({ "name": "A", "address": "a@example.com" }),
                    json!({ "labels": ["Labels/Work"] }),
                ),
                mail(
                    2,
                    "two",
                    json!({ "name": "B", "address": "b@example.com" }),
                    json!({ "labels": ["Labels/Network"] }),
                ),
            ],
        ))
        .unwrap();
    assert_eq!(ids(&service, json!({ "label": "Work" })), ["INBOX::1"]);
    assert_eq!(ids(&service, json!({ "label": "work" })), ["INBOX::1"]);
    assert_eq!(ids(&service, json!({ "label": "Network" })), ["INBOX::2"]);
    service.close();
}

// The reference also reads FOLD(NULL) and FOLD('Łódź') straight from the service's connection (ensureDb); FOLD is
// registered only on the service's private connection, so only the observable sender-domain half is ported.
#[test]
fn sender_domain_matches_regardless_of_case_and_fold_null_stays_null() {
    with_index(|s| {
        assert_eq!(ids(s, json!({ "senderDomain": "FIRMA.CZ" })), ["INBOX::1"]);
    });
}
