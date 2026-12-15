//! Stores written by the reference app (tests/fixtures/<store>/gen.mjs), with keys this app does not know and
//! values of the wrong type added by hand: they load, and a save keeps every key, in its place.
//! With PMB_FIXTURE_OUT set, the stores this app wrote are copied there (to check them in the reference by hand).
#![allow(clippy::unwrap_used)]

use std::path::{Path, PathBuf};

use chrono::Utc;
use pmb_core::types::{ProtonConnectionConfig, ProtonMailConfig};
use pmb_services::brief::BriefStore;
use pmb_services::category::CategoryService;
use pmb_services::commitment::{CommitmentService, CommitmentStatus};
use pmb_services::contact::{ContactPatch, ContactService};
use pmb_services::reply_reminder::ReplyReminderService;
use serde_json::{Map, Value};

fn fixture(store: &str) -> (tempfile::TempDir, PathBuf) {
    let from = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(store);
    let dir = tempfile::tempdir().unwrap();
    for entry in std::fs::read_dir(&from).unwrap() {
        let entry = entry.unwrap();
        if entry.file_name() != "gen.mjs" {
            std::fs::copy(entry.path(), dir.path().join(entry.file_name())).unwrap();
        }
    }
    (dir, from)
}

fn read(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// Equal as JSON text: key order counts.
fn assert_same(actual: &Value, expected: &Value) {
    assert_eq!(
        serde_json::to_string_pretty(actual).unwrap(),
        serde_json::to_string_pretty(expected).unwrap()
    );
}

fn export(dir: &Path, file: &str) {
    if let Some(out) = std::env::var_os("PMB_FIXTURE_OUT") {
        let out = PathBuf::from(out);
        std::fs::create_dir_all(&out).unwrap();
        std::fs::copy(dir.join(file), out.join(file)).unwrap();
    }
}

fn obj(value: &mut Value) -> &mut Map<String, Value> {
    value.as_object_mut().unwrap()
}

fn config(dir: &Path) -> ProtonMailConfig {
    let conn = ProtonConnectionConfig {
        host: "127.0.0.1".into(),
        port: 1,
        secure: false,
        secure_explicit: None,
        username: "owner@example.com".into(),
        password: "x".into(),
    };
    ProtonMailConfig {
        smtp: conn.clone(),
        imap: conn,
        data_dir: dir.display().to_string(),
        debug: false,
        cache_enabled: true,
        analytics_enabled: true,
        auto_sync: false,
        sync_interval: 5,
        runtime: Default::default(),
        accounts: vec![],
    }
}

#[test]
fn contacts_written_by_the_reference_load_and_survive_a_save() {
    let (dir, _) = fixture("contacts");
    let path = dir.path().join("contacts.json");
    let original = read(&path);
    let service = ContactService::new(&config(dir.path()));
    let list = service.list().unwrap();
    assert_eq!(list.len(), 3);
    assert_eq!(list[0].tags.as_deref().unwrap(), ["vip", "client"]);
    assert_eq!(list[0].aliases.as_deref().unwrap(), ["Annie"]);
    assert_eq!(
        list[1].org, None,
        "a number where text belongs reads as absent"
    );
    assert_eq!(list[2].display_name_from.as_deref(), Some("import"));
    assert_eq!(
        service.tags_for("ann.smith@gmail.com").unwrap(),
        ["vip", "client"]
    );

    // A save that changes nothing but the time it was touched.
    let bob = service
        .update("bob@example.org", &ContactPatch::default(), None)
        .unwrap()
        .contact
        .unwrap();
    let mut expected = original.clone();
    obj(&mut expected["items"][&bob.id])
        .insert("updatedAt".into(), Value::String(bob.updated_at.clone()));
    assert_same(&read(&path), &expected);
    export(dir.path(), "contacts.json");
}

#[test]
fn categories_written_by_the_reference_load_and_survive_a_save() {
    let (dir, _) = fixture("categories");
    let path = dir.path().join("categories.json");
    let original = read(&path);
    let service = CategoryService::new(dir.path());
    let state = service.list().unwrap();
    assert_eq!(state.categories.len(), 2);
    assert_eq!(state.categories[0].draft.automated, Some(true));
    assert_eq!(
        state.categories[1].draft.keywords, None,
        "a text where a list belongs reads as absent"
    );
    assert_eq!(state.learned.len(), 2);

    let defined = service
        .define(
            &serde_json::from_str(r#"{"name":"people"}"#).unwrap(),
            Utc::now(),
        )
        .unwrap();
    // `{ ...draft, createdAt, updatedAt }`: the fields in place, the dates last.
    let mut expected = original.clone();
    let people = obj(&mut expected["categories"][1]);
    let created = people.shift_remove("createdAt").unwrap();
    people.insert("createdAt".into(), created);
    people.insert(
        "updatedAt".into(),
        Value::String(defined.category.updated_at.unwrap()),
    );
    assert_same(&read(&path), &expected);
    export(dir.path(), "categories.json");
}

#[test]
fn commitments_written_by_the_reference_load_and_survive_a_save() {
    let (dir, _) = fixture("commitments");
    let path = dir.path().join("commitments.json");
    let original = read(&path);
    let ledger = CommitmentService::new(dir.path());
    let list = ledger.list().unwrap();
    assert_eq!(
        list.len(),
        2,
        "an entry that does not read as a commitment is kept, not listed"
    );
    assert_eq!(list[0].with.as_deref(), Some("pat@client.example"));
    let closed = ledger
        .close(&list[1].id, CommitmentStatus::Dismissed, Utc::now())
        .unwrap()
        .unwrap();
    let mut expected = original.clone();
    let item = obj(&mut expected["items"][1]);
    item.insert("status".into(), Value::String("dismissed".into()));
    item.insert("closedAt".into(), Value::String(closed.closed_at.unwrap()));
    assert_same(&read(&path), &expected);
    export(dir.path(), "commitments.json");
}

#[test]
fn a_brief_mark_written_by_the_reference_loads_and_survives_a_save() {
    let (dir, _) = fixture("brief");
    let path = dir.path().join("brief.json");
    let original = read(&path);
    let store = BriefStore::new(dir.path());
    let state = store.read().unwrap();
    assert_eq!(
        store.since_for(&state, "home"),
        Some("2026-10-22T08:00:00.000Z")
    );
    assert_eq!(
        store.since_for(&state, "other"),
        Some("2026-10-20T08:00:00.000Z")
    );
    store
        .mark_seen("2026-10-25T08:00:00.000Z", Some(&["work".to_owned()]))
        .unwrap();
    let mut expected = original.clone();
    obj(&mut expected["byAccount"]).insert(
        "work".into(),
        Value::String("2026-10-25T08:00:00.000Z".into()),
    );
    assert_same(&read(&path), &expected);
    export(dir.path(), "brief.json");
}

#[test]
fn reply_reminders_written_by_the_reference_load_and_survive_a_save() {
    let (dir, _) = fixture("reply-reminders");
    let path = dir.path().join("reply-reminders.json");
    let original = read(&path);
    let service = ReplyReminderService::new(&config(dir.path()));
    let list = service.list().unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].note.as_deref(), Some("ask about the budget"));
    assert!(list[0].due_notified_at.is_some());
    let taken = service.take_due(&[list[1].id.clone()], Utc::now()).unwrap();
    let mut expected = original.clone();
    obj(&mut expected["items"][&list[1].id]).insert(
        "dueNotifiedAt".into(),
        Value::String(taken[0].due_notified_at.clone().unwrap()),
    );
    assert_same(&read(&path), &expected);
    export(dir.path(), "reply-reminders.json");
}

#[test]
fn a_store_holding_null_is_an_error_and_left_alone_as_in_the_reference() {
    let dir = tempfile::tempdir().unwrap();
    let write = |file: &str| std::fs::write(dir.path().join(file), "null").unwrap();
    for file in [
        "contacts.json",
        "categories.json",
        "commitments.json",
        "brief.json",
        "reply-reminders.json",
    ] {
        write(file);
    }
    assert!(ContactService::new(&config(dir.path())).list().is_err());
    assert!(CategoryService::new(dir.path()).list().is_err());
    assert!(CommitmentService::new(dir.path()).list().is_err());
    assert!(BriefStore::new(dir.path()).read().is_err());
    assert!(
        ReplyReminderService::new(&config(dir.path()))
            .list()
            .is_err()
    );
    let names: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(!names.iter().any(|n| n.contains(".corrupt")), "{names:?}");
    // A list where an object belongs (or the reverse) reads as empty, as the reference's lenient reads do.
    std::fs::write(dir.path().join("commitments.json"), r#"{"items":{"a":1}}"#).unwrap();
    assert!(
        CommitmentService::new(dir.path())
            .list()
            .unwrap()
            .is_empty()
    );
    std::fs::write(dir.path().join("reply-reminders.json"), r#"{"items":[1]}"#).unwrap();
    assert!(
        ReplyReminderService::new(&config(dir.path()))
            .list()
            .unwrap()
            .is_empty()
    );
}
