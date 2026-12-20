//! A measurement, not a check: all-folder search_emails and search_indexed_emails, end to end through the
//! dispatcher, on an index of PMB_SEARCH_BENCH_ROWS messages (built once in PMB_SEARCH_BENCH_DIR when given), while
//! a write holds the index. Does nothing unless PMB_SEARCH_BENCH_ROWS is set; meant for a release build.
#![allow(clippy::unwrap_used)]

mod common;

use std::time::Instant;

use pmb_core::types::{
    EmailAddress, EmailSummary, FolderInfo, MailboxSyncCheckpoint, SyncStrategy,
};
use pmb_index::{LocalIndexService, SnapshotInput};
use pmb_mail::testing::fake_bridge::FakeFolder;
use serde_json::json;

const ADDRESS: &str = "owner@example.com";
const FOLDERS: [(&str, Option<&str>, u32); 3] = [
    ("INBOX", Some("\\Inbox"), 1),
    ("Archive", Some("\\Archive"), 2),
    ("Sent", Some("\\Sent"), 3),
];
const WORDS: [&str; 10] = [
    "invoice", "plan", "budget", "meeting", "report", "contract", "lunch", "release", "review",
    "quote",
];

fn folder_info(path: &str, special_use: Option<&str>, count: u32) -> FolderInfo {
    FolderInfo {
        path: path.into(),
        name: path.into(),
        delimiter: "/".into(),
        special_use: special_use.map(str::to_owned),
        listed: true,
        subscribed: true,
        noselect: None,
        flags: Vec::new(),
        messages: Some(u64::from(count)),
        unseen: Some(0),
        uid_next: Some(count + 1),
    }
}

fn email(folder: &str, uid: u32, validity: u32) -> EmailSummary {
    let i = uid as usize;
    let date = pmb_core::js::iso_from_millis(1_700_000_000_000 + i as i64 * 60_000).unwrap();
    EmailSummary {
        id: pmb_core::helpers::create_email_id(folder, uid, Some(&validity.to_string())),
        folder: folder.into(),
        uid,
        seq: uid,
        message_id: Some(format!("<{folder}-{uid}@example.com>")),
        subject: format!("{} {} {}", WORDS[i % 10], WORDS[(i / 10) % 10], i / 4),
        from: vec![EmailAddress {
            name: Some(format!("Person {}", i % 300)),
            address: Some(format!("person{}@domain{}.example", i % 300, i % 40)),
        }],
        to: vec![EmailAddress {
            name: None,
            address: Some(ADDRESS.into()),
        }],
        date: Some(date.clone()),
        internal_date: Some(date),
        is_read: !i.is_multiple_of(5),
        preview: Some(format!(
            "Hello, about the {} for {} — can you reply?",
            WORDS[i % 10],
            WORDS[(i / 7) % 10]
        )),
        size: Some(4_000),
        ..EmailSummary::default()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn search_latency_on_a_large_index() {
    let Ok(rows) = std::env::var("PMB_SEARCH_BENCH_ROWS") else {
        return;
    };
    let rows: u32 = rows.parse().unwrap();
    let per_folder = rows / 3;
    let temp = tempfile::tempdir().unwrap();
    let dir = std::env::var("PMB_SEARCH_BENCH_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| temp.path().to_path_buf());
    std::fs::create_dir_all(&dir).unwrap();
    let bridge = common::bridge(
        ADDRESS,
        FOLDERS
            .iter()
            .map(|(path, special, validity)| {
                let folder = FakeFolder::new(
                    *validity,
                    vec![common::message(per_folder, "Last", "a@x.com")],
                );
                (
                    (*path).to_owned(),
                    match special {
                        Some(flag) => folder.special(flag),
                        None => folder,
                    },
                )
            })
            .collect(),
    )
    .await;
    let mut config = common::config(
        vec![common::account(
            ADDRESS,
            bridge.port,
            &dir.display().to_string(),
        )],
        common::runtime(),
    );
    config.auto_sync = true;
    config.sync_interval = 600;
    config.runtime.auto_sync_folder = Some("*".into());
    config.runtime.startup_sync = false;
    config.runtime.idle_watch_enabled = false;

    let index = std::sync::Arc::new(LocalIndexService::new(config.clone()));
    let stored = index.get_freshness().unwrap().stored_message_count;
    // The background refresh a search starts may drop a few rows the fake Bridge lacks: built once.
    if stored < u64::from(rows) * 9 / 10 {
        let started = Instant::now();
        let folders: Vec<FolderInfo> = FOLDERS
            .iter()
            .map(|(path, special, _)| folder_info(path, *special, per_folder))
            .collect();
        for (path, _, validity) in FOLDERS {
            for start in (1..=per_folder).step_by(20_000) {
                let end = (start + 19_999).min(per_folder);
                let last = end == per_folder;
                index
                    .record_snapshot(&SnapshotInput {
                        folders: folders.clone(),
                        folder_list_complete: true,
                        emails: (start..=end)
                            .map(|uid| email(path, uid, validity))
                            .collect(),
                        synced_at: pmb_core::js::now_iso(),
                        folder_stats: if last {
                            vec![MailboxSyncCheckpoint {
                                folder: path.into(),
                                uid_validity: Some(validity.to_string()),
                                uid_next: Some(per_folder + 1),
                                highest_uid: Some(per_folder),
                                last_sync_at: Some(pmb_core::js::now_iso()),
                                last_full_sync_at: Some(pmb_core::js::now_iso()),
                                strategy: Some(SyncStrategy::Full),
                                total: Some(u64::from(per_folder)),
                                backfilled_to_uid: Some(1),
                                ..MailboxSyncCheckpoint::default()
                            }]
                        } else {
                            Vec::new()
                        },
                    })
                    .unwrap();
            }
        }
        eprintln!("built {rows} rows in {:?}", started.elapsed());
    }
    index.close();

    let dispatcher = pmb_tools::Dispatcher::new(config).unwrap();
    dispatcher.start_background_work();
    let index = dispatcher.context().accounts.primary().index.clone();
    for holding in [false, true] {
        let writer = holding.then(|| {
            let index = index.clone();
            std::thread::spawn(move || {
                // 20,000 rewritten rows in one snapshot: seconds of the writer.
                index
                    .record_snapshot(&SnapshotInput {
                        folders: Vec::new(),
                        folder_list_complete: false,
                        emails: (1..=20_000).map(|uid| email("INBOX", uid, 1)).collect(),
                        synced_at: pmb_core::js::now_iso(),
                        folder_stats: Vec::new(),
                    })
                    .unwrap();
            })
        });
        if holding {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        }
        for (tool, args) in [
            ("search_emails", json!({ "subject": "invoice budget" })),
            ("search_indexed_emails", json!({ "query": "invoice" })),
            (
                "search_indexed_emails",
                json!({ "query": "contract", "limit": 250 }),
            ),
        ] {
            for round in 1..=3 {
                let started = Instant::now();
                let answer = common::call(&dispatcher, tool, args.clone()).await;
                let took = started.elapsed();
                let json = answer.json.unwrap_or_default();
                eprintln!(
                    "{tool} {args} (write running: {holding}, call {round}): {took:?}, source {}, {} emails",
                    json["source"],
                    json["emails"].as_array().map_or(0, Vec::len)
                );
            }
        }
        if let Some(writer) = writer {
            writer.join().unwrap();
        }
    }
}
