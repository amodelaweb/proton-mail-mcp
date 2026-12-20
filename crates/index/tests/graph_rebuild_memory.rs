//! A full rebuild of the thread graph (a new graph version, or a graph out of step with the messages) holds one window
//! of messages at a time, not the whole index (ADR-034). Measured in processes of their own: one writes the index,
//! one rebuilds its graph.
#![allow(clippy::unwrap_used)]

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use common::{raw, service, snapshot};
use pmb_index::PAGE_CACHE_KIB;
use serde_json::{Value, json};

const MESSAGES: usize = 20_000;

fn rss() -> usize {
    let out = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<usize>()
        .unwrap_or(0)
        * 1024
}

const WORDS: [&str; 10] = [
    "invoice", "plan", "budget", "meeting", "report", "contract", "lunch", "release", "review",
    "quote",
];

fn iso(millis: i64) -> String {
    pmb_core::js::iso_from_millis(millis).unwrap()
}

fn workload(n: usize) -> Value {
    let folders: Vec<Value> = ["INBOX", "Archive", "Sent"]
        .iter()
        .map(|path| {
            json!({
                "path": path, "name": path, "delimiter": "/",
                "specialUse": format!("\\{}", if *path == "INBOX" { "Inbox" } else { path }),
                "listed": true, "subscribed": true, "flags": [], "messages": n, "unseen": 0,
            })
        })
        .collect();
    let people: Vec<String> = (0..300)
        .map(|i| format!("person{i}@domain{}.example", i % 40))
        .collect();
    let start = 1_767_225_600_000_i64; // 2026-01-01T00:00:00Z
    let emails: Vec<Value> = (0..n)
        .map(|i| {
            let folder = if i % 7 == 0 {
                "Sent"
            } else if i % 3 == 0 {
                "Archive"
            } else {
                "INBOX"
            };
            let thread = i / 4;
            let from = if folder == "Sent" {
                "owner@example.com".to_owned()
            } else {
                people[(i * 31) % people.len()].clone()
            };
            let to = if folder == "Sent" {
                people[i % people.len()].clone()
            } else {
                "owner@example.com".to_owned()
            };
            let date = iso(start + i as i64 * 600_000);
            let root = format!("<t{thread}-0@example.com>");
            let mut email = json!({
                "id": format!("{folder}::{}", i + 1), "folder": folder, "uid": i + 1, "seq": i + 1,
                "messageId": format!("<t{thread}-{}@example.com>", i % 4),
                "subject": format!("{}{} {thread}", if i % 4 == 0 { "" } else { "Re: " }, WORDS[thread % 10]),
                "from": [{ "name": from, "address": from }], "to": [{ "address": to }],
                "date": date, "internalDate": date, "isRead": i % 5 != 0, "isStarred": i % 50 == 0,
                "preview": format!("Hello, about the {} — can you reply?", WORDS[i % 10]),
                "hasAttachments": i % 11 == 0,
            });
            if i % 4 != 0 {
                email["inReplyTo"] = json!(root);
                email["references"] = json!([root]);
            }
            email
        })
        .collect();
    let stats: Vec<Value> = ["INBOX", "Archive", "Sent"]
        .iter()
        .map(|f| json!({ "folder": f, "fetched": n, "total": n, "strategy": "full" }))
        .collect();
    json!({
        "syncedAt": "2026-04-01T00:00:00.000Z", "folders": folders, "folderListComplete": true, "emails": emails,
        "folderStats": stats,
    })
}

/// Not a check of its own: the child processes of `a_graph_rebuild_holds_a_window_not_the_index`.
#[test]
fn graph_rebuild_child() {
    let (Ok(step), Ok(dir)) = (
        std::env::var("PMB_GRAPH_STEP"),
        std::env::var("PMB_GRAPH_DIR"),
    ) else {
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    if step == "write" {
        let index = service(&dir);
        let all = workload(MESSAGES);
        for window in all["emails"].as_array().unwrap().chunks(5_000) {
            let mut part = all.clone();
            part["emails"] = json!(window);
            index.record_snapshot(&snapshot(part)).unwrap();
        }
        index.close();
        return;
    }
    // A graph from another version: the next open rebuilds it.
    raw(&dir)
        .execute(
            "UPDATE metadata SET value = '0' WHERE key = 'threadGraphVersion'",
            [],
        )
        .unwrap();
    let peak = Arc::new(AtomicUsize::new(rss()));
    let stop = Arc::new(AtomicBool::new(false));
    let sampler = {
        let (peak, stop) = (peak.clone(), stop.clone());
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                peak.fetch_max(rss(), Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(20));
            }
        })
    };
    let index = service(&dir);
    index.get_freshness().unwrap();
    stop.store(true, Ordering::Relaxed);
    sampler.join().unwrap();
    assert_eq!(
        raw(&dir)
            .query_row("SELECT COUNT(*) FROM thread_members", [], |row| row
                .get::<_, i64>(0))
            .unwrap(),
        MESSAGES as i64
    );
    std::fs::write(dir.join("peak"), peak.load(Ordering::Relaxed).to_string()).unwrap();
}

fn child(step: &str, dir: &std::path::Path) {
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "graph_rebuild_child", "--test-threads=1"])
        .env("PMB_GRAPH_STEP", step)
        .env("PMB_GRAPH_DIR", dir)
        .stdout(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "{step} failed");
}

#[test]
fn a_graph_rebuild_holds_a_window_not_the_index() {
    let dir = tempfile::tempdir().unwrap();
    child("write", dir.path());
    child("rebuild", dir.path());
    let peak: usize = std::fs::read_to_string(dir.path().join("peak"))
        .unwrap()
        .parse()
        .unwrap();
    // The page cache fills as every row is read; beyond it, one window's threads. Rebuilt whole, 20,000 messages
    // took about 120 MB.
    let page_cache = PAGE_CACHE_KIB as usize * 1024;
    assert!(peak < page_cache + (16 << 20), "peak {} MB", peak >> 20);
}
