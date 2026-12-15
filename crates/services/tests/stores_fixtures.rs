//! Stores written by the TypeScript reference (tests/fixtures/<store>/gen.mjs, with unknown keys added by hand) load
//! in Rust, and a Rust write keeps every key, unknown ones included, in the file's order.
#![cfg(unix)]
#![allow(clippy::unwrap_used)]

mod stores_common;

use std::path::{Path, PathBuf};

use chrono::Utc;
use pmb_core::types::{DraftStatus, Priority, RemoteSyncState};
use pmb_services::draft_store::DraftStoreService;
use pmb_services::event_log::{EventLogService, EventType, NewEvent};
use pmb_services::template::TemplateService;
use pmb_services::triage_plan::{PlanStatus, PlanUndo, TriagePlanService};
use pmb_services::undo_journal::{JournalStatus, UndoJournalService};
use serde_json::{Value, json};
use stores_common::owner;

const CENTURY_MS: i64 = 100 * 365 * 24 * 3600 * 1000;

fn fixture(store: &str, file: &str) -> String {
    let path: PathBuf = [env!("CARGO_MANIFEST_DIR"), "tests/fixtures", store, file]
        .iter()
        .collect();
    std::fs::read_to_string(path).unwrap()
}

/// A temp data dir holding `text` as `file`.
fn data_dir(file: &str, text: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(file), text).unwrap();
    dir
}

fn read(dir: &Path, file: &str) -> String {
    std::fs::read_to_string(dir.join(file)).unwrap()
}

/// Same keys in the same order, same values, same two-space layout as `JSON.stringify(value, null, 2)`.
fn assert_same_file(actual: &str, expected: &Value) {
    assert_eq!(actual, serde_json::to_string_pretty(expected).unwrap());
}

#[test]
fn drafts_written_by_the_reference_load_and_survive_a_rust_write() {
    let mut expected: Value = serde_json::from_str(&fixture("drafts", "drafts.json")).unwrap();
    let ids: Vec<String> = expected["drafts"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    let (full, sent) = (&ids[0], &ids[1]);
    // A sent draft is pruned 30 days after it was sent: keep the fixture's one young.
    expected["drafts"][sent]["sentAt"] = json!(pmb_core::js::now_iso());
    let dir = data_dir(
        "drafts.json",
        &serde_json::to_string_pretty(&expected).unwrap(),
    );
    let store = DraftStoreService::new(&owner(dir.path()));

    let draft = store.get_draft(full).unwrap();
    assert_eq!(draft.priority, Some(Priority::High));
    assert_eq!(draft.remote_sync_state, RemoteSyncState::Synced);
    assert_eq!(draft.remote_draft.as_ref().unwrap().uid, Some(3));
    assert_eq!(
        draft.attachments[0].content_type.as_deref(),
        Some("text/plain")
    );
    assert_eq!(draft.subject, "Re: Zażółć 😀");
    assert_eq!(store.get_draft(sent).unwrap().status, DraftStatus::Sent);
    assert_eq!(store.list_drafts(true).unwrap().len(), 2);

    let failed = store.mark_remote_sync_error(full, "boom").unwrap();
    expected["updatedAt"] = json!(failed.updated_at);
    let record = &mut expected["drafts"][full];
    record["updatedAt"] = json!(failed.updated_at);
    record["remoteSyncState"] = json!("sync_failed");
    record["remoteSyncError"] = json!("boom");
    assert_same_file(&read(dir.path(), "drafts.json"), &expected);
}

#[test]
fn templates_written_by_the_reference_load_and_survive_a_rust_write() {
    let text = fixture("templates", "templates.json");
    let dir = data_dir("templates.json", &text);
    let service = TemplateService::new(&owner(dir.path()));
    let list = service.list().unwrap();
    let names: Vec<&str> = list.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["plain", "welcome"]);
    assert_eq!(list[1].variables, ["imię", "order.id"]);
    assert!(list[1].is_html);

    let temporary = service.create("temporary", "s", "b", false).unwrap();
    service.delete(&temporary.id).unwrap();
    assert_eq!(read(dir.path(), "templates.json"), text);
}

#[test]
fn an_event_log_written_by_the_reference_loads_and_survives_rotation() {
    let text = fixture("events", "events.jsonl");
    let lines: Vec<&str> = text.lines().collect();
    // The fixture is the generation before the current one; the current one is full, so the next append rotates and
    // rewrites the important events of the fixture next to the current ones.
    let dir = data_dir("events.1.jsonl", &text);
    let log = EventLogService::new(dir.path(), "owner@example.com");
    let all = log.read_all().unwrap();
    assert_eq!(all.len(), 3);
    assert_eq!(all[0].from.as_deref(), Some("ann@example.com"));
    assert_eq!(all[1].extra.get("futureField"), Some(&json!(1)));

    let filler: Vec<NewEvent> = (0..1000)
        .map(|i| NewEvent {
            email_id: Some(format!("INBOX::{i}")),
            ..NewEvent::new(EventType::AutoresponderReplied)
        })
        .collect();
    let appended = log.append(filler, Utc::now()).unwrap();
    assert_eq!(
        appended[0].seq,
        all[2].seq + 1,
        "numbers continue from the reference's"
    );
    log.append(vec![NewEvent::new(EventType::PlanUndone)], Utc::now())
        .unwrap();

    let rotated = read(dir.path(), "events.1.jsonl");
    let rotated: Vec<&str> = rotated.lines().collect();
    assert_eq!(
        rotated[..2],
        lines[1..],
        "send.failed and plan.applied are kept byte for byte"
    );
    assert_eq!(rotated.len(), 1002);
}

#[test]
fn undo_journals_written_by_the_reference_load_and_survive_a_rust_write() {
    let text = fixture("undo-journals", "undo-journals.json");
    let dir = data_dir("undo-journals.json", &text);
    let service = UndoJournalService::new(dir.path(), Some(CENTURY_MS));
    let journals = service.list().unwrap();
    assert_eq!(journals.len(), 3);
    assert_eq!(journals[0].status, JournalStatus::Done);
    let item = &journals[0].items[0];
    assert_eq!(
        item.moved_to.as_ref().unwrap().email_id.as_deref(),
        Some("Archive::9")
    );
    assert_eq!(item.extra.get("futureItemField"), Some(&json!(1)));
    assert_eq!(
        journals[1].irreversible.as_deref(),
        Some("permanent delete")
    );
    assert_eq!(journals[2].status, JournalStatus::Undoing);

    // Writing the same items back changes nothing in the file.
    service
        .complete(&journals[0].id, journals[0].items.clone())
        .unwrap();
    assert_eq!(read(dir.path(), "undo-journals.json"), text);
}

#[test]
fn triage_plans_written_by_the_reference_load_and_survive_a_rust_write() {
    let text = fixture("triage-plans", "triage-plans.json");
    let dir = data_dir("triage-plans.json", &text);
    let service = TriagePlanService::new(dir.path(), None);
    let plans = service.list().unwrap();
    assert_eq!(plans.len(), 2);
    assert_eq!(plans[0].status, PlanStatus::Applied);
    assert_eq!(plans[0].items[2].n, 3);
    let applied = plans[0].applied.clone().unwrap();
    assert!(
        matches!(&applied[0].undo, Some(PlanUndo::Move { back_to, extra, .. }) if back_to == "INBOX" && extra.contains_key("futureUndoField"))
    );
    assert_eq!(
        service.declined_senders().unwrap(),
        ["d@x.example".to_owned()].into()
    );

    // Item 1 is not undone yet, so the plan stays applied: the file must not change at all.
    service.mark_undone(&plans[0].id, applied).unwrap();
    assert_eq!(read(dir.path(), "triage-plans.json"), text);
}

#[test]
fn a_record_with_a_field_of_the_wrong_type_is_skipped_not_the_store() {
    let mut drafts: Value = serde_json::from_str(&fixture("drafts", "drafts.json")).unwrap();
    let ids: Vec<String> = drafts["drafts"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    drafts["drafts"][&ids[0]]["subject"] = json!(5);
    let dir = data_dir(
        "drafts.json",
        &serde_json::to_string_pretty(&drafts).unwrap(),
    );
    let store = DraftStoreService::new(&owner(dir.path()));
    assert_eq!(store.list_drafts(true).unwrap().len(), 1);
    assert!(store.get_draft(&ids[0]).is_err());
    store.mark_remote_sync_error(&ids[1], "x").unwrap();
    let after: Value = serde_json::from_str(&read(dir.path(), "drafts.json")).unwrap();
    assert_eq!(
        after["drafts"][&ids[0]], drafts["drafts"][&ids[0]],
        "the unreadable record is kept as it was"
    );

    let mut plans: Value =
        serde_json::from_str(&fixture("triage-plans", "triage-plans.json")).unwrap();
    plans["plans"][1]["items"] = json!("oops");
    let dir = data_dir(
        "triage-plans.json",
        &serde_json::to_string_pretty(&plans).unwrap(),
    );
    let service = TriagePlanService::new(dir.path(), None);
    assert_eq!(service.list().unwrap().len(), 1);
    service.create(vec![], Utc::now()).unwrap();
    let after: Value = serde_json::from_str(&read(dir.path(), "triage-plans.json")).unwrap();
    assert_eq!(after["plans"][1], plans["plans"][1]);

    let mut journals: Value =
        serde_json::from_str(&fixture("undo-journals", "undo-journals.json")).unwrap();
    journals["journals"][1]["status"] = json!(7);
    let dir = data_dir(
        "undo-journals.json",
        &serde_json::to_string_pretty(&journals).unwrap(),
    );
    let service = UndoJournalService::new(dir.path(), Some(CENTURY_MS));
    assert_eq!(service.list().unwrap().len(), 2);

    let mut events = fixture("events", "events.jsonl");
    events.push_str("{\"seq\":1797114199699,\"at\":\"2026-12-01T10:00:00.000Z\",\"type\":\"send.sent\",\"subject\":5}\n");
    let dir = data_dir("events.jsonl", &events);
    let all = EventLogService::new(dir.path(), "owner@example.com")
        .read_all()
        .unwrap();
    assert_eq!(all.len(), 4);
    assert_eq!(
        (all[3].subject.as_deref(), all[3].extra.get("subject")),
        (None, Some(&json!(5)))
    );
}

/// Writes Rust-made stores to `$PMB_EXPORT_DIR` for a by-hand check that the reference reads them.
#[test]
#[ignore = "by hand: PMB_EXPORT_DIR=<dir> cargo test -p pmb-services --test stores_fixtures -- --ignored"]
fn export_rust_written_stores() {
    let dir = PathBuf::from(std::env::var("PMB_EXPORT_DIR").unwrap());
    std::fs::create_dir_all(&dir).unwrap();
    let config = owner(&dir);
    let drafts = DraftStoreService::new(&config);
    let draft = drafts
        .create_draft(pmb_services::draft_store::CreateDraftInput {
            to: vec!["a@example.com".into()],
            subject: "from rust".into(),
            body: "b".into(),
            priority: Some(Priority::Low),
            ..Default::default()
        })
        .unwrap();
    drafts.mark_remote_sync_error(&draft.id, "boom").unwrap();
    TemplateService::new(&config)
        .create("rust", "Hi {{name}}", "b", false)
        .unwrap();
    EventLogService::new(&dir, "owner@example.com")
        .append(
            vec![NewEvent {
                ref_id: Some("send.1".into()),
                ..NewEvent::new(EventType::SendSent)
            }],
            Utc::now(),
        )
        .unwrap();
    let undo = UndoJournalService::new(&dir, None);
    let journal = undo
        .begin(
            pmb_services::undo_journal::UndoTool::BulkMove,
            vec![],
            None,
            Utc::now(),
        )
        .unwrap();
    undo.complete(&journal.id, vec![]).unwrap();
    let triage = TriagePlanService::new(&dir, None);
    let plan = triage.create(vec![], Utc::now()).unwrap();
    triage.begin_apply(&plan.id).unwrap();
}
