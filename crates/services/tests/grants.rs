//! Ported from delegation-grants (the GrantService half) and adversarial-approval-delegation (hand-edited stores,
//! stale-clock expiry, the 30-day cap on read), as service-level checks.
#![allow(clippy::unwrap_used)]

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use chrono::{DateTime, Duration, Utc};
use pmb_core::config::build_config;
use pmb_core::js::iso_string;
use pmb_services::grant::{Grant, GrantCall, GrantInput, GrantService, GrantStatus, grant_status};
use serde_json::{Value, json};

const ADDRESS: &str = "owner@example.com";

fn service(dir: &Path) -> GrantService {
    let env: HashMap<&str, &str> = HashMap::from([
        ("PROTONMAIL_USERNAME", ADDRESS),
        ("PROTONMAIL_PASSWORD", "x"),
        ("PROTONMAIL_DATA_DIR", dir.to_str().unwrap()),
    ]);
    GrantService::new(&build_config(&env).unwrap(), ADDRESS)
}

fn input() -> GrantInput {
    GrantInput {
        note: None,
        tools: vec!["send_email".into()],
        recipients: vec!["bob@example.com".into()],
        max_uses: 2.0,
        expires_at: Utc::now() + Duration::hours(1),
    }
}

fn bob() -> Vec<String> {
    vec!["bob@example.com".into()]
}

fn call(recipients: &[String]) -> GrantCall<'_> {
    GrantCall {
        tool: "send_email",
        recipients,
    }
}

fn error(service: &GrantService, input: &GrantInput) -> String {
    service
        .create_grant(input, Utc::now())
        .unwrap_err()
        .to_string()
}

#[test]
fn a_grant_is_made_with_its_limits_checked_and_kept_in_an_owner_only_file() {
    let dir = tempfile::tempdir().unwrap();
    let grants = service(dir.path());
    for tool in [
        "delete_email",
        "empty_folder",
        "set_rule",
        "set_autoresponder",
        "approve_plan",
        "unsubscribe_sender",
        "send_test_email",
        "respond_to_invite",
        "bulk_delete",
    ] {
        let only = GrantInput {
            tools: vec![tool.into()],
            ..input()
        };
        assert!(
            error(&grants, &only).contains("can cover only send_email"),
            "{tool}"
        );
        let mixed = GrantInput {
            tools: vec!["send_email".into(), tool.into()],
            ..input()
        };
        assert!(
            error(&grants, &mixed).contains(&format!("(not {tool})")),
            "{tool}"
        );
    }
    assert!(
        error(
            &grants,
            &GrantInput {
                tools: vec![],
                ..input()
            }
        )
        .contains("can cover only")
    );
    assert!(
        error(
            &grants,
            &GrantInput {
                recipients: vec![],
                ..input()
            }
        )
        .contains("recipient must be")
    );
    assert!(
        error(
            &grants,
            &GrantInput {
                recipients: vec!["bob@example.com".into(), "*@example.com".into()],
                ..input()
            }
        )
        .contains("not valid: *@example.com")
    );
    assert!(
        error(
            &grants,
            &GrantInput {
                recipients: vec!["bо@example.com".into()],
                ..input()
            }
        )
        .contains("recipient must be")
    );
    for uses in [0.0, 51.0, 1.5] {
        assert!(
            error(
                &grants,
                &GrantInput {
                    max_uses: uses,
                    ..input()
                }
            )
            .contains("1 to 50")
        );
    }
    let past = GrantInput {
        expires_at: Utc::now() - Duration::seconds(1),
        ..input()
    };
    assert!(error(&grants, &past).contains("in the future"));
    let far = GrantInput {
        expires_at: Utc::now() + Duration::days(31),
        ..input()
    };
    assert!(error(&grants, &far).contains("at most 30 days"));
    assert!(
        grants.list().unwrap().is_empty(),
        "nothing was stored by the refused attempts"
    );

    let grant = grants
        .create_grant(
            &GrantInput {
                tools: vec!["send_email".into(), "forward_email".into()],
                recipients: vec![
                    "Bob@Example.com".into(),
                    "@acme.org".into(),
                    "bob@example.com".into(),
                ],
                max_uses: 50.0,
                expires_at: Utc::now() + Duration::days(30) - Duration::seconds(1),
                note: Some("Quarterly  report".into()),
            },
            Utc::now(),
        )
        .unwrap();
    assert!(grant.id.starts_with("g-") && grant.id.len() == 10);
    assert_eq!(
        grant.recipients,
        ["bob@example.com", "@acme.org"],
        "normalised and de-duplicated"
    );
    assert_eq!(grant.account, ADDRESS);
    assert_eq!(grant.used_count, 0);
    assert!(!grant.revoked);
    assert_eq!(grant.note, "Quarterly report");
    assert_eq!(grant_status(&grant, Utc::now()), GrantStatus::Active);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(dir.path().join("grants.json"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let stored: Value =
        serde_json::from_str(&fs::read_to_string(dir.path().join("grants.json")).unwrap()).unwrap();
    assert_eq!(stored["version"], 1);
    let keys: Vec<&String> = stored["grants"][0].as_object().unwrap().keys().collect();
    assert_eq!(
        keys,
        [
            "id",
            "note",
            "account",
            "tools",
            "recipients",
            "maxUses",
            "expiresAt",
            "usedCount",
            "createdAt",
            "revoked"
        ]
    );
}

#[test]
fn each_send_spends_exactly_one_use_and_a_grant_is_refused_after_max_uses() {
    let dir = tempfile::tempdir().unwrap();
    let grants = service(dir.path());
    let grant = grants.create_grant(&input(), Utc::now()).unwrap();
    let recipients = bob();
    let now = Utc::now();
    assert_eq!(
        grants.find(&call(&recipients), now).unwrap().unwrap().id,
        grant.id
    );
    assert_eq!(
        grants
            .find(&call(&recipients), now)
            .unwrap()
            .unwrap()
            .used_count,
        0,
        "finding spends nothing"
    );
    assert_eq!(grants.claim(&call(&recipients), now).unwrap().unwrap().1, 1);
    assert_eq!(grants.claim(&call(&recipients), now).unwrap().unwrap().1, 0);
    assert!(
        grants.claim(&call(&recipients), now).unwrap().is_none(),
        "the third send is refused"
    );
    assert!(grants.find(&call(&recipients), now).unwrap().is_none());
    let stored = &grants.list().unwrap()[0];
    assert_eq!(stored.used_count, 2);
    assert_eq!(grant_status(stored, now), GrantStatus::UsedUp);
    let leftovers: Vec<_> = fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".tmp") || name.ends_with(".lock"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

#[test]
fn an_expired_revoked_or_not_covering_grant_is_never_claimed() {
    let dir = tempfile::tempdir().unwrap();
    let grants = service(dir.path());
    let recipients = bob();
    let soon = grants.create_grant(&input(), Utc::now()).unwrap();
    let later = Utc::now() + Duration::hours(2);
    assert!(
        grants
            .find(&call(&recipients), Utc::now())
            .unwrap()
            .is_some()
    );
    assert!(
        grants.find(&call(&recipients), later).unwrap().is_none(),
        "expired"
    );
    assert!(grants.claim(&call(&recipients), later).unwrap().is_none());
    assert_eq!(grant_status(&soon, later), GrantStatus::Expired);

    let revoked = grants.revoke_grant(&soon.id).unwrap();
    assert!(revoked.found && !revoked.already_revoked);
    let again = grants.revoke_grant(&soon.id).unwrap();
    assert!(again.found && again.already_revoked);
    assert_eq!(
        serde_json::to_value(grants.revoke_grant("g-00000000").unwrap()).unwrap(),
        json!({ "id": "g-00000000", "found": false, "alreadyRevoked": false })
    );
    assert!(
        grants
            .claim(&call(&recipients), Utc::now())
            .unwrap()
            .is_none(),
        "revoked"
    );
    assert_eq!(
        grant_status(&grants.list().unwrap()[0], Utc::now()),
        GrantStatus::Revoked
    );

    grants
        .create_grant(
            &GrantInput {
                max_uses: 5.0,
                ..input()
            },
            Utc::now(),
        )
        .unwrap();
    let now = Utc::now();
    let forward = GrantCall {
        tool: "forward_email",
        recipients: &recipients,
    };
    assert!(
        grants.claim(&forward, now).unwrap().is_none(),
        "tool not listed"
    );
    for others in [
        vec!["eve@example.com".to_owned()],
        vec!["bob@example.com".to_owned(), "eve@example.com".to_owned()],
        vec![],
    ] {
        assert!(
            grants.claim(&call(&others), now).unwrap().is_none(),
            "{others:?}"
        );
    }
    let delete = GrantCall {
        tool: "delete_email",
        recipients: &recipients,
    };
    assert!(grants.claim(&delete, now).unwrap().is_none());
    assert!(
        grants
            .list()
            .unwrap()
            .iter()
            .all(|grant| grant.used_count == 0),
        "none of that spent a use"
    );
}

#[test]
fn of_several_grants_the_one_that_lapses_first_is_spent_first() {
    let dir = tempfile::tempdir().unwrap();
    let grants = service(dir.path());
    let later = grants
        .create_grant(
            &GrantInput {
                expires_at: Utc::now() + Duration::hours(5),
                ..input()
            },
            Utc::now(),
        )
        .unwrap();
    let sooner = grants.create_grant(&input(), Utc::now()).unwrap();
    let recipients = bob();
    assert_eq!(
        grants
            .claim(&call(&recipients), Utc::now())
            .unwrap()
            .unwrap()
            .0
            .id,
        sooner.id
    );
    let stored: Vec<Grant> = grants.list().unwrap();
    assert_eq!(
        stored.iter().find(|g| g.id == later.id).unwrap().used_count,
        0
    );
}

fn with_entries(dir: &Path, template: &Value, changes: Vec<Value>) {
    let mut grants = vec![template.clone()];
    for change in changes {
        let mut entry = template.clone();
        match change {
            Value::Object(fields) => {
                for (key, value) in fields {
                    if value == json!("<remove>") {
                        entry.as_object_mut().unwrap().remove(&key);
                    } else {
                        entry[key] = value;
                    }
                }
                grants.push(entry);
            }
            other => grants.push(other),
        }
    }
    fs::write(
        dir.join("grants.json"),
        json!({ "version": 1, "grants": grants }).to_string(),
    )
    .unwrap();
}

fn stored_template(dir: &Path) -> Value {
    let stored: Value =
        serde_json::from_str(&fs::read_to_string(dir.join("grants.json")).unwrap()).unwrap();
    stored["grants"][0].clone()
}

#[test]
fn a_store_that_was_tampered_with_or_damaged_honours_nothing_it_should_not() {
    let dir = tempfile::tempdir().unwrap();
    let good = service(dir.path())
        .create_grant(&input(), Utc::now())
        .unwrap();
    let template = stored_template(dir.path());
    with_entries(
        dir.path(),
        &template,
        vec![
            json!({ "id": "g-aaaaaaa1", "tools": ["delete_email", "approve_plan"] }),
            json!({ "id": "g-aaaaaaa2", "recipients": ["*", "*@example.com", "@com"] }),
            json!({ "id": "g-aaaaaaa3", "maxUses": 9999 }),
            json!({ "id": "g-aaaaaaa4", "account": "someone-else@example.com" }),
            json!({ "id": "g-aaaaaaa5", "usedCount": "none" }),
            json!({ "id": "g-aaaaaaa6", "revoked": "no" }),
            json!({ "id": "g-aaaaaaa7", "expiresAt": "soon" }),
            json!({ "id": "not-an-id" }),
            json!({ "id": "g-aaaaaaa8", "tools": ["send_email", "delete_email"], "recipients": ["eve@example.com", "*"], "note": "x\u{202e}evil" }),
            json!("garbage"),
            Value::Null,
        ],
    );
    let read = service(dir.path()).list().unwrap();
    let mut ids: Vec<&str> = read.iter().map(|g| g.id.as_str()).collect();
    ids.sort_unstable();
    let mut expected = vec![good.id.as_str(), "g-aaaaaaa5", "g-aaaaaaa6", "g-aaaaaaa8"];
    expected.sort_unstable();
    assert_eq!(ids, expected);
    let narrowed = read.iter().find(|g| g.id == "g-aaaaaaa8").unwrap();
    assert_eq!(narrowed.tools, ["send_email"]);
    assert_eq!(
        narrowed.recipients,
        ["eve@example.com"],
        "doubtful parts are dropped, never widened"
    );
    assert_eq!(
        narrowed.note, "x evil",
        "a bidi override in a note is stripped"
    );
    let status = |id: &str| grant_status(read.iter().find(|g| g.id == id).unwrap(), Utc::now());
    assert_eq!(
        status("g-aaaaaaa5"),
        GrantStatus::UsedUp,
        "an unreadable count counts as used up"
    );
    assert_eq!(
        status("g-aaaaaaa6"),
        GrantStatus::Revoked,
        "an unreadable revoked flag counts as revoked"
    );

    // A store that is not JSON covers nothing, and is kept for the person to look at.
    fs::write(dir.path().join("grants.json"), "{ not json").unwrap();
    assert!(service(dir.path()).list().unwrap().is_empty());
    assert!(
        service(dir.path())
            .claim(&call(&bob()), Utc::now())
            .unwrap()
            .is_none()
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("grants.json.corrupt")).unwrap(),
        "{ not json"
    );
}

#[test]
fn a_stored_grant_that_outlives_the_maximum_or_has_no_readable_creation_time_is_not_honoured() {
    let dir = tempfile::tempdir().unwrap();
    let good = service(dir.path())
        .create_grant(&input(), Utc::now())
        .unwrap();
    let template = stored_template(dir.path());
    let created = DateTime::parse_from_rfc3339(template["createdAt"].as_str().unwrap())
        .unwrap()
        .with_timezone(&Utc);
    let days = |n: i64| iso_string(created + Duration::days(n));
    with_entries(
        dir.path(),
        &template,
        vec![
            json!({ "id": "g-bbbbbbb1", "expiresAt": "9999-12-31T00:00:00.000Z" }),
            json!({ "id": "g-bbbbbbb2", "expiresAt": days(31) }),
            json!({ "id": "g-bbbbbbb3", "expiresAt": days(30) }),
            json!({ "id": "g-bbbbbbb4", "createdAt": "<remove>", "expiresAt": days(1) }),
            json!({ "id": "g-bbbbbbb5", "createdAt": "yesterday", "expiresAt": days(1) }),
        ],
    );
    let mut ids: Vec<String> = service(dir.path())
        .list()
        .unwrap()
        .into_iter()
        .map(|g| g.id)
        .collect();
    ids.sort();
    let mut expected = vec![good.id.clone(), "g-bbbbbbb3".into()];
    expected.sort();
    assert_eq!(ids, expected);
    let claimed = service(dir.path())
        .claim(&call(&bob()), Utc::now())
        .unwrap()
        .unwrap();
    assert_eq!(claimed.0.id, good.id);
}

#[test]
fn a_hand_edited_store_cannot_widen_what_the_cli_would_have_allowed() {
    let dir = tempfile::tempdir().unwrap();
    service(dir.path()).list().unwrap();
    let future = iso_string(Utc::now() + Duration::hours(1));
    let base = json!({ "id": "g-aaaaaaaa", "note": "", "account": ADDRESS, "tools": ["send_email"], "recipients": ["bob@example.com"], "maxUses": 2, "expiresAt": future, "usedCount": 0, "createdAt": future, "revoked": false });
    let with = |key: &str, value: Value| {
        let mut grant = base.clone();
        if value == json!("<remove>") {
            grant.as_object_mut().unwrap().remove(key);
        } else {
            grant[key] = value;
        }
        grant
    };
    let bad = [
        with("maxUses", json!(1e308)),
        with("maxUses", json!("5")),
        with("maxUses", json!(51)),
        with("usedCount", json!(-5)),
        with("usedCount", json!("0")),
        with("usedCount", Value::Null),
        with("revoked", json!("<remove>")),
        with("revoked", json!("false")),
        with("expiresAt", json!("garbage")),
        with("tools", json!("send_email")),
        with("recipients", json!(["*@example.com"])),
        with("recipients", json!(["@"])),
        with("recipients", json!(["@com"])),
        with("account", json!("other@example.com")),
        with("id", json!("g-AAAAAAAA")),
        serde_json::from_str(r#"{"id":"g-bbbbbbbb","__proto__":{"revoked":false}}"#).unwrap(),
    ];
    for grant in bad {
        fs::write(
            dir.path().join("grants.json"),
            json!({ "version": 1, "grants": [grant] }).to_string(),
        )
        .unwrap();
        assert!(
            service(dir.path())
                .claim(&call(&bob()), Utc::now())
                .unwrap()
                .is_none(),
            "accepted hand-edited grant {grant}"
        );
    }
}

#[test]
fn a_stale_clock_expiry_is_never_honoured() {
    let dir = tempfile::tempdir().unwrap();
    service(dir.path()).list().unwrap();
    let now = Utc::now();
    for expires in [
        now - Duration::milliseconds(1),
        now,
        DateTime::<Utc>::UNIX_EPOCH,
    ] {
        let grant = json!({ "id": "g-aaaaaaaa", "note": "", "account": ADDRESS, "tools": ["send_email"], "recipients": ["bob@example.com"], "maxUses": 2, "usedCount": 0, "createdAt": iso_string(now), "expiresAt": iso_string(expires), "revoked": false });
        fs::write(
            dir.path().join("grants.json"),
            json!({ "version": 1, "grants": [grant] }).to_string(),
        )
        .unwrap();
        assert!(
            service(dir.path())
                .claim(&call(&bob()), now)
                .unwrap()
                .is_none()
        );
    }
}

// The reference spawns server processes; separate services on threads contend on the same file lock.
#[test]
fn writers_racing_for_the_last_uses_are_given_each_use_once() {
    let dir = tempfile::tempdir().unwrap();
    service(dir.path())
        .create_grant(
            &GrantInput {
                max_uses: 3.0,
                ..input()
            },
            Utc::now(),
        )
        .unwrap();
    let racers: Vec<_> = (0..3)
        .map(|_| {
            let dir = dir.path().to_owned();
            std::thread::spawn(move || {
                let grants = service(&dir);
                (0..6)
                    .filter(|_| grants.claim(&call(&bob()), Utc::now()).unwrap().is_some())
                    .count()
            })
        })
        .collect();
    let claimed: usize = racers.into_iter().map(|r| r.join().unwrap()).sum();
    assert_eq!(claimed, 3);
    assert_eq!(service(dir.path()).list().unwrap()[0].used_count, 3);
}

#[test]
fn a_grant_file_of_another_account_covers_nothing_here() {
    let dir = tempfile::tempdir().unwrap();
    service(dir.path())
        .create_grant(&input(), Utc::now())
        .unwrap();
    let env: HashMap<&str, &str> = HashMap::from([
        ("PROTONMAIL_USERNAME", ADDRESS),
        ("PROTONMAIL_PASSWORD", "x"),
        ("PROTONMAIL_DATA_DIR", dir.path().to_str().unwrap()),
    ]);
    let other = GrantService::new(&build_config(&env).unwrap(), "someone@example.com");
    assert!(other.list().unwrap().is_empty());
}

// ---- Cross-app fixtures (tests/fixtures/grants/gen.mjs, written by the TypeScript GrantService) ----

fn fixture(name: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let from = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/grants")
        .join(name);
    fs::copy(from.join("grants.json"), dir.path().join("grants.json")).unwrap();
    dir
}

#[test]
fn a_store_written_by_the_typescript_app_reads_and_claims_exactly_as_there() {
    let dir = fixture("before");
    let now = DateTime::parse_from_rfc3339("2026-12-01T10:00:01Z")
        .unwrap()
        .with_timezone(&Utc);
    let grants = service(dir.path());
    let listed = grants.list().unwrap();
    assert_eq!(listed.len(), 3);
    assert_eq!(listed[0].note, "Quarterly report to Bob");
    assert_eq!(listed[0].recipients, ["bob@example.com", "@acme.org"]);
    assert_eq!(grant_status(&listed[1], now), GrantStatus::Revoked);
    let (claimed, remaining) = grants.claim(&call(&bob()), now).unwrap().unwrap();
    assert_eq!(claimed.id, listed[2].id, "the one that lapses first");
    assert_eq!(remaining, 2);
    // Byte for byte what the reference wrote after the same claim; like the reference, the save keeps only the
    // fields a grant is rebuilt from (readStoredGrant), so the hand-added key is gone in both.
    let expected =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/grants/after-claim/grants.json");
    assert_eq!(
        fs::read_to_string(dir.path().join("grants.json")).unwrap(),
        fs::read_to_string(expected).unwrap()
    );
}
