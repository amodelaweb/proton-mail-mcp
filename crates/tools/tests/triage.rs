//! The triage tools through the dispatcher against a fake Bridge: the server tests of the reference's
//! test/triage-plan.test.mjs, and the undo_plan / list_plans parts of test/undo-journal.test.mjs (journals seeded
//! through the service; the bulk tools that write them in use are tested with their own module).
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use chrono::Utc;
use common::{Rig, runtime};
use pmb_core::helpers::create_email_id;
use pmb_core::types::{EmailAction, ProtonRuntimeConfig};
use pmb_mail::testing::fake_bridge::{FakeFolder, FakeMessage, MessageOptions, create_message};
use pmb_services::undo_journal::{JournalItem, MovedTo, UndoTool};
use serde_json::{Value, json};

const OWNER: &str = "owner@example.com";

fn msg(uid: u32, subject: &str, from: &str, list: bool, flags: &[&str]) -> FakeMessage {
    create_message(
        uid,
        MessageOptions {
            subject: Some(subject.into()),
            from: Some(from.into()),
            headers: if list {
                vec![("List-Unsubscribe".into(), "<mailto:u@x.example>".into())]
            } else {
                vec![]
            },
            flags: flags.iter().map(|f| (*f).to_owned()).collect(),
            ..MessageOptions::default()
        },
    )
}

fn folders() -> Vec<(String, FakeFolder)> {
    vec![
        (
            "INBOX".into(),
            FakeFolder::new(
                1,
                vec![
                    msg(1, "Deals A", "deals@shop.example", true, &[]),
                    msg(2, "Deals B", "news@paper.example", true, &[]),
                    msg(3, "Read newsletter", "old@list.example", true, &["\\Seen"]),
                    msg(4, "A person", "pat@client.example", false, &[]),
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
    ]
}

fn policy(actions: Vec<EmailAction>) -> ProtonRuntimeConfig {
    ProtonRuntimeConfig {
        allow_send: false,
        allow_remote_draft_sync: false,
        allowed_actions: actions,
        auto_sync_limit_per_folder: 50,
        ..runtime()
    }
}

fn default_actions() -> Vec<EmailAction> {
    vec![
        EmailAction::Archive,
        EmailAction::Move,
        EmailAction::MarkRead,
    ]
}

async fn rig_with(folders: Vec<(String, FakeFolder)>, actions: Vec<EmailAction>) -> Rig {
    Rig::start_with(vec![(OWNER, folders)], policy(actions)).await
}

async fn rig() -> Rig {
    rig_with(folders(), default_actions()).await
}

async fn ok(rig: &Rig, name: &str, args: Value) -> Value {
    let answer = rig.call(name, args).await;
    assert!(!answer.error, "{name}: {}", answer.text);
    answer.json.unwrap()
}

async fn err(rig: &Rig, name: &str, args: Value) -> String {
    let answer = rig.call(name, args).await;
    assert!(answer.error, "{name} should fail: {}", answer.text);
    answer.text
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

fn items(plan: &Value) -> &Vec<Value> {
    plan["items"].as_array().unwrap()
}

#[tokio::test]
async fn a_plan_is_proposed_approved_in_part_applied_and_undone() {
    let rig = rig().await;
    let plan = ok(&rig, "plan_inbox", json!({})).await;
    assert!(plan["planId"].is_string(), "{plan}");
    let mut proposed: Vec<&str> = items(&plan)
        .iter()
        .map(|i| i["subject"].as_str().unwrap())
        .collect();
    proposed.sort();
    assert_eq!(
        proposed,
        vec!["Deals A", "Deals B", "Read newsletter"],
        "automatic mail only, never the person"
    );
    assert!(
        items(&plan)
            .iter()
            .all(|i| i["do"] == "archive" && i["reason"].as_str().is_some_and(|r| !r.is_empty()))
    );
    assert_eq!(subjects(&rig, "INBOX").len(), 4, "planning changes nothing");

    let deals_b = items(&plan)
        .iter()
        .find(|i| i["subject"] == "Deals B")
        .unwrap()["n"]
        .clone();
    let applied = ok(
        &rig,
        "approve_plan",
        json!({ "planId": plan["planId"], "exclude": [deals_b] }),
    )
    .await;
    assert_eq!(applied["applied"], 2);
    assert_eq!(applied["leftOut"], json!([deals_b]));
    assert_eq!(subjects(&rig, "INBOX"), vec!["A person", "Deals B"]);
    assert_eq!(subjects(&rig, "Archive").len(), 2);
    assert!(
        err(&rig, "approve_plan", json!({ "planId": plan["planId"] }))
            .await
            .contains("already applied")
    );

    let undone = ok(&rig, "undo_plan", json!({ "planId": plan["planId"] })).await;
    assert_eq!(undone["undone"], 2);
    assert_eq!(undone["status"], "undone");
    assert_eq!(
        subjects(&rig, "INBOX").len(),
        4,
        "everything is back in the INBOX"
    );
    assert!(subjects(&rig, "Archive").is_empty());

    let again = ok(&rig, "plan_inbox", json!({})).await;
    assert!(
        !items(&again)
            .iter()
            .any(|i| i["from"] == "news@paper.example"),
        "a sender left out of an approved plan is not proposed again"
    );
}

#[tokio::test]
async fn the_models_own_items_are_checked_and_delete_is_not_a_plan_action() {
    let rig = rig().await;
    let refused = err(
        &rig,
        "plan_inbox",
        json!({ "scan": false, "items": [{ "emailId": "x", "action": "delete" }] }),
    )
    .await;
    assert!(
        refused.contains("Deleting is not part of a plan"),
        "{refused}"
    );
    let needs_target = err(
        &rig,
        "plan_inbox",
        json!({ "scan": false, "items": [{ "emailId": "x", "action": "move" }] }),
    )
    .await;
    assert!(needs_target.contains("needs a target"), "{needs_target}");
}

#[tokio::test]
async fn an_action_the_runtime_policy_does_not_allow_is_reported_and_skipped_on_approval() {
    let rig = rig_with(folders(), vec![EmailAction::MarkRead]).await;
    let plan = ok(&rig, "plan_inbox", json!({})).await;
    assert_eq!(plan["notAllowedNow"], json!(["archive"]));
    let result = ok(&rig, "approve_plan", json!({ "planId": plan["planId"] })).await;
    assert_eq!(result["applied"], 0);
    assert_eq!(result["failed"].as_array().unwrap().len(), 3);
    assert_eq!(subjects(&rig, "INBOX").len(), 4);
}

#[tokio::test]
async fn a_retried_approval_is_refused_and_trash_is_not_a_plan_target() {
    let rig = rig().await;
    let plan = ok(&rig, "plan_inbox", json!({})).await;
    let args = json!({ "planId": plan["planId"] });
    let (first, second) = tokio::join!(
        rig.call("approve_plan", args.clone()),
        rig.call("approve_plan", args.clone())
    );
    let outcomes = [first, second];
    assert_eq!(
        outcomes
            .iter()
            .filter(|r| !r.error && r.json.as_ref().unwrap()["applied"] == 3)
            .count(),
        1,
        "{outcomes:?}"
    );
    assert_eq!(
        outcomes
            .iter()
            .filter(|r| r.error
                && (r.text.contains("already applying") || r.text.contains("already applied")))
            .count(),
        1,
        "the second is told it was already taken"
    );
    assert_eq!(subjects(&rig, "Archive").len(), 3, "applied once");

    let again = err(
        &rig,
        "plan_inbox",
        json!({ "scan": false, "items": [{ "emailId": "x", "action": "move", "target": "Trash" }] }),
    )
    .await;
    assert!(again.contains("does not move mail to Trash"), "{again}");
}

#[tokio::test]
async fn a_malformed_selection_is_rejected() {
    let rig = rig().await;
    let plan = ok(&rig, "plan_inbox", json!({})).await;
    for bad in [
        json!({ "exclude": 3 }),
        json!({ "items": "1,2" }),
        json!({ "exclude": ["a"] }),
    ] {
        let mut args = bad.clone();
        args["planId"] = plan["planId"].clone();
        let error = err(&rig, "approve_plan", args).await;
        assert!(
            error.contains("must be an array of item numbers"),
            "{bad}: {error}"
        );
    }
    let good = ok(
        &rig,
        "approve_plan",
        json!({ "planId": plan["planId"], "items": [1] }),
    )
    .await;
    assert_eq!(good["applied"], 1, "a good selection still works");
}

#[tokio::test]
async fn undo_does_not_invent_state_a_message_that_was_already_read_stays_read() {
    let rig = rig().await;
    let listed = ok(
        &rig,
        "search_indexed_emails",
        json!({ "folder": "INBOX", "query": "Read newsletter" }),
    )
    .await;
    let id = listed["emails"][0]["id"].as_str().unwrap().to_owned();
    let plan = ok(
        &rig,
        "plan_inbox",
        json!({ "scan": false, "items": [{ "emailId": id, "action": "mark_read", "reason": "tidy" }] }),
    )
    .await;
    assert_eq!(
        ok(&rig, "approve_plan", json!({ "planId": plan["planId"] })).await["applied"],
        1
    );
    let undone = ok(&rig, "undo_plan", json!({ "planId": plan["planId"] })).await;
    assert_eq!(undone["undone"], 0, "there was nothing to put back");
    let inbox = rig.bridges[0].folder("INBOX").unwrap();
    let seen = inbox
        .messages
        .iter()
        .find(|m| m.subject == "Read newsletter")
        .unwrap();
    assert!(seen.has_flag("\\Seen"), "still read on the server");
}

#[tokio::test]
async fn a_label_bridge_reports_as_labels_name_counts_as_already_there_so_undo_leaves_it() {
    // Bridge shows a label as a copy in Labels/<name>; the reference stubbed getEmailById to report it.
    let mut list = folders();
    let mut copy = msg(1, "Deals A", "deals@shop.example", true, &[]);
    copy.uid = 1;
    list.push(("Labels/Receipts".into(), FakeFolder::new(9, vec![copy])));
    let rig = rig_with(list, default_actions()).await;
    let first = ok(&rig, "plan_inbox", json!({})).await;
    let email_id = items(&first)
        .iter()
        .find(|i| i["subject"] == "Deals A")
        .unwrap()["emailId"]
        .clone();
    for target in ["Receipts", "Labels/Receipts"] {
        let plan = ok(
            &rig,
            "plan_inbox",
            json!({ "scan": false, "items": [{ "emailId": email_id, "action": "label", "target": target }] }),
        )
        .await;
        let applied = ok(&rig, "approve_plan", json!({ "planId": plan["planId"] })).await;
        assert_eq!(applied["applied"], 1, "{applied}");
        let labelled = subjects(&rig, "Labels/Receipts").len();
        ok(&rig, "undo_plan", json!({ "planId": plan["planId"] })).await;
        assert_eq!(
            subjects(&rig, "Labels/Receipts").len(),
            labelled,
            "the label was there before the plan: undo must leave it"
        );
    }
}

#[tokio::test]
async fn list_plans_shows_each_stored_plan_the_cap_and_the_slots_left_and_changes_nothing() {
    let rig = rig().await;
    let empty = ok(&rig, "list_plans", json!({})).await;
    assert_eq!(
        [
            &empty["total"],
            &empty["cap"],
            &empty["slotsRemaining"],
            &empty["evictable"],
            &empty["plans"]
        ],
        [&json!(0), &json!(200), &json!(200), &json!(0), &json!([])]
    );

    let first = ok(&rig, "plan_inbox", json!({})).await;
    let second = ok(
        &rig,
        "plan_inbox",
        json!({ "scan": false, "items": [{ "emailId": items(&first)[0]["emailId"], "action": "mark_read" }] }),
    )
    .await;
    ok(&rig, "approve_plan", json!({ "planId": first["planId"] })).await;
    let inbox_before = subjects(&rig, "INBOX").len();

    let one = ok(&rig, "list_plans", json!({})).await;
    assert_eq!(one["total"], 2);
    assert_eq!(one["slotsRemaining"], 198);
    assert_eq!(
        one["evictable"], 1,
        "only the open plan can be dropped to make room"
    );
    assert!(one["note"].as_str().unwrap().contains("oldest first"));
    assert_eq!(one["byStatus"], json!({ "applied": 1, "open": 1 }));
    let ids: Vec<&Value> = one["plans"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| &p["planId"])
        .collect();
    assert_eq!(
        ids,
        vec![&second["planId"], &first["planId"]],
        "newest first"
    );
    let (open, applied) = (&one["plans"][0], &one["plans"][1]);
    assert_eq!(
        [
            &open["status"],
            &open["items"],
            &open["undoDataHeld"],
            &open["appliedAt"]
        ],
        [&json!("open"), &json!(1), &json!(false), &Value::Null]
    );
    assert_eq!(
        [
            &applied["status"],
            &applied["items"],
            &applied["undoDataHeld"]
        ],
        [&json!("applied"), &json!(items(&first).len()), &json!(true)]
    );
    assert!(applied["createdAt"].is_string() && applied["appliedAt"].is_string());
    assert_eq!(applied["undoableItems"], json!(items(&first).len()));
    assert_eq!(
        subjects(&rig, "INBOX").len(),
        inbox_before,
        "listing changes nothing"
    );

    ok(&rig, "undo_plan", json!({ "planId": first["planId"] })).await;
    let listed = ok(&rig, "list_plans", json!({})).await;
    let two = listed["plans"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["planId"] == first["planId"])
        .unwrap();
    assert_eq!(
        [&two["status"], &two["undoDataHeld"], &two["undoableItems"]],
        [&json!("undone"), &json!(false), &json!(0)]
    );
    assert_eq!(
        listed["evictable"], 2,
        "an undone plan can be dropped like an open one"
    );
}

// ---- undo_plan with an undoId (test/undo-journal.test.mjs) ----

fn journal_item(uid: u32) -> JournalItem {
    JournalItem {
        email_id: create_email_id("INBOX", uid, Some("1")),
        folder: "INBOX".into(),
        message_id: Some(format!("<m{uid}@fake.bridge>")),
        flags_before: Some(vec![]),
        ok: None,
        error: None,
        moved_to: None,
        flags_added: None,
        flags_removed: None,
        labels_added: None,
        labels_removed: None,
        irreversible: None,
        undone: None,
        undo_error: None,
        extra: Default::default(),
    }
}

/// What bulk_move of INBOX uid 1 to Archive leaves: the message in Archive and a finished journal.
async fn moved_to_archive(rig: &Rig) -> String {
    let bundle = rig.dispatcher.context().primary().clone();
    let item = journal_item(1);
    let journal = bundle
        .undo_journal
        .begin(UndoTool::BulkMove, vec![item.clone()], None, Utc::now())
        .unwrap();
    let moved = bundle
        .imap
        .move_email(&item.email_id, "Archive", None)
        .await
        .unwrap();
    let done = JournalItem {
        ok: Some(true),
        moved_to: Some(MovedTo {
            folder: "Archive".into(),
            email_id: moved.target_email_id,
            extra: Default::default(),
        }),
        ..item
    };
    bundle
        .undo_journal
        .complete(&journal.id, vec![done])
        .unwrap();
    journal.id
}

#[tokio::test]
async fn an_expired_journal_is_refused_and_an_unfinished_one_is_not_guessed_at() {
    let rig = rig().await;
    let undo_id = moved_to_archive(&rig).await;
    let file = rig.dirs[0].path().join("undo-journals.json");
    let mut state: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    state["journals"][0]["createdAt"] = json!(pmb_core::js::iso_string(
        Utc::now() - chrono::Duration::days(8)
    ));
    std::fs::write(&file, state.to_string()).unwrap();
    let expired = err(&rig, "undo_plan", json!({ "undoId": undo_id })).await;
    assert!(expired.contains("expired"), "{expired}");
    assert_eq!(subjects(&rig, "Archive"), vec!["Deals A"], "nothing moved");

    let bundle = rig.dispatcher.context().primary().clone();
    let pending = bundle
        .undo_journal
        .begin(UndoTool::BulkMove, vec![journal_item(3)], None, Utc::now())
        .unwrap();
    let never = err(&rig, "undo_plan", json!({ "undoId": pending.id })).await;
    assert!(never.contains("never finished"), "{never}");
    let missing = err(&rig, "undo_plan", json!({ "undoId": "undo-00000000" })).await;
    assert!(missing.contains("No undo journal"), "{missing}");
    let both = err(
        &rig,
        "undo_plan",
        json!({ "undoId": undo_id, "planId": "plan-x" }),
    )
    .await;
    assert!(both.contains("planId or undoId, not both"), "{both}");
}

#[tokio::test]
async fn list_plans_shows_the_stored_undo_journals_and_undo_plan_puts_a_move_back() {
    let rig = rig().await;
    let undo_id = moved_to_archive(&rig).await;
    let listed = ok(&rig, "list_plans", json!({})).await;
    let journals = listed["undoJournals"].as_array().unwrap();
    assert_eq!(journals.len(), 1);
    assert_eq!(journals[0]["undoId"], json!(undo_id));
    assert_eq!(journals[0]["undoableItems"], 1);
    assert_eq!(journals[0]["status"], "done");

    let back = ok(&rig, "undo_plan", json!({ "undoId": undo_id })).await;
    assert_eq!(back["undone"], 1, "{back}");
    assert_eq!(back["failed"], json!([]));
    assert_eq!(back["status"], "undone");
    assert_eq!(back["undoId"], json!(undo_id));
    assert_eq!(subjects(&rig, "INBOX").len(), 4);
    let again = err(&rig, "undo_plan", json!({ "undoId": undo_id })).await;
    assert!(again.contains("already undone"), "{again}");
}

// ---- test/approval-binding.test.mjs (approve_plan) and test/events.test.mjs (plan announcements) ----

struct Asker {
    plans: std::path::PathBuf,
    plan_id: String,
    rewrite_to: Option<String>,
}

impl pmb_services::approval::ElicitingServer for Asker {
    fn can_elicit(&self) -> bool {
        true
    }
    async fn elicit(
        &self,
        _message: &str,
        _timeout: std::time::Duration,
    ) -> Result<pmb_services::approval::ElicitAction, pmb_services::approval::ElicitError> {
        // Another process (or a later call) rewrites the stored plan after the person was shown it.
        if let Some(other) = &self.rewrite_to {
            let mut state: Value =
                serde_json::from_str(&std::fs::read_to_string(&self.plans).unwrap()).unwrap();
            for plan in state["plans"].as_array_mut().unwrap() {
                if plan["id"] == self.plan_id.as_str() {
                    plan["items"][0]["emailId"] = json!(other);
                }
            }
            std::fs::write(&self.plans, state.to_string()).unwrap();
        }
        Ok(pmb_services::approval::ElicitAction::Accept)
    }
}

async fn inbox_ids(rig: &Rig) -> Vec<String> {
    let listed = ok(
        rig,
        "search_indexed_emails",
        json!({ "folder": "INBOX", "limit": 10 }),
    )
    .await;
    let mut ids: Vec<(u64, String)> = listed["emails"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            (
                e["uid"].as_u64().unwrap(),
                e["id"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    ids.sort();
    ids.into_iter().map(|(_, id)| id).collect()
}

#[tokio::test]
async fn approve_plan_refuses_a_plan_whose_items_changed_after_the_question() {
    for rewrite in [true, false] {
        let rig = Rig::start_with(
            vec![(OWNER, folders())],
            ProtonRuntimeConfig {
                approval: Some(pmb_core::types::ApprovalMode::Elicit),
                ..policy(default_actions())
            },
        )
        .await;
        let ids = inbox_ids(&rig).await;
        let made = ok(
            &rig,
            "plan_inbox",
            json!({ "scan": false, "items": [{ "emailId": ids[0], "action": "archive" }] }),
        )
        .await;
        let plan_id = made["planId"].as_str().unwrap().to_owned();
        let asker = Asker {
            plans: rig.dirs[0].path().join("triage-plans.json"),
            plan_id: plan_id.clone(),
            rewrite_to: rewrite.then(|| ids[1].clone()),
        };
        let args = json!({ "planId": plan_id }).as_object().unwrap().clone();
        let result = rig
            .dispatcher
            .call_with("approve_plan", args, &asker)
            .await
            .unwrap();
        let text = result["content"][0]["text"].as_str().unwrap();
        if rewrite {
            assert_eq!(result["isError"], true, "{text}");
            assert!(text.contains("changed after you were asked"), "{text}");
            assert!(subjects(&rig, "Archive").is_empty(), "nothing is applied");
        } else {
            assert_ne!(result["isError"], true, "{text}");
            assert_eq!(subjects(&rig, "Archive"), vec!["Deals A"], "{text}");
        }
    }
}

#[tokio::test]
async fn applying_and_undoing_a_triage_plan_are_announced() {
    let rig = rig().await;
    let ids = inbox_ids(&rig).await;
    let plan = ok(
        &rig,
        "plan_inbox",
        json!({ "scan": false, "items": [{ "emailId": ids[0], "action": "mark_read" }] }),
    )
    .await;
    let plan_id = plan["planId"].clone();
    ok(&rig, "approve_plan", json!({ "planId": plan_id })).await;
    ok(&rig, "undo_plan", json!({ "planId": plan_id })).await;
    let bundle = rig.dispatcher.context().primary().clone();
    bundle.event_log.flush();
    let events: Vec<_> = bundle
        .event_log
        .read_all()
        .unwrap()
        .into_iter()
        .filter(|event| event.event_type.starts_with("plan."))
        .collect();
    let seen: Vec<(String, Option<String>)> = events
        .iter()
        .map(|event| (event.event_type.clone(), event.ref_id.clone()))
        .collect();
    let id = plan_id.as_str().map(str::to_owned);
    assert_eq!(
        seen,
        vec![
            ("plan.applied".to_owned(), id.clone()),
            ("plan.undone".to_owned(), id)
        ]
    );
    assert!(events[0].detail.as_deref().unwrap().contains("1 applied"));
}
