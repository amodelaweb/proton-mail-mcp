//! The bench/index-workload.mjs workload (synthetic mailbox: 3 folders, threads of 4, one snapshot, then threads,
//! digest, actionable and search reads) at 5k, 10k and 20k messages. The snapshot write must grow linearly: before
//! the full-text rows were keyed by rowid every write scanned the whole table, so 4x the messages took ~16x the time.
#![allow(clippy::unwrap_used)]

mod common;

use std::time::Duration;

use cpu_time::ThreadTime;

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

/// The snapshot write of a fixed small mailbox, in this thread's CPU time: what one unit of index work costs right now.
fn reference_write() -> Duration {
    let dir = temp_dir();
    let index = service(dir.path());
    let input = snapshot(workload(REFERENCE_SIZE));
    let started = ThreadTime::now();
    index.record_snapshot(&input).unwrap();
    let elapsed = started.elapsed();
    index.close();
    elapsed
}

/// The reference mailbox: small enough to cost little, big enough to measure.
const REFERENCE_SIZE: usize = 500;

/// One run at `n` messages: the snapshot write, reads, then one small incremental sync of 40 messages on top, each in
/// this thread's CPU time (the index runs in-process on it, and wall-clock time on a busy machine measures the load),
/// and the reference write measured around the snapshot write.
struct Run {
    write: Duration,
    read: Duration,
    incremental: Duration,
    reference: Duration,
}

impl Run {
    /// The snapshot write in reference writes. A busy machine slows this thread too (an efficiency core, shared
    /// caches), but it slows the reference measured beside it alike, so the ratio stays the index's own.
    fn write_units(&self) -> f64 {
        self.write.as_secs_f64() / self.reference.as_secs_f64()
    }
}

fn run(n: usize) -> Run {
    let dir = temp_dir();
    let index = service(dir.path());
    let input = snapshot(workload(n));
    let before = reference_write();
    let started = ThreadTime::now();
    index.record_snapshot(&input).unwrap();
    let write = started.elapsed();
    let reference = (before + reference_write()) / 2;
    let started = ThreadTime::now();
    reads(&index);
    let read = started.elapsed();

    // A later sync: 40 new replies to existing threads, the way a periodic sync lands.
    let mut more = workload(n + 40);
    let tail: Vec<Value> = more["emails"].as_array().unwrap()[n..].to_vec();
    more["emails"] = json!(tail);
    for stat in more["folderStats"].as_array_mut().unwrap() {
        stat["strategy"] = json!("recent");
    }
    let started = ThreadTime::now();
    index.record_snapshot(&snapshot(more)).unwrap();
    let incremental = started.elapsed();
    assert_eq!(
        index.get_status().unwrap().stored_message_count,
        (n + 40) as u64
    );
    index.close();
    Run {
        write,
        read,
        incremental,
        reference,
    }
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
    // Each round runs every size, and each size keeps its best round: a burst of load then reaches all sizes alike.
    let mut best: Vec<Option<Run>> = sizes.iter().map(|_| None).collect();
    for _ in 0..2 {
        for (n, best) in sizes.iter().zip(&mut best) {
            let run = run(*n);
            if best
                .as_ref()
                .is_none_or(|b| run.write_units() < b.write_units())
            {
                *best = Some(run);
            }
        }
    }
    let best: Vec<Run> = best.into_iter().flatten().collect();
    for (n, run) in sizes.iter().zip(&best) {
        eprintln!(
            "index workload n={n} (CPU time): snapshot {:.2}s ({:.1} reference writes), reads {:.2}s, 40-message sync {:.3}s",
            run.write.as_secs_f64(),
            run.write_units(),
            run.read.as_secs_f64(),
            run.incremental.as_secs_f64()
        );
    }
    let growth = sizes[sizes.len() - 1] as f64 / sizes[0] as f64;
    let write = best[best.len() - 1].write_units() / best[0].write_units();
    // Linear is `growth`x; the quadratic write was growth²x. Twice linear leaves room for noise.
    assert!(
        write < growth * 2.0,
        "snapshot write grew {write:.1}x for {growth}x the messages"
    );
}
