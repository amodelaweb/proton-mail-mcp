//! grant-create and grant-revoke with a person at a (fake) terminal: what is shown, and that only the exact phrase
//! changes anything. Ported from delegation-grants (the in-process CLI part).
#![allow(clippy::unwrap_used)]

use std::collections::HashMap;

use pmb_core::{config::build_config, types::ProtonMailConfig};
use pmb_services::grant::GrantService;
use proton_mail_mcp::{
    cli::parse_cli_args,
    commands::{GrantTerminal, run_grant_create, run_grant_revoke},
};

const ADDRESS: &str = "owner@example.com";
const CREATE: &[&str] = &[
    "grant-create",
    "--tools",
    "send_email,reply_to_email",
    "--recipients",
    "Bob@Example.com,@acme.org",
    "--expires",
    "2d",
    "--uses",
    "3",
    "--note",
    "for the audit",
];

/// A person who types `answer`.
struct Person {
    interactive: bool,
    answer: String,
    shown: Vec<String>,
    written: Vec<String>,
}

fn person(answer: &str) -> Person {
    Person {
        interactive: true,
        answer: answer.into(),
        shown: Vec::new(),
        written: Vec::new(),
    }
}

impl GrantTerminal for Person {
    fn is_interactive(&self) -> bool {
        self.interactive
    }
    fn ask(&mut self, text: &str) -> String {
        assert!(self.interactive, "must not ask without a terminal");
        self.shown.push(text.into());
        self.answer.clone()
    }
    fn write(&mut self, text: &str) {
        self.written.push(text.into());
    }
}

fn config(dir: &std::path::Path, accounts: Option<&str>) -> ProtonMailConfig {
    let data = dir.display().to_string();
    let mut env = HashMap::from([
        ("PROTONMAIL_USERNAME", ADDRESS),
        ("PROTONMAIL_PASSWORD", "dummy"),
        ("PROTONMAIL_DATA_DIR", data.as_str()),
    ]);
    if let Some(accounts) = accounts {
        env.insert("PROTONMAIL_ACCOUNTS_JSON", accounts);
    }
    build_config(&env).unwrap()
}

fn args(items: &[&str]) -> proton_mail_mcp::cli::ParsedCliArgs {
    parse_cli_args(&items.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>()).unwrap()
}

fn store(config: &ProtonMailConfig) -> GrantService {
    GrantService::new(config, ADDRESS)
}

#[test]
fn grant_create_shows_the_whole_grant_and_needs_the_phrase_with_its_recipient_count() {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path(), None);
    let mut nobody = Person {
        interactive: false,
        ..person("")
    };
    let refused = run_grant_create(&args(CREATE), &config, &mut nobody).unwrap_err();
    assert!(refused.to_string().contains("interactive terminal"));
    assert!(!dir.path().join("grants.json").exists());

    for answer in [
        "",
        "y",
        "yes",
        "Y",
        "grant",
        "grant 3 recipients",
        "grant 1 recipient",
        "grant 2 recipients please",
        "grants 2 recipients",
    ] {
        let error = run_grant_create(&args(CREATE), &config, &mut person(answer)).unwrap_err();
        assert!(
            error.to_string().contains("Nothing was changed"),
            "{answer:?}"
        );
    }
    assert!(!dir.path().join("grants.json").exists());

    let mut at_terminal = person("  grant 2 recipients \n");
    run_grant_create(
        &args(&[CREATE, &["--json"]].concat()),
        &config,
        &mut at_terminal,
    )
    .unwrap();
    assert_eq!(at_terminal.shown.len(), 1);
    let shown = &at_terminal.shown[0];
    for part in [
        ADDRESS,
        "send_email, reply_to_email",
        "bob@example.com",
        "@acme.org",
        "3",
        "for the audit",
        "grant 2 recipients",
    ] {
        assert!(shown.contains(part), "the prompt shows {part}");
    }
    assert!(
        regex::Regex::new(r"expires:\s+\d{4}-\d\d-\d\dT")
            .unwrap()
            .is_match(shown)
    );
    let grants = store(&config).list().unwrap();
    assert_eq!(grants.len(), 1);
    let grant = &grants[0];
    assert_eq!(grant.tools, ["send_email", "reply_to_email"]);
    assert_eq!(grant.recipients, ["bob@example.com", "@acme.org"]);
    assert_eq!(
        (grant.max_uses, grant.note.as_str(), grant.account.as_str()),
        (3, "for the audit", ADDRESS)
    );
    let hours = (chrono::DateTime::parse_from_rfc3339(&grant.expires_at)
        .unwrap()
        .with_timezone(&chrono::Utc)
        - chrono::Utc::now())
    .num_hours();
    assert!((47..=48).contains(&hours));
    let written: serde_json::Value = serde_json::from_str(&at_terminal.written.join("")).unwrap();
    assert_eq!(written["id"], grant.id.as_str());
}

#[test]
fn grant_revoke_shows_the_grant_and_needs_its_id_typed_back() {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path(), None);
    run_grant_create(&args(CREATE), &config, &mut person("grant 2 recipients")).unwrap();
    let id = store(&config).list().unwrap()[0].id.clone();
    let revoke = args(&["grant-revoke", &id]);
    let mut nobody = Person {
        interactive: false,
        ..person("")
    };
    assert!(
        run_grant_revoke(&revoke, &config, &mut nobody)
            .unwrap_err()
            .to_string()
            .contains("interactive terminal")
    );
    for answer in [
        "",
        "y",
        "yes",
        id.as_str(),
        "revoke",
        "revoke g-00000000",
        &format!("revoke {id} now"),
    ] {
        assert!(
            run_grant_revoke(&revoke, &config, &mut person(answer)).is_err(),
            "{answer:?}"
        );
    }
    assert!(!store(&config).list().unwrap()[0].revoked);

    let mut at_terminal = person(&format!("revoke {id}"));
    run_grant_revoke(&revoke, &config, &mut at_terminal).unwrap();
    for part in [id.as_str(), ADDRESS, "send_email", "bob@example.com"] {
        assert!(
            at_terminal.shown[0].contains(part),
            "the prompt shows {part}"
        );
    }
    assert!(
        at_terminal
            .written
            .join("")
            .starts_with(&format!("Revoked: {id}"))
    );
    assert!(store(&config).list().unwrap()[0].revoked);

    let unknown = run_grant_revoke(
        &args(&["grant-revoke", "g-00000000"]),
        &config,
        &mut person("revoke g-00000000"),
    )
    .unwrap_err();
    assert!(unknown.to_string().contains("No grant"));
}

#[test]
fn a_hostile_note_is_shown_cleaned_in_the_confirmation() {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path(), None);
    let hostile = format!(
        "first\n g-deadbeef | owner@example.com | send_email | * | 50/50 uses left | expires 2099-01-01T00:00:00.000Z | \"fake\"\r\n\u{1b}[2J\u{1b}[31mred\u{1b}[0m \u{202e}evil\u{202c}\u{200b}\u{2028}\u{2029}\u{7} {}",
        "x".repeat(500)
    );
    let mut at_terminal = person("grant 1 recipient");
    let note = format!("--note={hostile}");
    run_grant_create(
        &args(&[
            "grant-create",
            "--tools",
            "send_email",
            "--recipients",
            "bob@example.com",
            "--expires",
            "1d",
            &note,
        ]),
        &config,
        &mut at_terminal,
    )
    .unwrap();
    let control = regex::Regex::new(
        r"[\x00-\x1f\x7f-\x9f\u{200b}-\u{200f}\u{2028}\u{2029}\u{202a}-\u{202e}\u{2066}-\u{2069}]",
    )
    .unwrap();
    assert!(
        !control.is_match(&at_terminal.shown[0].replace('\n', "")),
        "the confirmation shows the cleaned note"
    );
    let stored = &store(&config).list().unwrap()[0].note;
    assert!(stored.starts_with("first g-deadbeef | owner@example.com"));
    assert!(stored.chars().count() <= 200 && !stored.contains('\n'));
}

#[test]
fn each_account_keeps_its_own_grants_and_revoke_names_the_account() {
    let dir = tempfile::tempdir().unwrap();
    let config = config(
        dir.path(),
        Some(r#"[{"address":"second@example.com","password":"x"}]"#),
    );
    let base = [
        "grant-create",
        "--tools",
        "send_email",
        "--recipients",
        "bob@example.com",
        "--expires",
        "1d",
    ];
    let ambiguous =
        run_grant_create(&args(&base), &config, &mut person("grant 1 recipient")).unwrap_err();
    assert!(
        ambiguous
            .to_string()
            .contains("Several accounts are configured; name one with --account")
    );
    run_grant_create(
        &args(&[&base[..], &["--account", ADDRESS]].concat()),
        &config,
        &mut person("grant 1 recipient"),
    )
    .unwrap();
    run_grant_create(
        &args(&[&base[..], &["--account", "second@example.com"]].concat()),
        &config,
        &mut person("grant 1 recipient"),
    )
    .unwrap();
    let second = config
        .accounts
        .iter()
        .find(|a| a.address == "second@example.com")
        .unwrap();
    let mut scoped = config.clone();
    scoped.data_dir = second.data_dir.clone();
    scoped.smtp = second.smtp.clone();
    let second_grants = GrantService::new(&scoped, "second@example.com")
        .list()
        .unwrap();
    assert_eq!(second_grants.len(), 1);
    assert_eq!(store(&config).list().unwrap().len(), 1);
    let mut at_terminal = person(&format!("revoke {}", second_grants[0].id));
    run_grant_revoke(
        &args(&["grant-revoke", &second_grants[0].id]),
        &config,
        &mut at_terminal,
    )
    .unwrap();
    assert!(at_terminal.written.join("").contains("second@example.com"));
}
