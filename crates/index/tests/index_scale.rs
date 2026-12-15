//! The bench/index-workload.mjs workload (synthetic mailbox: 3 folders, threads of 4, one snapshot, then threads,
//! digest, actionable and search reads) at 5k, 10k and 20k messages. The snapshot write must grow linearly: before
//! the full-text rows were keyed by rowid every write scanned the whole table, so 4x the messages took ~16x the time.
#![allow(clippy::unwrap_used)]

mod common;

use std::time::{Duration, Instant};

use common::{service, snapshot, temp_dir};
use pmb_core::types::SearchEmailsInput;
use pmb_index::{ActionableQuery, DigestQuery, LocalIndexService, ThreadsQuery};
use serde_json::{Value, json};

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

fn reads(index: &LocalIndexService) {
    for r in 0..3 {
        index
            .get_threads(&ThreadsQuery {
                limit: Some(50),
                ..ThreadsQuery::default()
            })
            .unwrap();
        index
            .get_threads(&ThreadsQuery {
                query: Some(WORDS[r].into()),
                limit: Some(50),
                ..ThreadsQuery::default()
            })
            .unwrap();
        index
            .get_actionable_threads(&ActionableQuery {
                limit: Some(50),
                ..ActionableQuery::default()
            })
            .unwrap();
        index
            .get_inbox_digest(&DigestQuery {
                limit: Some(20),
                ..DigestQuery::default()
            })
            .unwrap();
        index
            .search(&SearchEmailsInput {
                query: Some(WORDS[r + 3].into()),
                limit: Some(100),
                ..SearchEmailsInput::default()
            })
            .unwrap();
    }
}

/// (snapshot write, reads, then one small incremental sync of 40 messages on top).
fn run(n: usize) -> (Duration, Duration, Duration) {
    let dir = temp_dir();
    let index = service(dir.path());
    let input = snapshot(workload(n));
    let started = Instant::now();
    index.record_snapshot(&input).unwrap();
    let write = started.elapsed();
    let started = Instant::now();
    reads(&index);
    let read = started.elapsed();

    // A later sync: 40 new replies to existing threads, the way a periodic sync lands.
    let mut more = workload(n + 40);
    let tail: Vec<Value> = more["emails"].as_array().unwrap()[n..].to_vec();
    more["emails"] = json!(tail);
    for stat in more["folderStats"].as_array_mut().unwrap() {
        stat["strategy"] = json!("recent");
    }
    let started = Instant::now();
    index.record_snapshot(&snapshot(more)).unwrap();
    let incremental = started.elapsed();
    assert_eq!(
        index.get_status().unwrap().stored_message_count,
        (n + 40) as u64
    );
    index.close();
    (write, read, incremental)
}

fn sizes() -> Vec<usize> {
    // The bench's own sizes (5000,10000,20000) are for a release build; the default keeps the debug suite quick.
    std::env::var("PMB_INDEX_BENCH_SIZES")
        .ok()
        .map(|v| v.split(',').filter_map(|n| n.trim().parse().ok()).collect())
        .filter(|v: &Vec<usize>| v.len() >= 2)
        .unwrap_or_else(|| vec![2_000, 4_000, 8_000])
}

#[test]
fn the_index_workload_scales_linearly_with_the_message_count() {
    let sizes = sizes();
    // The best of two runs: a busy machine only ever adds time.
    let timings: Vec<(usize, (Duration, Duration, Duration))> = sizes
        .iter()
        .map(|&n| {
            let (a, b) = (run(n), run(n));
            (n, (a.0.min(b.0), a.1.min(b.1), a.2.min(b.2)))
        })
        .collect();
    for (n, (write, read, incremental)) in &timings {
        eprintln!(
            "index workload n={n}: snapshot {:.2}s, reads {:.2}s, 40-message sync {:.3}s",
            write.as_secs_f64(),
            read.as_secs_f64(),
            incremental.as_secs_f64()
        );
    }
    let (first, last) = (&timings[0], &timings[timings.len() - 1]);
    let growth = last.0 as f64 / first.0 as f64;
    let write = last.1.0.as_secs_f64() / first.1.0.as_secs_f64();
    // Linear is `growth`x; the quadratic write was growth²x. Twice linear leaves room for noise.
    assert!(
        write < growth * 2.0,
        "snapshot write grew {write:.1}x for {growth}x the messages"
    );
}
