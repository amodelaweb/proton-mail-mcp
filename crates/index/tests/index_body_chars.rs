//! Ported from test/index-body-chars.test.mjs (the LocalIndexService parts): index_body_chars sets how much of a
//! message's text the full-text index keeps; changing it rebuilds the index instead of mixing rows.
//! The reference syncs from a fake IMAP bridge; here `sync` hands the index what that sync collects: the 220-character
//! preview, plus `indexText` cut at the limit when the limit is above the default (as SimpleIMAPService.indexBodyText).
#![allow(clippy::unwrap_used)]

mod common;

use std::path::Path;

use common::{config, raw, snapshot, temp_dir};
use pmb_core::helpers::{DEFAULT_INDEX_BODY_CHARS, preview_text};
use pmb_core::types::SearchEmailsInput;
use pmb_index::LocalIndexService;
use serde_json::{Value, json};

const NEEDLE: &str = "zephyrquokka";

// The needle sits well beyond the first 220 characters (and beyond 1000).
fn long_body() -> String {
    format!(
        "{}{NEEDLE} is only mentioned here.\r\n",
        "Quarterly planning notes and other filler words. ".repeat(30)
    )
}

fn open(dir: &Path, chars: Option<u32>) -> LocalIndexService {
    let mut config = config(dir);
    config.runtime.index_body_chars = chars;
    LocalIndexService::new(config)
}

fn message(uid: u32, subject: &str, body: Option<&str>, chars: Option<u32>) -> Value {
    let date = format!("2026-03-24T10:{uid:02}:00.000Z");
    let mut value = json!({
        "id": format!("INBOX::{uid}"), "folder": "INBOX", "uid": uid, "seq": uid, "messageId": format!("<m{uid}@fake.bridge>"),
        "subject": subject, "from": [{ "name": "Alice", "address": "alice@example.com" }], "to": [{ "address": "owner@example.com" }],
        "date": date, "internalDate": date,
    });
    // A flags-only refresh brings no body.
    if let Some(body) = body {
        value["preview"] = json!(preview_text(Some(body), DEFAULT_INDEX_BODY_CHARS));
        let limit = chars.map_or(DEFAULT_INDEX_BODY_CHARS, |c| c as usize);
        if limit > DEFAULT_INDEX_BODY_CHARS {
            value["indexText"] = json!(preview_text(Some(body), limit));
        }
    }
    value
}

fn sync_with(index: &LocalIndexService, chars: Option<u32>, with_bodies: bool) -> Vec<Value> {
    let long = long_body();
    let body = |text: &'static str| if with_bodies { Some(text) } else { None };
    let emails = vec![
        message(1, "Planning", with_bodies.then_some(long.as_str()), chars),
        message(2, "Other", body("Body of mail 2\r\n"), chars),
    ];
    index
        .record_snapshot(&snapshot(json!({
            "syncedAt": "2026-03-24T12:00:00.000Z",
            "folders": [{ "path": "INBOX", "name": "INBOX", "delimiter": "/", "listed": true, "subscribed": true, "flags": [], "messages": 2, "unseen": 2 }],
            "folderStats": [{ "folder": "INBOX", "uidValidity": "7", "fetched": 2, "total": 2, "strategy": "recent" }],
            "emails": emails.clone(),
        })))
        .unwrap();
    emails
}

fn sync(index: &LocalIndexService, chars: Option<u32>) -> Vec<Value> {
    sync_with(index, chars, true)
}

fn hits(index: &LocalIndexService, query: &str) -> pmb_index::SearchResult {
    index
        .search(&SearchEmailsInput {
            query: Some(query.into()),
            limit: Some(10),
            ..SearchEmailsInput::default()
        })
        .unwrap()
}

fn stored(index: &LocalIndexService) -> u64 {
    index.get_freshness().unwrap().stored_message_count
}

#[test]
fn the_default_220_indexes_nothing_beyond_the_preview() {
    let dir = temp_dir();
    let index = open(dir.path(), None);
    let emails = sync(&index, None);
    assert!(
        emails.iter().all(|e| e.get("indexText").is_none()),
        "no extra text is collected at the default"
    );
    assert_eq!(
        hits(&index, NEEDLE).emails.len(),
        0,
        "a word past the first 220 characters is not searchable"
    );
    assert_eq!(
        hits(&index, "quarterly").emails.len(),
        1,
        "a word inside the preview still is"
    );
    index.close();
}

#[test]
fn a_raised_limit_finds_a_word_past_the_first_220_characters_and_the_answer_keeps_the_short_preview()
 {
    let dir = temp_dir();
    let index = open(dir.path(), Some(5000));
    sync(&index, Some(5000));
    let found = hits(&index, NEEDLE);
    assert_eq!(found.emails.len(), 1);
    let email = &found.emails[0];
    assert_eq!(email.subject, "Planning");
    // 219 characters and "...", as previewText has always cut it.
    let preview_len = email
        .preview
        .as_deref()
        .unwrap_or_default()
        .encode_utf16()
        .count();
    assert!(preview_len <= 222, "preview stays short, was {preview_len}");
    assert_eq!(email.index_text, None);
    assert!(
        !serde_json::to_string(&found).unwrap().contains(NEEDLE),
        "the longer text is not returned"
    );

    // A flags-only refresh brings no body: the stored text must survive it.
    sync_with(&index, Some(5000), false);
    assert_eq!(hits(&index, NEEDLE).emails.len(), 1);

    // The stored text is cut at the limit.
    index.close();
    let body: String = raw(dir.path())
        .query_row("SELECT body FROM message_bodies", [], |r| r.get(0))
        .unwrap();
    assert!(body.encode_utf16().count() <= 5000 && body.contains(NEEDLE));
}

#[test]
fn the_limit_cuts_the_stored_text() {
    let dir = temp_dir();
    let index = open(dir.path(), Some(1000));
    sync(&index, Some(1000));
    assert_eq!(
        hits(&index, NEEDLE).emails.len(),
        0,
        "the word lies beyond 1000 characters"
    );
    assert_eq!(hits(&index, "quarterly").emails.len(), 1);
    index.close();
}

#[test]
fn changing_the_limit_clears_the_index_so_it_is_built_again_not_mixed() {
    let dir = temp_dir();
    let first = open(dir.path(), None);
    sync(&first, None);
    assert_eq!(stored(&first), 2);
    first.close();

    // Raised: the rows built from the preview alone are dropped, then a new sync fills the index with the longer text.
    let raised = open(dir.path(), Some(5000));
    assert_eq!(stored(&raised), 0, "old rows are not kept beside new ones");
    assert_eq!(
        raised.get_status().unwrap().sync_checkpoints.len(),
        0,
        "the checkpoints go too, so the next sync fetches again"
    );
    sync(&raised, Some(5000));
    assert_eq!(stored(&raised), 2);
    assert_eq!(hits(&raised, NEEDLE).emails.len(), 1);

    // Same value again: nothing is cleared.
    raised.close();
    let same = open(dir.path(), Some(5000));
    assert_eq!(stored(&same), 2);
    assert_eq!(hits(&same, NEEDLE).emails.len(), 1);

    // Back to the default: the longer text is gone with the rows.
    same.close();
    let lowered = open(dir.path(), None);
    assert_eq!(stored(&lowered), 0);
    sync(&lowered, None);
    assert_eq!(hits(&lowered, NEEDLE).emails.len(), 0);
    assert_eq!(stored(&lowered), 2);
    lowered.close();
}

#[test]
fn an_index_that_was_built_before_the_setting_existed_is_kept_at_the_default() {
    let dir = temp_dir();
    let first = open(dir.path(), None);
    sync(&first, None);
    first.close();
    // 220 spelled out is the same as unset.
    let explicit = open(dir.path(), Some(220));
    assert_eq!(stored(&explicit), 2);
    explicit.close();
}
