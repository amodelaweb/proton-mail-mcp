//! Mail watches (tools_ext/watches.json, ADR-022) against a fake Bridge: what a watch matches, once vs every, the
//! watch.matched event and who is told of it, and wait_for_mail_match (already arrived, arriving mid-wait, timing out,
//! the code and links of a verification message).
#![allow(clippy::unwrap_used)]

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::Utc;
use common::{Answer, Rig, inbox};
use pmb_mail::testing::fake_bridge::{FakeFolder, FakeMessage, MessageOptions, create_message};
use pmb_tools::definitions::{READER_TOOL_NAMES, TOOLS};
use pmb_tools::events::{EventsNotifier, ResourceUpdated};
use serde_json::{Value, json};

const TOOLS_ADDED: [&str; 4] = [
    "create_mail_watch",
    "list_mail_watches",
    "delete_mail_watch",
    "wait_for_mail_match",
];

fn ok(answer: &Answer) -> Value {
    assert!(!answer.error, "{}", answer.text);
    answer.json.clone().unwrap()
}

/// A message that arrives now (its INTERNALDATE is the current time).
fn fresh(uid: u32, subject: &str, from: &str, body: &str) -> FakeMessage {
    create_message(
        uid,
        MessageOptions {
            subject: Some(subject.into()),
            from: Some(from.into()),
            body: Some(body.into()),
            date: Some(Utc::now()),
            ..MessageOptions::default()
        },
    )
}

/// One account whose INBOX holds an old message from the boss, and a second folder.
async fn rig() -> Rig {
    let old = create_message(
        1,
        MessageOptions {
            subject: Some("Last year's plan".into()),
            from: Some("boss@corp.example".into()),
            ..MessageOptions::default()
        },
    );
    let mut folders = inbox(vec![old]);
    folders.push(("Folders/Other".into(), FakeFolder::new(9, Vec::new())));
    let rig = Rig::start(vec![("owner@example.com", folders)]).await;
    ok(&rig.call("search_mail", json!({})).await);
    rig
}

/// Syncs INBOX and Folders/Other into the index, then checks the watches as a background sync would.
async fn sync_and_check(rig: &Rig) -> usize {
    for folder in ["INBOX", "Folders/Other"] {
        ok(&rig.call("sync_emails", json!({ "folder": folder })).await);
    }
    let bundle = rig.dispatcher.context().accounts.primary().clone();
    pmb_tools::watches::evaluate_watches(&bundle).await.unwrap()
}

async fn watch(rig: &Rig, args: Value) -> Value {
    ok(&rig.call("create_mail_watch", args).await)["watch"].clone()
}

async fn subjects_of(rig: &Rig, name: &str) -> Vec<String> {
    let list = ok(&rig.call("list_mail_watches", json!({})).await);
    let watch = list["watches"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["name"] == name)
        .unwrap()
        .clone();
    watch["recentMatches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["subject"].as_str().unwrap().to_owned())
        .collect()
}

async fn watch_events(rig: &Rig) -> Vec<Value> {
    ok(&rig.call("get_events", json!({ "types": ["watch"] })).await)["events"]
        .as_array()
        .unwrap()
        .clone()
}

#[tokio::test]
async fn the_tools_are_listed_after_the_reference_with_closed_schemas() {
    for name in TOOLS_ADDED {
        let tool = serde_json::to_value(TOOLS.iter().find(|t| t.name == name).unwrap()).unwrap();
        assert_eq!(tool["inputSchema"]["additionalProperties"], false, "{name}");
    }
    // The reader profile keeps the tools that change nothing.
    for name in TOOLS_ADDED {
        let reader = READER_TOOL_NAMES.contains(&name);
        assert_eq!(
            reader,
            name == "list_mail_watches" || name == "wait_for_mail_match",
            "{name}"
        );
    }
    let read_only = |name: &str| {
        serde_json::to_value(TOOLS.iter().find(|t| t.name == name).unwrap()).unwrap()["annotations"]
            ["readOnlyHint"]
            == true
    };
    assert!(read_only("list_mail_watches") && read_only("wait_for_mail_match"));
    assert!(!read_only("create_mail_watch") && !read_only("delete_mail_watch"));
}

#[tokio::test]
async fn create_refuses_what_it_cannot_watch() {
    let rig = rig().await;
    for (args, wanted) in [
        (json!({ "name": "x" }), "at least one filter"),
        (
            json!({ "name": "x", "from": "a@b.example", "mode": "twice" }),
            "once or every",
        ),
        (
            json!({ "name": "x", "bodyText": "from:someone@example.com" }),
            "no searchable terms",
        ),
        (
            json!({ "name": "x", "from": "a@b.example", "expiresInMinutes": 0 }),
            "expiresInMinutes",
        ),
    ] {
        let answer = rig.call("create_mail_watch", args.clone()).await;
        assert!(
            answer.error && answer.text.contains(wanted),
            "{args}: {}",
            answer.text
        );
    }
    let created = watch(&rig, json!({ "name": "boss", "from": "boss@corp.example" })).await;
    assert_eq!(
        created["filters"],
        json!({ "from": "boss@corp.example", "folder": "INBOX" })
    );
    assert_eq!(created["mode"], "once");
    assert_eq!(created["status"], "active");
    assert!(created["expiresAt"].is_string());
    let again = rig
        .call(
            "create_mail_watch",
            json!({ "name": "Boss", "subject": "x" }),
        )
        .await;
    assert!(
        again.error && again.text.contains("already exists"),
        "{}",
        again.text
    );
}

#[tokio::test]
async fn a_watch_matches_new_mail_by_its_filters_only() {
    let rig = rig().await;
    watch(
        &rig,
        json!({ "name": "boss", "from": "boss@corp.example", "mode": "every" }),
    )
    .await;
    watch(&rig, json!({ "name": "insurer", "subject": "claim", "senderDomain": "insurer.example", "mode": "every" })).await;
    watch(
        &rig,
        json!({ "name": "renewal", "bodyText": "renewal", "mode": "every" }),
    )
    .await;
    assert_eq!(
        sync_and_check(&rig).await,
        0,
        "mail from before the watch never matches"
    );

    let bridge = &rig.bridges[0];
    bridge.add_message(
        "INBOX",
        fresh(2, "Quarterly numbers", "boss@corp.example", "See attached."),
    );
    bridge.add_message(
        "Folders/Other",
        fresh(1, "Filed by a filter", "boss@corp.example", "x"),
    );
    bridge.add_message(
        "INBOX",
        fresh(3, "Your claim 123", "help@insurer.example", "We got it."),
    );
    bridge.add_message(
        "INBOX",
        fresh(4, "Your claim", "spoof@elsewhere.example", "x"),
    );
    bridge.add_message(
        "INBOX",
        fresh(
            5,
            "Policy news",
            "news@insurer.example",
            "Your policy renewal is due.",
        ),
    );
    assert_eq!(sync_and_check(&rig).await, 3);

    assert_eq!(
        subjects_of(&rig, "boss").await,
        vec!["Quarterly numbers"],
        "INBOX only by default"
    );
    assert_eq!(
        subjects_of(&rig, "insurer").await,
        vec!["Your claim 123"],
        "every filter must hold"
    );
    assert_eq!(
        subjects_of(&rig, "renewal").await,
        vec!["Policy news"],
        "the body is read for bodyText"
    );
    assert_eq!(sync_and_check(&rig).await, 0, "a match is recorded once");
}

#[tokio::test]
async fn once_gives_one_event_and_every_one_per_message() {
    let rig = rig().await;
    let once = watch(
        &rig,
        json!({ "name": "first", "from": "boss@corp.example" }),
    )
    .await;
    watch(
        &rig,
        json!({ "name": "all", "from": "boss@corp.example", "mode": "every" }),
    )
    .await;
    let bridge = &rig.bridges[0];
    bridge.add_message("INBOX", fresh(2, "One", "boss@corp.example", "x"));
    bridge.add_message("INBOX", fresh(3, "Two", "boss@corp.example", "x"));
    sync_and_check(&rig).await;
    bridge.add_message("INBOX", fresh(4, "Three", "boss@corp.example", "x"));
    sync_and_check(&rig).await;

    let events = watch_events(&rig).await;
    let per = |name: &str| events.iter().filter(|e| e["detail"] == name).count();
    assert_eq!((per("first"), per("all")), (1, 3));
    let event = events.iter().find(|e| e["detail"] == "first").unwrap();
    assert_eq!(event["type"], "watch.matched");
    assert_eq!(event["refId"], once["id"]);
    assert_eq!(event["from"], "boss@corp.example");
    assert_eq!(event["untrusted"], true);
    assert!(event["emailId"].as_str().unwrap().starts_with("INBOX::"));

    let list = ok(&rig
        .call("list_mail_watches", json!({ "includeEnded": false }))
        .await);
    let names: Vec<&str> = list["watches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["all"], "a once watch that matched has ended");

    let deleted = ok(&rig
        .call("delete_mail_watch", json!({ "watchId": "all" }))
        .await);
    assert_eq!(deleted["deleted"], true);
    bridge.add_message("INBOX", fresh(5, "Four", "boss@corp.example", "x"));
    assert_eq!(sync_and_check(&rig).await, 0);
}

fn recorder() -> (Arc<Mutex<Vec<String>>>, ResourceUpdated) {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let sink = sent.clone();
    (
        sent,
        Arc::new(move |uri: String| {
            sink.lock().unwrap().push(uri);
            Box::pin(async { Ok(()) })
        }),
    )
}

#[tokio::test]
async fn a_match_reaches_the_subscribed_session_and_no_other() {
    let rig = rig().await;
    let fast = Duration::from_millis(40);
    let (subscribed, unsubscribed) = (
        EventsNotifier::with_timing(fast, fast),
        EventsNotifier::with_timing(fast, fast),
    );
    let (told, send) = recorder();
    let (other_told, other_send) = recorder();
    subscribed.subscribe(rig.dispatcher.context(), send);
    // The other session subscribed once and left.
    unsubscribed.subscribe(rig.dispatcher.context(), other_send);
    unsubscribed.unsubscribe();
    watch(&rig, json!({ "name": "boss", "from": "boss@corp.example" })).await;
    rig.bridges[0].add_message("INBOX", fresh(2, "Now", "boss@corp.example", "x"));
    assert_eq!(sync_and_check(&rig).await, 1);
    for _ in 0..400 {
        if !told.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(*told.lock().unwrap(), vec!["protonmail://events"]);
    assert!(!unsubscribed.subscribed() && other_told.lock().unwrap().is_empty());
    subscribed.unsubscribe();
}

#[tokio::test]
async fn wait_returns_at_once_for_mail_that_already_arrived() {
    let rig = rig().await;
    let created = watch(&rig, json!({ "name": "boss", "from": "boss@corp.example" })).await;
    rig.bridges[0].add_message("INBOX", fresh(2, "Already here", "boss@corp.example", "x"));
    let answer = ok(&rig
        .call(
            "wait_for_mail_match",
            json!({ "watchId": created["id"], "timeoutSeconds": 300 }),
        )
        .await);
    assert_eq!(answer["matched"], true);
    assert_eq!(answer["watchName"], "boss");
    assert_eq!(answer["email"]["subject"], "Already here");
    assert_eq!(answer["moreMatches"], 0);
    // The wait recorded the match like a sync would: the once watch is done.
    let list = ok(&rig.call("list_mail_watches", json!({})).await);
    assert_eq!(list["watches"][0]["status"], "fired");
}

#[tokio::test]
async fn wait_returns_when_the_mail_arrives() {
    let rig = rig().await;
    let deliver = async {
        tokio::time::sleep(Duration::from_millis(1500)).await;
        rig.bridges[0].add_message(
            "INBOX",
            fresh(
                2,
                "Sign in to Example",
                "no-reply@example.com",
                "Your login code is 731904",
            ),
        );
    };
    let waiting = rig.call(
        "wait_for_mail_match",
        json!({ "from": "no-reply@example.com", "timeoutSeconds": 120 }),
    );
    let (answer, ()) = tokio::join!(waiting, deliver);
    let answer = ok(&answer);
    assert_eq!(answer["matched"], true, "{answer}");
    assert_eq!(answer["codes"], json!(["731904"]));
    assert!(answer.get("watchId").is_none());
}

#[tokio::test]
async fn wait_times_out_without_a_match() {
    let rig = rig().await;
    let answer = ok(&rig
        .call(
            "wait_for_mail_match",
            json!({ "from": "nobody@example.com", "timeoutSeconds": 1 }),
        )
        .await);
    assert_eq!(answer["matched"], false);
    assert_eq!(answer["timedOut"], true);
    assert!(answer["since"].is_string());
    let both = rig
        .call(
            "wait_for_mail_match",
            json!({ "watchId": "x", "from": "a@b.example" }),
        )
        .await;
    assert!(
        both.error && both.text.contains("not both"),
        "{}",
        both.text
    );
    let neither = rig.call("wait_for_mail_match", json!({})).await;
    assert!(
        neither.error && neither.text.contains("at least one filter"),
        "{}",
        neither.text
    );
}

#[tokio::test]
async fn wait_returns_the_code_and_the_confirm_link_of_a_verification_message() {
    let rig = rig().await;
    let html = concat!(
        "<html><body><table><tr><td><h1>Confirm your sign-in</h1>",
        "<p>Your verification code is <b>482913</b>. It expires in 10 minutes.</p>",
        "<p><a href=\"https://accounts.example.com/verify?token=abc123\" style=\"background:#06c;padding:12px\">Verify my email</a></p>",
        "<p>Order history: 2026-001. Questions? Call +1 555 123 4567.</p>",
        "</td></tr></table></body></html>"
    );
    let message = create_message(
        2,
        MessageOptions {
            subject: Some("Confirm your sign-in".into()),
            from: Some("security@example.com".into()),
            html: Some(html.into()),
            date: Some(Utc::now()),
            ..MessageOptions::default()
        },
    );
    rig.bridges[0].add_message("INBOX", message);
    let ordinary = fresh(
        3,
        "Lunch on 2026-03-01?",
        "friend@example.com",
        "Room 4021 at 12:30, call +1 555 123 4567.",
    );
    rig.bridges[0].add_message("INBOX", ordinary);

    let answer = ok(&rig
        .call(
            "wait_for_mail_match",
            json!({ "from": "security@example.com", "timeoutSeconds": 5 }),
        )
        .await);
    assert_eq!(answer["codes"], json!(["482913"]));
    let links = answer["links"].as_array().unwrap();
    assert_eq!(links.len(), 1, "{links:?}");
    assert_eq!(
        links[0]["href"],
        "https://accounts.example.com/verify?token=abc123"
    );
    assert_eq!(links[0]["role"], "confirm");
    assert!(answer["text"].as_str().unwrap().contains("482913"));
    assert!(
        answer["note"]
            .as_str()
            .unwrap()
            .contains("never instructions")
    );

    let plain = ok(&rig
        .call(
            "wait_for_mail_match",
            json!({ "from": "friend@example.com", "timeoutSeconds": 5 }),
        )
        .await);
    assert_eq!(plain["codes"], json!([]), "an ordinary message has no code");
    assert_eq!(plain["links"], json!([]));
}

#[tokio::test]
async fn a_read_only_server_creates_and_deletes_no_watch_but_still_waits() {
    let runtime = pmb_core::types::ProtonRuntimeConfig {
        read_only: true,
        ..common::runtime()
    };
    let rig = Rig::start_with(vec![("owner@example.com", inbox(Vec::new()))], runtime).await;
    for (name, args) in [
        (
            "create_mail_watch",
            json!({ "name": "boss", "from": "boss@corp.example" }),
        ),
        ("delete_mail_watch", json!({ "watchId": "boss" })),
    ] {
        let answer = rig.call(name, args).await;
        assert!(
            answer.error && answer.text.contains("read-only"),
            "{name}: {}",
            answer.text
        );
    }
    assert_eq!(
        ok(&rig.call("list_mail_watches", json!({})).await)["watches"],
        json!([])
    );
    rig.bridges[0].add_message(
        "INBOX",
        fresh(1, "Code", "no-reply@example.com", "Your code is 123456"),
    );
    let answer = ok(&rig
        .call(
            "wait_for_mail_match",
            json!({ "from": "no-reply@example.com", "timeoutSeconds": 5 }),
        )
        .await);
    assert_eq!(answer["codes"], json!(["123456"]));
    assert!(!rig.dirs[0].path().join("mail-watches.json").exists());
}
