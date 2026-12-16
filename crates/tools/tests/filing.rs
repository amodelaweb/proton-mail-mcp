//! get_filing_candidates and file_emails (ADR-014) through the dispatcher against a fake Bridge: the dry run changes
//! nothing, a real run applies exactly the labels and moves decided, undo_plan puts them back, and every gate (read-only,
//! confirmation, approval) stops it before anything changes.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::sync::Mutex;
use std::time::Duration;

use common::{Rig, runtime};
use pmb_core::helpers::create_email_id;
use pmb_core::types::{ApprovalMode, ProtonRuntimeConfig};
use pmb_mail::testing::fake_bridge::{FakeFolder, FakeMessage, MessageOptions, create_message};
use pmb_services::approval::{ElicitAction, ElicitError, ElicitingServer, needs_approval};
use pmb_tools::dispatch::declared_arguments;
use serde_json::{Value, json};

const OWNER: &str = "owner@example.com";

fn msg(uid: u32, subject: &str, from: &str, list: bool) -> FakeMessage {
    create_message(
        uid,
        MessageOptions {
            subject: Some(subject.into()),
            from: Some(from.into()),
            headers: if list {
                vec![("List-Id".into(), "News <news.shop.example>".into())]
            } else {
                vec![]
            },
            ..MessageOptions::default()
        },
    )
}

/// INBOX: 1 a receipt, 2 a newsletter, 3 a note already labelled Old (its copy in Labels/Old has the same Message-ID).
fn folders() -> Vec<(String, FakeFolder)> {
    vec![
        (
            "INBOX".into(),
            FakeFolder::new(
                1,
                vec![
                    msg(1, "Your receipt", "billing@shop.example", false),
                    msg(2, "Weekly deals", "news@shop.example", true),
                    msg(3, "Old note", "pat@client.example", false),
                ],
            ),
        ),
        (
            "Archive".into(),
            FakeFolder::new(2, vec![]).special("\\Archive"),
        ),
        (
            "Trash".into(),
            FakeFolder::new(3, vec![]).special("\\Trash"),
        ),
        ("Folders".into(), FakeFolder::new(4, vec![])),
        ("Folders/Receipts".into(), FakeFolder::new(5, vec![])),
        ("Labels".into(), FakeFolder::new(6, vec![])),
        ("Labels/Finance".into(), FakeFolder::new(7, vec![])),
        (
            "Labels/Old".into(),
            FakeFolder::new(8, vec![msg(3, "Old note", "pat@client.example", false)]),
        ),
    ]
}

async fn rig_with(runtime: ProtonRuntimeConfig) -> Rig {
    Rig::start_with(vec![(OWNER, folders())], runtime).await
}

async fn rig() -> Rig {
    rig_with(runtime()).await
}

fn id(uid: u32) -> String {
    create_email_id("INBOX", uid, Some("1"))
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
        .unwrap_or_default()
        .messages
        .iter()
        .map(|m| m.subject.clone())
        .collect();
    out.sort();
    out
}

/// Every folder's subjects, to prove a call changed nothing.
fn mailbox(rig: &Rig) -> Vec<(String, Vec<String>)> {
    let names: Vec<String> = rig.bridges[0]
        .state()
        .folders
        .iter()
        .map(|(name, _)| name.clone())
        .collect();
    let mut all: Vec<(String, Vec<String>)> = names
        .into_iter()
        .map(|name| {
            let subjects = subjects(rig, &name);
            (name, subjects)
        })
        .collect();
    all.sort();
    all
}

/// Receipt: label Finance and move to Folders/Receipts. Newsletter: moveTo INBOX (already there). Old note: take Old off.
fn decisions() -> Value {
    json!([
        { "emailId": id(1), "addLabels": ["Finance"], "moveTo": "Folders/Receipts", "reason": "a receipt" },
        { "emailId": id(2), "moveTo": "INBOX", "reason": "keep" },
        { "emailId": id(3), "removeLabels": ["Old"], "reason": "not old any more" },
    ])
}

fn filing(extra: Value) -> Value {
    let mut args = json!({ "criteria": "receipts to Finance", "decisions": decisions() });
    for (key, value) in extra.as_object().unwrap() {
        args[key] = value.clone();
    }
    args
}

fn result<'a>(answer: &'a Value, email_id: &str) -> &'a Value {
    answer["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["emailId"] == email_id)
        .unwrap()
}

#[tokio::test]
async fn candidates_list_the_mail_with_its_metadata_and_where_it_can_go() {
    let rig = rig().await;
    let page = ok(&rig, "get_filing_candidates", json!({ "limit": 2 })).await;
    assert_eq!(page["total"], 3, "{page}");
    assert_eq!(page["emails"].as_array().unwrap().len(), 2);
    assert_eq!(page["nextOffset"], 2);
    let email = &page["emails"][0];
    for key in [
        "emailId",
        "from",
        "subject",
        "date",
        "folder",
        "labels",
        "preview",
        "isAutomated",
    ] {
        assert!(email.get(key).is_some(), "{key} missing: {email}");
    }
    let folders = page["folders"].as_array().unwrap();
    assert!(folders.contains(&json!("Folders/Receipts")), "{page}");
    assert!(
        !folders.contains(&json!("Trash")),
        "Trash is not a filing target"
    );
    assert!(
        !folders
            .iter()
            .any(|f| f.as_str().unwrap().starts_with("Labels/"))
    );
    let mut labels: Vec<&str> = page["labels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l.as_str().unwrap())
        .collect();
    labels.sort_unstable();
    assert_eq!(labels, vec!["Finance", "Old"]);

    let rest = ok(
        &rig,
        "get_filing_candidates",
        json!({ "limit": 2, "offset": 2 }),
    )
    .await;
    assert_eq!(rest["emails"].as_array().unwrap().len(), 1);
    assert!(rest.get("nextOffset").is_none());

    let newsletter = ok(&rig, "get_filing_candidates", json!({ "query": "deals" })).await;
    assert_eq!(newsletter["emails"][0]["isAutomated"], true, "{newsletter}");
}

#[tokio::test]
async fn unfiled_only_leaves_out_mail_that_already_carries_a_label() {
    let rig = rig().await;
    let all = ok(&rig, "get_filing_candidates", json!({})).await;
    let old = all["emails"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["subject"] == "Old note")
        .unwrap()
        .clone();
    assert_eq!(old["labels"], json!(["Old"]), "{old}");
    let unfiled = ok(
        &rig,
        "get_filing_candidates",
        json!({ "unfiledOnly": true }),
    )
    .await;
    let mut got: Vec<&str> = unfiled["emails"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["subject"].as_str().unwrap())
        .collect();
    got.sort_unstable();
    assert_eq!(got, vec!["Weekly deals", "Your receipt"]);
}

/// A label folder Bridge is slow to open is not waited for: the candidates come back within the read budget, and the
/// ones it may hold say their labels are incomplete instead of passing for unlabelled.
#[tokio::test(flavor = "multi_thread")]
async fn a_slow_label_folder_marks_the_candidates_labels_incomplete() {
    let rig = rig().await;
    rig.bridges[0].delay_next("EXAMINE \"LABELS/OLD\"", 4000);
    let started = std::time::Instant::now();
    let unfiled = ok(
        &rig,
        "get_filing_candidates",
        json!({ "unfiledOnly": true }),
    )
    .await;
    assert!(
        started.elapsed() < Duration::from_millis(3000),
        "{:?}",
        started.elapsed()
    );
    let emails = unfiled["emails"].as_array().unwrap();
    assert_eq!(emails.len(), 3, "{unfiled}");
    assert!(
        emails.iter().all(|e| e["labelsComplete"] == false),
        "{unfiled}"
    );
}

#[tokio::test]
async fn the_dry_run_says_exactly_what_would_change_and_changes_nothing() {
    let rig = rig().await;
    let before = mailbox(&rig);
    let preview = ok(&rig, "file_emails", filing(json!({}))).await;
    assert_eq!(preview["dryRun"], true);
    assert_eq!(
        preview["counts"],
        json!({ "emails": 3, "toChange": 2, "unchanged": 1, "conflicts": 0, "invalid": 0,
                "labelsToAdd": 1, "labelsToRemove": 1, "moves": 1 })
    );
    let receipt = result(&preview, &id(1));
    assert_eq!(receipt["status"], "change");
    assert_eq!(receipt["addLabels"], json!(["Finance"]));
    assert_eq!(receipt["moveTo"], "Folders/Receipts");
    assert_eq!(receipt["subject"], "Your receipt");
    assert_eq!(result(&preview, &id(2))["status"], "unchanged");
    assert_eq!(result(&preview, &id(3))["removeLabels"], json!(["Old"]));
    assert_eq!(mailbox(&rig), before, "a dry run changes nothing");
}

#[tokio::test]
async fn a_real_run_applies_labels_and_moves_exactly_and_undo_puts_them_back() {
    let rig = rig().await;
    let before = mailbox(&rig);
    let refused = err(&rig, "file_emails", filing(json!({ "dryRun": false }))).await;
    assert!(refused.contains("confirmed: true"), "{refused}");
    assert_eq!(mailbox(&rig), before);

    let done = ok(
        &rig,
        "file_emails",
        filing(json!({ "dryRun": false, "confirmed": true })),
    )
    .await;
    assert_eq!(done["counts"]["succeeded"], 2, "{done}");
    assert_eq!(done["counts"]["failed"], 0);
    assert_eq!(done["counts"]["moved"], 1);
    assert_eq!(subjects(&rig, "INBOX"), vec!["Old note", "Weekly deals"]);
    assert_eq!(subjects(&rig, "Folders/Receipts"), vec!["Your receipt"]);
    assert_eq!(subjects(&rig, "Labels/Finance"), vec!["Your receipt"]);
    assert!(subjects(&rig, "Labels/Old").is_empty());
    let new_id = result(&done, &id(1))["newEmailId"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert_eq!(
        new_id,
        create_email_id("Folders/Receipts", 1, Some("5")),
        "{done}"
    );
    let undo_id = done["undoId"].as_str().unwrap().to_owned();

    let undone = ok(&rig, "undo_plan", json!({ "undoId": undo_id })).await;
    assert_eq!(undone["undone"], 2, "{undone}");
    assert_eq!(undone["tool"], "file_emails");
    assert_eq!(
        subjects(&rig, "INBOX"),
        vec!["Old note", "Weekly deals", "Your receipt"]
    );
    assert!(subjects(&rig, "Folders/Receipts").is_empty());
    assert!(subjects(&rig, "Labels/Finance").is_empty());
    assert_eq!(subjects(&rig, "Labels/Old"), vec!["Old note"]);
}

#[tokio::test]
async fn read_only_mode_refuses_before_anything_changes() {
    let rig = rig_with(ProtonRuntimeConfig {
        read_only: true,
        ..runtime()
    })
    .await;
    let before = mailbox(&rig);
    let refused = err(
        &rig,
        "file_emails",
        filing(json!({ "dryRun": false, "confirmed": true })),
    )
    .await;
    assert!(refused.contains("read-only"), "{refused}");
    assert_eq!(mailbox(&rig), before);
}

#[tokio::test]
async fn a_missing_folder_is_reported_and_blocks_the_whole_run() {
    let rig = rig().await;
    let before = mailbox(&rig);
    let args = json!({ "criteria": "x", "decisions": [
        { "emailId": id(1), "moveTo": "Folders/Nope" },
        { "emailId": id(2), "moveTo": "Trash" },
        { "emailId": id(3), "addLabels": ["Brand new"], "removeLabels": ["Never made"] },
    ]});
    let preview = ok(&rig, "file_emails", args.clone()).await;
    assert_eq!(
        preview["missingFolders"],
        json!(["Folders/Nope"]),
        "{preview}"
    );
    assert_eq!(preview["refusedFolders"], json!(["Trash"]));
    assert_eq!(preview["missingLabels"], json!(["Brand new"]));
    assert_eq!(result(&preview, &id(1))["status"], "invalid");
    assert_eq!(preview["counts"]["invalid"], 3);

    let mut apply = args.clone();
    apply["dryRun"] = json!(false);
    apply["confirmed"] = json!(true);
    let refused = err(&rig, "file_emails", apply).await;
    assert!(refused.contains("Folders/Nope"), "{refused}");
    assert!(refused.contains("Nothing was changed"), "{refused}");
    assert_eq!(mailbox(&rig), before);
}

#[tokio::test]
async fn create_missing_creates_labels_but_never_folders() {
    let rig = rig().await;
    let args = json!({ "criteria": "x", "createMissing": true, "dryRun": false, "confirmed": true, "decisions": [
        { "emailId": id(1), "addLabels": ["Brand new"] },
    ]});
    let done = ok(&rig, "file_emails", args).await;
    assert_eq!(done["createdLabels"], json!(["Brand new"]), "{done}");
    assert_eq!(subjects(&rig, "Labels/Brand new"), vec!["Your receipt"]);

    let refused = err(
        &rig,
        "file_emails",
        json!({ "criteria": "x", "createMissing": true, "dryRun": false, "confirmed": true, "decisions": [
            { "emailId": id(2), "moveTo": "Folders/Nope" },
        ]}),
    )
    .await;
    assert!(refused.contains("Folders/Nope"), "{refused}");
    assert!(rig.bridges[0].folder("Folders/Nope").is_none());
}

#[tokio::test]
async fn a_message_gone_since_the_dry_run_is_reported_and_the_rest_applied() {
    let rig = rig().await;
    let args = json!({ "criteria": "x", "decisions": [
        { "emailId": id(1), "addLabels": ["Finance"] },
        { "emailId": id(2), "moveTo": "Archive" },
    ]});
    let preview = ok(&rig, "file_emails", args.clone()).await;
    assert_eq!(preview["counts"]["toChange"], 2, "{preview}");

    rig.bridges[0]
        .state()
        .folder_mut("INBOX")
        .unwrap()
        .messages
        .retain(|m| m.uid != 2);

    let mut apply = args;
    apply["dryRun"] = json!(false);
    apply["confirmed"] = json!(true);
    let done = ok(&rig, "file_emails", apply).await;
    assert_eq!(done["counts"]["conflicts"], 1, "{done}");
    assert_eq!(done["counts"]["succeeded"], 1);
    assert_eq!(result(&done, &id(2))["status"], "conflict");
    assert!(result(&done, &id(2))["error"].is_string());
    assert_eq!(subjects(&rig, "Labels/Finance"), vec!["Your receipt"]);
    assert!(subjects(&rig, "Archive").is_empty());
}

// ---- approval (PROTONMAIL_APPROVAL=elicit) ----

struct Person {
    asked: Mutex<Vec<String>>,
    answer: ElicitAction,
}

impl ElicitingServer for Person {
    fn can_elicit(&self) -> bool {
        true
    }
    async fn elicit(&self, message: &str, _timeout: Duration) -> Result<ElicitAction, ElicitError> {
        self.asked.lock().unwrap().push(message.to_owned());
        Ok(self.answer)
    }
}

async fn ask(rig: &Rig, person: &Person, args: Value) -> (bool, String) {
    let args = args.as_object().unwrap().clone();
    match rig.dispatcher.call_with("file_emails", args, person).await {
        Ok(result) => (
            result["isError"] == true,
            result["content"][0]["text"]
                .as_str()
                .unwrap_or("")
                .to_owned(),
        ),
        Err(error) => (true, error.message),
    }
}

fn eliciting() -> ProtonRuntimeConfig {
    ProtonRuntimeConfig {
        approval: Some(ApprovalMode::Elicit),
        ..runtime()
    }
}

#[test]
fn only_a_real_run_needs_approval() {
    let declared = declared_arguments("file_emails");
    let asks =
        |args: Value| needs_approval("file_emails", args.as_object().unwrap(), &declared).unwrap();
    assert!(!asks(json!({ "decisions": [] })), "dry run is the default");
    assert!(!asks(json!({ "dryRun": true })));
    assert!(asks(json!({ "dryRun": false })));
}

#[tokio::test]
async fn the_person_sees_every_change_and_a_decline_applies_nothing() {
    let rig = rig_with(eliciting()).await;
    let before = mailbox(&rig);
    let person = Person {
        asked: Mutex::new(Vec::new()),
        answer: ElicitAction::Decline,
    };
    let (dry_error, _) = ask(&rig, &person, filing(json!({}))).await;
    assert!(!dry_error);
    assert!(
        person.asked.lock().unwrap().is_empty(),
        "a dry run is not asked about"
    );

    let (error, text) = ask(&rig, &person, filing(json!({ "dryRun": false }))).await;
    assert!(error, "{text}");
    assert!(text.contains("declined"), "{text}");
    assert_eq!(mailbox(&rig), before);
    let asked = person.asked.lock().unwrap().clone();
    assert_eq!(asked.len(), 1);
    let question = &asked[0];
    for expected in [
        "Approve file_emails?",
        "Criteria (from the assistant): \"receipts to Finance\"",
        "Messages: 3",
        "Change: add label \"Finance\": 1 message(s)",
        "Change: move to \"Folders/Receipts\": 1 message(s)",
        "Change: remove label \"Old\": 1 message(s)",
        "subject \"Your receipt\"",
    ] {
        assert!(
            question.contains(expected),
            "{expected} not in:\n{question}"
        );
    }

    let yes = Person {
        asked: Mutex::new(Vec::new()),
        answer: ElicitAction::Accept,
    };
    let (error, text) = ask(&rig, &yes, filing(json!({ "dryRun": false }))).await;
    assert!(!error, "{text}");
    assert_eq!(subjects(&rig, "Folders/Receipts"), vec!["Your receipt"]);
}
