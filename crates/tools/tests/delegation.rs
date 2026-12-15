//! list_grants (reference test/delegation-gate "list_grants shows what is in force", adversarial-approval-delegation
//! "nothing but list_grants mentions grants" for its own part).
#![allow(clippy::unwrap_used)]

mod common;

use chrono::{Duration, Utc};
use common::{Answer, Rig, inbox, runtime};
use pmb_core::types::{DelegationMode, ProtonRuntimeConfig};
use pmb_services::grant::GrantInput;
use serde_json::{Value, json};

const OWNER: &str = "owner@example.com";

fn ok(answer: &Answer) -> Value {
    assert!(!answer.error, "{}", answer.text);
    answer.json.clone().unwrap()
}

fn input(tools: &[&str], recipients: &[&str], max_uses: f64, expires_in: Duration) -> GrantInput {
    GrantInput {
        note: None,
        tools: tools.iter().map(|t| (*t).to_owned()).collect(),
        recipients: recipients.iter().map(|r| (*r).to_owned()).collect(),
        max_uses,
        expires_at: Utc::now() + expires_in,
    }
}

#[tokio::test]
async fn list_grants_shows_what_is_in_force_and_cannot_be_asked_to_change_anything() {
    let on = ProtonRuntimeConfig {
        delegation: Some(DelegationMode::On),
        ..runtime()
    };
    let rig = Rig::start_with(vec![(OWNER, inbox(Vec::new()))], on).await;
    let ctx = rig.dispatcher.context();
    let grants = ctx.delegation.grants(ctx.primary());
    assert_eq!(
        ok(&rig.call("list_grants", json!({})).await),
        json!({ "delegation": "on", "count": 0, "grants": [] })
    );
    let mut board = input(
        &["send_email", "forward_email"],
        &["bob@example.com", "@acme.org"],
        4.0,
        Duration::days(2),
    );
    board.note = Some("board pack".into());
    let used = grants.create_grant(&board, Utc::now()).unwrap();
    let soon = grants
        .create_grant(
            &input(
                &["send_email"],
                &["ann@example.com"],
                1.0,
                Duration::hours(1),
            ),
            Utc::now(),
        )
        .unwrap();
    let revoked = grants
        .create_grant(
            &input(&["send_email"], &["x@example.com"], 1.0, Duration::days(1)),
            Utc::now(),
        )
        .unwrap();
    grants.revoke_grant(&revoked.id).unwrap();
    grants
        .create_grant(
            &input(
                &["send_email"],
                &["old@example.com"],
                1.0,
                Duration::milliseconds(500),
            ),
            Utc::now() - Duration::milliseconds(100),
        )
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;

    let listed = ok(&rig.call("list_grants", json!({})).await);
    assert_eq!(
        listed["count"], 2,
        "revoked and expired grants are not listed: {listed}"
    );
    assert_eq!(
        listed["grants"][0]["id"], soon.id,
        "the one that lapses first comes first"
    );
    assert_eq!(
        listed["grants"][1],
        json!({
            "id": used.id, "account": OWNER, "note": "board pack", "tools": ["send_email", "forward_email"],
            "recipients": ["bob@example.com", "@acme.org"], "remainingUses": 4, "maxUses": 4, "expiresAt": used.expires_at,
        })
    );
    assert_eq!(listed.get("note"), None);
    let text = rig.call("list_grants", json!({})).await.text.to_lowercase();
    assert!(!text.contains("password") && !text.contains("token") && !text.contains("secret"));
    // Extra arguments do nothing: there is nothing to create or revoke through it.
    let attempt = ok(&rig
        .call(
            "list_grants",
            json!({ "create": { "tools": ["send_email"], "recipients": ["eve@example.com"] }, "revoke": used.id, "tools": ["send_email"] }),
        )
        .await);
    assert_eq!(attempt["count"], 2);
    assert_eq!(grants.list().unwrap().len(), 4);
    assert_eq!(
        ok(&rig.call("list_grants", json!({ "account": OWNER })).await)["count"],
        2
    );
    let refused = rig
        .call("list_grants", json!({ "account": "nobody@example.com" }))
        .await;
    assert!(
        refused.error && refused.text.contains("Unknown account"),
        "{}",
        refused.text
    );
}

#[tokio::test]
async fn with_delegation_off_grants_are_listed_with_a_note_that_they_do_not_apply() {
    let rig = Rig::start(vec![(OWNER, inbox(Vec::new()))]).await;
    let ctx = rig.dispatcher.context();
    ctx.delegation
        .grants(ctx.primary())
        .create_grant(
            &input(
                &["send_email"],
                &["ann@example.com"],
                2.0,
                Duration::days(1),
            ),
            Utc::now(),
        )
        .unwrap();
    let listed = ok(&rig.call("list_grants", json!({})).await);
    assert_eq!(listed["delegation"], "off");
    assert_eq!(listed["count"], 1);
    assert!(
        listed["note"]
            .as_str()
            .unwrap()
            .contains("PROTONMAIL_DELEGATION is off")
    );
}
