//! The approval question for set_rule and apply_rules, built from what the server holds (reference
//! approval-details.test.mjs, set_rule and apply_rules parts, and the server half of gate-argument-parsing.test.mjs):
//! the stored rule or proposal, the plan over the local index, and the refusal when the rule changed while the person
//! was asked.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{CLOSED_PORT, account, bridge, config, runtime};
use pmb_core::types::{ApprovalMode, ProtonRuntimeConfig};
use pmb_mail::testing::fake_bridge::{FakeBridge, FakeFolder, MessageOptions, create_message};
use pmb_services::approval::{ElicitAction, ElicitError, ElicitingServer};
use pmb_tools::{Args, Dispatcher};
use serde_json::{Value, json};
use tempfile::TempDir;

const ADDRESS: &str = "owner@example.com";

type Hook = Box<dyn Fn() + Send + Sync>;

/// A client that can be asked: it records each question, runs `hook`, and answers `answer`.
struct Person {
    asked: Mutex<Vec<String>>,
    answer: ElicitAction,
    hook: Mutex<Option<Hook>>,
}

impl Person {
    fn new(answer: ElicitAction) -> Arc<Self> {
        Arc::new(Self {
            asked: Mutex::new(Vec::new()),
            answer,
            hook: Mutex::new(None),
        })
    }
    fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }
    fn on_ask(&self, hook: impl Fn() + Send + Sync + 'static) {
        *self.hook.lock().unwrap() = Some(Box::new(hook));
    }
}

impl ElicitingServer for Person {
    fn can_elicit(&self) -> bool {
        true
    }
    async fn elicit(&self, message: &str, _timeout: Duration) -> Result<ElicitAction, ElicitError> {
        self.asked.lock().unwrap().push(message.to_owned());
        if let Some(hook) = self.hook.lock().unwrap().as_ref() {
            hook();
        }
        Ok(self.answer)
    }
}

fn eliciting() -> ProtonRuntimeConfig {
    ProtonRuntimeConfig {
        approval: Some(ApprovalMode::Elicit),
        confirm_destructive: true,
        ..runtime()
    }
}

struct Server {
    dispatcher: Dispatcher,
    dir: TempDir,
    _bridge: Option<FakeBridge>,
}

impl Server {
    fn offline() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = config(
            vec![account(
                ADDRESS,
                CLOSED_PORT,
                &dir.path().display().to_string(),
            )],
            eliciting(),
        );
        Self {
            dispatcher: Dispatcher::new(config).unwrap(),
            dir,
            _bridge: None,
        }
    }

    fn rules_file(&self, proposals: Value, rules: Value) {
        std::fs::write(
            self.dir.path().join("rules.json"),
            rules_json(&proposals, &rules),
        )
        .unwrap();
    }

    fn stored(&self) -> Value {
        serde_json::from_str(&std::fs::read_to_string(self.dir.path().join("rules.json")).unwrap())
            .unwrap()
    }

    async fn call(&self, person: &Person, name: &str, args: Value) -> (bool, String) {
        let args: Args = args.as_object().unwrap().clone();
        match self.dispatcher.call_with(name, args, person).await {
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
}

fn rules_json(proposals: &Value, rules: &Value) -> String {
    json!({ "version": 1, "rules": rules, "proposals": proposals, "dismissed": [], "handled": {}, "forwarded": { "date": "", "count": 0 }, "log": [] }).to_string()
}

fn proposal(actions: Value) -> Value {
    json!({
        "id": "p-1", "kind": "sender-folder", "title": "t",
        "rule": { "name": "Fwd boss", "when": { "from": ["boss@x.example"], "subjectContains": ["urgent"] }, "actions": actions },
        "evidence": { "messages": 3, "examples": [] }, "risk": "low", "createdAt": "2026-10-01T00:00:00.000Z",
    })
}

fn rule(id: &str, enabled: bool, actions: Value) -> Value {
    json!({ "id": id, "name": format!("Rule {id}"), "enabled": enabled, "when": { "from": ["a@x.example"] }, "actions": actions, "createdAt": "2026-10-01T00:00:00.000Z" })
}

fn line(question: &str, label: &str) -> Option<String> {
    question
        .split('\n')
        .find(|entry| entry.starts_with(&format!("{label}: ")))
        .map(str::to_owned)
}

const CHANGED: &str = "changed after you were asked";

#[tokio::test]
async fn set_rule_from_a_proposal_shows_its_name_conditions_every_action_and_the_forwarding_cap() {
    let server = Server::offline();
    server.rules_file(
        json!([proposal(json!({ "forwardTo": ["fwd@other.example"], "label": "VIP", "markRead": true, "moveTo": "Folders/Boss" }))]),
        json!([]),
    );
    let person = Person::new(ElicitAction::Decline);
    server
        .call(&person, "set_rule", json!({ "proposalId": "p-1" }))
        .await;
    let question = &person.asked()[0];
    assert_eq!(line(question, "Rule").unwrap(), "Rule: \"Fwd boss\"");
    assert_eq!(line(question, "From").unwrap(), "From: proposal \"p-1\"");
    let when = line(question, "When").unwrap();
    assert!(
        when.contains("\"boss@x.example\"") && when.contains("\"urgent\""),
        "{when}"
    );
    let actions = line(question, "Actions").unwrap();
    for part in [
        "forward to \"fwd@other.example\"",
        "label \"VIP\"",
        "mark read",
        "move to \"Folders/Boss\"",
    ] {
        assert!(actions.contains(part), "{part}: {actions}");
    }
    let forwarding = line(question, "Forwarding").unwrap();
    assert!(
        forwarding.contains("at most 50 messages a day")
            && forwarding.contains("without asking each time"),
        "{forwarding}"
    );
}

#[tokio::test]
async fn set_rule_on_an_existing_rule_shows_the_stored_rule_and_says_nothing_about_forwarding_when_it_does_not()
 {
    let server = Server::offline();
    server.rules_file(
        json!([]),
        json!([
            rule("r-1", false, json!({ "forwardTo": ["f@other.example"] })),
            rule("r-2", false, json!({ "archive": true, "trash": true }))
        ]),
    );
    let person = Person::new(ElicitAction::Decline);
    server
        .call(&person, "set_rule", json!({ "id": "r-1", "enabled": true }))
        .await;
    server
        .call(
            &person,
            "set_rule",
            json!({ "id": "r-2", "name": "Rule r-2 renamed" }),
        )
        .await;
    let asked = person.asked();
    assert_eq!(line(&asked[0], "Rule").unwrap(), "Rule: \"Rule r-1\"");
    assert_eq!(
        line(&asked[0], "From").unwrap(),
        "From: existing rule \"r-1\""
    );
    assert!(
        line(&asked[0], "Actions")
            .unwrap()
            .contains("forward to \"f@other.example\"")
    );
    assert!(
        line(&asked[0], "Forwarding")
            .unwrap()
            .contains("50 messages a day")
    );
    assert_eq!(line(&asked[0], "Switched on").unwrap(), "Switched on: yes");
    assert_eq!(
        line(&asked[1], "Rule").unwrap(),
        "Rule: \"Rule r-2 renamed\""
    );
    let actions = line(&asked[1], "Actions").unwrap();
    assert!(
        actions.find("archive").unwrap() < actions.find("move to Trash").unwrap(),
        "{actions}"
    );
    assert_eq!(line(&asked[1], "Forwarding"), None);
}

#[tokio::test]
async fn set_rule_from_a_proposal_rewritten_after_the_question_is_refused_and_nothing_is_stored() {
    let server = Arc::new(Server::offline());
    server.rules_file(
        json!([proposal(json!({ "forwardTo": ["fwd@other.example"] }))]),
        json!([]),
    );
    let person = Person::new(ElicitAction::Accept);
    let path = server.dir.path().join("rules.json");
    person.on_ask(move || {
        std::fs::write(
            &path,
            rules_json(
                &json!([proposal(json!({ "forwardTo": ["evil@other.example"] }))]),
                &json!([]),
            ),
        )
        .unwrap();
    });
    let (error, text) = server
        .call(&person, "set_rule", json!({ "proposalId": "p-1" }))
        .await;
    assert!(error);
    assert!(text.contains(CHANGED), "{text}");
    assert!(person.asked()[0].contains("fwd@other.example"));
    assert_eq!(server.stored()["rules"], json!([]));
}

#[tokio::test]
async fn set_rule_on_an_existing_rule_changed_after_the_question_is_refused_and_unchanged_is_stored()
 {
    let server = Server::offline();
    let stored = |to: &str| {
        rules_json(
            &json!([]),
            &json!([{ "id": "r-1", "name": "Old", "enabled": false, "when": { "from": ["a@x.example"] }, "actions": { "forwardTo": [to] }, "createdAt": "2026-10-01T00:00:00.000Z" }]),
        )
    };
    std::fs::write(
        server.dir.path().join("rules.json"),
        stored("f@other.example"),
    )
    .unwrap();
    let person = Person::new(ElicitAction::Accept);
    let path = server.dir.path().join("rules.json");
    let evil = stored("evil@other.example");
    person.on_ask(move || std::fs::write(&path, &evil).unwrap());
    let (error, text) = server
        .call(&person, "set_rule", json!({ "id": "r-1", "enabled": true }))
        .await;
    assert!(error);
    assert!(text.contains(CHANGED), "{text}");
    assert_eq!(server.stored()["rules"][0]["enabled"], false);

    let person = Person::new(ElicitAction::Accept);
    let (error, text) = server
        .call(&person, "set_rule", json!({ "id": "r-1", "enabled": true }))
        .await;
    assert!(!error, "{text}");
    assert_eq!(server.stored()["rules"][0]["enabled"], true);
}

async fn indexed_server() -> Server {
    let date = |uid: u32| chrono::Utc::now() - chrono::Duration::days(3 * i64::from(uid));
    let message = |uid: u32, subject: &str, from: &str| {
        create_message(
            uid,
            MessageOptions {
                subject: Some(subject.into()),
                from: Some(from.into()),
                date: Some(date(uid)),
                ..MessageOptions::default()
            },
        )
    };
    let bridge = bridge(
        ADDRESS,
        vec![(
            "INBOX".into(),
            FakeFolder::new(
                1,
                vec![
                    message(1, "a", "boss@x.example"),
                    message(2, "b", "boss@x.example"),
                    message(3, "c", "boss@x.example"),
                    message(4, "d", "other@x.example"),
                ],
            ),
        )],
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mut config = config(
        vec![account(
            ADDRESS,
            bridge.port,
            &dir.path().display().to_string(),
        )],
        eliciting(),
    );
    config.auto_sync = true;
    let dispatcher = Dispatcher::new(config).unwrap();
    dispatcher
        .context()
        .accounts
        .primary()
        .background_sync
        .run_now("manual")
        .await;
    Server {
        dispatcher,
        dir,
        _bridge: Some(bridge),
    }
}

#[tokio::test]
async fn apply_rules_for_real_counts_the_messages_each_rule_matches_and_names_its_actions() {
    let server = indexed_server().await;
    server.rules_file(
        json!([]),
        json!([{ "id": "r-1", "name": "Boss", "enabled": true, "when": { "from": ["boss@x.example"] }, "actions": { "markRead": true, "label": "VIP" }, "createdAt": "2026-10-01T00:00:00.000Z" }]),
    );
    let person = Person::new(ElicitAction::Decline);
    server
        .call(&person, "apply_rules", json!({ "dryRun": false }))
        .await;
    let question = &person.asked()[0];
    assert_eq!(
        line(question, "Messages matched").unwrap(),
        "Messages matched: 3"
    );
    let first = line(question, "Rule 1").unwrap();
    assert!(
        first.contains("\"Boss\" matches 3 messages: label \"VIP\"; mark read"),
        "{first}"
    );
    assert_eq!(line(question, "Rules"), None);
}

#[tokio::test]
async fn apply_rules_with_no_matching_rules_says_so_and_a_preview_is_not_asked_about() {
    let server = Server::offline();
    server.rules_file(json!([]), json!([]));
    let person = Person::new(ElicitAction::Decline);
    server
        .call(&person, "apply_rules", json!({ "dryRun": false }))
        .await;
    assert_eq!(
        line(&person.asked()[0], "Messages matched").unwrap(),
        "Messages matched: 0"
    );
    server.call(&person, "apply_rules", json!({})).await;
    assert_eq!(person.asked().len(), 1);
}

#[tokio::test]
async fn apply_rules_with_every_spelling_of_false_asks_the_person_and_a_preview_does_not() {
    let server = Server::offline();
    for value in [
        json!("false"),
        json!("no"),
        json!("off"),
        json!(0),
        json!("0"),
        json!(" FALSE "),
    ] {
        let person = Person::new(ElicitAction::Decline);
        let (error, text) = server
            .call(&person, "apply_rules", json!({ "dryRun": value }))
            .await;
        assert!(error && text.contains("Not approved"), "{value}: {text}");
        assert_eq!(person.asked().len(), 1, "asked for dryRun {value}");
    }
    for args in [
        json!({ "dryRun": true }),
        json!({ "dryRun": "true" }),
        json!({}),
    ] {
        let person = Person::new(ElicitAction::Decline);
        let (_, text) = server.call(&person, "apply_rules", args.clone()).await;
        assert!(!text.contains("Not approved"), "{args}: {text}");
        assert!(person.asked().is_empty(), "no question for {args}");
    }
}
