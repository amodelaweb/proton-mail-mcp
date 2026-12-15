//! Mailbox rules end to end (reference rules-integration.test.mjs, the export_sieve tool test of sieve-export.test.mjs,
//! the apply_rules part of undo-journal.test.mjs, and the rules part of audit-gates.test.mjs): rules running by
//! themselves after a sync against a fake Bridge, apply_rules previews and runs, suggest_rules, and the gates on set_rule.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use chrono::{DateTime, Duration, Utc};
use common::{CLOSED_PORT, Rig, account, bridge, call, config, connection, runtime};
use pmb_core::types::{EmailAction, ProtonRuntimeConfig};
use pmb_mail::testing::fake_bridge::{
    FakeBridge, FakeFolder, FakeMessage, MessageOptions, create_message,
};
use pmb_mail::testing::fake_smtp::{FakeSmtp, FakeSmtpOptions, start_fake_smtp};
use pmb_services::rules::RulePatch;
use pmb_tools::{Bundle, Dispatcher};
use serde_json::{Value, json};
use tempfile::TempDir;

const ADDRESS: &str = "owner@example.com";

fn soon(offset_ms: i64) -> DateTime<Utc> {
    Utc::now() + Duration::milliseconds(60_000 + offset_ms)
}

fn mail(
    uid: u32,
    subject: &str,
    from: &str,
    date: DateTime<Utc>,
    list: Option<&str>,
) -> FakeMessage {
    create_message(
        uid,
        MessageOptions {
            subject: Some(subject.into()),
            from: Some(from.into()),
            date: Some(date),
            headers: list
                .map(|value| vec![("List-Unsubscribe".to_owned(), value.to_owned())])
                .unwrap_or_default(),
            ..MessageOptions::default()
        },
    )
}

fn folders(inbox: Vec<FakeMessage>) -> Vec<(String, FakeFolder)> {
    vec![
        ("INBOX".into(), FakeFolder::new(1, inbox)),
        ("Folders/Geek".into(), FakeFolder::new(2, Vec::new())),
        (
            "Archive".into(),
            FakeFolder::new(3, Vec::new()).special("\\Archive"),
        ),
        (
            "Trash".into(),
            FakeFolder::new(4, Vec::new()).special("\\Trash"),
        ),
    ]
}

/// One account over a fake Bridge (and a fake SMTP server for forwards).
struct Setup {
    dispatcher: Dispatcher,
    bridge: FakeBridge,
    smtp: FakeSmtp,
    _dir: TempDir,
}

impl Setup {
    async fn start(inbox: Vec<FakeMessage>, runtime: ProtonRuntimeConfig) -> Self {
        let bridge = bridge(ADDRESS, folders(inbox)).await;
        let smtp = start_fake_smtp(FakeSmtpOptions::default()).await;
        let dir = tempfile::tempdir().unwrap();
        let mut account = account(ADDRESS, bridge.port, &dir.path().display().to_string());
        account.smtp = connection(smtp.port, ADDRESS);
        let mut config = config(vec![account], runtime);
        config.auto_sync = true;
        let dispatcher = Dispatcher::new(config).unwrap();
        Self {
            dispatcher,
            bridge,
            smtp,
            _dir: dir,
        }
    }

    fn bundle(&self) -> Bundle {
        self.dispatcher.context().accounts.primary().clone()
    }

    async fn sync(&self) {
        self.bundle().background_sync.run_now("manual").await;
    }

    fn set(&self, name: &str, when: Value, actions: Value) {
        self.bundle()
            .rules
            .set(
                &RulePatch {
                    name: Some(name.into()),
                    when: Some(when),
                    actions: Some(actions),
                    ..RulePatch::default()
                },
                None,
                None,
            )
            .unwrap();
    }

    fn subjects(&self, folder: &str) -> Vec<String> {
        self.bridge
            .folder(folder)
            .unwrap()
            .messages
            .iter()
            .map(|m| m.subject.clone())
            .collect()
    }

    async fn call(&self, name: &str, args: Value) -> common::Answer {
        call(&self.dispatcher, name, args).await
    }
}

#[tokio::test]
async fn a_rule_files_new_mail_by_itself_forwards_a_persons_mail_once_and_leaves_list_mail_alone() {
    let setup = Setup::start(
        vec![
            mail(1, "Lunch?", "alice@example.com", soon(0), None),
            mail(2, "Urgent", "boss@example.com", soon(1), None),
            mail(
                3,
                "Sale",
                "boss@example.com",
                soon(2),
                Some("<mailto:u@x.example>"),
            ),
            mail(
                4,
                "Old",
                "alice@example.com",
                "2020-01-01T00:00:00Z".parse().unwrap(),
                None,
            ),
        ],
        runtime(),
    )
    .await;
    setup.set(
        "alice to Geek",
        json!({ "from": ["alice@example.com"] }),
        json!({ "markRead": true, "moveTo": "Folders/Geek" }),
    );
    setup.set(
        "boss to phone",
        json!({ "from": ["boss@example.com"] }),
        json!({ "forwardTo": ["me@elsewhere.example"], "forwardNote": "FYI" }),
    );
    setup.sync().await;

    assert_eq!(
        setup.subjects("Folders/Geek"),
        ["Lunch?"],
        "only mail after the rule was switched on is filed"
    );
    let geek = setup.bridge.folder("Folders/Geek").unwrap();
    assert!(geek.messages[0].has_flag("\\Seen"), "and marked read");
    assert!(
        setup.subjects("INBOX").contains(&"Old".to_owned()),
        "mail from before stays"
    );

    let sent = setup.smtp.received();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].rcpt, ["me@elsewhere.example"]);
    let data = String::from_utf8_lossy(&sent[0].data);
    assert!(data.contains("Subject: Fwd: Urgent"), "{data}");
    assert!(data.contains("X-Forwarded-By: proton-mail-mcp"), "{data}");
    assert!(data.contains("Auto-Submitted: auto-generated"), "{data}");
    assert!(data.contains("FYI"), "{data}");

    setup.sync().await;
    assert_eq!(
        setup.smtp.received().len(),
        1,
        "a second sync does not forward it again"
    );
    let state = setup.bundle().rules.get().unwrap();
    assert!(
        state
            .recent
            .iter()
            .any(|entry| entry.rule_name == "boss to phone"
                && entry.did.iter().any(|d| d.starts_with("forwarded")))
    );
}

#[tokio::test]
async fn a_rule_that_trashes_never_runs_by_itself_apply_rules_previews_then_does_it() {
    let setup = Setup::start(
        vec![mail(
            1,
            "Promo",
            "promo@shop.example",
            soon(0),
            Some("<mailto:u@shop.example>"),
        )],
        runtime(),
    )
    .await;
    setup.set(
        "promo to trash",
        json!({ "from": ["promo@shop.example"], "automated": true }),
        json!({ "trash": true }),
    );
    setup.sync().await;
    assert_eq!(setup.subjects("INBOX").len(), 1, "left alone by the sync");

    let preview = setup.call("apply_rules", json!({})).await;
    let preview = preview.json.expect(&preview.text);
    assert_eq!(preview["dryRun"], true, "a preview unless told otherwise");
    assert_eq!(preview["matched"], 1);
    assert_eq!(preview["results"][0]["actions"], json!(["move to Trash"]));
    assert!(
        preview["next"]
            .as_str()
            .unwrap()
            .contains("This was a preview")
    );
    assert_eq!(
        setup.subjects("INBOX").len(),
        1,
        "the preview changed nothing"
    );

    let done = setup.call("apply_rules", json!({ "dryRun": false })).await;
    let done = done.json.expect(&done.text);
    assert_eq!(done["changed"], 1);
    assert!(setup.subjects("INBOX").is_empty());
    assert_eq!(setup.subjects("Trash").len(), 1);
}

#[tokio::test]
async fn apply_rules_obeys_the_policy_deleting_needs_confirmation_and_a_disallowed_action_touches_nothing()
 {
    let messages = || {
        vec![mail(
            1,
            "Old stuff",
            "old@x.example",
            soon(0),
            Some("<mailto:u@x.example>"),
        )]
    };
    let wipe = |setup: &Setup| {
        setup.set(
            "wipe",
            json!({ "from": ["old@x.example"], "automated": true }),
            json!({ "delete": true }),
        )
    };
    let mut strict = runtime();
    strict.confirm_destructive = true;
    let setup = Setup::start(messages(), strict.clone()).await;
    wipe(&setup);
    setup.sync().await;
    let refused = setup.call("apply_rules", json!({ "dryRun": false })).await;
    assert!(
        refused.error && refused.text.contains("Confirmation required"),
        "{}",
        refused.text
    );
    assert_eq!(setup.subjects("INBOX").len(), 1);
    let done = setup
        .call("apply_rules", json!({ "dryRun": false, "confirmed": true }))
        .await;
    assert_eq!(done.json.expect(&done.text)["changed"], 1);
    assert!(setup.subjects("INBOX").is_empty());

    strict.allowed_actions = vec![EmailAction::MarkRead];
    let setup = Setup::start(messages(), strict).await;
    wipe(&setup);
    setup.sync().await;
    let refused = setup
        .call("apply_rules", json!({ "dryRun": false, "confirmed": true }))
        .await;
    assert!(
        refused.error
            && refused
                .text
                .contains("disabled by the current runtime policy"),
        "{}",
        refused.text
    );
    assert_eq!(setup.subjects("INBOX").len(), 1, "nothing was touched");
}

#[tokio::test]
async fn suggest_rules_proposes_from_the_index_changes_nothing_and_a_proposal_can_be_accepted_or_dismissed()
 {
    let newsletter = (0..6)
        .map(|i| {
            mail(
                i + 1,
                &format!("Issue {i}"),
                "weekly@news.example",
                Utc::now() - Duration::days(3 * (i64::from(i) + 1)),
                Some("<mailto:u@news.example>"),
            )
        })
        .collect();
    let setup = Setup::start(newsletter, runtime()).await;
    setup.sync().await;
    let found = setup.call("suggest_rules", json!({})).await;
    let found = found.json.expect(&found.text);
    let proposals = found["proposals"].as_array().unwrap();
    assert_eq!(proposals.len(), 1, "{found}");
    assert_eq!(proposals[0]["risk"], "low");
    assert_eq!(
        proposals[0]["rule"]["actions"],
        json!({ "markRead": true, "archive": true })
    );
    assert_eq!(found["scanned"]["messages"], 6);
    assert_eq!(setup.subjects("INBOX").len(), 6, "the scan changed nothing");

    let id = proposals[0]["id"].as_str().unwrap();
    let accepted = setup.call("set_rule", json!({ "proposalId": id })).await;
    assert_eq!(accepted.json.expect(&accepted.text)["rule"]["source"], id);
    let rules = setup.call("get_rules", json!({})).await.json.unwrap();
    assert_eq!(rules["account"], ADDRESS);
    assert_eq!(rules["rules"].as_array().unwrap().len(), 1);
    assert!(
        rules["proposals"].as_array().unwrap().is_empty(),
        "an accepted proposal is gone"
    );
    let unknown = setup
        .call("set_rule", json!({ "proposalId": "p-unknown" }))
        .await;
    assert!(
        unknown.error && unknown.text.contains("No pending proposal"),
        "{}",
        unknown.text
    );
    let removed = setup
        .call("delete_rule", json!({ "id": rules["rules"][0]["id"] }))
        .await;
    assert_eq!(removed.json.expect(&removed.text)["removed"], "rule");
    let gone = setup.call("delete_rule", json!({ "id": "r-gone" })).await;
    assert!(
        gone.error && gone.text.contains("No rule or proposal with id r-gone."),
        "{}",
        gone.text
    );
}

/// A server with no Bridge behind it: the rule tools only touch the data directory.
fn offline(runtime: ProtonRuntimeConfig) -> (Dispatcher, TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let config = config(
        vec![account(
            ADDRESS,
            CLOSED_PORT,
            &dir.path().display().to_string(),
        )],
        runtime,
    );
    (Dispatcher::new(config).unwrap(), dir)
}

fn confirming() -> ProtonRuntimeConfig {
    ProtonRuntimeConfig {
        confirm_destructive: true,
        ..runtime()
    }
}

#[tokio::test]
async fn a_forwarding_rule_is_gated_like_a_send_and_needs_a_narrowing_condition() {
    let forward = json!({ "name": "fwd", "when": { "from": ["pat@client.example"] }, "actions": { "forwardTo": ["me@elsewhere.example"] } });
    let with = |extra: Value| {
        let mut args = forward.clone();
        args.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        args
    };
    let (server, _dir) = offline(confirming());
    let unconfirmed = call(&server, "set_rule", forward.clone()).await;
    assert!(unconfirmed.error);
    assert!(
        unconfirmed.text.contains("Confirmation required"),
        "{}",
        unconfirmed.text
    );
    let ok = call(&server, "set_rule", with(json!({ "confirmed": true }))).await;
    assert!(!ok.error, "{}", ok.text);
    let ok = ok.json.unwrap();
    assert!(
        ok["warnings"]
            .to_string()
            .contains("only mail that arrives from now on")
    );
    assert!(
        ok["warnings"]
            .to_string()
            .contains("Background sync is off")
    );
    let id = ok["rule"]["id"].clone();
    let broad = call(
        &server,
        "set_rule",
        json!({ "name": "all", "when": { "unread": true }, "actions": { "forwardTo": ["me@elsewhere.example"] }, "confirmed": true }),
    )
    .await;
    assert!(broad.error);
    assert!(
        broad
            .text
            .contains("condition on the sender, the subject or an attachment"),
        "{}",
        broad.text
    );
    let off = call(&server, "set_rule", json!({ "id": id, "enabled": false })).await;
    assert!(!off.error, "{}", off.text);
    let del = call(&server, "delete_rule", json!({ "id": id })).await;
    assert!(!del.error, "{}", del.text);

    let (server, _dir) = offline(ProtonRuntimeConfig {
        allow_send: false,
        ..confirming()
    });
    let refused = call(&server, "set_rule", with(json!({ "confirmed": true }))).await;
    assert!(
        refused.error
            && refused
                .text
                .contains("disabled by the current runtime policy"),
        "{}",
        refused.text
    );

    let (server, _dir) = offline(ProtonRuntimeConfig {
        restrict_outbound_to_self: true,
        ..confirming()
    });
    let refused = call(&server, "set_rule", with(json!({ "confirmed": true }))).await;
    assert!(
        refused.error,
        "an outside address is not allowed when mail is confined to the user"
    );

    let (server, _dir) = offline(ProtonRuntimeConfig {
        read_only: true,
        allow_send: false,
        ..confirming()
    });
    let refused = call(
        &server,
        "set_rule",
        json!({ "name": "x", "when": { "from": ["a@b.c"] }, "actions": { "markRead": true } }),
    )
    .await;
    assert!(refused.error, "no rule can be added in a read-only setup");
    let none = call(&server, "get_rules", json!({})).await;
    assert!(!none.error, "{}", none.text);
}

#[tokio::test]
async fn a_forwarding_rule_may_not_point_at_an_address_of_the_same_account() {
    let (server, _dir) = offline(confirming());
    for to in [ADDRESS.to_owned(), ADDRESS.to_uppercase()] {
        let refused = call(
            &server,
            "set_rule",
            json!({ "name": "loop", "when": { "from": ["pat@client.example"] }, "actions": { "forwardTo": [to] }, "confirmed": true }),
        )
        .await;
        assert!(refused.error);
        assert!(refused.text.contains("would come back"), "{}", refused.text);
    }
}

#[tokio::test]
async fn read_only_mode_still_switches_a_rule_off_and_deletes_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().display().to_string();
    let writable = Dispatcher::new(config(
        vec![account(ADDRESS, CLOSED_PORT, &path)],
        runtime(),
    ))
    .unwrap();
    let made = call(
        &writable,
        "set_rule",
        json!({ "name": "x", "when": { "from": ["a@b.example"] }, "actions": { "markRead": true } }),
    )
    .await;
    let id = made.json.expect(&made.text)["rule"]["id"].clone();
    let read_only = Dispatcher::new(config(
        vec![account(ADDRESS, CLOSED_PORT, &path)],
        ProtonRuntimeConfig {
            read_only: true,
            ..runtime()
        },
    ))
    .unwrap();
    let off = call(
        &read_only,
        "set_rule",
        json!({ "id": id, "enabled": false }),
    )
    .await;
    assert!(!off.error, "{}", off.text);
    assert_eq!(off.json.unwrap()["rule"]["enabled"], false);
    let deleted = call(&read_only, "delete_rule", json!({ "id": id })).await;
    assert!(!deleted.error, "{}", deleted.text);
}

#[tokio::test]
async fn export_sieve_all_rules_one_rule_even_switched_off_unknown_id_and_none() {
    let (server, _dir) = offline(runtime());
    let empty = call(&server, "export_sieve", json!({})).await.json.unwrap();
    assert_eq!(empty["script"], "");
    assert_eq!(empty["note"], "There are no rules to export.");
    let news = call(
        &server,
        "set_rule",
        json!({ "name": "news", "when": { "from": ["@news.example"], "automated": true }, "actions": { "markRead": true, "archive": true } }),
    )
    .await
    .json
    .unwrap();
    let off = call(
        &server,
        "set_rule",
        json!({ "name": "geek", "enabled": false, "when": { "from": ["geek@x.example"] }, "actions": { "moveTo": "Folders/Geek" } }),
    )
    .await
    .json
    .unwrap();
    let all = call(&server, "export_sieve", json!({})).await.json.unwrap();
    assert_eq!(all["account"], ADDRESS);
    let script = all["script"].as_str().unwrap();
    assert!(script.contains("news.example"), "{script}");
    assert!(
        !script.contains("Folders/Geek"),
        "a switched-off rule is not exported with the rest: {script}"
    );
    assert!(
        all["note"]
            .as_str()
            .unwrap()
            .starts_with("Not tried on a Proton account")
    );
    let one = call(
        &server,
        "export_sieve",
        json!({ "ruleId": off["rule"]["id"] }),
    )
    .await
    .json
    .unwrap();
    let script = one["script"].as_str().unwrap();
    assert!(
        script.contains("Geek"),
        "a named rule is exported even when switched off: {script}"
    );
    assert!(!script.contains("news.example"));
    let unknown = call(&server, "export_sieve", json!({ "ruleId": "r-nope" })).await;
    assert!(
        unknown.error && unknown.text.contains("No rule with id r-nope."),
        "{}",
        unknown.text
    );
    let _ = news;
}

#[tokio::test]
async fn apply_rules_journals_a_real_run_and_a_dry_run_writes_no_journal() {
    let setup = Setup::start(
        vec![
            mail(
                1,
                "A",
                "list@x.example",
                soon(0),
                Some("<mailto:u@x.example>"),
            ),
            mail(
                2,
                "B",
                "list@x.example",
                soon(1),
                Some("<mailto:u@x.example>"),
            ),
        ],
        runtime(),
    )
    .await;
    setup.sync().await;
    setup.set(
        "file",
        json!({ "from": ["list@x.example"] }),
        json!({ "markRead": true, "moveTo": "Folders/Geek" }),
    );
    let preview = setup.call("apply_rules", json!({})).await.json.unwrap();
    assert!(preview.get("undo").is_none(), "a dry run returns no undoId");
    assert!(setup.bundle().undo_journal.list().unwrap().is_empty());

    let done = setup.call("apply_rules", json!({ "dryRun": false })).await;
    let done = done.json.expect(&done.text);
    assert_eq!(done["changed"], 2);
    assert_eq!(done["undo"]["reversible"], 2, "{done}");
    assert_eq!(setup.subjects("Folders/Geek").len(), 2);
    let undo_id = done["undo"]["undoId"].as_str().unwrap();
    assert!(done["undo"]["note"].as_str().unwrap().contains(undo_id));
    let journals = setup.bundle().undo_journal.list().unwrap();
    assert_eq!(journals.len(), 1);
    assert!(
        journals[0]
            .items
            .iter()
            .all(|item| item.ok == Some(true) && item.moved_to.is_some())
    );
}

#[tokio::test]
async fn apply_rules_limit_covers_the_first_messages_and_says_how_many_more_match() {
    let setup = Setup::start(
        (1..=3)
            .map(|uid| {
                mail(
                    uid,
                    &format!("M{uid}"),
                    "bulk@x.example",
                    soon(i64::from(uid)),
                    None,
                )
            })
            .collect(),
        runtime(),
    )
    .await;
    setup.sync().await;
    setup.set(
        "read",
        json!({ "from": ["bulk@x.example"] }),
        json!({ "markRead": true }),
    );
    let preview = setup
        .call("apply_rules", json!({ "limit": 2 }))
        .await
        .json
        .unwrap();
    assert_eq!(preview["matched"], 3);
    assert_eq!(preview["messages"], 2);
    assert_eq!(
        preview["note"],
        "1 more match; this run covers the first 2."
    );
    let unknown = setup.call("apply_rules", json!({ "ruleId": "r-x" })).await;
    assert!(unknown.error && unknown.text.contains("No rule with id r-x."));
}

#[tokio::test]
async fn apply_rules_without_enabled_rules_says_so() {
    let rig = Rig::start(vec![(ADDRESS, common::inbox(Vec::new()))]).await;
    let answer = rig.call("apply_rules", json!({ "dryRun": false })).await;
    let answer = answer.json.expect(&answer.text);
    assert_eq!(answer["note"], "There are no enabled rules.");
    assert_eq!(answer["dryRun"], false);
}

#[tokio::test]
async fn apply_rules_moves_and_marks_are_undone_and_a_delete_is_counted_as_irreversible() {
    let old: DateTime<Utc> = "2020-01-01T00:00:00Z".parse().unwrap();
    let list = Some("<mailto:u@x.example>");
    let setup = Setup::start(
        vec![
            mail(1, "Promo", "promo@shop.example", old, list),
            mail(2, "Old stuff", "old@x.example", old, list),
        ],
        runtime(),
    )
    .await;
    setup.set(
        "promo away",
        json!({ "from": ["promo@shop.example"], "automated": true }),
        json!({ "markRead": true, "moveTo": "Folders/Geek" }),
    );
    setup.set(
        "wipe",
        json!({ "from": ["old@x.example"], "automated": true }),
        json!({ "delete": true }),
    );
    setup.sync().await;

    let done = setup.call("apply_rules", json!({ "dryRun": false })).await;
    let done = done.json.expect(&done.text);
    assert_eq!(done["changed"], 2, "{done}");
    assert_eq!(done["undo"]["reversible"], 1);
    assert_eq!(
        done["undo"]["irreversible"], 1,
        "the delete cannot be put back"
    );
    assert!(setup.subjects("INBOX").is_empty());
    assert_eq!(setup.subjects("Folders/Geek"), ["Promo"]);
    assert!(setup.bridge.folder("Folders/Geek").unwrap().messages[0].has_flag("\\Seen"));

    let back = pmb_tools::undo::undo_journal(
        &setup.bundle(),
        done["undo"]["undoId"].as_str().unwrap(),
        false,
    )
    .await
    .unwrap();
    assert_eq!(back.undone, 1, "{back:?}");
    assert_eq!(back.irreversible, 1);
    assert_eq!(
        setup.subjects("INBOX"),
        ["Promo"],
        "the deleted one stays deleted"
    );
    assert!(
        !setup.bridge.folder("INBOX").unwrap().messages[0].has_flag("\\Seen"),
        "and the read mark the rule added is gone"
    );
    assert!(setup.subjects("Folders/Geek").is_empty());
}
