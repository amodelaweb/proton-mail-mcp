//! Helpers for the LocalIndexService tests: the reference's fixtures are written as JSON and read here.
#![allow(dead_code, clippy::unwrap_used)]

use std::path::Path;

use pmb_core::types::{
    EmailSummary, FlagSweep, FolderInfo, MailboxSyncCheckpoint, ProtonConnectionConfig,
    ProtonMailConfig, ProtonRuntimeConfig,
};
use pmb_index::{LocalIndexService, SnapshotInput};
use serde_json::{Value, json};

pub fn config_for(dir: &Path, user: &str) -> ProtonMailConfig {
    let connection = |port| ProtonConnectionConfig {
        host: "127.0.0.1".into(),
        port,
        secure: false,
        secure_explicit: None,
        username: user.into(),
        password: "x".into(),
    };
    ProtonMailConfig {
        smtp: connection(1025),
        imap: connection(1143),
        data_dir: dir.display().to_string(),
        debug: false,
        cache_enabled: true,
        analytics_enabled: true,
        auto_sync: false,
        sync_interval: 5,
        runtime: ProtonRuntimeConfig::default(),
        accounts: vec![],
    }
}

/// The reference tests' config: owner@example.com.
pub fn config(dir: &Path) -> ProtonMailConfig {
    config_for(dir, "owner@example.com")
}

pub fn service(dir: &Path) -> LocalIndexService {
    LocalIndexService::new(config(dir))
}

fn overlay(mut base: Value, extra: Value) -> Value {
    if let (Value::Object(base_map), Value::Object(extra_map)) = (&mut base, extra) {
        for (key, value) in extra_map {
            base_map.insert(key, value);
        }
    }
    base
}

/// An EmailSummary from the reference's JSON shape; missing list/flag fields default to empty/false.
/// `indexText` (not part of the JSON form) is read too.
pub fn email(value: Value) -> EmailSummary {
    let index_text = value
        .get("indexText")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let base = json!({
        "from": [], "to": [], "cc": [], "bcc": [], "replyTo": [], "isRead": false, "isStarred": false,
        "flags": [], "hasAttachments": false, "attachments": [], "labels": [], "seq": 0, "subject": "",
    });
    let mut parsed: EmailSummary = serde_json::from_value(overlay(base, value)).unwrap();
    parsed.index_text = index_text;
    parsed
}

pub fn folder(value: Value) -> FolderInfo {
    let base = json!({ "delimiter": "/", "listed": true, "subscribed": true, "flags": [] });
    let value = overlay(base, value);
    let value = if value.get("name").is_none() {
        let path = value["path"].clone();
        overlay(value, json!({ "name": path }))
    } else {
        value
    };
    serde_json::from_value(value).unwrap()
}

/// A checkpoint; `flagSweep` (in memory only, so not part of the JSON form) is read too.
pub fn checkpoint(value: Value) -> MailboxSyncCheckpoint {
    let sweep = value
        .get("flagSweep")
        .map(|s| serde_json::from_value::<FlagSweep>(s.clone()).unwrap());
    let mut parsed: MailboxSyncCheckpoint = serde_json::from_value(value).unwrap();
    parsed.flag_sweep = sweep;
    parsed
}

/// A recordSnapshot input in the reference's JSON shape: {syncedAt, folders, folderStats, emails, folderListComplete}.
pub fn snapshot(value: Value) -> SnapshotInput {
    let list = |key: &str| {
        value
            .get(key)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    SnapshotInput {
        folders: list("folders").into_iter().map(folder).collect(),
        folder_list_complete: value
            .get("folderListComplete")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        emails: list("emails").into_iter().map(email).collect(),
        synced_at: value
            .get("syncedAt")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        folder_stats: list("folderStats").into_iter().map(checkpoint).collect(),
    }
}

/// A fresh temporary data directory.
pub fn temp_dir() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

pub fn db_path(dir: &Path) -> std::path::PathBuf {
    dir.join("mail-index.sqlite")
}

/// A raw connection to the index file (the reference tests open it with better-sqlite3).
pub fn raw(dir: &Path) -> rusqlite::Connection {
    rusqlite::Connection::open(db_path(dir)).unwrap()
}
