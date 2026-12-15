//! Templates, reply reminders and snoozing through the dispatcher (reference test/reply-reminders,
//! own-record-lookup templates, read-only-local-writes template parts, snooze-resilience snooze_email handler,
//! local-dates snooze_email, account-filter / multi-account list_snoozed) against fake Bridges.
#![allow(clippy::unwrap_used)]

mod common;

use chrono::{Datelike, Duration, Local, TimeZone, Utc};
use common::{Answer, Rig, inbox, message, runtime};
use pmb_mail::testing::fake_bridge::{MessageOptions, create_message};
use pmb_services::reply_reminder::ReminderInput;
use serde_json::{Value, json};

const OWNER: &str = "owner@example.com";
const WORK: &str = "work@example.com";
const DAY: i64 = 86_400_000;

fn ok(answer: &Answer) -> Value {
    assert!(!answer.error, "{}", answer.text);
    answer.json.clone().unwrap()
}

fn millis(value: &Value) -> i64 {
    chrono::DateTime::parse_from_rfc3339(value.as_str().unwrap())
        .unwrap()
        .timestamp_millis()
}

/// A message the owner sent (to ann), so a reply from ann answers it.
fn proposal() -> Vec<(String, pmb_mail::testing::fake_bridge::FakeFolder)> {
    inbox(vec![create_message(
        1,
        MessageOptions {
            subject: Some("Proposal".into()),
            from: Some(OWNER.into()),
            to: Some("ann@example.com".into()),
            date: Some(Utc::now() - Duration::days(4)),
            ..MessageOptions::default()
        },
    )])
}

// ---- templates --------------------------------------------------------------------------------------------------

#[tokio::test]
async fn templates_are_created_listed_rendered_and_deleted() {
    let rig = Rig::start(vec![(OWNER, inbox(Vec::new()))]).await;
    let created = ok(&rig
        .call(
            "create_template",
            json!({ "name": "welcome", "subject": "Hi {{name}}", "body": "Hello {{name}}, {{day}}" }),
        )
        .await);
    let id = created["id"].as_str().unwrap().to_owned();
    assert_eq!(created["variables"], json!(["name", "day"]));
    let again = rig
        .call(
            "create_template",
            json!({ "name": "welcome", "subject": "s", "body": "b" }),
        )
        .await;
    assert!(
        again.error && again.text.contains("already exists"),
        "{}",
        again.text
    );

    assert_eq!(
        ok(&rig.call("list_templates", json!({})).await)
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        ok(&rig.call("get_template", json!({ "id": id })).await)["name"],
        "welcome"
    );

    let rendered = ok(&rig
        .call(
            "render_template",
            json!({ "id": id, "variables": { "name": "Ann" } }),
        )
        .await);
    assert_eq!(rendered["subject"], "Hi Ann");
    assert_eq!(rendered["missingVariables"], json!(["day"]));
    for bad in [json!("x"), json!(["a"]), json!(3)] {
        let refused = rig
            .call("render_template", json!({ "id": id, "variables": bad }))
            .await;
        assert!(refused.error);
        assert!(
            refused.text.contains("variables must be an object"),
            "{}",
            refused.text
        );
    }

    // An inherited name is not a template.
    for key in ["constructor", "__proto__", "toString"] {
        let missing = rig.call("get_template", json!({ "id": key })).await;
        assert!(
            missing.error && missing.text.contains("Template not found"),
            "{key}: {}",
            missing.text
        );
        assert_eq!(
            ok(&rig.call("delete_template", json!({ "id": key })).await),
            json!({ "id": key, "deleted": false })
        );
    }
    assert_eq!(
        ok(&rig.call("delete_template", json!({ "id": id })).await),
        json!({ "id": id, "deleted": true })
    );
    assert_eq!(ok(&rig.call("list_templates", json!({})).await), json!([]));
}

#[tokio::test]
async fn template_writes_are_refused_read_only_and_delete_asks_for_confirmation() {
    let read_only = pmb_core::types::ProtonRuntimeConfig {
        read_only: true,
        allow_send: false,
        ..runtime()
    };
    let rig = Rig::start_with(vec![(OWNER, inbox(Vec::new()))], read_only).await;
    for (name, args) in [
        (
            "create_template",
            json!({ "name": "t", "subject": "s", "body": "b" }),
        ),
        (
            "delete_template",
            json!({ "id": "does-not-exist", "confirmed": true }),
        ),
    ] {
        let refused = rig.call(name, args).await;
        assert!(
            refused.error && refused.text.contains("read-only"),
            "{name}: {}",
            refused.text
        );
    }
    assert!(!rig.call("list_templates", json!({})).await.error);

    let confirming = pmb_core::types::ProtonRuntimeConfig {
        confirm_destructive: true,
        ..runtime()
    };
    let rig = Rig::start_with(vec![(OWNER, inbox(Vec::new()))], confirming).await;
    let asked = rig.call("delete_template", json!({ "id": "x" })).await;
    assert!(
        asked.error && asked.text.contains("Confirmation required"),
        "{}",
        asked.text
    );
    assert!(
        !rig.call("delete_template", json!({ "id": "x", "confirmed": true }))
            .await
            .error
    );
}

// ---- reply reminders --------------------------------------------------------------------------------------------

#[tokio::test]
async fn a_reminder_is_set_moved_by_setting_it_again_and_listed_as_waiting() {
    let rig = Rig::start(vec![(OWNER, proposal())]).await;
    let set = ok(&rig
        .call(
            "set_reply_reminder",
            json!({ "emailId": "INBOX::1", "afterDays": 5, "note": "ask about the budget" }),
        )
        .await);
    assert_eq!(set["state"], "waiting");
    assert_eq!(set["subject"], "Proposal");
    assert_eq!(set["note"], "ask about the budget");
    let again = ok(&rig
        .call(
            "set_reply_reminder",
            json!({ "emailId": "INBOX::1", "afterDays": 10 }),
        )
        .await);
    assert_eq!(again["id"], set["id"], "same message, same reminder");
    let listed = ok(&rig.call("list_reply_reminders", json!({})).await);
    assert_eq!(listed["total"], 1);
    assert_eq!(listed["reminders"][0]["state"], "waiting");
    assert!(millis(&listed["reminders"][0]["remindAt"]) > Utc::now().timestamp_millis() + 9 * DAY);
}

#[tokio::test]
async fn bad_reminder_dates_are_refused_and_after_days_is_kept_in_range() {
    let rig = Rig::start(vec![(OWNER, proposal())]).await;
    let iso = |offset: i64| (Utc::now() + Duration::milliseconds(offset)).to_rfc3339();
    for args in [
        json!({ "remindAt": "not a date" }),
        json!({ "remindAt": iso(-DAY) }),
        json!({ "afterDays": 2, "remindAt": iso(DAY) }),
        json!({ "afterDays": "soon" }),
    ] {
        let mut call = args.clone();
        call["emailId"] = json!("INBOX::1");
        assert!(rig.call("set_reply_reminder", call).await.error, "{args}");
    }
    assert_eq!(
        ok(&rig.call("list_reply_reminders", json!({})).await)["total"],
        0
    );
    let far = ok(&rig
        .call(
            "set_reply_reminder",
            json!({ "emailId": "INBOX::1", "afterDays": 400 }),
        )
        .await);
    let days = (millis(&far["remindAt"]) - Utc::now().timestamp_millis()) as f64 / DAY as f64;
    assert!(days > 364.0 && days <= 365.0, "{days}");
    let bad_status = rig
        .call("list_reply_reminders", json!({ "status": "late" }))
        .await;
    assert!(
        bad_status
            .text
            .contains("status must be open, due, answered or all.")
    );
}

#[tokio::test]
async fn a_reminder_past_its_date_is_due_and_an_answer_from_someone_else_settles_it() {
    let rig = Rig::start(vec![(OWNER, proposal())]).await;
    let bundle = rig.dispatcher.context().primary().clone();
    bundle
        .reply_reminders
        .set(ReminderInput {
            email_id: "INBOX::1".into(),
            message_id: "<m1@fake.bridge>".into(),
            subject: "Proposal".into(),
            to: vec!["ann@example.com".into()],
            remind_at: Utc::now() - Duration::seconds(1),
            note: None,
            now: Some(Utc::now() - Duration::days(3)),
        })
        .unwrap();
    let due = ok(&rig.call("list_reply_reminders", json!({})).await);
    assert_eq!(due["due"], 1);
    assert_eq!(due["reminders"][0]["state"], "due");
    assert!(due["reminders"][0]["daysOverdue"].as_i64().unwrap() >= 0);

    let reply = |uid: u32, from: &str| {
        create_message(
            uid,
            MessageOptions {
                subject: Some("Re: Proposal".into()),
                from: Some(from.into()),
                date: Some(Utc::now() - Duration::minutes(1)),
                headers: vec![
                    ("In-Reply-To".into(), "<m1@fake.bridge>".into()),
                    ("References".into(), "<m1@fake.bridge>".into()),
                ],
                ..MessageOptions::default()
            },
        )
    };
    // Your own follow-up does not count as an answer; Ann's reply does.
    rig.bridges[0].add_message("INBOX", reply(2, OWNER));
    assert_eq!(
        ok(&rig.call("list_reply_reminders", json!({})).await)["reminders"][0]["state"],
        "due"
    );
    rig.bridges[0].add_message("INBOX", reply(3, "ann@example.com"));
    let after = ok(&rig
        .call("list_reply_reminders", json!({ "status": "all" }))
        .await);
    assert_eq!(after["reminders"][0]["state"], "answered", "{after}");
    assert_eq!(after["reminders"][0]["answeredBy"], "ann@example.com");
    assert_eq!(
        ok(&rig.call("list_reply_reminders", json!({})).await)["total"],
        0,
        "answered ones are left out by default"
    );
}

#[tokio::test]
async fn a_reminder_is_cancelled_by_its_id_and_an_unknown_id_says_so() {
    let rig = Rig::start(vec![(OWNER, proposal())]).await;
    let set = ok(&rig
        .call(
            "set_reply_reminder",
            json!({ "emailId": "INBOX::1", "afterDays": 2 }),
        )
        .await);
    assert_eq!(
        ok(&rig
            .call("cancel_reply_reminder", json!({ "id": "constructor" }))
            .await),
        json!({ "id": "constructor", "canceled": false })
    );
    assert_eq!(
        ok(&rig
            .call("cancel_reply_reminder", json!({ "id": set["id"] }))
            .await)["canceled"],
        true
    );
    assert_eq!(
        ok(&rig
            .call("cancel_reply_reminder", json!({ "id": set["id"] }))
            .await)["canceled"],
        false
    );
    assert_eq!(
        ok(&rig
            .call("list_reply_reminders", json!({ "status": "all" }))
            .await)["total"],
        0
    );
}

#[tokio::test]
async fn read_only_keeps_reminders_from_being_set_or_cancelled_but_still_lists_them() {
    let read_only = pmb_core::types::ProtonRuntimeConfig {
        read_only: true,
        allow_send: false,
        ..runtime()
    };
    let rig = Rig::start_with(vec![(OWNER, proposal())], read_only).await;
    for (name, args) in [
        (
            "set_reply_reminder",
            json!({ "emailId": "INBOX::1", "afterDays": 2 }),
        ),
        ("cancel_reply_reminder", json!({ "id": "x" })),
    ] {
        let refused = rig.call(name, args).await;
        assert!(
            refused.text.to_lowercase().contains("read-only"),
            "{name}: {}",
            refused.text
        );
    }
    assert!(!rig.call("list_reply_reminders", json!({})).await.error);
}

#[tokio::test]
async fn with_two_accounts_reminder_ids_carry_the_prefix_and_account_narrows_the_list() {
    let rig = Rig::start(vec![(OWNER, proposal()), (WORK, proposal())]).await;
    let personal = ok(&rig
        .call(
            "set_reply_reminder",
            json!({ "emailId": "INBOX::1", "afterDays": 2 }),
        )
        .await);
    let work = ok(&rig
        .call(
            "set_reply_reminder",
            json!({ "emailId": format!("{}::INBOX::1", rig.slug(1)), "afterDays": 2 }),
        )
        .await);
    assert!(
        !personal["id"].as_str().unwrap().contains("::"),
        "the primary account's ids stay plain"
    );
    assert!(
        work["id"]
            .as_str()
            .unwrap()
            .starts_with(&format!("{}::", rig.slug(1))),
        "{work}"
    );
    assert_eq!(
        ok(&rig.call("list_reply_reminders", json!({})).await)["total"],
        2
    );
    assert_eq!(
        ok(&rig
            .call("list_reply_reminders", json!({ "account": WORK }))
            .await)["total"],
        1
    );
    assert_eq!(
        ok(&rig
            .call("cancel_reply_reminder", json!({ "id": work["id"] }))
            .await)["canceled"],
        true
    );
    assert_eq!(
        ok(&rig.call("list_reply_reminders", json!({})).await)["total"],
        1
    );
}

// ---- snoozing ---------------------------------------------------------------------------------------------------

#[tokio::test]
async fn snooze_email_refuses_bad_far_and_past_wake_times_and_reads_a_zoneless_time_as_local() {
    let rig = Rig::start(vec![(OWNER, inbox(vec![message(5, "Later", "a@x.com")]))]).await;
    for (wake_at, words) in [
        ("+275760-09-13T00:00:00.000Z", "wakeAt"),
        ("not a time", "not a valid ISO 8601 timestamp: not a time"),
        ("2001-01-01T00:00:00Z", "wakeAt must be in the future."),
    ] {
        let refused = rig
            .call(
                "snooze_email",
                json!({ "emailId": "INBOX::5", "wakeAt": wake_at }),
            )
            .await;
        assert!(
            refused.error && refused.text.contains(words),
            "{wake_at}: {}",
            refused.text
        );
    }
    let far = (Utc::now() + Duration::days(11 * 365)).to_rfc3339();
    let refused = rig
        .call(
            "snooze_email",
            json!({ "emailId": "INBOX::5", "wakeAt": far }),
        )
        .await;
    assert!(
        refused.text.contains("more than ten years away"),
        "{}",
        refused.text
    );
    assert!(
        rig.commands(0, &["MOVE", "UID MOVE"]).is_empty(),
        "nothing moved"
    );

    let year = Utc::now().year() + 1;
    let snoozed = ok(&rig
        .call(
            "snooze_email",
            json!({ "emailId": "INBOX::5", "wakeAt": format!("{year}-03-05T09:30:00") }),
        )
        .await);
    let local = Local.with_ymd_and_hms(year, 3, 5, 9, 30, 0).unwrap();
    assert_eq!(
        millis(&snoozed["wakeAt"]),
        local.timestamp_millis(),
        "no offset given: this computer's local time"
    );
    assert!(snoozed["note"].as_str().unwrap().contains("cancel_snooze"));
    let listed = ok(&rig
        .call("list_snoozed", json!({ "status": "pending" }))
        .await);
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert_eq!(listed[0]["id"], snoozed["id"]);
    assert_eq!(
        ok(&rig.call("list_snoozed", json!({ "status": "woken" })).await),
        json!([])
    );

    let canceled = ok(&rig
        .call("cancel_snooze", json!({ "id": snoozed["id"] }))
        .await);
    assert_eq!(canceled["status"], "canceled");
    assert_eq!(canceled["id"], snoozed["id"]);
}

#[tokio::test]
async fn snoozing_is_gated_like_archiving() {
    let no_archive = pmb_core::types::ProtonRuntimeConfig {
        allowed_actions: Vec::new(),
        ..runtime()
    };
    let rig = Rig::start_with(
        vec![(OWNER, inbox(vec![message(5, "Later", "a@x.com")]))],
        no_archive,
    )
    .await;
    let wake_at = (Utc::now() + Duration::days(1)).to_rfc3339();
    for (name, args) in [
        (
            "snooze_email",
            json!({ "emailId": "INBOX::5", "wakeAt": wake_at }),
        ),
        ("cancel_snooze", json!({ "id": "x" })),
    ] {
        let refused = rig.call(name, args).await;
        assert!(
            refused.error && refused.text.contains("archive"),
            "{name}: {}",
            refused.text
        );
    }
}

#[tokio::test]
async fn with_two_accounts_snoozes_go_to_their_own_account_and_list_snoozed_prefixes_and_narrows() {
    let folders = || inbox(vec![message(5, "Later", "a@x.com")]);
    let rig = Rig::start(vec![(OWNER, folders()), (WORK, folders())]).await;
    let wake_at = (Utc::now() + Duration::days(1)).to_rfc3339();
    let prefix = format!("{}::", rig.slug(1));
    let personal = ok(&rig
        .call(
            "snooze_email",
            json!({ "emailId": "INBOX::5", "wakeAt": wake_at }),
        )
        .await);
    let work = ok(&rig
        .call(
            "snooze_email",
            json!({ "emailId": format!("{prefix}INBOX::5"), "wakeAt": wake_at }),
        )
        .await);
    assert!(!personal["id"].as_str().unwrap().contains("::"));
    assert!(work["id"].as_str().unwrap().starts_with(&prefix), "{work}");
    assert!(
        work["emailId"].as_str().unwrap().starts_with(&prefix),
        "{work}"
    );
    assert_eq!(
        rig.commands(1, &["UID MOVE", "MOVE"]).len(),
        1,
        "moved on the work Bridge"
    );

    let all = ok(&rig.call("list_snoozed", json!({})).await);
    assert_eq!(all.as_array().unwrap().len(), 2);
    let only = ok(&rig.call("list_snoozed", json!({ "account": WORK })).await);
    assert_eq!(only.as_array().unwrap().len(), 1);
    assert_eq!(only[0]["id"], work["id"]);
    assert!(
        only[0]["currentEmailId"]
            .as_str()
            .unwrap()
            .starts_with(&prefix)
    );
    assert!(
        rig.call("list_snoozed", json!({ "account": "nobody@example.com" }))
            .await
            .error
    );

    let canceled = ok(&rig.call("cancel_snooze", json!({ "id": work["id"] })).await);
    assert_eq!(canceled["status"], "canceled");
    assert!(
        canceled["currentEmailId"]
            .as_str()
            .unwrap()
            .starts_with(&prefix)
    );
    let pending = ok(&rig
        .call("list_snoozed", json!({ "status": "pending" }))
        .await);
    assert_eq!(pending.as_array().unwrap().len(), 1);
    assert_eq!(pending[0]["id"], personal["id"]);
}
