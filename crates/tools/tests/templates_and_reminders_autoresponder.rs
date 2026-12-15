//! set_autoresponder, get_autoresponder and preview_autoresponder through the dispatcher (reference
//! test/autoresponder-integration gating, autoresponder-v3 preview tool, approval-details set_autoresponder).
#![allow(clippy::unwrap_used)]

mod common;

use std::sync::Mutex;
use std::time::Duration;

use chrono::Utc;
use common::{Answer, Rig, inbox, runtime};
use pmb_core::types::{ApprovalMode, ProtonRuntimeConfig};
use pmb_mail::testing::fake_bridge::{MessageOptions, create_message};
use pmb_services::approval::{ElicitAction, ElicitError, ElicitingServer};
use pmb_services::autoresponder::AutoresponderPatch;
use pmb_tools::Bundle;
use serde_json::{Value, json};

const OWNER: &str = "owner@example.com";
const PL: &str = "Dzień dobry, czy możemy się spotkać w przyszłym tygodniu? Nie wiem, jak to zrobić, ale proszę o odpowiedź.";
const EN: &str = "Hello, could you please have a look at the attached file and tell me what you think of the plan for this week?";

fn ok(answer: &Answer) -> Value {
    assert!(!answer.error, "{}", answer.text);
    answer.json.clone().unwrap()
}

async fn with_runtime(change: impl FnOnce(&mut ProtonRuntimeConfig)) -> Rig {
    let mut config = runtime();
    change(&mut config);
    Rig::start_with(vec![(OWNER, inbox(Vec::new()))], config).await
}

#[tokio::test]
async fn switching_the_autoresponder_on_is_gated_like_a_send_and_switching_it_off_never_is() {
    let rig = with_runtime(|r| r.confirm_destructive = true).await;
    let unconfirmed = rig
        .call(
            "set_autoresponder",
            json!({ "enabled": true, "body": "Away" }),
        )
        .await;
    assert!(
        unconfirmed.error && unconfirmed.text.contains("Confirmation required"),
        "{}",
        unconfirmed.text
    );
    let on = ok(&rig
        .call(
            "set_autoresponder",
            json!({ "enabled": true, "body": "Away", "confirmed": true }),
        )
        .await);
    assert_eq!(on["rule"]["enabled"], true);
    assert_eq!(on["account"], OWNER);
    assert!(
        on["warnings"][0]
            .as_str()
            .unwrap()
            .contains("PROTONMAIL_AUTO_SYNC"),
        "{on}"
    );
    let shown = ok(&rig.call("get_autoresponder", json!({})).await);
    assert_eq!(shown["active"], true);
    assert_eq!(shown["serverCan"], json!({ "send": true, "draft": true }));
    assert_eq!(shown["backgroundSync"]["enabled"], false);
    assert_eq!(shown["rule"]["body"], "Away");
    ok(&rig
        .call("set_autoresponder", json!({ "enabled": false }))
        .await);
    assert_eq!(
        ok(&rig.call("get_autoresponder", json!({})).await)["active"],
        false
    );

    // A server that may not send can still prepare drafts: switching on is allowed, and says so.
    let rig = with_runtime(|r| {
        r.confirm_destructive = true;
        r.allow_send = false;
    })
    .await;
    let drafts = ok(&rig
        .call(
            "set_autoresponder",
            json!({ "enabled": true, "body": "Away" }),
        )
        .await);
    assert!(drafts["warnings"].to_string().contains("draft"), "{drafts}");
    ok(&rig
        .call("set_autoresponder", json!({ "enabled": false }))
        .await);

    let rig = with_runtime(|r| {
        r.confirm_destructive = true;
        r.restrict_outbound_to_self = true;
    })
    .await;
    let drafts = ok(&rig
        .call(
            "set_autoresponder",
            json!({ "enabled": true, "body": "Away" }),
        )
        .await);
    assert!(drafts["warnings"].to_string().contains("draft"), "{drafts}");

    // With nothing it may do at all (read-only), it is refused; switching off still works.
    let rig = with_runtime(|r| {
        r.read_only = true;
        r.allow_send = false;
    })
    .await;
    let refused = rig
        .call(
            "set_autoresponder",
            json!({ "enabled": true, "body": "Away", "confirmed": true }),
        )
        .await;
    assert!(
        refused.error && refused.text.contains("neither send mail nor write drafts"),
        "{}",
        refused.text
    );
    let changed = rig
        .call("set_autoresponder", json!({ "body": "Other" }))
        .await;
    assert!(
        changed.error && changed.text.contains("read-only"),
        "{}",
        changed.text
    );
    ok(&rig
        .call("set_autoresponder", json!({ "enabled": false }))
        .await);
}

#[tokio::test]
async fn a_draft_only_reply_needs_no_confirmation_unless_a_rule_replies() {
    let rig = with_runtime(|r| r.confirm_destructive = true).await;
    ok(&rig
        .call(
            "set_autoresponder",
            json!({ "enabled": true, "body": "Away", "mode": "draft" }),
        )
        .await);
    let rule_sends = rig
        .call(
            "set_autoresponder",
            json!({ "rules": [{ "name": "vip", "from": ["boss@x.example"], "action": "reply", "body": "hi" }] }),
        )
        .await;
    assert!(
        rule_sends
            .text
            .contains("Change the switched-on automatic reply of owner@example.com"),
        "{}",
        rule_sends.text
    );
    // An empty body is "not given" (the stored one stays): only a fresh reply can have language texts alone.
    let rig = with_runtime(|r| r.confirm_destructive = true).await;
    let no_text = ok(&rig
        .call(
            "set_autoresponder",
            json!({ "enabled": true, "body": "", "mode": "draft", "bodies": { "pl": "Nie ma mnie" } }),
        )
        .await);
    assert!(
        no_text["warnings"].to_string().contains("only mail in pl"),
        "{no_text}"
    );
}

#[tokio::test]
async fn preview_autoresponder_shows_the_language_and_text_each_message_would_get() {
    let recent = || Some(Utc::now() - chrono::Duration::hours(1));
    let mail = |uid: u32, from: &str, body: &str| {
        create_message(
            uid,
            MessageOptions {
                subject: Some(format!("Question {uid}")),
                from: Some(from.into()),
                body: Some(body.into()),
                date: recent(),
                ..MessageOptions::default()
            },
        )
    };
    let rig = Rig::start(vec![(
        OWNER,
        inbox(vec![
            mail(1, "jan@example.pl", PL),
            mail(2, "pat@example.com", EN),
        ]),
    )])
    .await;
    let empty = ok(&rig.call("preview_autoresponder", json!({})).await);
    assert_eq!(empty["configured"], false);
    assert_eq!(empty["messages"], json!([]));

    ok(&rig
        .call("search_indexed_emails", json!({ "folder": "INBOX" }))
        .await);
    let set = ok(&rig
        .call(
            "set_autoresponder",
            json!({
                "body": "Away until {returnDate}.",
                "bodies": { "pl": "Wracam {returnDate}, pilne: {backupContact}." },
                "returnDate": "2027-01-04",
                "backupContact": "Anna",
            }),
        )
        .await);
    assert_eq!(
        set["rule"]["bodies"],
        json!({ "pl": "Wracam {returnDate}, pilne: {backupContact}." })
    );
    assert!(
        rig.call("set_autoresponder", json!({ "bodies": { "xx": "?" } }))
            .await
            .error
    );

    let preview = ok(&rig
        .call("preview_autoresponder", json!({ "days": 99 }))
        .await);
    assert_eq!(preview["configured"], true);
    assert_eq!(preview["lookedAt"], json!({ "days": 14, "messages": 2 }));
    let by = |from: &str| {
        preview["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["from"] == from)
            .cloned()
            .unwrap()
    };
    let jan = by("jan@example.pl");
    assert_eq!(
        (
            jan["language"].clone(),
            jan["textFrom"].clone(),
            jan["replyBody"].clone()
        ),
        (
            json!("pl"),
            json!("language"),
            json!("Wracam 4 stycznia 2027, pilne: Anna.")
        ),
        "{preview}"
    );
    let pat = by("pat@example.com");
    assert_eq!(
        (
            pat["language"].clone(),
            pat["textFrom"].clone(),
            pat["replyBody"].clone()
        ),
        (
            json!("en"),
            json!("default"),
            json!("Away until 4 January 2027.")
        )
    );
    assert_eq!(pat["styled"], false);
    assert_eq!(pat["would"], preview["messages"][0]["would"]);
    let counted: u64 = ["reply", "draft", "skip"]
        .iter()
        .map(|key| preview["counts"][key].as_u64().unwrap())
        .sum();
    assert_eq!(counted, 2);
    let state = rig
        .dispatcher
        .context()
        .primary()
        .autoresponder
        .get()
        .unwrap();
    assert_eq!(state.sent_total, 0, "a preview sends nothing");
}

/// A client that accepts every question, after running `on_ask`.
struct Accepting {
    asked: Mutex<Vec<String>>,
    on_ask: Box<dyn Fn() + Send + Sync>,
}

impl ElicitingServer for Accepting {
    fn can_elicit(&self) -> bool {
        true
    }
    async fn elicit(&self, message: &str, _timeout: Duration) -> Result<ElicitAction, ElicitError> {
        self.asked.lock().unwrap().push(message.to_owned());
        (self.on_ask)();
        Ok(ElicitAction::Accept)
    }
}

async fn asked_call(rig: &Rig, client: &Accepting, args: Value) -> (bool, String) {
    let Value::Object(args) = args else {
        unreachable!()
    };
    match rig
        .dispatcher
        .call_with("set_autoresponder", args, client)
        .await
    {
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

async fn eliciting() -> (Rig, Bundle) {
    let rig = with_runtime(|r| {
        r.confirm_destructive = true;
        r.approval = Some(ApprovalMode::Elicit);
    })
    .await;
    let bundle = rig.dispatcher.context().primary().clone();
    (rig, bundle)
}

#[tokio::test]
async fn the_question_shows_the_reply_merged_with_the_stored_one() {
    let (rig, _) = eliciting().await;
    let client = Accepting {
        asked: Mutex::default(),
        on_ask: Box::new(|| {}),
    };
    let (error, text) = asked_call(
        &rig,
        &client,
        json!({ "enabled": true, "subject": "Away", "body": "Old text", "mode": "draft" }),
    )
    .await;
    assert!(!error, "{text}");
    asked_call(&rig, &client, json!({ "body": "New text" })).await;
    let asked = client.asked.lock().unwrap().clone();
    let question = &asked[1];
    let line = |label: &str| {
        question
            .lines()
            .find(|line| line.starts_with(&format!("{label}: ")))
            .unwrap_or("")
            .to_owned()
    };
    assert!(
        question.starts_with("Approve set_autoresponder?\nAccount: \"owner@example.com\"\n"),
        "{question}"
    );
    assert_eq!(line("Reply text"), "Reply text: \"New text\"");
    assert_eq!(line("Reply subject"), "Reply subject: \"Away\"");
    assert_eq!(line("Mode"), "Mode: draft");
    assert_eq!(line("Automatic reply"), "Automatic reply: on");
}

#[tokio::test]
async fn a_stored_reply_changed_after_the_question_is_refused_and_an_unchanged_one_is_set() {
    let (rig, bundle) = eliciting().await;
    let quiet = Accepting {
        asked: Mutex::default(),
        on_ask: Box::new(|| {}),
    };
    let (error, text) = asked_call(&rig, &quiet, json!({ "enabled": true, "body": "Hello" })).await;
    assert!(!error, "{text}");
    assert_eq!(
        bundle.autoresponder.get().unwrap().rule.unwrap().body,
        "Hello"
    );

    let (error, text) = asked_call(
        &rig,
        &quiet,
        json!({ "enabled": false, "subject": "Away", "body": "Old text" }),
    )
    .await;
    assert!(!error, "{text}");
    let meddler = bundle.clone();
    let meddling = Accepting {
        asked: Mutex::default(),
        on_ask: Box::new(move || {
            let patch = AutoresponderPatch {
                subject: Some("Changed meanwhile".into()),
                ..AutoresponderPatch::default()
            };
            meddler.autoresponder.set(&patch, None, None).unwrap();
        }),
    };
    let (error, text) = asked_call(&rig, &meddling, json!({ "body": "Shown text" })).await;
    assert!(error, "{text}");
    assert!(text.contains("changed after you were asked"), "{text}");
    assert!(meddling.asked.lock().unwrap()[0].contains("Reply subject: \"Away\""));
    let stored = bundle.autoresponder.get().unwrap().rule.unwrap();
    assert_eq!(stored.subject, "Changed meanwhile");
    assert_eq!(stored.body, "Old text");
}
