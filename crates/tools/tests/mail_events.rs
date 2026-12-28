//! The Events extension over the mail watch matcher (pmb_tools::mail_events, ADR-022) against a fake Bridge:
//! events/list, events/poll cursors (start from now, replay, dedup, maxAgeMs), the verification type, errors, and the
//! events/stream loop (active, event, heartbeat, cancellation).
#![allow(clippy::unwrap_used)]

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::Utc;
use common::{Rig, inbox};
use pmb_mail::testing::fake_bridge::{FakeMessage, MessageOptions, create_message};
use pmb_tools::mail_events::{self, EventsError};
use serde_json::{Value, json};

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

async fn rig() -> Rig {
    let old = create_message(
        1,
        MessageOptions {
            subject: Some("Old".into()),
            from: Some("boss@corp.example".into()),
            ..MessageOptions::default()
        },
    );
    Rig::start(vec![("owner@example.com", inbox(vec![old]))]).await
}

async fn poll(rig: &Rig, params: Value) -> Value {
    mail_events::poll(rig.dispatcher.context(), &params)
        .await
        .unwrap()
}

#[test]
fn list_describes_both_types_with_poll_and_push_and_closed_schemas() {
    let list = mail_events::list();
    assert_eq!(list["resultType"], "complete");
    let names: Vec<&str> = list["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["email.received", "email.verification_received"]);
    for event in list["events"].as_array().unwrap() {
        assert_eq!(event["delivery"], json!(["poll", "push"]));
        assert_eq!(event["inputSchema"]["additionalProperties"], false);
        for key in ["from", "subject", "bodyText", "folder", "label", "account"] {
            assert!(event["inputSchema"]["properties"][key].is_object(), "{key}");
        }
        assert!(event["description"].as_str().unwrap().contains("untrusted"));
    }
    let verification = &list["events"][1]["payloadSchema"];
    assert!(
        verification["properties"]["codes"].is_object()
            && verification["properties"]["links"].is_object()
    );
    assert!(list["events"][0]["payloadSchema"]["properties"]["codes"].is_null());
}

/// The JSON block under "## Event types" in docs/mail-events.md is what events/list returns.
#[test]
fn the_docs_show_the_event_types_events_list_returns() {
    let doc = include_str!("../../../docs/mail-events.md");
    let block = doc
        .split("<!-- events/list -->\n```json\n")
        .nth(1)
        .and_then(|rest| rest.split("\n```").next())
        .expect("docs/mail-events.md has an events/list block");
    let documented: Value = serde_json::from_str(block).unwrap();
    let listed = mail_events::list();
    assert!(
        documented == listed,
        "docs/mail-events.md is out of date; its events/list block must be:\n{}",
        serde_json::to_string_pretty(&listed).unwrap()
    );
}

#[tokio::test]
async fn poll_starts_from_now_then_delivers_each_new_match_once() {
    let rig = rig().await;
    let args = json!({ "from": "boss@corp.example" });
    let first = poll(
        &rig,
        json!({ "name": "email.received", "arguments": args, "cursor": null }),
    )
    .await;
    assert_eq!(
        first["events"],
        json!([]),
        "null starts from now: the old mail is not replayed"
    );
    assert_eq!(first["resultType"], "complete");
    assert_eq!(
        (first["hasMore"].clone(), first["truncated"].clone()),
        (json!(false), json!(false))
    );
    assert!(first["nextPollMs"].as_u64().unwrap() >= 1000);

    let bridge = &rig.bridges[0];
    bridge.add_message("INBOX", fresh(2, "Budget", "boss@corp.example", "x"));
    bridge.add_message("INBOX", fresh(3, "Lunch", "friend@example.com", "x"));
    let second = poll(
        &rig,
        json!({ "name": "email.received", "arguments": args, "cursor": first["cursor"] }),
    )
    .await;
    let events = second["events"].as_array().unwrap();
    assert_eq!(events.len(), 1, "{second}");
    let event = &events[0];
    assert_eq!(event["name"], "email.received");
    assert_eq!(event["eventId"], event["data"]["messageId"]);
    assert_eq!(event["data"]["subject"], "Budget");
    assert_eq!(event["data"]["from"], "boss@corp.example");
    assert_eq!(event["data"]["account"], "owner@example.com");
    assert_eq!(event["data"]["folder"], "INBOX");
    assert_eq!(event["timestamp"], event["data"]["receivedAt"]);
    assert!(
        event.get("cursor").is_none(),
        "poll carries the cursor at the response level"
    );

    let third = poll(
        &rig,
        json!({ "name": "email.received", "arguments": args, "cursor": second["cursor"] }),
    )
    .await;
    assert_eq!(
        third["events"],
        json!([]),
        "a delivered message is not delivered again"
    );
    // Replaying from the earlier cursor gives the same eventId (client-side dedup).
    let again = poll(
        &rig,
        json!({ "name": "email.received", "arguments": args, "cursor": first["cursor"] }),
    )
    .await;
    assert_eq!(again["events"][0]["eventId"], event["eventId"]);
}

#[tokio::test]
async fn max_events_pages_and_max_age_truncates() {
    let rig = rig().await;
    let start = poll(
        &rig,
        json!({ "name": "email.received", "arguments": {}, "cursor": null }),
    )
    .await;
    for uid in 2..5 {
        rig.bridges[0].add_message(
            "INBOX",
            fresh(uid, &format!("Mail {uid}"), "a@example.com", "x"),
        );
    }
    let page = poll(&rig, json!({ "name": "email.received", "arguments": {}, "cursor": start["cursor"], "maxEvents": 2 })).await;
    assert_eq!(page["events"].as_array().unwrap().len(), 2);
    assert_eq!(page["hasMore"], true);
    let rest = poll(
        &rig,
        json!({ "name": "email.received", "arguments": {}, "cursor": page["cursor"] }),
    )
    .await;
    assert_eq!(rest["events"].as_array().unwrap().len(), 1);
    assert_eq!(rest["hasMore"], false);

    // A week-old cursor with maxAgeMs is moved up to now - maxAgeMs and says so.
    let stale = "m1.".to_owned()
        + &base64::Engine::encode(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD,
            json!({ "t": 1_700_000_000_000_i64, "ids": [] }).to_string(),
        );
    let bounded = poll(
        &rig,
        json!({ "name": "email.received", "arguments": {}, "cursor": stale, "maxAgeMs": 60000 }),
    )
    .await;
    assert_eq!(bounded["truncated"], true);
    assert_eq!(
        bounded["events"].as_array().unwrap().len(),
        3,
        "the last minute is replayed"
    );
}

#[tokio::test]
async fn verification_events_carry_codes_and_links_and_skip_ordinary_mail() {
    let rig = rig().await;
    let start = poll(
        &rig,
        json!({ "name": "email.verification_received", "arguments": {}, "cursor": null }),
    )
    .await;
    rig.bridges[0].add_message(
        "INBOX",
        fresh(2, "Lunch?", "friend@example.com", "Room 4021 at 12:30."),
    );
    rig.bridges[0].add_message(
        "INBOX",
        fresh(
            3,
            "Sign in",
            "no-reply@example.com",
            "Your verification code is 604217.",
        ),
    );
    let found = poll(&rig, json!({ "name": "email.verification_received", "arguments": {}, "cursor": start["cursor"] })).await;
    let events = found["events"].as_array().unwrap();
    assert_eq!(events.len(), 1, "{found}");
    assert_eq!(events[0]["data"]["codes"], json!(["604217"]));
    assert_eq!(events[0]["data"]["links"], json!([]));
    let next = poll(&rig, json!({ "name": "email.verification_received", "arguments": {}, "cursor": found["cursor"] })).await;
    assert_eq!(
        next["events"],
        json!([]),
        "the skipped ordinary mail is behind the cursor too"
    );
}

#[tokio::test]
async fn bad_requests_are_the_extension_errors() {
    let rig = rig().await;
    let ctx = rig.dispatcher.context();
    let error = |params: Value| async move { mail_events::poll(ctx, &params).await.unwrap_err() };
    let unknown =
        error(json!({ "name": "calendar.created", "arguments": {}, "cursor": null })).await;
    assert_eq!(
        (unknown.code(), unknown.data()),
        (-32023, Some(json!({ "kind": "event" })))
    );
    let bad_arg =
        error(json!({ "name": "email.received", "arguments": { "sender": "x" }, "cursor": null }))
            .await;
    assert!(
        matches!(bad_arg, EventsError::InvalidParams(ref text) if text.contains("sender")),
        "{bad_arg:?}"
    );
    let bad_cursor =
        error(json!({ "name": "email.received", "arguments": {}, "cursor": "nope" })).await;
    assert_eq!(bad_cursor.code(), -32602);
    let bad_account = error(json!({ "name": "email.received", "arguments": { "account": "x@y.example" }, "cursor": null })).await;
    assert_eq!(bad_account.code(), -32602);
}

#[tokio::test]
async fn a_stream_is_confirmed_delivers_on_arrival_beats_when_quiet_and_stops_when_cancelled() {
    let rig = rig().await;
    let ctx = rig.dispatcher.context();
    let params = json!({ "name": "email.received", "arguments": { "from": "boss@corp.example" }, "cursor": null });
    let sub = mail_events::subscription(ctx, &params).unwrap();
    let (from, skipped) = mail_events::start(&params["cursor"], &params["maxAgeMs"]).unwrap();
    let sent: Arc<Mutex<Vec<(String, Value)>>> = Arc::default();
    let sink = sent.clone();
    let send = move |method: &'static str, params: Value| {
        sink.lock().unwrap().push((method.to_owned(), params));
        async { Ok(()) }
    };
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let beat = mail_events::heartbeat(&json!(5000));
    let streaming = mail_events::stream(ctx, sub, from, skipped, beat, send, async {
        let _ = stopped.await;
    });
    let methods = || -> Vec<String> {
        sent.lock()
            .unwrap()
            .iter()
            .map(|(m, _)| m.clone())
            .collect()
    };
    let driving = async {
        let wait_for = |method: &'static str| {
            let methods = &methods;
            async move {
                for _ in 0..600 {
                    if methods().iter().any(|m| m == method) {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                panic!("no {method}: {:?}", methods());
            }
        };
        wait_for("notifications/events/active").await;
        rig.bridges[0].add_message("INBOX", fresh(2, "Budget", "boss@corp.example", "x"));
        wait_for("notifications/events/event").await;
        wait_for("notifications/events/heartbeat").await;
        stop.send(()).unwrap();
    };
    tokio::join!(streaming, driving);
    let sent = sent.lock().unwrap().clone();
    assert_eq!(sent[0].0, "notifications/events/active");
    assert_eq!(sent[0].1["heartbeatMs"], 5000);
    assert_eq!(sent[0].1["truncated"], false);
    let (_, event) = sent
        .iter()
        .find(|(m, _)| m == "notifications/events/event")
        .unwrap();
    assert_eq!(event["data"]["subject"], "Budget");
    assert!(event["cursor"].as_str().unwrap().starts_with("m1."));
    let (_, beat) = sent
        .iter()
        .find(|(m, _)| m == "notifications/events/heartbeat")
        .unwrap();
    assert!(beat["cursor"].is_string());
    assert_eq!(
        sent.iter()
            .filter(|(m, _)| m == "notifications/events/event")
            .count(),
        1
    );
    assert!(!sent.iter().any(|(m, _)| m == "notifications/events/error"));
}

/// ADR-020: events/poll and events/stream skip the tool layer, so their payloads carry the marking themselves.
#[tokio::test]
async fn with_untrusted_marking_poll_and_stream_payloads_are_marked() {
    use pmb_core::untrusted::{BEGIN, END};
    let marked = |text: &Value| {
        let text = text.as_str().unwrap();
        text.starts_with(BEGIN) && text.ends_with(">>") && text.contains(END)
    };
    let rig = Rig::start_with(
        vec![("owner@example.com", inbox(Vec::new()))],
        pmb_core::types::ProtonRuntimeConfig {
            untrusted_marking: true,
            ..common::runtime()
        },
    )
    .await;
    let start = poll(
        &rig,
        json!({ "name": "email.verification_received", "arguments": {}, "cursor": null }),
    )
    .await;
    rig.bridges[0].add_message(
        "INBOX",
        create_message(
            2,
            MessageOptions {
                subject: Some("Sign in".into()),
                from: Some("no-reply@example.com".into()),
                body: Some("Your verification code is 604217.".into()),
                html: Some(
                    "<p>Your verification code is 604217.</p><a href=\"https://example.com/login?t=1\">Sign in now</a>"
                        .into(),
                ),
                date: Some(Utc::now()),
                ..MessageOptions::default()
            },
        ),
    );
    let found = poll(&rig, json!({ "name": "email.verification_received", "arguments": {}, "cursor": start["cursor"] })).await;
    let data = &found["events"][0]["data"];
    assert!(
        marked(&data["subject"]) && marked(&data["fromName"]),
        "{data}"
    );
    assert_eq!(data["from"], "no-reply@example.com");
    assert_eq!(data["codes"], json!(["604217"]));
    let links = data["links"].as_array().unwrap();
    assert!(!links.is_empty(), "{data}");
    for link in links {
        assert!(marked(&link["text"]), "{link}");
        assert!(
            link["href"].as_str().unwrap().starts_with("https://"),
            "{link}"
        );
    }

    let ctx = rig.dispatcher.context();
    let params = json!({ "name": "email.received", "arguments": { "from": "boss@corp.example" }, "cursor": null });
    let sub = mail_events::subscription(ctx, &params).unwrap();
    let (from, skipped) = mail_events::start(&params["cursor"], &params["maxAgeMs"]).unwrap();
    let sent: Arc<Mutex<Vec<(String, Value)>>> = Arc::default();
    let sink = sent.clone();
    let send = move |method: &'static str, params: Value| {
        sink.lock().unwrap().push((method.to_owned(), params));
        async { Ok(()) }
    };
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let streaming = mail_events::stream(
        ctx,
        sub,
        from,
        skipped,
        mail_events::heartbeat(&json!(5000)),
        send,
        async {
            let _ = stopped.await;
        },
    );
    let has = |method: &str| sent.lock().unwrap().iter().any(|(m, _)| m == method);
    let driving = async {
        while !has("notifications/events/active") {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        rig.bridges[0].add_message("INBOX", fresh(3, "Budget", "boss@corp.example", "x"));
        for _ in 0..600 {
            if has("notifications/events/event") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        stop.send(()).unwrap();
    };
    tokio::join!(streaming, driving);
    let sent = sent.lock().unwrap().clone();
    let (_, event) = sent
        .iter()
        .find(|(m, _)| m == "notifications/events/event")
        .expect("an event was streamed");
    assert!(marked(&event["data"]["subject"]), "{event}");
    assert_eq!(event["data"]["from"], "boss@corp.example");
}

#[tokio::test]
async fn poll_answers_while_the_sync_is_stuck_and_keeps_the_cursor() {
    let rig = rig().await;
    let first = poll(&rig, json!({ "name": "email.received", "cursor": null })).await;
    let bridge = &rig.bridges[0];
    bridge.add_message("INBOX", fresh(2, "Budget", "boss@corp.example", "x"));
    bridge.delay_next("STATUS", 15_000);
    bridge.delay_next("SELECT", 15_000);
    bridge.delay_next("EXAMINE", 15_000);

    let started = std::time::Instant::now();
    let stuck = poll(
        &rig,
        json!({ "name": "email.received", "cursor": first["cursor"] }),
    )
    .await;
    assert!(
        started.elapsed() < std::time::Duration::from_secs(14),
        "{stuck}"
    );
    assert_eq!(stuck["events"], json!([]));
    assert_eq!(stuck["cursor"], first["cursor"]);
}
