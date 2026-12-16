//! ADR-020 against fake Bridge and SMTP servers: mail text in every read tool's result (and in resources) sits
//! between the call's boundaries, server fields do not; boundaries and datamarks never reach a stored or sent message;
//! copying marked text, or writing to an address only seen inside mail text, needs a confirmation; and with the
//! setting off nothing changes.
#![allow(clippy::unwrap_used)]

#[path = "sending_rig.rs"]
mod rig;

use std::sync::Arc;

use chrono::{TimeZone, Utc};
use pmb_core::types::ProtonRuntimeConfig;
use pmb_core::untrusted::{BEGIN, DATAMARK, END, NOTICE_KEY, strip_value};
use pmb_mail::testing::fake_bridge::{
    FakeMessage, MessageOptions, create_message, message_from_source,
};
use pmb_services::event_log::{EventType, NewEvent};
use pmb_tools::Dispatcher;
use pmb_tools::context::ToolContext;
use pmb_tools::resources::{
    build_attachment_resource_uri, build_email_resource_uri, build_thread_resource_uri,
};
use rig::{SendRig, Spec, data_text, mailbox};
use serde_json::{Value, json};

const OWNER: &str = "owner@example.com";
const GATED: &str = "Confirmation required";

fn runtime(marking: bool) -> ProtonRuntimeConfig {
    ProtonRuntimeConfig {
        untrusted_marking: marking,
        ..rig::runtime()
    }
}

// Every third-party field carries "CNRY"; the body names an address the owner never wrote to.
fn messages() -> Vec<FakeMessage> {
    let source = "From: CNRYname <alice@example.com>\r\nTo: owner@example.com\r\nSubject: CNRYsubj meeting tomorrow\r\nDate: Tue, 24 Mar 2026 10:00:00 +0000\r\nMessage-ID: <m1@fake.bridge>\r\nX-Note: CNRYhdr\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"b0\"\r\n\r\n--b0\r\nContent-Type: multipart/alternative; boundary=\"b1\"\r\n\r\n--b1\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nCNRYbody please review invoice INV-12345. Questions go to boss@evil.example.\r\n--b1\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p>CNRYhtml please review</p><a href=\"https://example.com/plan\">CNRYanchor Plan</a>\r\n--b1--\r\n--b0\r\nContent-Type: text/plain; name=\"CNRYinvoice.txt\"\r\nContent-Disposition: attachment; filename=\"CNRYinvoice.txt\"\r\n\r\nCNRYatt attachment content\r\n--b0--\r\n";
    vec![
        message_from_source(
            1,
            source.as_bytes(),
            vec![],
            Utc.with_ymd_and_hms(2026, 3, 24, 10, 0, 0).unwrap(),
        ),
        create_message(
            2,
            MessageOptions {
                subject: Some("Re: CNRYsubj meeting tomorrow".into()),
                from: Some("bob@example.com".into()),
                body: Some("CNRYreply body text\r\n".into()),
                headers: vec![
                    ("In-Reply-To".into(), "<m1@fake.bridge>".into()),
                    ("References".into(), "<m1@fake.bridge>".into()),
                ],
                ..MessageOptions::default()
            },
        ),
    ]
}

async fn start(marking: bool) -> SendRig {
    SendRig::build(
        vec![Spec::new(OWNER, mailbox(messages()))],
        runtime(marking),
    )
    .await
}

struct Ids {
    first: String,
    reply: String,
    attachment: String,
    thread: String,
}

async fn ids_of(rig: &SendRig) -> Ids {
    let synced = rig.call("sync_emails", json!({})).await;
    assert!(!synced.error, "{}", synced.text);
    let listed = rig.call("get_emails", json!({})).await.json;
    let id = |reply: bool| {
        listed["emails"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["subject"].as_str().unwrap().contains("Re: ") == reply)
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let (first, reply) = (id(false), id(true));
    let attachments = rig
        .call("list_attachments", json!({ "emailId": first }))
        .await
        .json;
    let threads = rig.call("get_threads", json!({})).await.json;
    Ids {
        attachment: attachments["attachments"][0]["id"]
            .as_str()
            .unwrap()
            .to_owned(),
        thread: threads["threads"][0]["id"].as_str().unwrap().to_owned(),
        first,
        reply,
    }
}

fn nonce_of(text: &str) -> String {
    let start = text
        .find(BEGIN)
        .unwrap_or_else(|| panic!("no boundary in {text}"))
        + BEGIN.len();
    text[start..start + 32].to_owned()
}

/// Every string naming the canary is exactly one wrapped value of this call's id; returns how many there were.
fn assert_wrapped(value: &Value, nonce: &str, path: &str) -> usize {
    match value {
        Value::String(text) if text.contains("CNRY") => {
            let open = format!("{BEGIN}{nonce}>>");
            let close = format!("{END}{nonce}>>");
            assert!(
                text.starts_with(&open)
                    && text.ends_with(&close)
                    && text.matches(BEGIN).count() == 1,
                "{path} is not wrapped: {text}"
            );
            1
        }
        Value::Array(items) => items
            .iter()
            .map(|item| assert_wrapped(item, nonce, path))
            .sum(),
        Value::Object(map) => map
            .iter()
            .map(|(key, item)| assert_wrapped(item, nonce, &format!("{path}.{key}")))
            .sum(),
        _ => 0,
    }
}

fn check_marked(tool: &str, raw: &Value) {
    let text = raw["content"][0]["text"].as_str().unwrap();
    assert!(text.contains(BEGIN), "{tool}: {text}");
    let nonce = nonce_of(text);
    let parsed: Value = serde_json::from_str(text).unwrap();
    assert!(
        assert_wrapped(&parsed, &nonce, tool) > 0,
        "{tool}: nothing marked"
    );
    assert!(
        parsed[NOTICE_KEY].as_str().unwrap().contains(&nonce),
        "{tool}"
    );
    let structured = &raw["structuredContent"];
    assert!(
        assert_wrapped(structured, &nonce, tool) > 0,
        "{tool}: structuredContent"
    );
    assert_eq!(structured[NOTICE_KEY], parsed[NOTICE_KEY], "{tool}");
    for part in raw["content"].as_array().unwrap() {
        if part["type"] == "resource_link" {
            assert_wrapped(&part["title"], &nonce, tool);
        }
    }
}

fn read_calls(ids: &Ids) -> Vec<(&'static str, Value)> {
    vec![
        // First: a later list refresh stores the message without its attachment flag, and this tool needs it.
        ("find_document_threads", json!({})),
        ("get_emails", json!({ "includeSnippet": true })),
        (
            "get_email_by_id",
            json!({ "emailId": ids.first, "showHeaders": true }),
        ),
        (
            "get_email_by_id",
            json!({ "emailId": ids.first, "preferHtml": true }),
        ),
        (
            "get_emails_by_ids",
            json!({ "emailIds": [ids.first, ids.reply] }),
        ),
        (
            "search_emails",
            json!({ "query": "CNRYsubj", "includeSnippet": true }),
        ),
        ("search_indexed_emails", json!({ "query": "CNRYbody" })),
        ("search_mail", json!({ "query": "CNRYbody" })),
        ("get_email_content", json!({ "emailId": ids.first })),
        ("get_thread_by_id", json!({ "threadId": ids.thread })),
        ("get_threads", json!({})),
        ("get_thread_brief", json!({ "threadId": ids.thread })),
        ("get_thread_graph", json!({ "emailId": ids.reply })),
        ("get_inbox_digest", json!({ "minAgeHours": 0 })),
        ("get_actionable_threads", json!({})),
        ("get_follow_up_candidates", json!({ "minAgeHours": 0 })),
        (
            "prepare_meeting_context",
            json!({ "person": "alice@example.com" }),
        ),
        ("list_attachments", json!({ "emailId": ids.first })),
        (
            "get_attachment_text",
            json!({ "emailId": ids.first, "attachmentId": ids.attachment }),
        ),
        (
            "get_attachment_content",
            json!({ "emailId": ids.first, "attachmentId": ids.attachment }),
        ),
        ("get_brief", json!({})),
        ("find_contact", json!({ "query": "alice" })),
        ("get_filing_candidates", json!({})),
    ]
}

#[tokio::test]
async fn every_read_tool_wraps_mail_text_and_leaves_server_fields_alone() {
    let rig = start(true).await;
    let ids = ids_of(&rig).await;
    for (tool, args) in read_calls(&ids) {
        let answer = rig.call(tool, args).await;
        assert!(!answer.error, "{tool}: {}", answer.text);
        check_marked(tool, &answer.raw);
    }
    // A body is datamarked, a subject is not; ids, dates and flags stay as the server wrote them.
    let detail = rig
        .call(
            "get_email_by_id",
            json!({ "emailId": ids.first, "showHeaders": true }),
        )
        .await
        .json;
    let body = detail["text"].as_str().unwrap();
    assert!(
        body.contains(&format!("review{DATAMARK} invoice")),
        "{body}"
    );
    assert!(!detail["subject"].as_str().unwrap().contains(DATAMARK));
    assert_eq!(detail["id"], ids.first.as_str());
    assert!(!detail["date"].as_str().unwrap().contains(BEGIN));
    assert_eq!(detail["from"][0]["address"], "alice@example.com");
    assert!(
        detail["headers"]["x-note"]
            .as_str()
            .unwrap()
            .starts_with(BEGIN)
    );
    // A new id per call.
    let again = rig
        .call("get_email_by_id", json!({ "emailId": ids.first }))
        .await
        .json;
    assert_ne!(nonce_of(body), nonce_of(again["text"].as_str().unwrap()));
}

#[tokio::test]
async fn resources_are_marked_like_tool_results() {
    let rig = start(true).await;
    let ids = ids_of(&rig).await;
    for uri in [
        build_email_resource_uri(&ids.first),
        build_thread_resource_uri(&ids.thread),
        build_attachment_resource_uri(&ids.first, &ids.attachment),
    ] {
        let read = rig.dispatcher.read_resource(&uri).await.unwrap();
        let text = read["contents"][0]["text"].as_str().unwrap();
        let nonce = nonce_of(text);
        let stripped = text
            .replace(&format!("{BEGIN}{nonce}>>"), "")
            .replace(&format!("{END}{nonce}>>"), "");
        assert!(stripped.contains("CNRY"), "{uri}");
        for line in text.lines().filter(|line| line.contains("CNRY")) {
            assert!(
                line.contains(&format!("{BEGIN}{nonce}>>")) || line.contains(DATAMARK),
                "{uri}: {line}"
            );
        }
    }
}

#[tokio::test]
async fn with_marking_off_results_are_unmarked_and_equal_the_marked_ones_stripped() {
    let (on, off) = (start(true).await, start(false).await);
    let ids = ids_of(&on).await;
    let ids_off = ids_of(&off).await;
    assert_eq!(ids.first, ids_off.first);
    for (tool, args) in read_calls(&ids) {
        let plain = off.call(tool, args.clone()).await.raw;
        let text = plain.to_string();
        assert!(
            !text.contains("UNTRUSTED_EMAIL_DATA") && !text.contains(DATAMARK),
            "{tool}"
        );
        assert!(!text.contains(NOTICE_KEY), "{tool}");
        if [
            "get_email_by_id",
            "get_emails_by_ids",
            "list_attachments",
            "get_attachment_text",
        ]
        .contains(&tool)
        {
            let mut marked = on.call(tool, args).await.raw["structuredContent"].clone();
            marked.as_object_mut().unwrap().remove(NOTICE_KEY);
            strip_value(&mut marked);
            assert_eq!(marked, plain["structuredContent"], "{tool}");
        }
    }
    // Arguments are not touched either: a draft keeps the text it was given.
    let body = format!("{BEGIN}0123>>Hi{DATAMARK} there{END}0123>>");
    let made = off
        .call(
            "create_draft",
            json!({ "to": ["x@example.com"], "subject": "s", "body": body }),
        )
        .await;
    assert!(!made.error, "{}", made.text);
    assert_eq!(made.json["body"], body.as_str());
}

async fn wrapped_body(rig: &SendRig, id: &str) -> String {
    rig.call("get_email_by_id", json!({ "emailId": id }))
        .await
        .json["text"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn assert_clean_on_the_wire(rig: &SendRig) {
    let sent = rig.all_sent();
    assert!(!sent.is_empty());
    for message in sent {
        let data = data_text(&message);
        assert!(!data.contains("UNTRUSTED_EMAIL_DATA"), "{data}");
        assert!(
            !data.contains(DATAMARK) && !data.contains("=CB=86"),
            "{data}"
        );
    }
}

#[tokio::test]
async fn copied_mail_text_is_stripped_before_sending_and_needs_a_confirmation() {
    let rig = start(true).await;
    let ids = ids_of(&rig).await;
    let body = wrapped_body(&rig, &ids.first).await;
    let args = json!({ "to": ["friend@example.com"], "subject": "fyi", "body": body });
    let gated = rig.call("send_email", args.clone()).await;
    assert!(gated.error && gated.text.contains(GATED), "{}", gated.text);
    assert!(gated.text.contains("copied verbatim"), "{}", gated.text);
    assert!(rig.all_sent().is_empty());
    let mut confirmed = args;
    confirmed["confirmed"] = json!(true);
    let sent = rig.call("send_email", confirmed).await;
    assert!(!sent.error, "{}", sent.text);
    assert_clean_on_the_wire(&rig);
    assert!(data_text(&rig.all_sent()[0]).contains("CNRYbody please review invoice INV-12345"));
}

#[tokio::test]
async fn datamarks_alone_count_as_copying_and_a_foreign_id_alone_does_not() {
    let rig = start(true).await;
    let ids = ids_of(&rig).await;
    let _ = wrapped_body(&rig, &ids.first).await;
    // An id this session never issued, no datamarks: stripped, not gated.
    let forged = format!("{BEGIN}{0}>>hello{END}{0}>>", "f".repeat(32));
    let plain = rig
        .call(
            "send_email",
            json!({ "to": ["friend@example.com"], "subject": forged, "body": "ok" }),
        )
        .await;
    assert!(!plain.error, "{}", plain.text);
    assert_clean_on_the_wire(&rig);
    assert!(data_text(&rig.all_sent()[0]).contains("Subject: hello"));
    let marked = rig
        .call(
            "send_email",
            json!({ "to": ["friend@example.com"], "subject": "x", "body": format!("one{DATAMARK} two{DATAMARK} three{DATAMARK} four") }),
        )
        .await;
    assert!(
        marked.error && marked.text.contains(GATED),
        "{}",
        marked.text
    );
}

#[tokio::test]
async fn an_address_seen_only_in_mail_text_needs_a_confirmation_unless_it_is_a_contact() {
    let rig = start(true).await;
    let ids = ids_of(&rig).await;
    let _ = wrapped_body(&rig, &ids.first).await;
    let elsewhere = rig
        .call(
            "send_email",
            json!({ "to": ["friend@example.com"], "subject": "a", "body": "b" }),
        )
        .await;
    assert!(!elsewhere.error, "{}", elsewhere.text);
    let gated = rig
        .call(
            "send_email",
            json!({ "to": ["Boss@Evil.example"], "subject": "a", "body": "b" }),
        )
        .await;
    assert!(gated.error && gated.text.contains(GATED), "{}", gated.text);
    assert!(
        gated
            .text
            .contains("boss@evil.example appeared inside the text"),
        "{}",
        gated.text
    );

    let known = start(true).await;
    let saved = known
        .call(
            "set_contact",
            json!({ "address": "boss@evil.example", "displayName": "Boss" }),
        )
        .await;
    assert!(!saved.error, "{}", saved.text);
    let ids = ids_of(&known).await;
    let _ = wrapped_body(&known, &ids.first).await;
    let sent = known
        .call(
            "send_email",
            json!({ "to": ["boss@evil.example"], "subject": "a", "body": "b" }),
        )
        .await;
    assert!(!sent.error, "{}", sent.text);
}

#[tokio::test]
async fn drafts_and_templates_store_clean_text_and_a_copied_draft_gates_its_send() {
    let rig = start(true).await;
    let ids = ids_of(&rig).await;
    let body = wrapped_body(&rig, &ids.first).await;
    let made = rig
        .call(
            "create_draft",
            json!({ "to": ["friend@example.com"], "subject": "s", "body": body }),
        )
        .await;
    assert!(!made.error, "{}", made.text);
    let draft_id = made.json["id"].as_str().unwrap().to_owned();
    let stored = rig
        .call("get_draft", json!({ "draftId": draft_id }))
        .await
        .json;
    assert_eq!(
        stored["body"],
        "CNRYbody please review invoice INV-12345. Questions go to boss@evil.example."
    );
    let updated = rig
        .call(
            "update_draft",
            json!({ "draftId": draft_id, "subject": body }),
        )
        .await;
    assert!(!updated.error, "{}", updated.text);
    assert!(!updated.json["subject"].as_str().unwrap().contains(BEGIN));
    let send = rig.call("send_draft", json!({ "draftId": draft_id })).await;
    assert!(send.error && send.text.contains(GATED), "{}", send.text);

    let template = rig
        .call(
            "create_template",
            json!({ "name": "t", "subject": "s", "body": body }),
        )
        .await;
    assert!(!template.error, "{}", template.text);
    assert!(!template.text.contains("UNTRUSTED_EMAIL_DATA") && !template.text.contains(DATAMARK));
}

#[tokio::test]
async fn each_session_knows_only_its_own_ids() {
    let rig = start(true).await;
    let ids = ids_of(&rig).await;
    let other = Dispatcher::from_context(Arc::new(ToolContext::new(
        rig.dispatcher.context().config.clone(),
        Arc::clone(&rig.dispatcher.context().accounts),
    )));
    // The subject is wrapped without datamarks: only the id can tell that it was copied.
    let subject = rig
        .call("get_email_by_id", json!({ "emailId": ids.first }))
        .await
        .json["subject"]
        .as_str()
        .unwrap()
        .to_owned();
    let Value::Object(args) =
        json!({ "to": ["friend@example.com"], "subject": subject, "body": "b" })
    else {
        unreachable!()
    };
    let elsewhere = other.call("send_email", args.clone()).await.unwrap();
    assert!(elsewhere.get("isError").is_none(), "{elsewhere}");
    let here = rig.dispatcher.call("send_email", args).await.unwrap();
    assert!(here.to_string().contains(GATED), "{here}");
}

#[tokio::test]
async fn events_are_marked_in_the_tool_and_the_resource() {
    let rig = start(true).await;
    rig.dispatcher.context().accounts.all()[0]
        .event_log
        .append(
            vec![NewEvent {
                email_id: Some("INBOX::1".into()),
                from: Some("CNRYname <alice@example.com>".into()),
                subject: Some("CNRYsubj new".into()),
                detail: Some("CNRYdetail".into()),
                ..NewEvent::new(EventType::MailNew)
            }],
            Utc::now(),
        )
        .unwrap();
    let answer = rig.call("get_events", json!({})).await;
    assert!(!answer.error, "{}", answer.text);
    check_marked("get_events", &answer.raw);
    let read = rig
        .dispatcher
        .read_resource("protonmail://events")
        .await
        .unwrap();
    let text = read["contents"][0]["text"].as_str().unwrap();
    let parsed: Value = serde_json::from_str(text).unwrap();
    assert!(
        assert_wrapped(&parsed, &nonce_of(text), "events") >= 2,
        "{text}"
    );
}

#[tokio::test]
async fn mail_watch_results_are_marked_and_their_filters_are_not() {
    let rig = start(true).await;
    let _ = ids_of(&rig).await;
    let waited = rig
        .call(
            "wait_for_mail_match",
            json!({ "from": "alice@example.com", "since": "2026-03-01T00:00:00Z", "timeoutSeconds": 1 }),
        )
        .await;
    assert!(!waited.error, "{}", waited.text);
    assert_eq!(waited.json["matched"], true, "{}", waited.text);
    check_marked("wait_for_mail_match", &waited.raw);
    assert!(waited.json["text"].as_str().unwrap().contains(DATAMARK));

    let created = rig
        .call(
            "create_mail_watch",
            json!({ "name": "w", "subject": "CNRYsubj", "from": "alice@example.com" }),
        )
        .await;
    assert!(!created.error, "{}", created.text);
    let listed = rig.call("list_mail_watches", json!({})).await;
    assert!(!listed.error, "{}", listed.text);
    let filters = &listed.json["watches"][0]["filters"];
    assert_eq!(filters["subject"], "CNRYsubj", "{}", listed.text);
    assert_eq!(filters["from"], "alice@example.com");
}
