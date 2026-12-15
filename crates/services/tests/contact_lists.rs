//! The contact list store (ADR-013): what is kept on disk, and what it refuses.
#![allow(clippy::unwrap_used)]

use std::path::Path;

use pmb_core::types::{ProtonConnectionConfig, ProtonMailConfig};
use pmb_services::contact_lists::{ContactListService, ListMember, ListUpdate, MAX_MEMBERS};
use serde_json::Value;

fn config(dir: &Path) -> ProtonMailConfig {
    let conn = ProtonConnectionConfig {
        host: "x".into(),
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

fn address(text: &str) -> ListMember {
    ListMember::Address {
        address: text.into(),
        name: None,
    }
}

fn err<T: std::fmt::Debug>(result: pmb_services::Result<T>, pattern: &str) {
    let error = result.unwrap_err().to_string();
    assert!(error.contains(pattern), "{error}");
}

#[test]
fn a_list_round_trips_through_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let store = ContactListService::new(&config(dir.path()));
    let created = store
        .create(
            "  Team  ",
            Some("Weekly update".into()),
            vec![
                address("ANA@Example.com"),
                ListMember::Address {
                    address: "bo@example.com".into(),
                    name: Some("Bo".into()),
                },
                ListMember::Contact {
                    contact_id: "c-1".into(),
                },
                address("ana@example.com"),
            ],
        )
        .unwrap();
    assert_eq!(created.name, "Team");
    // Lowercased and deduplicated.
    assert_eq!(created.members.len(), 3);

    // A new instance reads what the first wrote.
    let again = ContactListService::new(&config(dir.path()));
    assert_eq!(again.get(&created.id).unwrap(), created);
    assert_eq!(again.get("team").unwrap(), created);
    let raw: Value = serde_json::from_str(
        &std::fs::read_to_string(dir.path().join("contact-lists.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(raw["version"], 1);
    let record = &raw["items"][&created.id];
    assert_eq!(record["members"][0]["address"], "ana@example.com");
    assert_eq!(record["members"][1]["name"], "Bo");
    assert_eq!(record["members"][2]["contactId"], "c-1");
    assert!(record["createdAt"].is_string());

    let updated = again
        .update(
            "Team",
            ListUpdate {
                name: Some("Core team".into()),
                description: Some(None),
                add_members: vec![address("cy@example.com")],
                remove_members: vec!["ANA@example.com".into(), "c-1".into()],
            },
        )
        .unwrap();
    assert_eq!(updated.name, "Core team");
    assert_eq!(updated.description, None);
    let keys: Vec<String> = updated
        .members
        .iter()
        .map(|m| serde_json::to_value(m).unwrap().to_string())
        .collect();
    assert_eq!(
        keys,
        [
            r#"{"address":"bo@example.com","name":"Bo"}"#,
            r#"{"address":"cy@example.com"}"#
        ]
    );
    assert_eq!(store.list().unwrap(), vec![updated.clone()]);

    store.delete("core TEAM").unwrap();
    assert!(again.list().unwrap().is_empty());
    err(store.get(&updated.id), "No contact list");
}

#[test]
fn bad_input_is_refused_and_nothing_is_written() {
    let dir = tempfile::tempdir().unwrap();
    let store = ContactListService::new(&config(dir.path()));
    err(store.create(" ", None, vec![]), "name must be 1-100");
    err(
        store.create(&"x".repeat(101), None, vec![]),
        "name must be 1-100",
    );
    err(
        store.create("A", None, vec![address("not an address")]),
        "is not an e-mail address",
    );
    let too_many = (0..=MAX_MEMBERS)
        .map(|i| address(&format!("p{i}@example.com")))
        .collect();
    err(store.create("A", None, too_many), "at most 100 members");
    assert!(store.list().unwrap().is_empty());

    store.create("Friends", None, vec![]).unwrap();
    err(store.create("FRIENDS", None, vec![]), "already exists");
    store.create("Family", None, vec![]).unwrap();
    err(
        store.update(
            "Family",
            ListUpdate {
                name: Some("friends".into()),
                ..ListUpdate::default()
            },
        ),
        "already exists",
    );
    err(
        store.update(
            "Family",
            ListUpdate {
                remove_members: vec!["nobody@example.com".into()],
                ..ListUpdate::default()
            },
        ),
        "is not a member of Family",
    );
    err(store.delete("Nope"), "No contact list");
}

#[test]
fn a_corrupt_file_is_set_aside_and_the_store_starts_empty() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("contact-lists.json");
    std::fs::write(&path, "{ not json").unwrap();
    let store = ContactListService::new(&config(dir.path()));
    assert!(store.list().unwrap().is_empty());
    assert!(dir.path().join("contact-lists.json.corrupt").exists());
    store.create("Fresh", None, vec![]).unwrap();
    assert_eq!(store.list().unwrap().len(), 1);
}
