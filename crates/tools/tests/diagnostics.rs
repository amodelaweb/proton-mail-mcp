//! The diagnostic and sync tools against fake Bridges (reference test/sync-account-routing, read-only-local-writes
//! clear_cache/clear_index, account-filter get_index_status, the run_background_sync route pmb-services deferred
//! here, and the status tools' shapes).
#![allow(clippy::unwrap_used)]

mod common;

use common::{Rig, inbox, message, runtime};
use serde_json::{Value, json};

const OWNER: &str = "owner@example.com";
const WORK: &str = "work@example.com";

async fn one() -> Rig {
    Rig::start(vec![(
        OWNER,
        inbox(vec![
            message(1, "One", "a@x.com"),
            message(2, "Two", "b@x.com"),
        ]),
    )])
    .await
}

async fn two() -> Rig {
    Rig::start(vec![
        (OWNER, inbox(vec![message(1, "Personal", "a@x.com")])),
        (WORK, inbox(vec![message(1, "Work", "b@x.com")])),
    ])
    .await
}

fn ok(answer: &common::Answer) -> Value {
    assert!(!answer.error, "{}", answer.text);
    answer.json.clone().unwrap()
}

#[tokio::test]
async fn sync_tools_reject_an_unknown_account_instead_of_silently_using_the_primary() {
    let rig = two().await;
    for name in [
        "sync_emails",
        "sync_folders",
        "run_background_sync",
        "wait_for_mailbox_changes",
        "get_index_status",
    ] {
        let answer = rig
            .call(
                name,
                json!({ "account": "nobody@example.com", "timeoutSeconds": 1 }),
            )
            .await;
        assert!(answer.error, "{name}");
        assert!(
            answer.text.contains("Unknown account"),
            "{name}: {}",
            answer.text
        );
    }
}

#[tokio::test]
async fn run_background_sync_with_account_reports_that_accounts_index_not_the_primarys() {
    let rig = two().await;
    let answer = rig
        .call("run_background_sync", json!({ "account": rig.slug(1) }))
        .await;
    let body = ok(&answer);
    let secondary = rig.dirs[1].path().display().to_string();
    assert!(
        body["index"]["path"]
            .as_str()
            .unwrap()
            .starts_with(&secondary),
        "{}",
        answer.text
    );
    assert!(body["backgroundSync"].is_object());
}

#[tokio::test]
async fn get_index_status_follows_the_account_and_defaults_to_the_primary() {
    let rig = two().await;
    let work = ok(&rig
        .call("get_index_status", json!({ "account": WORK }))
        .await);
    let primary = ok(&rig.call("get_index_status", json!({})).await);
    assert!(
        work["path"]
            .as_str()
            .unwrap()
            .starts_with(&rig.dirs[1].path().display().to_string())
    );
    assert_ne!(work["path"], primary["path"]);
    assert_eq!(primary["embeddings"], json!({ "configured": false }));
    let background = &primary["backgroundSync"];
    assert_eq!(background["enabled"], false);
    assert_eq!(background["folders"], "INBOX");
    assert!(background["idleWatching"].is_boolean());
}

#[tokio::test]
async fn sync_emails_with_arguments_commits_the_folder_and_reports_its_progress() {
    let rig = one().await;
    let answer = rig.call("sync_emails", json!({ "folder": "INBOX" })).await;
    let body = ok(&answer);
    assert_eq!(body["complete"], true);
    assert_eq!(body["remainingFolders"], json!([]));
    assert_eq!(body["budgetMs"], 45_000);
    assert!(body.get("note").is_none());
    assert_eq!(body["synced"]["folder"], "INBOX");
    assert_eq!(body["synced"]["full"], false);
    let progress = &body["synced"]["folderProgress"][0];
    assert_eq!(progress["folder"], "INBOX");
    assert_eq!(progress["fetched"], 2);
    assert_eq!(progress["moreHistory"], false);
    assert_eq!(body["index"]["storedMessageCount"], 2);
    let status = ok(&rig.call("get_index_status", json!({})).await);
    assert!(
        status["syncCheckpoints"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["folder"] == "INBOX"),
        "the folder's checkpoint is recorded"
    );
    let found = ok(&rig
        .call("search_indexed_emails", json!({ "query": "Two" }))
        .await);
    assert_eq!(found["emails"][0]["subject"], "Two");
}

#[tokio::test]
async fn sync_emails_without_arguments_runs_the_background_sync_configuration() {
    let rig = one().await;
    let body = ok(&rig.call("sync_emails", json!({})).await);
    assert!(body["backgroundSync"].is_object());
    assert!(body.get("synced").is_none());
    let index = body["index"].as_object().unwrap();
    assert!(index.contains_key("storedMessageCount") && index.contains_key("path"));
}

#[tokio::test]
async fn sync_emails_rejects_a_full_that_is_not_a_boolean() {
    let rig = one().await;
    let answer = rig
        .call("sync_emails", json!({ "folder": "INBOX", "full": "maybe" }))
        .await;
    assert!(answer.error);
}

#[tokio::test]
async fn clear_cache_and_clear_index_are_refused_in_read_only_mode_and_pass_otherwise() {
    let mut read_only = runtime();
    read_only.read_only = true;
    let rig = Rig::start_with(vec![(OWNER, inbox(Vec::new()))], read_only).await;
    for name in ["clear_cache", "clear_index"] {
        let answer = rig.call(name, json!({})).await;
        assert!(answer.error, "{name}");
        assert!(
            answer.text.to_lowercase().contains("read-only mode"),
            "{name}: {}",
            answer.text
        );
    }
    let rig = one().await;
    rig.call("sync_emails", json!({ "folder": "INBOX" })).await;
    let cache = ok(&rig.call("clear_cache", json!({})).await);
    assert!(cache["clearedAt"].is_string());
    assert!(cache.get("clearedMessages").is_some());
    let index = ok(&rig.call("clear_index", json!({})).await);
    assert!(index["clearedAt"].is_string());
    assert!(index["path"].is_string());
    assert_eq!(
        ok(&rig.call("get_index_status", json!({})).await)["storedMessageCount"],
        0
    );
}

#[tokio::test]
async fn list_accounts_describes_every_account_and_checks_connections_on_request() {
    let rig = two().await;
    let body = ok(&rig.call("list_accounts", json!({})).await);
    assert_eq!(body["total"], 2);
    let accounts = body["accounts"].as_array().unwrap();
    assert_eq!(accounts[0]["address"], OWNER);
    assert_eq!(accounts[0]["isPrimary"], true);
    assert_eq!(accounts[1]["isPrimary"], false);
    assert_eq!(accounts[1]["slug"], rig.slug(1));
    assert_eq!(accounts[1]["imapUsername"], WORK);
    assert!(accounts[0].get("connection").is_none());
    assert!(body["note"].as_str().unwrap().contains("'<slug>::'"));

    let checked = ok(&rig
        .call("list_accounts", json!({ "checkConnections": true }))
        .await);
    let connection = &checked["accounts"][1]["connection"];
    assert_eq!(connection["imap"], json!({ "ok": true }));
    // SMTP points at a port nothing listens on.
    assert_eq!(connection["smtp"]["ok"], false);
    assert!(connection["smtp"]["error"].is_string());
}

#[tokio::test]
async fn get_connection_status_reports_each_side_without_the_raw_error() {
    let rig = one().await;
    let body = ok(&rig.call("get_connection_status", json!({})).await);
    assert_eq!(body["imap"]["ok"], true);
    assert_eq!(body["imap"]["message"], "IMAP connection verified.");
    assert_eq!(body["imap"]["tlsMode"], "unverified-loopback");
    assert_eq!(body["smtp"]["ok"], false);
    assert_eq!(body["smtp"]["message"], "SMTP connection failed.");
    assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
    assert!(body["entrypoint"].is_string());
}

#[tokio::test]
async fn run_doctor_diagnoses_an_unreachable_bridge_and_probes_idle_on_request() {
    let rig = one().await;
    let body = ok(&rig.call("run_doctor", json!({})).await);
    assert_eq!(body["imap"]["ok"], true);
    assert_eq!(body["smtp"]["ok"], false);
    assert_eq!(body["smtp"]["diagnosis"]["cause"], "bridge_unreachable");
    assert!(body["imap"].get("diagnosis").is_none());
    assert_eq!(body["idleProbe"], json!({ "skipped": true }));
    assert_eq!(body["integrity"]["ok"], true);
    assert_eq!(
        body["drafts"],
        json!({ "total": 0, "syncFailed": 0, "syncFailedIds": [] })
    );
    assert!(body["audit"]["path"].is_string());
    assert_eq!(
        body["accounts"][0]["connection"]["imap"],
        json!({ "ok": true })
    );
    assert_eq!(
        body["accounts"][0]["tlsMode"]["imap"],
        "unverified-loopback"
    );
    assert_eq!(
        body["capabilities"]["notSupported"]
            .as_array()
            .unwrap()
            .len(),
        4
    );

    let skipped = ok(&rig
        .call(
            "run_doctor",
            json!({ "includeSmtp": false, "includeImap": false, "includeIdleProbe": true, "idleTimeoutSeconds": 1 }),
        )
        .await);
    assert_eq!(skipped["smtp"]["ok"], true);
    assert_eq!(skipped["smtp"]["enabled"], false);
    assert!(skipped["accounts"][0].get("connection").is_none());
    assert!(
        skipped["idleProbe"].get("skipped").is_none(),
        "{}",
        skipped["idleProbe"]
    );
}

#[tokio::test]
async fn get_runtime_status_describes_the_primary_and_every_account() {
    let rig = two().await;
    let body = ok(&rig.call("get_runtime_status", json!({})).await);
    assert_eq!(body["audit"], json!({ "enabled": true }));
    assert_eq!(body["drafts"]["total"], 0);
    assert!(body["runtime"].is_object());
    assert!(body["health"].is_array());
    let accounts = body["accounts"].as_array().unwrap();
    assert_eq!(accounts.len(), 2);
    assert_eq!(accounts[1]["address"], WORK);
    assert!(accounts[1]["backgroundSync"].is_object());
}

#[tokio::test]
async fn wait_for_mailbox_changes_returns_after_its_timeout() {
    let rig = one().await;
    let started = std::time::Instant::now();
    let answer = rig
        .call("wait_for_mailbox_changes", json!({ "timeoutSeconds": 1 }))
        .await;
    assert!(!answer.error, "{}", answer.text);
    // Returned at the 1 s timeout, not hung; the margin is for a busy machine.
    assert!(started.elapsed() < std::time::Duration::from_secs(30));
}

#[tokio::test]
async fn audit_logs_page_through_the_newest_writes_and_verify() {
    let rig = one().await;
    for path in ["Folders/a", "Folders/b", "Folders/c"] {
        assert!(
            !rig.call("create_folder", json!({ "path": path }))
                .await
                .error
        );
    }
    let all = ok(&rig.call("get_audit_logs", json!({})).await);
    assert_eq!(all.as_array().unwrap().len(), 3);
    let page = ok(&rig
        .call("get_audit_logs", json!({ "limit": 1, "offset": 1 }))
        .await);
    let page = page.as_array().unwrap();
    assert_eq!(page.len(), 1);
    // As the reference: the newest limit+offset entries, oldest first, then sliced from offset.
    assert!(page[0].to_string().contains("Folders/c"), "{}", page[0]);
    let verified = ok(&rig.call("verify_audit_log", json!({})).await);
    assert_eq!(verified["ok"], true);
}

#[tokio::test]
async fn get_logs_returns_entries_and_the_dropped_count() {
    let rig = one().await;
    rig.call("get_email_by_id", json!({ "emailId": "nope" }))
        .await;
    let body = ok(&rig
        .call("get_logs", json!({ "level": "error", "limit": 5 }))
        .await);
    let entries = body["entries"].as_array().unwrap();
    assert!(entries.len() <= 5);
    assert!(entries.iter().all(|e| e["level"] == "error"));
    assert!(body["droppedCount"].is_number());
}
