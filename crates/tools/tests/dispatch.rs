//! The wrapper chain (reference test/all-tools-dispatch, tool-errors, argument-coercion, handler-arguments-declared,
//! multi-account-routing, multi-account-server-dispatch resources) and the account manager.
#![allow(clippy::unwrap_used)]

mod common;

use std::time::Duration;

use common::{CLOSED_PORT, Rig, account, call, config, inbox, message, runtime};
use pmb_tools::account_manager::{AccountManager, AccountManagerError};
use pmb_tools::definitions::TOOLS;
use pmb_tools::{Args, Dispatcher};
use serde_json::{Value, json};

const PORTED: [&str; 33] = [
    "get_folders",
    "sync_folders",
    "create_folder",
    "rename_folder",
    "delete_folder",
    "create_label",
    "rename_label",
    "delete_label",
    "folder_stats",
    "empty_folder",
    "get_labels",
    "count_messages",
    "get_emails",
    "get_email_by_id",
    "get_emails_by_ids",
    "search_emails",
    "search_indexed_emails",
    "get_threads",
    "get_actionable_threads",
    "get_inbox_digest",
    "get_follow_up_candidates",
    "find_document_threads",
    "prepare_meeting_context",
    "get_thread_brief",
    "get_thread_by_id",
    "top_senders",
    "get_email_stats",
    "get_email_analytics",
    "get_contacts",
    "get_volume_trends",
    "export_email",
    "import_email",
    "get_unsubscribe_info",
];

/// A value for an argument, made from its schema (the reference test's `sample`).
fn sample(name: &str, schema: &Value) -> Value {
    if let Some(first) = schema
        .get("enum")
        .and_then(Value::as_array)
        .and_then(|e| e.first())
    {
        return first.clone();
    }
    match schema.get("type").and_then(Value::as_str) {
        Some("string") => {
            let lower = name.to_lowercase();
            if ["email", "address", "from", "replyto"]
                .iter()
                .any(|n| lower.contains(n))
                || ["to", "cc", "bcc"].contains(&name)
            {
                json!("someone@example.com")
            } else if lower.ends_with("id") {
                json!("INBOX::1")
            } else if ["date", "since", "before", "wakeat"]
                .iter()
                .any(|n| lower.contains(n))
            {
                json!("2026-01-01T00:00:00Z")
            } else {
                json!("test")
            }
        }
        Some("number" | "integer") => json!(1),
        Some("boolean") => json!(false),
        Some("array") => schema
            .get("items")
            .map_or(json!([]), |items| json!([sample(name, items)])),
        Some("object") => json!({}),
        _ => json!("test"),
    }
}

fn arguments_for(tool: &rmcp::model::Tool) -> Args {
    let mut args = Args::new();
    if let Some(properties) = tool
        .input_schema
        .get("properties")
        .and_then(Value::as_object)
    {
        for (name, schema) in properties {
            if name == "account" || name == "outputPath" {
                continue;
            }
            args.insert(name.clone(), sample(name, schema));
        }
    }
    args
}

async fn every_tool_answers(addresses: &[&str]) {
    let dirs: Vec<tempfile::TempDir> = addresses
        .iter()
        .map(|_| tempfile::tempdir().unwrap())
        .collect();
    let accounts = addresses
        .iter()
        .zip(&dirs)
        .map(|(address, dir)| account(address, CLOSED_PORT, &dir.path().display().to_string()))
        .collect();
    let dispatcher = Dispatcher::new(config(accounts, runtime())).unwrap();
    for tool in TOOLS.iter() {
        let name = tool.name.to_string();
        let outcome = tokio::time::timeout(
            Duration::from_secs(60),
            dispatcher.call(&name, arguments_for(tool)),
        )
        .await
        .unwrap_or_else(|_| panic!("{name} hung"));
        match outcome {
            Ok(result) => {
                assert!(result["content"].is_array(), "{name}: {result}");
                let text = result["content"][0]["text"].as_str().unwrap_or("");
                assert!(!text.contains("panicked"), "{name}: {text}");
            }
            Err(error) => {
                // Only a tool no module answers yet is a protocol error (see docs/TOOLS-PLAN.md).
                assert!(!PORTED.contains(&name.as_str()), "{name}: {error:?}");
                assert_eq!(error.message, format!("Unknown tool: {name}"));
            }
        }
    }
}

#[tokio::test]
async fn every_tool_answers_without_crashing_one_account() {
    every_tool_answers(&["owner@example.com"]).await;
}

#[tokio::test]
async fn every_tool_answers_without_crashing_two_accounts() {
    every_tool_answers(&["owner@example.com", "second1@example.com"]).await;
}

#[tokio::test]
async fn an_unknown_tool_is_a_protocol_error_and_a_failure_is_an_error_result() {
    let rig = Rig::start(vec![("owner@example.com", inbox(vec![]))]).await;
    let unknown = rig
        .dispatcher
        .call("no_such_tool", Args::new())
        .await
        .unwrap_err();
    assert_eq!(unknown.code, -32602);
    assert_eq!(unknown.message, "Unknown tool: no_such_tool");
    // An argument problem, a policy refusal and a missing message all come back as isError results.
    for (name, args, text) in [
        (
            "get_email_by_id",
            json!({}),
            "emailId must be a non-empty string.",
        ),
        (
            "get_emails",
            json!({ "limit": "lots" }),
            "Expected a number but got \"lots\".",
        ),
        (
            "empty_folder",
            json!({ "folder": "INBOX" }),
            "empty_folder is disabled. Set PROTONMAIL_ALLOW_EMPTY_FOLDER=true to enable.",
        ),
    ] {
        let answer = rig.call(name, args).await;
        assert!(answer.error, "{name}");
        assert_eq!(answer.text, text);
        assert_eq!(answer.raw["isError"], true);
    }
    let missing = rig
        .call("get_email_by_id", json!({ "emailId": "INBOX::42::1" }))
        .await;
    assert!(missing.error);
    assert!(!missing.text.is_empty());
}

#[tokio::test]
async fn a_failed_connection_says_what_to_do() {
    let dir = tempfile::tempdir().unwrap();
    let dispatcher = Dispatcher::new(config(
        vec![account(
            "owner@example.com",
            CLOSED_PORT,
            &dir.path().display().to_string(),
        )],
        runtime(),
    ))
    .unwrap();
    let answer = call(&dispatcher, "get_folders", json!({})).await;
    assert!(answer.error);
    assert!(
        answer
            .text
            .starts_with("Could not connect to Proton Bridge."),
        "{}",
        answer.text
    );

    // Wrong password.
    let bridge = common::bridge("owner@example.com", inbox(vec![])).await;
    let mut wrong = account(
        "owner@example.com",
        bridge.port,
        &dir.path().display().to_string(),
    );
    wrong.imap.password = "nope".into();
    let dispatcher = Dispatcher::new(config(vec![wrong], runtime())).unwrap();
    let answer = call(&dispatcher, "get_folders", json!({})).await;
    assert!(
        answer.text.starts_with("IMAP authentication failed."),
        "{}",
        answer.text
    );
}

#[tokio::test]
async fn arguments_a_tool_does_not_declare_are_named_in_a_note() {
    let rig = Rig::start(vec![(
        "owner@example.com",
        inbox(vec![message(1, "a", "x@y.com")]),
    )])
    .await;
    let answer = rig
        .call("get_folders", json!({ "folder": "INBOX", "bogus": 1 }))
        .await;
    assert!(!answer.error);
    let parts = answer.raw["content"].as_array().unwrap();
    let note = parts.last().unwrap()["text"].as_str().unwrap();
    assert_eq!(
        note,
        "Note: get_folders does not accept \"folder\", \"bogus\"; ignored. It accepts: account."
    );
    // The note is added to error results too.
    let failed = rig.call("get_email_by_id", json!({ "zzz": true })).await;
    assert!(
        failed
            .text
            .contains("Note: get_email_by_id does not accept \"zzz\""),
        "{}",
        failed.text
    );
}

#[tokio::test]
async fn every_declared_argument_of_a_ported_tool_exists_in_its_schema() {
    // The handlers read only arguments their schema declares (handler-arguments-declared): the account argument in
    // particular, on every multi-account tool.
    for name in PORTED {
        let tool = TOOLS.iter().find(|tool| tool.name == name).unwrap();
        let properties = tool
            .input_schema
            .get("properties")
            .and_then(Value::as_object)
            .unwrap();
        let needs_account = ![
            "get_email_by_id",
            "get_emails_by_ids",
            "get_thread_brief",
            "get_thread_by_id",
            "export_email",
            "get_unsubscribe_info",
            "create_label",
            "rename_label",
            "delete_label",
        ]
        .contains(&name);
        assert_eq!(properties.contains_key("account"), needs_account, "{name}");
    }
}

#[tokio::test]
async fn resources_list_every_account_with_prefixed_ids_and_read_back() {
    let rig = Rig::start(vec![
        (
            "owner@example.com",
            inbox(vec![message(1, "Primary", "a@x.com")]),
        ),
        (
            "work@example.com",
            inbox(vec![message(1, "Work", "b@x.com")]),
        ),
    ])
    .await;
    rig.call("search_indexed_emails", json!({})).await;
    let work = &rig.dispatcher.context().accounts.all()[1];
    work.drafts
        .create_draft(pmb_services::draft_store::CreateDraftInput {
            to: vec!["c@x.com".into()],
            subject: "Draft subject".into(),
            body: "Draft body".into(),
            ..Default::default()
        })
        .unwrap();
    let resources = rig.dispatcher.list_resources().await.unwrap();
    let draft = resources
        .iter()
        .find(|r| r["title"] == "Draft subject")
        .unwrap();
    assert!(
        draft["uri"]
            .as_str()
            .unwrap()
            .starts_with("protonmail://draft/work-example-com%3A%3A")
    );
    let read = rig
        .dispatcher
        .read_resource(draft["uri"].as_str().unwrap())
        .await
        .unwrap();
    assert!(
        read["contents"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Draft body")
    );
    let email = resources
        .iter()
        .find(|r| r["title"] == "Work" && r["mimeType"] == "message/rfc822")
        .unwrap();
    let read = rig
        .dispatcher
        .read_resource(email["uri"].as_str().unwrap())
        .await
        .unwrap();
    assert!(
        read["contents"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("# Work")
    );
    let thread = resources
        .iter()
        .find(|r| {
            r["uri"]
                .as_str()
                .unwrap()
                .starts_with("protonmail://thread/")
        })
        .unwrap();
    assert!(
        rig.dispatcher
            .read_resource(thread["uri"].as_str().unwrap())
            .await
            .is_ok()
    );
    let error = rig
        .dispatcher
        .read_resource("protonmail://nope/x")
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Unsupported resource URI: protonmail://nope/x"
    );
}

#[tokio::test]
async fn ids_route_to_their_account_and_unknown_prefixes_stay_on_the_primary() {
    let rig = Rig::start(vec![
        ("owner@example.com", inbox(vec![])),
        ("work@example.com", inbox(vec![])),
    ])
    .await;
    let ctx = rig.dispatcher.context();
    let (bundle, rest) = ctx
        .resolve_account_for_email_id("work-example-com::INBOX::1::1")
        .unwrap();
    assert_eq!(
        (bundle.account.slug.as_str(), rest.as_str()),
        ("work-example-com", "INBOX::1::1")
    );
    let (bundle, rest) = ctx.resolve_account_for_email_id("INBOX::1::1").unwrap();
    assert_eq!(
        (bundle.account.slug.as_str(), rest.as_str()),
        ("owner-example-com", "INBOX::1::1")
    );
    let (bundle, rest) = ctx.resolve_account_for_email_id("ghost::INBOX::1").unwrap();
    assert_eq!(
        (bundle.account.slug.as_str(), rest.as_str()),
        ("owner-example-com", "ghost::INBOX::1")
    );
    assert_eq!(
        ctx.accounts
            .by_slug_or_primary(Some("ghost"))
            .unwrap_err()
            .to_string(),
        "Unknown account \"ghost\"."
    );
    assert_eq!(
        ctx.prefixed_id_for(&ctx.accounts.all()[1], "INBOX::1"),
        "work-example-com::INBOX::1"
    );
    assert_eq!(ctx.prefixed_id_for(ctx.primary(), "INBOX::1"), "INBOX::1");
}

#[tokio::test]
async fn the_account_manager_refuses_no_accounts_and_duplicate_slugs() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().display().to_string();
    let mut empty = config(vec![account("a@x.com", CLOSED_PORT, &path)], runtime());
    empty.accounts.clear();
    assert!(matches!(
        AccountManager::new(&empty),
        Err(AccountManagerError::NoAccounts)
    ));
    let twice = config(
        vec![
            account("a@x.com", CLOSED_PORT, &path),
            account("a@x.com", CLOSED_PORT, &path),
        ],
        runtime(),
    );
    assert_eq!(
        AccountManager::new(&twice).unwrap_err().to_string(),
        "Duplicate account slug \"a-x-com\" (from address \"a@x.com\") — configured account addresses must be unique."
    );
}

#[tokio::test]
async fn a_sync_announces_new_unread_inbox_mail_from_someone_else_once() {
    let fresh = pmb_mail::testing::fake_bridge::create_message(
        1,
        pmb_mail::testing::fake_bridge::MessageOptions {
            subject: Some("Fresh".into()),
            date: Some(chrono::Utc::now()),
            ..Default::default()
        },
    );
    let bridge = common::bridge(
        "owner@example.com",
        inbox(vec![fresh, message(2, "Old", "a@x.com")]),
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mut settings = config(
        vec![account(
            "owner@example.com",
            bridge.port,
            &dir.path().display().to_string(),
        )],
        runtime(),
    );
    settings.auto_sync = true;
    let dispatcher = Dispatcher::new(settings).unwrap();
    let bundle = dispatcher.context().primary().clone();
    bundle.background_sync.run_now("manual").await;
    bundle.background_sync.run_now("manual").await;
    let log = std::fs::read_to_string(dir.path().join("events.jsonl")).unwrap_or_default();
    let fresh: Vec<&str> = log
        .lines()
        .filter(|line| line.contains("\"mail.new\""))
        .collect();
    assert_eq!(fresh.len(), 1, "{log}");
    assert!(fresh[0].contains("Fresh"));
}
