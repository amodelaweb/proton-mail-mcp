//! Ported from test/rules-service.test.mjs and the rules part of test/local-dates.test.mjs.
#![allow(clippy::unwrap_used)]

mod rules_common;

use std::collections::BTreeMap;

use pmb_core::types::EmailSummary;
use pmb_services::rules::{
    ClaimOutcome, DispositionKind, MailRule, PlanOptions, ProposalKind, Removed, Risk, RulePatch,
    RuleThen, RuleWhen, RulesService, SuggestOptions, plan_changes, proposal_id, rule_matches,
    runs_automatically, suggest_rules,
};
use rules_common::{addr, config, iso, mail, ms};
use serde_json::json;

const DAY: i64 = 24 * 60 * 60 * 1000;

fn now() -> i64 {
    ms("2026-12-24T12:00:00Z")
}

fn ago(days: f64) -> String {
    iso(now() - (days * DAY as f64) as i64)
}

fn m(id: &str) -> EmailSummary {
    mail(id, &ago(2.0))
}

fn service() -> (tempfile::TempDir, RulesService) {
    let dir = tempfile::tempdir().unwrap();
    let service = RulesService::new(&config(dir.path()));
    (dir, service)
}

fn patch(value: serde_json::Value) -> RulePatch {
    serde_json::from_value(value).unwrap()
}

fn when(value: serde_json::Value) -> RuleWhen {
    serde_json::from_value(value).unwrap()
}

fn rule(
    id: &str,
    when_: serde_json::Value,
    actions: serde_json::Value,
    enabled: bool,
    activated: Option<String>,
) -> MailRule {
    MailRule {
        id: id.into(),
        name: id.into(),
        enabled,
        when: serde_json::from_value(when_).unwrap(),
        actions: serde_json::from_value(actions).unwrap(),
        activated_at: activated,
        ..MailRule::default()
    }
}

#[test]
fn conditions_sender_domain_subject_age_attachment_automated_unread_folder() {
    let mut msg = m("1");
    msg.subject = "Invoice March".into();
    msg.has_attachments = true;
    msg.from = vec![addr("billing@shop.example")];
    let t = |w: serde_json::Value, email: &EmailSummary| rule_matches(&when(w), email, now());
    assert!(t(json!({"from": ["billing@shop.example"]}), &msg));
    assert!(t(json!({"from": ["*@shop.example"]}), &msg));
    assert!(!t(json!({"from": ["@other.example"]}), &msg));
    assert!(t(json!({"subjectContains": ["invoice"]}), &msg));
    assert!(!t(json!({"subjectContains": ["receipt"]}), &msg));
    assert!(!t(
        json!({"subjectContains": ["x"], "olderThanDays": 1}),
        &msg
    ));
    assert!(t(json!({"olderThanDays": 1}), &msg));
    assert!(!t(json!({"olderThanDays": 10}), &msg), "arrived 2 days ago");
    assert!(t(json!({"hasAttachment": true}), &msg));
    assert!(!t(json!({"automated": true}), &msg));
    assert!(t(json!({"automated": false}), &msg));
    let mut unknown = m("2");
    unknown.is_automated = None;
    assert!(
        !t(json!({"automated": false}), &unknown),
        "unknown matches neither side"
    );
    let mut read = m("3");
    read.is_read = true;
    assert!(!t(json!({"unread": true}), &read));
    assert!(
        !t(
            json!({"from": ["alice@example.com"], "folder": "Archive"}),
            &msg
        ),
        "default folder is INBOX"
    );
    assert!(
        t(
            json!({"from": ["billing@shop.example"], "folder": "inbox"}),
            &msg
        ),
        "folder names compare without case"
    );
}

#[test]
fn a_rule_needs_a_condition_and_an_action_one_disposition_and_a_forward_needs_a_narrowing_condition()
 {
    let (_dir, service) = service();
    let rejects = |value: serde_json::Value, pattern: &str| {
        let error = service
            .set(&patch(value), None, None)
            .unwrap_err()
            .to_string();
        assert!(error.contains(pattern), "{error} lacks {pattern}");
    };
    rejects(
        json!({"name": "x", "when": {"folder": "INBOX"}, "actions": {"markRead": true}}),
        "at least one condition",
    );
    rejects(
        json!({"name": "x", "when": {"from": ["a@b.c"]}, "actions": {}}),
        "needs an action",
    );
    rejects(
        json!({"name": "x", "when": {"from": ["a@b.c"]}, "actions": {"archive": true, "trash": true}}),
        "only one of",
    );
    rejects(
        json!({"name": "x", "when": {"from": ["a@b.c"]}, "actions": {"bogus": true}}),
        "Unknown action",
    );
    rejects(
        json!({"name": "x", "when": {"bogus": 1}, "actions": {"markRead": true}}),
        "Unknown condition",
    );
    rejects(
        json!({"name": "x", "when": {"unread": true}, "actions": {"forwardTo": ["me@example.com"]}}),
        "condition on the sender, the subject or an attachment",
    );
    rejects(
        json!({"name": "x", "when": {"from": ["a@b.c"]}, "actions": {"forwardTo": ["not an address"]}}),
        "invalid address",
    );
    rejects(
        json!({"name": "x", "when": {"from": ["a@b.c"]}, "actions": {"forwardTo": ["1@b.c", "2@b.c", "3@b.c", "4@b.c"]}}),
        "1 to 3",
    );
    rejects(
        json!({"when": {"from": ["a@b.c"]}, "actions": {"markRead": true}}),
        "needs a name",
    );
    let created = service
        .set(
            &patch(json!({"name": "boss to phone", "when": {"from": ["boss@example.com"]}, "actions": {"forwardTo": ["me@elsewhere.example"], "markRead": false}})),
            Some(now()),
            None,
        )
        .unwrap();
    assert!(created.enabled);
    assert_eq!(created.activated_at, Some(iso(now())));
    let off = service
        .set(
            &patch(json!({"id": created.id, "enabled": false})),
            Some(now() + 1000),
            None,
        )
        .unwrap();
    assert_eq!(off.activated_at, created.activated_at);
    let on = service
        .set(
            &patch(json!({"id": created.id, "enabled": true})),
            Some(now() + 5000),
            None,
        )
        .unwrap();
    assert_eq!(
        on.activated_at,
        Some(iso(now() + 5000)),
        "switching on restarts 'only mail from now on'"
    );
    rejects(json!({"id": "nope", "enabled": true}), "No rule with id");
}

#[test]
fn planning_merges_rules_per_message_the_first_that_moves_or_removes_decides() {
    let rules = vec![
        rule(
            "r1",
            json!({"from": ["a@b.c"]}),
            json!({"label": "Clients", "markRead": true}),
            true,
            Some(ago(10.0)),
        ),
        rule(
            "r2",
            json!({"from": ["a@b.c"]}),
            json!({"archive": true}),
            true,
            Some(ago(10.0)),
        ),
        rule(
            "r3",
            json!({"from": ["a@b.c"]}),
            json!({"trash": true}),
            true,
            Some(ago(10.0)),
        ),
        rule(
            "r4",
            json!({"from": ["a@b.c"]}),
            json!({"moveTo": "Elsewhere"}),
            false,
            None,
        ),
    ];
    let mut msg = m("1");
    msg.from = vec![addr("a@b.c")];
    let ids = |change: &pmb_services::rules::PlannedChange| {
        change
            .rules
            .iter()
            .map(|r| r.id.clone())
            .collect::<Vec<_>>()
    };
    let plan = plan_changes(
        &rules,
        std::slice::from_ref(&msg),
        now(),
        &PlanOptions::default(),
    );
    assert_eq!(ids(&plan[0]), ["r1", "r2", "r3"]);
    assert!(plan[0].mark_read);
    assert_eq!(plan[0].label, ["Clients"]);
    assert_eq!(
        plan[0].disposition.as_ref().unwrap().kind,
        DispositionKind::Archive,
        "the first disposition wins"
    );
    let automatic = PlanOptions {
        automatic: true,
        ..PlanOptions::default()
    };
    let auto = plan_changes(&rules, std::slice::from_ref(&msg), now(), &automatic);
    assert_eq!(ids(&auto[0]), ["r1", "r2"]);
    assert!(!runs_automatically(&RuleThen {
        trash: Some(true),
        ..RuleThen::default()
    }));
    assert!(!runs_automatically(&RuleThen {
        delete: Some(true),
        ..RuleThen::default()
    }));
    assert!(runs_automatically(&RuleThen {
        archive: Some(true),
        mark_read: Some(true),
        ..RuleThen::default()
    }));
    let mut old = msg.clone();
    old.internal_date = Some(ago(30.0));
    assert!(plan_changes(&rules, &[old], now(), &automatic).is_empty());
    let id = msg.message_id.clone().unwrap();
    let handled = BTreeMap::from([
        ("r1".to_owned(), vec![id.clone()]),
        ("r2".to_owned(), vec![id]),
    ]);
    let options = PlanOptions {
        automatic: true,
        handled: Some(&handled),
        ..PlanOptions::default()
    };
    assert!(plan_changes(&rules, std::slice::from_ref(&msg), now(), &options).is_empty());
    let own = ["A@B.C".to_owned()];
    let options = PlanOptions {
        own_addresses: &own,
        ..PlanOptions::default()
    };
    assert!(
        plan_changes(&rules, &[msg], now(), &options).is_empty(),
        "your own address is never touched"
    );
}

#[test]
fn forwarding_goes_only_to_mail_from_people_and_only_after_switching_on() {
    let fwd = rule(
        "f",
        json!({"from": ["*@client.example"]}),
        json!({"forwardTo": ["me@elsewhere.example"], "forwardNote": "FYI"}),
        true,
        Some(ago(1.0)),
    );
    let mut person = mail("person", &ago(0.5));
    person.from = vec![addr("pat@client.example")];
    let mut list = mail("list", &ago(0.5));
    list.from = vec![addr("news@client.example")];
    list.is_automated = Some(true);
    let mut old = mail("old", &ago(5.0));
    old.from = vec![addr("pat@client.example")];
    let plan = plan_changes(
        std::slice::from_ref(&fwd),
        &[person, list.clone(), old],
        now(),
        &PlanOptions::default(),
    );
    let forwarded: Vec<&str> = plan
        .iter()
        .filter(|c| !c.forward_to.is_empty())
        .map(|c| c.email.id.as_str())
        .collect();
    assert_eq!(forwarded, ["person"]);
    assert_eq!(plan[0].forward_to[0].note.as_deref(), Some("FYI"));
    let mut wants = fwd.clone();
    wants.when.automated = Some(true);
    let with_automated = plan_changes(&[wants], &[list], now(), &PlanOptions::default());
    assert_eq!(
        with_automated[0].forward_to.len(),
        1,
        "the rule says it wants automated mail"
    );
}

fn newsletter(count: usize, spacing: f64, start: f64) -> Vec<EmailSummary> {
    (0..count)
        .map(|i| {
            let mut e = mail(&format!("n{i}-{spacing}"), &ago(start + i as f64 * spacing));
            e.from = vec![addr("weekly@news.example")];
            e.subject = format!("Issue {i}");
            e.is_automated = Some(true);
            e
        })
        .collect()
}

#[test]
fn the_scan_proposes_archiving_filing_and_cleaning_and_nothing_for_too_little_evidence() {
    let news = newsletter(8, 8.0, 10.0);
    let habit: Vec<EmailSummary> = (0..6)
        .map(|i| {
            let mut e = m(&format!("h{i}"));
            e.from = vec![addr("carol@work.example")];
            e.folder = "Projects".into();
            e.is_read = true;
            e
        })
        .collect();
    let few: Vec<EmailSummary> = (0..2)
        .map(|i| {
            let mut e = m(&format!("f{i}"));
            e.from = vec![addr("rare@x.example")];
            e.is_automated = Some(true);
            e
        })
        .collect();
    let trash: Vec<EmailSummary> = (0..25)
        .map(|i| {
            let mut e = mail(&format!("t{i}"), &ago(60.0));
            e.folder = "Trash".into();
            e.from = vec![addr("x@y.z")];
            e
        })
        .collect();
    let all: Vec<EmailSummary> = [news.clone(), habit, few, trash].concat();
    let options = SuggestOptions {
        now: Some(now()),
        ..SuggestOptions::default()
    };
    let proposals = suggest_rules(&all, &[], &[], &options);
    let mut kinds: Vec<ProposalKind> = proposals.iter().map(|p| p.kind).collect();
    kinds.sort_by_key(|k| format!("{k:?}"));
    assert_eq!(
        kinds,
        [
            ProposalKind::NewsletterArchive,
            ProposalKind::NewsletterCleanup,
            ProposalKind::SenderFolder,
            ProposalKind::TrashCleanup
        ]
    );
    let find = |kind: ProposalKind| proposals.iter().find(|p| p.kind == kind).unwrap();
    let archive = find(ProposalKind::NewsletterArchive);
    assert_eq!(
        serde_json::to_value(&archive.rule.actions).unwrap(),
        json!({"markRead": true, "archive": true})
    );
    assert_eq!(archive.risk, Risk::Low);
    assert_eq!(archive.evidence.messages, 8);
    assert_eq!(archive.evidence.unread_percent, Some(100));
    assert!(!archive.evidence.examples.is_empty());
    assert_eq!(
        find(ProposalKind::NewsletterCleanup).risk,
        Risk::Recoverable
    );
    assert_eq!(find(ProposalKind::TrashCleanup).risk, Risk::Permanent);
    assert_eq!(
        serde_json::to_value(&find(ProposalKind::SenderFolder).rule).unwrap(),
        json!({"name": "carol@work.example to Projects", "when": {"from": ["carol@work.example"], "automated": false}, "actions": {"moveTo": "Projects"}})
    );
    assert!(!proposals.iter().any(|p| {
        p.rule
            .when
            .from
            .as_ref()
            .is_some_and(|f| f.contains(&"rare@x.example".to_owned()))
    }));
    let dismissed = suggest_rules(&news, &[], std::slice::from_ref(&archive.id), &options);
    assert!(!dismissed.iter().any(|p| p.id == archive.id));
    let existing = MailRule {
        id: "r".into(),
        enabled: true,
        name: archive.rule.name.clone(),
        when: archive.rule.when.clone(),
        actions: archive.rule.actions.clone(),
        ..MailRule::default()
    };
    assert!(
        !suggest_rules(&news, &[existing], &[], &options)
            .iter()
            .any(|p| p.id == archive.id)
    );
    assert_eq!(
        proposal_id(&archive.rule.when, &archive.rule.actions),
        archive.id,
        "stable between scans"
    );
    // The same ids as the TypeScript app, so dismissed proposals stay dismissed across the two.
    assert_eq!(archive.id, "p-b1b759e8a9");
    assert_eq!(find(ProposalKind::TrashCleanup).id, "p-f7ba7221cb");
}

#[test]
fn accepting_clears_a_proposal_dismissing_remembers_it_and_forwards_are_capped() {
    let (_dir, service) = service();
    let news: Vec<EmailSummary> = (0..6)
        .map(|i| {
            let mut e = mail(&format!("n{i}"), &ago(5.0));
            e.from = vec![addr("weekly@news.example")];
            e.is_automated = Some(true);
            e
        })
        .collect();
    let options = SuggestOptions {
        now: Some(now()),
        ..SuggestOptions::default()
    };
    let found = service.suggest(&news, &options, true).unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(service.get().unwrap().proposals.len(), 1, "kept for later");
    let mut accept = serde_json::to_value(&found[0].rule).unwrap();
    accept["source"] = json!(found[0].id);
    let created = service.set(&patch(accept), Some(now()), None).unwrap();
    assert_eq!(created.source.as_deref(), Some(found[0].id.as_str()));
    assert!(service.get().unwrap().proposals.is_empty());
    assert!(
        service.suggest(&news, &options, true).unwrap().is_empty(),
        "already a rule"
    );
    assert_eq!(service.remove(&created.id).unwrap(), Removed::Rule);
    let again = service.suggest(&news, &options, true).unwrap();
    assert_eq!(service.remove(&again[0].id).unwrap(), Removed::Proposal);
    assert!(
        service.suggest(&news, &options, true).unwrap().is_empty(),
        "dismissed for good"
    );
    assert_eq!(service.remove("nothing").unwrap(), Removed::None);
    assert_eq!(service.reserve_forwards(30, Some(now())).unwrap(), 30);
    assert_eq!(
        service.reserve_forwards(30, Some(now())).unwrap(),
        20,
        "50 a day"
    );
    assert_eq!(service.reserve_forwards(5, Some(now())).unwrap(), 0);
    assert_eq!(
        service.reserve_forwards(5, Some(now() + DAY)).unwrap(),
        5,
        "a new day"
    );
}

#[test]
fn a_forward_is_claimed_once_per_rule_and_message_even_when_two_services_ask_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let results: Vec<ClaimOutcome> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let config = config(dir.path());
                scope.spawn(move || {
                    RulesService::new(&config)
                        .claim_forward("r1", "<m@x>", None)
                        .unwrap()
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert_eq!(
        results
            .iter()
            .filter(|r| **r == ClaimOutcome::Claimed)
            .count(),
        1,
        "{results:?}"
    );
    assert_eq!(
        results
            .iter()
            .filter(|r| **r == ClaimOutcome::Duplicate)
            .count(),
        3
    );
    let a = RulesService::new(&config(dir.path()));
    assert_eq!(
        a.claim_forward("r2", "<m@x>", None).unwrap(),
        ClaimOutcome::Claimed,
        "another rule may forward it"
    );
    assert_eq!(
        a.forwards_today(None).unwrap(),
        2,
        "each claim counts against the day"
    );
}

#[test]
fn the_forwarding_cap_resets_at_local_midnight() {
    use chrono::TimeZone;
    let local = |d: u32, h: u32, min: u32| {
        chrono::Local
            .with_ymd_and_hms(2026, 11, d, h, min, 0)
            .unwrap()
            .timestamp_millis()
    };
    let next_day = chrono::Local
        .with_ymd_and_hms(2026, 12, 1, 0, 5, 0)
        .unwrap()
        .timestamp_millis();
    let (_dir, rules) = service();
    assert_eq!(
        rules
            .reserve_forwards(1000, Some(local(30, 10, 0)))
            .unwrap(),
        50
    );
    assert_eq!(
        rules.reserve_forwards(1, Some(local(30, 23, 0))).unwrap(),
        0,
        "the same local day"
    );
    assert_eq!(rules.forwards_today(Some(local(30, 23, 0))).unwrap(), 50);
    assert_eq!(
        rules
            .claim_forward("r", "<m@x>", Some(local(30, 23, 30)))
            .unwrap(),
        ClaimOutcome::Limit
    );
    assert_eq!(rules.forwards_today(Some(next_day)).unwrap(), 0);
    assert_eq!(
        rules.claim_forward("r", "<m@x>", Some(next_day)).unwrap(),
        ClaimOutcome::Claimed
    );
}

#[test]
fn a_store_written_by_the_typescript_app_reads_and_an_unparseable_one_is_set_aside() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("rules.json");
    std::fs::write(
        &store,
        r#"{"version":1,"rules":[{"id":"r-1","name":"n","enabled":true,"when":{"from":["a@b.c"]},"actions":{"markRead":true},"createdAt":"2026-01-01T00:00:00.000Z","activatedAt":"2026-01-01T00:00:00.000Z"}],"proposals":[],"dismissed":["p-1"],"handled":{"r-1":["<m@x>"]},"forwarded":{"date":"2026-01-01","count":2},"log":[]}"#,
    )
    .unwrap();
    let service = RulesService::new(&config(dir.path()));
    let overview = service.get().unwrap();
    assert_eq!(
        overview.rules[0].when.from.as_deref(),
        Some(&["a@b.c".to_owned()][..])
    );
    assert_eq!(overview.dismissed, 1);
    assert_eq!(service.handled_map().unwrap()["r-1"], ["<m@x>"]);
    std::fs::write(&store, "{oops").unwrap();
    assert!(service.all_rules().unwrap().is_empty());
    assert!(dir.path().join("rules.json.corrupt").exists());
}

fn same_json_in_order(left: &str, right: &str) {
    let parse = |text: &str| {
        serde_json::to_string(&serde_json::from_str::<serde_json::Value>(text).unwrap()).unwrap()
    };
    assert_eq!(parse(left), parse(right));
}

// fixtures/rules/rules.json comes from the TypeScript app (gen.mjs there), with keys a newer version might add.
#[test]
fn a_store_written_by_the_reference_loads_and_a_save_keeps_it_whole() {
    let fixture = include_str!("fixtures/rules/rules.json");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rules.json");
    std::fs::write(&path, fixture).unwrap();
    let service = RulesService::new(&config(dir.path()));
    let overview = service.get().unwrap();
    assert_eq!(
        overview.rules.len(),
        2,
        "the entry that is not a rule is kept but not used"
    );
    assert_eq!(overview.rules[0].extra["futureRuleField"], json!([1, 2]));
    assert_eq!(overview.rules[0].when.extra["futureCondition"], json!(true));
    assert_eq!(
        overview.rules[0].actions.forward_note.as_deref(),
        Some("FYI")
    );
    assert!(!overview.rules[1].enabled);
    assert_eq!(overview.proposals.len(), 2);
    assert_eq!(overview.dismissed, 1);
    assert_eq!(overview.recent.len(), 2);
    assert_eq!(
        service.handled_map().unwrap()[&overview.rules[0].id],
        ["<m1@x>", "<m2@x>"]
    );
    assert_eq!(service.forwards_today(Some(now())).unwrap(), 2);
    // A load and a save that change nothing.
    service.record(Vec::new(), &[], 0, Some(now())).unwrap();
    same_json_in_order(&std::fs::read_to_string(&path).unwrap(), fixture);
}
