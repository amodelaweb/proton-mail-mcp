//! The stored reply graph (ADR-009.2): after every kind of write the graph a sync left behind equals one rebuilt from
//! scratch, its thread keys are the thread builder's, and the graph queries answer from it.
#![allow(clippy::unwrap_used)]

mod common;

use std::path::Path;

use common::{raw, service, snapshot, temp_dir};
use pmb_index::{LocalIndexService, SnapshotInput, ThreadsQuery};
use serde_json::{Value, json};

fn folders() -> Value {
    json!([
        { "path": "INBOX", "name": "INBOX", "delimiter": "/", "specialUse": "\\Inbox", "listed": true, "subscribed": true, "flags": [] },
        { "path": "Archive", "name": "Archive", "delimiter": "/", "specialUse": "\\Archive", "listed": true, "subscribed": true, "flags": [] },
        { "path": "Sent", "name": "Sent", "delimiter": "/", "specialUse": "\\Sent", "listed": true, "subscribed": true, "flags": [] },
    ])
}

struct Mail {
    folder: &'static str,
    uid: u32,
    message_id: Option<&'static str>,
    in_reply_to: Option<&'static str>,
    references: &'static [&'static str],
    thread_id: Option<&'static str>,
    subject: &'static str,
    from: &'static str,
    day: u32,
    read: bool,
}

const fn mail(folder: &'static str, uid: u32, message_id: &'static str, day: u32) -> Mail {
    Mail {
        folder,
        uid,
        message_id: Some(message_id),
        in_reply_to: None,
        references: &[],
        thread_id: None,
        subject: "Plans",
        from: "alice@example.com",
        day,
        read: true,
    }
}

impl Mail {
    fn json(&self) -> Value {
        let date = format!("2026-03-{:02}T09:00:00.000Z", self.day);
        let mut value = json!({
            "id": format!("{}::{}", self.folder, self.uid), "folder": self.folder, "uid": self.uid, "seq": self.uid,
            "subject": self.subject, "from": [{ "address": self.from }], "to": [{ "address": "owner@example.com" }],
            "date": date, "internalDate": date, "preview": "", "isRead": self.read,
        });
        let id = |v: &str| format!("<{v}@example.com>");
        if let Some(m) = self.message_id {
            value["messageId"] = json!(id(m));
        }
        if let Some(p) = self.in_reply_to {
            value["inReplyTo"] = json!(id(p));
        }
        if !self.references.is_empty() {
            value["references"] = json!(self.references.iter().map(|r| id(r)).collect::<Vec<_>>());
        }
        if let Some(t) = self.thread_id {
            value["threadId"] = json!(t);
        }
        value
    }
}

fn snap(emails: &[Mail], extra: Value) -> SnapshotInput {
    let mut value = json!({
        "syncedAt": "2026-03-25T10:00:00.000Z", "folders": folders(),
        "folderStats": [{ "folder": "INBOX", "strategy": "recent" }],
        "emails": emails.iter().map(Mail::json).collect::<Vec<_>>(),
    });
    if let Value::Object(extra) = extra {
        for (k, v) in extra {
            value[k] = v;
        }
    }
    snapshot(value)
}

type Dump = (
    Vec<Vec<String>>,
    Vec<Vec<String>>,
    Vec<Vec<String>>,
    Vec<Vec<String>>,
);

fn rows(db: &rusqlite::Connection, sql: &str) -> Vec<Vec<String>> {
    let mut stmt = db.prepare(sql).unwrap();
    let columns = stmt.column_count();
    stmt.query_map([], |row| {
        Ok((0..columns)
            .map(|i| match row.get_ref(i).unwrap() {
                rusqlite::types::ValueRef::Null => "NULL".to_owned(),
                rusqlite::types::ValueRef::Integer(n) => n.to_string(),
                rusqlite::types::ValueRef::Real(n) => n.to_string(),
                rusqlite::types::ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
                rusqlite::types::ValueRef::Blob(_) => "BLOB".to_owned(),
            })
            .collect())
    })
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

fn dump(dir: &Path) -> Dump {
    let db = raw(dir);
    (
        rows(&db, "SELECT * FROM thread_nodes ORDER BY canonical_id"),
        rows(&db, "SELECT * FROM thread_members ORDER BY email_id"),
        rows(
            &db,
            "SELECT * FROM thread_refs ORDER BY canonical_id, ref_id",
        ),
        rows(&db, "SELECT * FROM thread_stats ORDER BY thread_key"),
    )
}

/// The graph the writes left, then the graph rebuilt from scratch on the next open: they must be equal.
fn assert_matches_rebuild(index: LocalIndexService, dir: &Path) -> LocalIndexService {
    index.close();
    let incremental = dump(dir);
    raw(dir)
        .execute("DELETE FROM metadata WHERE key = 'threadGraphVersion'", [])
        .unwrap();
    let reopened = service(dir);
    reopened.get_status().unwrap();
    reopened.close();
    let rebuilt = dump(dir);
    assert_eq!(incremental, rebuilt);
    assert!(!rebuilt.1.is_empty());
    service(dir)
}

fn thread_ids(index: &LocalIndexService) -> Vec<(String, Vec<String>)> {
    let page = index
        .get_threads(&ThreadsQuery {
            limit: Some(100),
            ..ThreadsQuery::default()
        })
        .unwrap();
    let mut threads: Vec<(String, Vec<String>)> = page
        .threads
        .iter()
        .map(|t| {
            let mut ids: Vec<String> = t["messageIds"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap().to_owned())
                .collect();
            ids.sort();
            (t["id"].as_str().unwrap().to_owned(), ids)
        })
        .collect();
    threads.sort();
    threads
}

#[test]
fn every_kind_of_write_leaves_the_graph_a_full_rebuild_would_build() {
    let dir = temp_dir();
    let mut index = service(dir.path());
    // Unrelated mail, so each write below touches a small part of the index and takes the incremental path (a write
    // touching most of it rebuilds the whole graph).
    let filler: Vec<Value> = (100..160u32)
        .map(|uid| {
            json!({
                "id": format!("Sent::{uid}"), "folder": "Sent", "uid": uid, "seq": uid,
                "messageId": format!("<filler-{uid}@example.com>"), "subject": format!("Filler {uid}"),
                "from": [{ "address": "owner@example.com" }], "to": [{ "address": "dave@example.com" }],
                "date": "2026-03-01T09:00:00.000Z", "internalDate": "2026-03-01T09:00:00.000Z", "preview": "",
            })
        })
        .collect();
    index
        .record_snapshot(&snapshot(json!({
            "syncedAt": "2026-03-25T10:00:00.000Z", "folders": folders(),
            "folderStats": [{ "folder": "Sent", "strategy": "recent" }], "emails": filler,
        })))
        .unwrap();

    // A reply arrives before the message it answers, and one with no Message-ID at all.
    index
        .record_snapshot(&snap(
            &[
                Mail {
                    in_reply_to: Some("root"),
                    references: &["root"],
                    from: "bob@example.com",
                    ..mail("INBOX", 2, "reply", 11)
                },
                Mail {
                    message_id: None,
                    subject: "No id",
                    ..mail("INBOX", 3, "", 12)
                },
            ],
            json!({}),
        ))
        .unwrap();
    index = assert_matches_rebuild(index, dir.path());
    let before = thread_ids(&index);
    assert!(before.iter().any(|(id, _)| id == "ref:<root@example.com>"));

    // The parent arrives: both are one thread now. A copy of the reply lands in Archive, and a message with its own
    // IMAP thread id answers the reply.
    index
        .record_snapshot(&snap(
            &[
                mail("INBOX", 1, "root", 10),
                Mail {
                    in_reply_to: Some("root"),
                    references: &["root"],
                    from: "bob@example.com",
                    read: false,
                    ..mail("Archive", 7, "reply", 11)
                },
                Mail {
                    in_reply_to: Some("reply"),
                    references: &["root", "reply"],
                    thread_id: Some("T-9"),
                    ..mail("INBOX", 4, "imap-child", 13)
                },
            ],
            json!({ "folderStats": [{ "folder": "INBOX", "strategy": "recent" }, { "folder": "Archive", "strategy": "recent" }] }),
        ))
        .unwrap();
    index = assert_matches_rebuild(index, dir.path());
    let merged = thread_ids(&index);
    let root_thread = merged
        .iter()
        .find(|(_, ids)| ids.contains(&"INBOX::1".to_owned()))
        .unwrap();
    assert!(
        root_thread.1.contains(&"INBOX::2".to_owned())
            || root_thread.1.contains(&"Archive::7".to_owned())
    );

    // A reference cycle, and a reply to the IMAP-threaded message.
    index
        .record_snapshot(&snap(
            &[
                Mail {
                    in_reply_to: Some("loop-b"),
                    subject: "Loop",
                    ..mail("INBOX", 5, "loop-a", 14)
                },
                Mail {
                    in_reply_to: Some("loop-a"),
                    subject: "Loop",
                    ..mail("INBOX", 6, "loop-b", 15)
                },
                Mail {
                    in_reply_to: Some("imap-child"),
                    from: "carol@example.com",
                    ..mail("INBOX", 8, "after-imap", 16)
                },
            ],
            json!({}),
        ))
        .unwrap();
    index = assert_matches_rebuild(index, dir.path());

    // An orphan reply, then the message it answers on its own: only the reply's stored references can find it.
    index
        .record_snapshot(&snap(
            &[Mail {
                in_reply_to: Some("late"),
                references: &["late"],
                subject: "Late",
                from: "erin@example.com",
                ..mail("INBOX", 10, "early-reply", 19)
            }],
            json!({}),
        ))
        .unwrap();
    index = assert_matches_rebuild(index, dir.path());
    index
        .record_snapshot(&snap(
            &[Mail {
                subject: "Late",
                ..mail("INBOX", 11, "late", 18)
            }],
            json!({}),
        ))
        .unwrap();
    index = assert_matches_rebuild(index, dir.path());
    let late = index
        .get_thread_for_email("INBOX::11", None)
        .unwrap()
        .unwrap();
    assert_eq!(late.messages.len(), 2);

    // A flag sweep drops the root (expunged on the server) and marks a message read.
    index
        .record_snapshot(&snap(
            &[],
            json!({ "folderStats": [{ "folder": "INBOX", "strategy": "recent",
                "flagSweep": { "present": [2, 3, 4, 5, 6, 8, 10, 11], "unseen": [], "flagged": [3] } }] }),
        ))
        .unwrap();
    index = assert_matches_rebuild(index, dir.path());
    assert!(
        thread_ids(&index)
            .iter()
            .all(|(_, ids)| !ids.contains(&"INBOX::1".to_owned()))
    );

    // UIDVALIDITY changes: the folder is emptied, then refilled with one message.
    index
        .record_snapshot(&snap(
            &[mail("Archive", 9, "fresh", 17)],
            json!({ "folderStats": [{ "folder": "Archive", "uidValidity": "1", "strategy": "recent" }] }),
        ))
        .unwrap();
    index
        .record_snapshot(&snap(
            &[mail("Archive", 1, "fresh-2", 18)],
            json!({ "folderStats": [{ "folder": "Archive", "uidValidity": "2", "strategy": "recent" }] }),
        ))
        .unwrap();
    index = assert_matches_rebuild(index, dir.path());
    index.close();
}

fn conversation(index: &LocalIndexService) {
    index
        .record_snapshot(&snap(
            &[
                mail("INBOX", 1, "r", 10),
                Mail {
                    in_reply_to: Some("r"),
                    references: &["r"],
                    from: "owner@example.com",
                    ..mail("Sent", 1, "a1", 11)
                },
                Mail {
                    in_reply_to: Some("a1"),
                    references: &["r", "a1"],
                    from: "bob@example.com",
                    ..mail("INBOX", 2, "b", 12)
                },
                Mail {
                    in_reply_to: Some("r"),
                    references: &["r"],
                    from: "carol@example.com",
                    ..mail("INBOX", 3, "c", 13)
                },
            ],
            json!({ "folderStats": [{ "folder": "INBOX", "strategy": "recent" }, { "folder": "Sent", "strategy": "recent" }] }),
        ))
        .unwrap();
}

#[test]
fn the_graph_answers_parents_children_who_replied_to_whom_and_the_open_ends() {
    let dir = temp_dir();
    let index = service(dir.path());
    conversation(&index);
    let id = |v: &str| format!("<{v}@example.com>");

    let graph = index
        .get_thread_graph(Some("INBOX::2"), None)
        .unwrap()
        .unwrap();
    // The root names no parent, so the thread builder keys the thread by subject and participants.
    assert_eq!(graph.thread_id, "subject:plans::alice@example.com");
    assert_eq!(graph.focus, id("b"));
    assert_eq!(graph.roots, [id("r")]);
    assert_eq!(graph.ancestors, [id("a1"), id("r")]);
    assert!(graph.descendants.is_empty());
    assert_eq!(
        graph
            .nodes
            .iter()
            .map(|n| (n.id.clone(), n.depth))
            .collect::<Vec<_>>(),
        [(id("r"), 0), (id("a1"), 1), (id("b"), 2), (id("c"), 1)]
    );
    let replies: Vec<(String, String)> = graph
        .replies
        .iter()
        .map(|r| (r.from.clone().unwrap(), r.to.clone().unwrap()))
        .collect();
    assert_eq!(
        replies,
        [
            (
                "owner@example.com".to_owned(),
                "alice@example.com".to_owned()
            ),
            ("bob@example.com".to_owned(), "owner@example.com".to_owned()),
            (
                "carol@example.com".to_owned(),
                "alice@example.com".to_owned()
            ),
        ]
    );
    // The owner's own message is never an open end; b and c got no answer.
    assert_eq!(graph.unanswered, [id("b"), id("c")]);
    assert!(graph.nodes.iter().any(|n| n.id == id("a1") && n.outgoing));

    let by_message_id = index
        .get_thread_graph(None, Some(&id("r")))
        .unwrap()
        .unwrap();
    assert_eq!(by_message_id.focus, id("r"));
    let mut below = by_message_id.descendants.clone();
    below.sort();
    assert_eq!(below, [id("a1"), id("b"), id("c")]);

    // The graph's thread is the one the thread reads give.
    let thread = index
        .get_thread_for_email("INBOX::2", None)
        .unwrap()
        .unwrap();
    assert_eq!(thread.summary.id, graph.thread_id);
    assert_eq!(thread.messages.len(), 4);
    assert!(
        index
            .get_thread_graph(Some("INBOX::99"), None)
            .unwrap()
            .is_none()
    );
    index.close();
}
