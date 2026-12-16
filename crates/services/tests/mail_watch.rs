//! The mail watch store (ADR-022): what is kept on disk, once vs every, expiry, and what it refuses.
#![allow(clippy::unwrap_used)]

use std::path::Path;

use pmb_core::types::{ProtonConnectionConfig, ProtonMailConfig};
use pmb_services::mail_watch::{MATCH_HISTORY, MailWatchService, NewWatch, WatchMatch, WatchMode};
use serde_json::{Map, Value, json};

const NOW: i64 = 1_797_000_000_000;
const MINUTE: i64 = 60_000;

fn config(dir: &Path) -> ProtonMailConfig {
    let conn = ProtonConnectionConfig {
        host: "x".into(),
        port: 1,
        secure: false,
        secure_explicit: None,
        username: "owner@example.com".into(),
        password: "x".into(),
    };
    ProtonMailConfig {
        smtp: conn.clone(),
        imap: conn,
        data_dir: dir.display().to_string(),
        debug: false,
        cache_enabled: true,
        analytics_enabled: true,
        auto_sync: false,
        sync_interval: 5,
        runtime: Default::default(),
        accounts: vec![],
    }
}

fn query(value: Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}

fn new(name: &str, mode: WatchMode, minutes: Option<i64>) -> NewWatch {
    NewWatch {
        name: name.into(),
        query: query(json!({ "from": "boss@corp.example", "folder": "INBOX" })),
        mode,
        expires_in_minutes: minutes,
    }
}

fn found(id: &str) -> WatchMatch {
    WatchMatch {
        email_id: id.into(),
        from: Some("boss@corp.example".into()),
        subject: format!("Mail {id}"),
        arrived_at: None,
        matched_at: "2026-12-15T10:00:00.000Z".into(),
    }
}

fn ids(matches: &[WatchMatch]) -> Vec<&str> {
    matches.iter().map(|m| m.email_id.as_str()).collect()
}

#[test]
fn watches_persist_across_instances_and_are_found_by_id_or_name() {
    let dir = tempfile::tempdir().unwrap();
    let created = MailWatchService::new(&config(dir.path()))
        .create(new("Boss", WatchMode::Every, None), NOW)
        .unwrap();
    assert!(created.id.starts_with("w-"));
    assert_eq!(created.expires_at, None, "every never expires by default");

    let other = MailWatchService::new(&config(dir.path()));
    assert_eq!(other.list().unwrap(), vec![created.clone()]);
    assert_eq!(
        other.get("boss").unwrap().id,
        created.id,
        "by name, any case"
    );
    assert_eq!(other.get(&created.id).unwrap().name, "Boss");
    let text = std::fs::read_to_string(dir.path().join("mail-watches.json")).unwrap();
    let file: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        file["items"][&created.id]["query"]["from"],
        "boss@corp.example"
    );
    assert_eq!(file["items"][&created.id]["mode"], "every");

    assert_eq!(other.delete("Boss").unwrap().id, created.id);
    assert!(
        MailWatchService::new(&config(dir.path()))
            .list()
            .unwrap()
            .is_empty()
    );
    assert!(other.delete("Boss").is_err());
}

#[test]
fn once_takes_the_first_match_then_is_done() {
    let dir = tempfile::tempdir().unwrap();
    let service = MailWatchService::new(&config(dir.path()));
    let watch = service
        .create(new("code", WatchMode::Once, None), NOW)
        .unwrap();
    assert_eq!(
        watch.expires_at.as_deref(),
        Some("2026-12-12T14:40:00.000Z"),
        "a day by default"
    );
    assert_eq!(watch.status(NOW), "active");

    let added = service
        .record(&watch.id, vec![found("1"), found("2")], NOW + 1)
        .unwrap();
    assert_eq!(ids(&added), vec!["1"]);
    let stored = service.get(&watch.id).unwrap();
    assert_eq!(stored.status(NOW + 2), "fired");
    assert_eq!(stored.match_count, 1);
    assert!(
        service
            .record(&watch.id, vec![found("3")], NOW + 2)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn every_records_each_new_match_once_and_keeps_the_newest() {
    let dir = tempfile::tempdir().unwrap();
    let service = MailWatchService::new(&config(dir.path()));
    let watch = service
        .create(new("boss", WatchMode::Every, None), NOW)
        .unwrap();
    assert_eq!(
        ids(&service
            .record(&watch.id, vec![found("1"), found("2")], NOW)
            .unwrap()),
        vec!["1", "2"]
    );
    assert_eq!(
        ids(&service
            .record(&watch.id, vec![found("2"), found("3")], NOW)
            .unwrap()),
        vec!["3"],
        "a message already recorded is not recorded again"
    );
    let many: Vec<WatchMatch> = (10..10 + MATCH_HISTORY as u32 + 5)
        .map(|n| found(&n.to_string()))
        .collect();
    service.record(&watch.id, many, NOW).unwrap();
    let stored = service.get(&watch.id).unwrap();
    assert_eq!(stored.matches.len(), MATCH_HISTORY);
    assert_eq!(stored.match_count, 3 + MATCH_HISTORY as u64 + 5);
    assert_eq!(
        stored.matches.last().unwrap().email_id,
        (9 + MATCH_HISTORY + 5).to_string()
    );
    assert_eq!(stored.status(NOW), "active");
}

#[test]
fn an_expired_watch_records_nothing_and_old_ended_watches_make_room() {
    let dir = tempfile::tempdir().unwrap();
    let service = MailWatchService::new(&config(dir.path()));
    let watch = service
        .create(new("insurer", WatchMode::Every, Some(30)), NOW)
        .unwrap();
    assert!(watch.is_active(NOW + 29 * MINUTE));
    assert_eq!(watch.status(NOW + 30 * MINUTE), "expired");
    assert!(
        service
            .record(&watch.id, vec![found("1")], NOW + 31 * MINUTE)
            .unwrap()
            .is_empty()
    );

    // Eight days after it expired, creating another watch drops it.
    service
        .create(
            new("other", WatchMode::Once, None),
            NOW + 8 * 24 * 60 * MINUTE,
        )
        .unwrap();
    let names: Vec<String> = service
        .list()
        .unwrap()
        .into_iter()
        .map(|w| w.name)
        .collect();
    assert_eq!(names, vec!["other"]);
}

#[test]
fn refuses_bad_names_duplicates_empty_queries_and_bad_expiry() {
    let dir = tempfile::tempdir().unwrap();
    let service = MailWatchService::new(&config(dir.path()));
    service
        .create(new("boss", WatchMode::Every, None), NOW)
        .unwrap();
    let message = |result: pmb_services::Result<_>| result.unwrap_err().to_string();
    assert!(
        message(service.create(new("BOSS", WatchMode::Once, None), NOW)).contains("already exists")
    );
    assert!(
        message(service.create(new("  ", WatchMode::Once, None), NOW)).contains("name must be")
    );
    assert!(
        message(service.create(new("x", WatchMode::Once, Some(0)), NOW))
            .contains("expiresInMinutes")
    );
    let empty = NewWatch {
        query: Map::new(),
        ..new("y", WatchMode::Once, None)
    };
    assert!(message(service.create(empty, NOW)).contains("at least one filter"));
    assert_eq!(service.list().unwrap().len(), 1);
}
