//! A session whose policy is stricter than its accounts' (an HTTP session with a read-only token on a full server,
//! ADR-016): every tool that checks the policy reads the session's, so the account's looser one never lets a write
//! through. Covers the checks that used to read the account's config: categories, triage apply and undo, the rules
//! runner and the undo journal.
#![allow(clippy::unwrap_used)]

mod common;

use std::sync::Arc;

use chrono::{Duration, Utc};
use common::{Answer, Rig, call};
use pmb_core::config::restrict_runtime;
use pmb_core::helpers::create_email_id;
use pmb_core::types::SafetyMode;
use pmb_mail::testing::fake_bridge::{FakeFolder, FakeMessage, MessageOptions, create_message};
use pmb_services::rules::RulePatch;
use pmb_services::undo_journal::{JournalItem, MovedTo, UndoTool};
use pmb_tools::Dispatcher;
use pmb_tools::context::ToolContext;
use serde_json::{Value, json};

const OWNER: &str = "owner@example.com";

/// `fresh`: dated just ahead, as new mail the rules runner picks up.
fn automated(uid: u32, subject: &str, from: &str, fresh: bool) -> FakeMessage {
    create_message(
        uid,
        MessageOptions {
            subject: Some(subject.into()),
            from: Some(from.into()),
            date: fresh.then(|| Utc::now() + Duration::seconds(60)),
            headers: vec![("List-Unsubscribe".into(), "<mailto:u@x.example>".into())],
            ..MessageOptions::default()
        },
    )
}

async fn rig() -> Rig {
    rig_with(false).await
}

async fn rig_with(fresh: bool) -> Rig {
    let folders = vec![
        (
            "INBOX".into(),
            FakeFolder::new(
                1,
                vec![
                    automated(1, "Deals A", "deals@shop.example", fresh),
                    automated(2, "Your invoice 42", "billing@shop.example", fresh),
                ],
            ),
        ),
        (
            "Archive".into(),
            FakeFolder::new(3, vec![]).special("\\Archive"),
        ),
        (
            "Trash".into(),
            FakeFolder::new(4, vec![]).special("\\Trash"),
        ),
        ("Labels/Receipts".into(), FakeFolder::new(5, vec![])),
    ];
    Rig::start(vec![(OWNER, folders)]).await
}

/// A read-only session over the rig's (full) accounts.
fn read_only(rig: &Rig) -> Dispatcher {
    let base = rig.dispatcher.context();
    let mut config = base.config.clone();
    config.runtime = restrict_runtime(&config.runtime, SafetyMode::ReadOnly);
    Dispatcher::from_context(Arc::new(ToolContext::new(
        config,
        Arc::clone(&base.accounts),
    )))
}

fn subjects(rig: &Rig, folder: &str) -> Vec<String> {
    let mut out: Vec<String> = rig.bridges[0]
        .folder(folder)
        .unwrap()
        .messages
        .iter()
        .map(|m| m.subject.clone())
        .collect();
    out.sort();
    out
}

fn ok(answer: &Answer) -> Value {
    assert!(!answer.error, "{}", answer.text);
    answer.json.clone().unwrap()
}

fn refused(answer: &Answer) {
    assert!(answer.error, "should be refused: {}", answer.text);
    assert!(
        answer.text.contains("read-only") || answer.text.contains("runtime policy"),
        "{}",
        answer.text
    );
}

#[tokio::test]
async fn categories_follow_the_session() {
    let rig = rig().await;
    let session = read_only(&rig);
    let receipts = json!({ "name": "Receipts", "keywords": ["invoice"], "label": "Receipts" });
    refused(&call(&session, "define_category", receipts.clone()).await);
    ok(&rig.call("define_category", receipts).await);
    // Categorizing still previews, and the plan says the session cannot apply it.
    let plan = ok(&call(&session, "categorize_inbox", json!({ "dryRun": false })).await);
    assert!(
        plan["notAllowedNow"]
            .as_str()
            .is_some_and(|why| why.contains("read-only")),
        "{plan}"
    );
    let full = ok(&rig
        .call("categorize_inbox", json!({ "dryRun": false }))
        .await);
    assert!(full.get("notAllowedNow").is_none(), "{full}");
}

#[tokio::test]
async fn triage_apply_and_undo_follow_the_session() {
    let rig = rig().await;
    let session = read_only(&rig);
    let plan = ok(&rig.call("plan_inbox", json!({})).await);
    let blocked = ok(&call(&session, "plan_inbox", json!({})).await);
    assert!(blocked.to_string().contains("archive"), "{blocked}");
    // Applying from the read-only session moves nothing.
    let applied = call(
        &session,
        "approve_plan",
        json!({ "planId": plan["planId"] }),
    )
    .await;
    assert!(
        applied
            .text
            .contains("not allowed by the current runtime policy"),
        "{}",
        applied.text
    );
    assert_eq!(subjects(&rig, "INBOX").len(), 2);
    assert!(subjects(&rig, "Archive").is_empty());

    // Applied by a full session, the undo from the read-only one puts nothing back.
    let plan = ok(&rig.call("plan_inbox", json!({})).await);
    ok(&rig
        .call("approve_plan", json!({ "planId": plan["planId"] }))
        .await);
    assert_eq!(subjects(&rig, "Archive").len(), 2);
    let undone = call(&session, "undo_plan", json!({ "planId": plan["planId"] })).await;
    assert!(
        undone.text.contains("runtime policy") || undone.text.contains("read-only"),
        "{}",
        undone.text
    );
    assert_eq!(subjects(&rig, "Archive").len(), 2, "nothing moved back");
    ok(&rig
        .call("undo_plan", json!({ "planId": plan["planId"] }))
        .await);
    assert_eq!(subjects(&rig, "INBOX").len(), 2);
}

#[tokio::test]
async fn the_rules_runner_follows_the_session() {
    let mut rig = rig_with(true).await;
    // Rules run on the index, which a server with auto-sync keeps.
    let mut config = rig.dispatcher.context().config.clone();
    config.auto_sync = true;
    rig.dispatcher = Dispatcher::new(config).unwrap();
    let session = read_only(&rig);
    let bundle = rig.dispatcher.context().primary().clone();
    bundle
        .rules
        .set(
            &RulePatch {
                name: Some("deals away".into()),
                when: Some(json!({ "from": ["deals@shop.example"], "automated": true })),
                // Trashing never runs by itself after a sync, only through apply_rules.
                actions: Some(json!({ "trash": true })),
                ..RulePatch::default()
            },
            None,
            None,
        )
        .unwrap();
    bundle.background_sync.run_now("manual").await;
    let preview = ok(&call(&session, "apply_rules", json!({})).await);
    assert_eq!(preview["matched"], 1, "{preview}");
    refused(&call(&session, "apply_rules", json!({ "dryRun": false })).await);
    assert_eq!(subjects(&rig, "INBOX").len(), 2);
    let done = ok(&rig.call("apply_rules", json!({ "dryRun": false })).await);
    assert_eq!(done["changed"], 1, "{done}");
    assert_eq!(subjects(&rig, "Trash"), ["Deals A"]);
}

#[tokio::test]
async fn the_undo_journal_follows_the_session() {
    let rig = rig().await;
    let session = read_only(&rig);
    let bundle = rig.dispatcher.context().primary().clone();
    let item = JournalItem {
        email_id: create_email_id("INBOX", 1, Some("1")),
        folder: "INBOX".into(),
        message_id: Some("<m1@fake.bridge>".into()),
        flags_before: Some(vec![]),
        ..JournalItem::default()
    };
    let journal = bundle
        .undo_journal
        .begin(UndoTool::BulkMove, vec![item.clone()], None, Utc::now())
        .unwrap();
    let moved = bundle
        .imap
        .move_email(&item.email_id, "Archive", None)
        .await
        .unwrap();
    bundle
        .undo_journal
        .complete(
            &journal.id,
            vec![JournalItem {
                ok: Some(true),
                moved_to: Some(MovedTo {
                    folder: "Archive".into(),
                    email_id: moved.target_email_id,
                    extra: Default::default(),
                }),
                ..item
            }],
        )
        .unwrap();
    let refused_undo = call(&session, "undo_plan", json!({ "undoId": journal.id })).await;
    assert!(
        refused_undo.text.contains("read-only") || refused_undo.text.contains("runtime policy"),
        "{}",
        refused_undo.text
    );
    assert_eq!(subjects(&rig, "Archive"), ["Deals A"], "nothing moved back");
    let back = ok(&rig.call("undo_plan", json!({ "undoId": journal.id })).await);
    assert_eq!(back["undone"], 1, "{back}");
    assert!(subjects(&rig, "Archive").is_empty());
}
