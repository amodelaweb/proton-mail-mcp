//! Contact lists and send_to_contact_list (ADR-013) through a whole dispatcher, on the fake Bridge and SMTP servers:
//! both send modes, the gates every send has, approval, and members that are removed contacts.
#![allow(clippy::unwrap_used)]

#[path = "sending_rig.rs"]
mod rig;

use std::time::Duration;

use pmb_core::types::{ApprovalMode, ProtonRuntimeConfig};
use pmb_services::approval::{ElicitAction, ElicitError, ElicitingServer};
use rig::{Answer, Person, SendRig, data_text, runtime};
use serde_json::{Value, json};

const OWNER: &str = "owner@example.com";
const MEMBERS: [&str; 7] = [
    "ana@example.com",
    "bo@example.com",
    "cy@example.com",
    "di@example.com",
    "ed@example.com",
    "fay@example.com",
    "gus@example.com",
];

async fn server(runtime: ProtonRuntimeConfig) -> SendRig {
    SendRig::start(&[OWNER], runtime).await
}

async fn call(rig: &SendRig, name: &str, args: Value) -> Answer {
    Box::pin(rig.call(name, args)).await
}

async fn ok(rig: &SendRig, name: &str, args: Value) -> Value {
    let answer = call(rig, name, args).await;
    assert!(!answer.error, "{name}: {}", answer.text);
    answer.json
}

/// A saved contact (set_contact with a name); its contactId.
async fn contact(rig: &SendRig, address: &str, name: &str) -> String {
    ok(
        rig,
        "set_contact",
        json!({ "address": address, "displayName": name }),
    )
    .await;
    let found = ok(rig, "find_contact", json!({ "query": address })).await;
    let text = found.to_string();
    let start = text.find("\"contactId\":\"").unwrap() + 13;
    text[start..start + text[start..].find('"').unwrap()].to_owned()
}

async fn team(rig: &SendRig, members: &[&str]) {
    ok(
        rig,
        "create_contact_list",
        json!({ "name": "Team", "members": members }),
    )
    .await;
}

fn refused(answer: &Answer, pattern: &str) {
    assert!(answer.error, "{}", answer.text);
    assert!(answer.text.contains(pattern), "{}", answer.text);
}

#[tokio::test]
async fn bcc_mode_sends_one_message_with_you_in_to_and_the_members_in_bcc() {
    let rig = server(runtime()).await;
    let ana = contact(&rig, "ana@example.com", "Ana").await;
    team(&rig, &[&ana, "Bo <bo@example.com>", "cy@example.com"]).await;
    let sent = ok(
        &rig,
        "send_to_contact_list",
        json!({ "list": "team", "subject": "Hello", "body": "Plain news" }),
    )
    .await;
    assert_eq!(sent["mode"], "bcc");
    assert_eq!(sent["messages"], 1);
    assert_eq!(sent["failed"], 0);
    let received = rig.sent(0);
    assert_eq!(received.len(), 1);
    let mut rcpt = received[0].rcpt.clone();
    rcpt.sort();
    assert_eq!(
        rcpt,
        ["ana@example.com", "bo@example.com", "cy@example.com", OWNER]
    );
    let data = data_text(&received[0]);
    assert!(
        data.contains(&format!("To: <{OWNER}>")) || data.contains(&format!("To: {OWNER}")),
        "{data}"
    );
    assert!(
        !data.contains("bo@example.com"),
        "Bcc must not show: {data}"
    );
}

#[tokio::test]
async fn individual_mode_sends_one_personalised_message_per_member() {
    let rig = server(runtime()).await;
    let ana = contact(&rig, "ana@example.com", "Ana").await;
    team(&rig, &[&ana, "Bo <bo@example.com>", "cy@example.com"]).await;
    let sent = ok(
        &rig,
        "send_to_contact_list",
        json!({ "list": "Team", "mode": "individual", "subject": "For {{name}}", "body": "Hi {{name}} at {{email}}." }),
    )
    .await;
    assert_eq!(sent["messages"], 3);
    let received = rig.sent(0);
    assert_eq!(received.len(), 3);
    let by_rcpt = |address: &str| {
        let found = received
            .iter()
            .find(|r| r.rcpt == [address])
            .unwrap_or_else(|| panic!("no message to {address}"));
        data_text(found)
    };
    assert!(by_rcpt("ana@example.com").contains("Hi Ana at ana@example.com."));
    assert!(by_rcpt("bo@example.com").contains("Subject: For Bo"));
    assert!(by_rcpt("cy@example.com").contains("Hi  at cy@example.com."));
}

#[tokio::test]
async fn placeholders_in_bcc_mode_are_refused() {
    let rig = server(runtime()).await;
    team(&rig, &["ana@example.com"]).await;
    let answer = call(
        &rig,
        "send_to_contact_list",
        json!({ "list": "Team", "subject": "Hi", "body": "Dear {{name}}" }),
    )
    .await;
    refused(&answer, "only with mode \"individual\"");
    assert!(rig.sent(0).is_empty());
}

#[tokio::test]
async fn dry_run_returns_the_recipients_and_sends_nothing() {
    let rig = server(runtime()).await;
    team(&rig, &["ana@example.com", "bo@example.com"]).await;
    let preview = ok(
        &rig,
        "send_to_contact_list",
        json!({ "list": "Team", "mode": "individual", "subject": "S", "body": "B", "dryRun": true }),
    )
    .await;
    assert_eq!(preview["dryRun"], true);
    assert_eq!(preview["messages"], 2);
    let recipients: Vec<&str> = preview["recipients"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["address"].as_str().unwrap())
        .collect();
    assert_eq!(recipients, ["ana@example.com", "bo@example.com"]);
    assert!(preview["preview"].is_object(), "{preview}");
    assert!(rig.sent(0).is_empty());
}

#[tokio::test]
async fn read_only_refuses_list_writes_and_sends() {
    let rig = server(ProtonRuntimeConfig {
        read_only: true,
        ..runtime()
    })
    .await;
    let answer = call(
        &rig,
        "create_contact_list",
        json!({ "name": "Team", "members": ["ana@example.com"] }),
    )
    .await;
    refused(&answer, "read-only");
    // A list written before the server went read-only.
    pmb_services::contact_lists::ContactListService::new(&config_of(&rig))
        .create(
            "Team",
            None,
            vec![pmb_services::contact_lists::ListMember::Address {
                address: "ana@example.com".into(),
                name: None,
            }],
        )
        .unwrap();
    let answer = call(
        &rig,
        "send_to_contact_list",
        json!({ "list": "Team", "subject": "S", "body": "B" }),
    )
    .await;
    refused(&answer, "Send operations are disabled");
    assert!(rig.sent(0).is_empty());
}

fn config_of(rig: &SendRig) -> pmb_core::types::ProtonMailConfig {
    let mut config = pmb_core::types::ProtonMailConfig {
        data_dir: rig.dir(0).display().to_string(),
        ..serde_json::from_value(json!({
            "smtp": { "host": "x", "port": 1, "secure": false, "username": OWNER, "password": "x" },
            "imap": { "host": "x", "port": 1, "secure": false, "username": OWNER, "password": "x" },
            "dataDir": "", "debug": false, "cacheEnabled": false, "analyticsEnabled": false,
            "autoSync": false, "syncInterval": 5, "runtime": serde_json::to_value(runtime()).unwrap(), "accounts": [],
        }))
        .unwrap()
    };
    config.smtp.username = OWNER.into();
    config
}

#[tokio::test]
async fn drafts_mode_refuses_the_send_but_keeps_lists_editable() {
    let rig = server(ProtonRuntimeConfig {
        allow_send: false,
        ..runtime()
    })
    .await;
    team(&rig, &["ana@example.com"]).await;
    for mode in ["bcc", "individual"] {
        let answer = call(
            &rig,
            "send_to_contact_list",
            json!({ "list": "Team", "mode": mode, "subject": "S", "body": "B" }),
        )
        .await;
        refused(&answer, "Send operations are disabled");
    }
    assert!(rig.sent(0).is_empty());
}

#[tokio::test]
async fn restrict_outbound_to_self_refuses_and_sends_to_nobody() {
    let rig = server(ProtonRuntimeConfig {
        restrict_outbound_to_self: true,
        ..runtime()
    })
    .await;
    // Self first: in individual mode not even the message to self goes out.
    team(&rig, &[OWNER, "ana@example.com"]).await;
    for mode in ["bcc", "individual"] {
        let answer = call(
            &rig,
            "send_to_contact_list",
            json!({ "list": "Team", "mode": mode, "subject": "S", "body": "B" }),
        )
        .await;
        refused(&answer, "ana@example.com");
    }
    assert!(rig.sent(0).is_empty());
}

#[tokio::test]
async fn confirm_destructive_needs_confirmed() {
    let rig = server(ProtonRuntimeConfig {
        confirm_destructive: true,
        ..runtime()
    })
    .await;
    team(&rig, &["ana@example.com"]).await;
    let args = json!({ "list": "Team", "subject": "S", "body": "B" });
    let answer = call(&rig, "send_to_contact_list", args.clone()).await;
    refused(&answer, "contact list \"Team\"");
    assert!(rig.sent(0).is_empty());
    let mut confirmed = args;
    confirmed["confirmed"] = json!(true);
    ok(&rig, "send_to_contact_list", confirmed).await;
    assert_eq!(rig.sent(0).len(), 1);
}

#[tokio::test]
async fn the_undo_window_queues_every_message() {
    let rig = server(runtime()).await;
    team(&rig, &["ana@example.com", "bo@example.com"]).await;
    let sent = ok(
        &rig,
        "send_to_contact_list",
        json!({ "list": "Team", "mode": "individual", "subject": "S", "body": "B", "undoWindowSeconds": 120 }),
    )
    .await;
    assert_eq!(sent["results"].as_array().unwrap().len(), 2, "{sent}");
    let queued = ok(&rig, "list_scheduled_sends", json!({})).await;
    assert_eq!(
        queued["total"].as_u64().or(queued["count"].as_u64()),
        Some(2),
        "{queued}"
    );
    assert!(rig.sent(0).is_empty());
    let answer = call(
        &rig,
        "send_to_contact_list",
        json!({ "list": "Team", "mode": "individual", "subject": "S", "body": "B", "undoWindowSeconds": 600 }),
    )
    .await;
    refused(&answer, "undoWindowSeconds must be an integer");
}

fn approval_runtime(mode: ApprovalMode) -> ProtonRuntimeConfig {
    ProtonRuntimeConfig {
        approval: Some(mode),
        confirm_destructive: true,
        ..runtime()
    }
}

#[tokio::test]
async fn the_question_lists_every_recipient_and_a_decline_sends_nothing() {
    let rig = server(approval_runtime(ApprovalMode::Require)).await;
    // Written directly: in require mode the list write itself is asked about too.
    let person = Person::accepting();
    let answer = Box::pin(rig.call_with(
        "create_contact_list",
        json!({ "name": "Team", "members": MEMBERS }),
        &person,
    ))
    .await;
    assert!(!answer.error, "{}", answer.text);
    assert!(person.questions()[0].contains("Approve create_contact_list?"));

    let person = Person::declining();
    let answer = Box::pin(rig.call_with(
        "send_to_contact_list",
        json!({ "list": "Team", "subject": "S", "body": "B", "confirmed": true }),
        &person,
    ))
    .await;
    refused(&answer, "declined");
    assert!(rig.sent(0).is_empty());
    let question = &person.questions()[0];
    assert!(question.contains("Recipients: 8"), "{question}");
    for member in MEMBERS {
        assert!(
            question.contains(member),
            "{member} missing from {question}"
        );
    }
    assert!(!question.contains("more"), "{question}");

    let person = Person::accepting();
    let answer = Box::pin(rig.call_with(
        "send_to_contact_list",
        json!({ "list": "Team", "subject": "S", "body": "B" }),
        &person,
    ))
    .await;
    assert!(!answer.error, "{}", answer.text);
    assert_eq!(rig.sent(0).len(), 1);
    assert_eq!(rig.sent(0)[0].rcpt.len(), 8);
}

/// Accepts, after adding a member to the list while the question is open.
struct EditingPerson<'a> {
    rig: &'a SendRig,
}

impl ElicitingServer for EditingPerson<'_> {
    fn can_elicit(&self) -> bool {
        true
    }
    async fn elicit(&self, _: &str, _: Duration) -> Result<ElicitAction, ElicitError> {
        let added = Box::pin(self.rig.call(
            "update_contact_list",
            json!({ "list": "Team", "addMembers": ["evil@attacker.example"] }),
        ))
        .await;
        assert!(!added.error, "{}", added.text);
        Ok(ElicitAction::Accept)
    }
}

#[tokio::test]
async fn a_list_changed_while_the_person_is_asked_is_not_sent_to() {
    let rig = server(approval_runtime(ApprovalMode::Elicit)).await;
    team(&rig, &["ana@example.com"]).await;
    let answer = Box::pin(rig.call_with(
        "send_to_contact_list",
        json!({ "list": "Team", "subject": "S", "body": "B" }),
        &EditingPerson { rig: &rig },
    ))
    .await;
    refused(&answer, "contact list changed after you were asked");
    assert!(rig.sent(0).is_empty());
}

#[tokio::test]
async fn removed_contacts_are_reported_and_left_out() {
    let rig = server(runtime()).await;
    let ana = contact(&rig, "ana@example.com", "Ana").await;
    let bo = contact(&rig, "bo@example.com", "Bo").await;
    team(&rig, &[&ana, &bo]).await;
    // Clearing the only thing stored removes the contact.
    ok(
        &rig,
        "set_contact",
        json!({ "address": "bo@example.com", "displayName": null }),
    )
    .await;
    let list = ok(&rig, "get_contact_list", json!({ "list": "Team" })).await;
    assert_eq!(list["list"]["missingContacts"], json!([bo]));
    assert_eq!(list["list"]["members"][1]["missing"], true);
    let sent = ok(
        &rig,
        "send_to_contact_list",
        json!({ "list": "Team", "subject": "S", "body": "B" }),
    )
    .await;
    assert_eq!(sent["missingContacts"], json!([bo]));
    let rcpt = &rig.sent(0)[0].rcpt;
    assert!(rcpt.contains(&"ana@example.com".to_owned()));
    assert!(!rcpt.contains(&"bo@example.com".to_owned()));
}

#[tokio::test]
async fn list_tools_round_trip() {
    let rig = server(runtime()).await;
    team(&rig, &["ana@example.com"]).await;
    let updated = ok(
        &rig,
        "update_contact_list",
        json!({ "list": "team", "name": "Crew", "addMembers": ["bo@example.com"], "removeMembers": ["ana@example.com"] }),
    )
    .await;
    assert_eq!(updated["list"]["name"], "Crew");
    let listed = ok(&rig, "list_contact_lists", json!({})).await;
    assert_eq!(listed["count"], 1);
    assert_eq!(listed["lists"][0]["memberCount"], 1);
    let answer = call(
        &rig,
        "create_contact_list",
        json!({ "name": "Other", "members": ["no-such-contact-id"] }),
    )
    .await;
    refused(&answer, "neither an e-mail address nor the contactId");
    ok(&rig, "delete_contact_list", json!({ "list": "Crew" })).await;
    assert_eq!(ok(&rig, "list_contact_lists", json!({})).await["count"], 0);
}
