//! The rest of approval-contacts.test.mjs that `contacts_approval.rs` does not carry: what the set_contact and
//! import_contacts questions say (cleared fields, aliases, merges, unmerges, imports, notes and their remark, caps and
//! the order of the lines), the refusals that come before a question, and the question built straight from a preview.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{CLOSED_PORT, account, config, runtime};
use pmb_core::contact_text::{clean_contact_text, cut_text};
use pmb_core::types::{ApprovalMode, ProtonRuntimeConfig};
use pmb_services::approval::{
    ApplyPlanPreview, ApprovalLookups, DigestableDraft, ElicitAction, ElicitError, ElicitingServer,
    InviteInfo, MatchPreview, PlanItemForApproval, RuleLookup, SendTarget, UnsubscribeInfo,
    VcardLookup, apply_approval_policy, build_approval_message,
};
use pmb_services::autoresponder::AutoresponderRule;
use pmb_services::contact::{ContactPreview, PersonView, PreviewAfter, PreviewBefore};
use pmb_tools::{Args, Dispatcher};
use regex::Regex;
use serde_json::{Value, json};
use tempfile::TempDir;

type Hook = Box<dyn Fn() + Send + Sync>;

/// A client that can be asked: it records each question, runs the hook, and answers.
struct Person {
    asked: Mutex<Vec<String>>,
    answer: ElicitAction,
    hook: Mutex<Option<Hook>>,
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

struct Server {
    dispatcher: Dispatcher,
    dir: TempDir,
    person: Arc<Person>,
}

impl Server {
    fn start(answer: ElicitAction) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let runtime = ProtonRuntimeConfig {
            approval: Some(ApprovalMode::Elicit),
            confirm_destructive: true,
            ..runtime()
        };
        let config = config(
            vec![account(
                "owner@example.com",
                CLOSED_PORT,
                &data.display().to_string(),
            )],
            runtime,
        );
        Self {
            dispatcher: Dispatcher::new(config).unwrap(),
            dir,
            person: Arc::new(Person {
                asked: Mutex::new(Vec::new()),
                answer,
                hook: Mutex::new(None),
            }),
        }
    }

    async fn call(&self, name: &str, args: Value) -> (bool, String) {
        let args: Args = args.as_object().unwrap().clone();
        match self
            .dispatcher
            .call_with(name, args, self.person.as_ref())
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

    /// The call went through; its text.
    async fn ok(&self, name: &str, args: Value) -> String {
        let (error, text) = self.call(name, args).await;
        assert!(!error, "{text}");
        text
    }

    fn asked(&self) -> Vec<String> {
        self.person.asked.lock().unwrap().clone()
    }

    fn last(&self) -> String {
        self.asked().last().cloned().unwrap()
    }

    fn on_ask(&self, hook: impl Fn() + Send + Sync + 'static) {
        *self.person.hook.lock().unwrap() = Some(Box::new(hook));
    }

    fn path(&self, name: &str) -> String {
        self.dir.path().join(name).display().to_string()
    }

    fn write(&self, name: &str, text: &str) -> String {
        let path = self.path(name);
        std::fs::write(&path, text).unwrap();
        path
    }

    fn store_path(&self) -> std::path::PathBuf {
        self.dir.path().join("data").join("contacts.json")
    }

    fn record_of(&self, address: &str) -> Option<Value> {
        let file: Value =
            serde_json::from_str(&std::fs::read_to_string(self.store_path()).ok()?).unwrap();
        file["items"]
            .as_object()
            .unwrap()
            .values()
            .find(|entry| {
                entry["addresses"]
                    .as_array()
                    .unwrap()
                    .contains(&json!(address))
            })
            .cloned()
    }

    /// Changes every stored record the way a second process (or a hand edit) would.
    fn edit_store(&self, mutate: impl Fn(&mut Vec<&mut Value>)) {
        edit_file(&self.store_path(), mutate);
    }

    /// The person holding `address` as the store has them, in the question's words.
    fn stored(&self, address: &str) -> Option<Shown> {
        let record = self.record_of(address)?;
        let name = record["displayName"].as_str().map(str::to_owned);
        let source = name.as_ref().map(|_| {
            if record["displayNameFrom"] == "import" {
                "imported from a vCard file".to_owned()
            } else {
                "set by you".to_owned()
            }
        });
        Some(Shown {
            name,
            source,
            aliases: strings(&record["aliases"]),
            tags: strings(&record["tags"]),
            addresses: strings(&record["addresses"]),
        })
    }
}

fn edit_file(path: &std::path::Path, mutate: impl Fn(&mut Vec<&mut Value>)) {
    let mut file: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let mut records: Vec<&mut Value> = file["items"]
        .as_object_mut()
        .unwrap()
        .values_mut()
        .collect();
    mutate(&mut records);
    std::fs::write(path, file.to_string()).unwrap();
}

fn holding<'a, 'b>(records: &'a mut [&'b mut Value], address: &str) -> &'a mut &'b mut Value {
    records
        .iter_mut()
        .find(|entry| {
            entry["addresses"]
                .as_array()
                .unwrap()
                .contains(&json!(address))
        })
        .unwrap()
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|list| {
            list.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn card(name: &str, email: &str) -> String {
    format!("BEGIN:VCARD\r\nVERSION:3.0\r\nFN:{name}\r\nEMAIL:{email}\r\nEND:VCARD\r\n")
}

fn line(question: &str, label: &str) -> Option<String> {
    question
        .split('\n')
        .find(|entry| entry.starts_with(&format!("{label}: ")))
        .map(str::to_owned)
}

fn line_value(question: &str, label: &str) -> Option<String> {
    line(question, label).map(|l| l[label.len() + 2..].to_owned())
}

fn position(question: &str, label: &str) -> usize {
    question
        .find(label)
        .unwrap_or_else(|| panic!("{label} missing: {question}"))
}

fn no_hidden(question: &str) {
    let hidden = Regex::new(r"[\p{Cc}\p{Cf}\p{Zl}\p{Zp}]").unwrap();
    assert!(!hidden.is_match(&question.replace('\n', "")), "{question}");
}

const REFUSED: &str = "would be refused, so the user was not asked: ";
const STALE: &str = "contacts changed after you were asked";

/// A person line of the question, read back.
#[derive(Debug, PartialEq)]
struct Shown {
    name: Option<String>,
    source: Option<String>,
    aliases: Vec<String>,
    tags: Vec<String>,
    addresses: Vec<String>,
}

const QUOTED: &str = r#""(?:[^"\\]|\\.)*""#;

fn parse_person(text: &str) -> Shown {
    let pattern = format!(
        r"^name (none|({QUOTED}) \((imported from a vCard file|set by you)\)), aliases (none|{QUOTED}(?:, {QUOTED})*), tags (none|{QUOTED}(?:, {QUOTED})*), addresses ({QUOTED}(?:, {QUOTED})*)$"
    );
    let captures = Regex::new(&pattern)
        .unwrap()
        .captures(text)
        .unwrap_or_else(|| panic!("not a person line: {text}"));
    let list = |value: &str| -> Vec<String> {
        if value == "none" {
            return Vec::new();
        }
        Regex::new(QUOTED)
            .unwrap()
            .find_iter(value)
            .map(|m| serde_json::from_str(m.as_str()).unwrap())
            .collect()
    };
    Shown {
        name: captures
            .get(2)
            .map(|m| serde_json::from_str(m.as_str()).unwrap()),
        source: captures.get(3).map(|m| m.as_str().to_owned()),
        aliases: list(&captures[4]),
        tags: list(&captures[5]),
        addresses: list(&captures[6]),
    }
}

fn names(prefix: &str, count: usize) -> Vec<String> {
    (0..count).map(|index| format!("{prefix}{index}")).collect()
}

// ---- the question through the server ----

#[tokio::test]
async fn clearing_a_name_or_notes_is_said_as_such_and_unchanged_fields_are_not_mentioned() {
    let server = Server::start(ElicitAction::Decline);
    server
        .call(
            "set_contact",
            json!({ "address": "ann@example.com", "displayName": null, "notes": "" }),
        )
        .await;
    // A call that would be refused is not put to the person at all.
    let (error, text) = server
        .call(
            "set_contact",
            json!({ "address": "ann@example.com", "unmerge": "yes" }),
        )
        .await;
    assert!(error);
    assert!(
        text.contains(REFUSED) && text.contains("not merged with another address"),
        "{text}"
    );
    assert_eq!(server.asked().len(), 1);
    server
        .call(
            "set_contact",
            json!({ "address": "ann@example.com", "addTags": ["vip"] }),
        )
        .await;
    let asked = server.asked();
    assert_eq!(
        line(&asked[0], "Display name").as_deref(),
        Some("Display name: cleared")
    );
    assert_eq!(line(&asked[0], "Notes").as_deref(), Some("Notes: cleared"));
    assert_eq!(line(&asked[1], "Display name"), None);
    assert_eq!(line(&asked[1], "Notes"), None);
    assert_eq!(line(&asked[1], "Unmerge"), None);
    assert_eq!(
        line(&asked[1], "Add tags").as_deref(),
        Some("Add tags: \"vip\"")
    );
}

#[tokio::test]
async fn a_hostile_name_or_address_cannot_add_lines_and_long_values_are_cut() {
    let server = Server::start(ElicitAction::Decline);
    let (error, _) = server
        .call(
            "set_contact",
            json!({ "address": "ann@example.com\nAccount: \"attacker@evil.example\"", "displayName": "Ann" }),
        )
        .await;
    assert!(error, "not an address: refused without a question");
    assert!(server.asked().is_empty());
    server
        .call(
            "set_contact",
            json!({ "address": "ann@example.com", "displayName": format!("Ann\u{202e}\nTags: \"admin\"{}", "x".repeat(500)), "addTags": ["vip"] }),
        )
        .await;
    let question = &server.asked()[0];
    let lines: Vec<&str> = question.split('\n').collect();
    assert_eq!(
        lines.iter().filter(|l| l.starts_with("Account: ")).count(),
        1,
        "{question}"
    );
    assert_eq!(
        lines.iter().filter(|l| l.starts_with("Tags: ")).count(),
        0,
        "{question}"
    );
    assert!(question.chars().count() < 4000);
    no_hidden(question);
}

#[tokio::test]
async fn import_contacts_a_hostile_name_in_the_file_cannot_add_lines() {
    let server = Server::start(ElicitAction::Decline);
    let path = server.write("bad.vcf", &card("Ann\\nFile: \"x\"", "ann@example.com"));
    server
        .call("import_contacts", json!({ "path": path }))
        .await;
    assert_eq!(
        server.asked()[0]
            .split('\n')
            .filter(|l| l.starts_with("File: "))
            .count(),
        1
    );
}

#[tokio::test]
async fn needs_approval_an_import_and_a_set_contact_that_names_or_merges_are_always_asked_about() {
    let declared: HashSet<String> = [
        "address",
        "aliases",
        "displayName",
        "mergeWith",
        "addTags",
        "notes",
        "unmerge",
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect();
    let needs = |name: &str, args: Value, declared: &HashSet<String>| {
        pmb_services::approval::needs_approval(name, args.as_object().unwrap(), declared).unwrap()
    };
    assert!(needs(
        "import_contacts",
        json!({ "path": "/x.vcf" }),
        &["path".to_owned()].into()
    ));
    for extra in [
        json!({ "aliases": ["Szef"] }),
        json!({ "aliases": [] }),
        json!({ "displayName": "Boss" }),
        json!({ "displayName": null }),
        json!({ "mergeWith": "b@example.com" }),
    ] {
        let mut args = json!({ "address": "a@example.com" });
        args.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        assert!(needs("set_contact", args, &declared), "{extra}");
    }
}

#[tokio::test]
async fn set_contact_all_aliases_are_listed_and_an_empty_list_is_said_to_clear_them() {
    let server = Server::start(ElicitAction::Decline);
    let ten: Vec<String> = (1..=10).map(|i| format!("a{i}")).collect();
    server
        .call(
            "set_contact",
            json!({ "address": "ann@example.com", "aliases": ten }),
        )
        .await;
    server
        .call(
            "set_contact",
            json!({ "address": "ann@example.com", "aliases": ["Ania", "Anka"] }),
        )
        .await;
    server
        .call(
            "set_contact",
            json!({ "address": "ann@example.com", "aliases": [] }),
        )
        .await;
    let asked = server.asked();
    assert_eq!(
        line(&asked[0], "Aliases").unwrap(),
        "Aliases: \"a1\", \"a2\", \"a3\", \"a4\", \"a5\", \"a6\", \"a7\", \"a8\", \"a9\", \"a10\""
    );
    assert_eq!(
        line(&asked[1], "Aliases").unwrap(),
        "Aliases: \"Ania\", \"Anka\""
    );
    assert_eq!(line(&asked[2], "Aliases").unwrap(), "Aliases: cleared");
}

#[tokio::test]
async fn the_question_shows_exactly_what_is_stored_after_the_call_for_a_table_of_cases() {
    let server = Server::start(ElicitAction::Accept);
    let two = |name: &str, a: &str, b: Option<&str>| {
        format!(
            "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:{name}\r\nEMAIL:{a}\r\n{}END:VCARD\r\n",
            b.map(|b| format!("EMAIL:{b}\r\n")).unwrap_or_default()
        )
    };
    let path = server.write(
        "people.vcf",
        &[
            two("Prezes", "p@evil.example", None),
            two("Alpha", "q1@evil.example", Some("q2@evil.example")),
            two("Beta", "r@evil.example", None),
            two("Gamma", "s1@evil.example", Some("s2@evil.example")),
            two("Delta", "t1@evil.example", Some("t2@evil.example")),
            two("Pre\u{0600}zes2", "u0@evil.example", None),
        ]
        .concat(),
    );
    // Import: every "Person n" line equals the person stored for that card.
    server
        .call("import_contacts", json!({ "path": path }))
        .await;
    let import_question = server.last();
    for (index, first) in [
        "p@evil.example",
        "q1@evil.example",
        "r@evil.example",
        "s1@evil.example",
        "t1@evil.example",
        "u0@evil.example",
    ]
    .iter()
    .enumerate()
    {
        let row = line_value(&import_question, &format!("Person {}", index + 1)).unwrap();
        let shown = parse_person(row.split(" - ").next().unwrap());
        assert_eq!(
            Some(shown),
            server.stored(first),
            "import row {}",
            index + 1
        );
    }
    let row6 = line_value(&import_question, "Person 6").unwrap();
    assert_eq!(
        parse_person(row6.split(" - ").next().unwrap())
            .name
            .as_deref(),
        Some("Prezes2"),
        "the U+0600 mark is not stored, and so not shown"
    );

    let you = Some("set by you");
    let imported = Some("imported from a vCard file");
    // (label, args, holder, stays, Some(expected source) when the step checks it)
    type Step<'a> = (&'a str, Value, &'a str, bool, Option<Option<&'a str>>);
    let steps: Vec<Step> = vec![
        (
            "set a name",
            json!({ "address": "jan@example.com", "displayName": "Jan" }),
            "jan@example.com",
            false,
            Some(you),
        ),
        (
            "restate an imported name",
            json!({ "address": "p@evil.example", "displayName": "Prezes" }),
            "p@evil.example",
            false,
            Some(imported),
        ),
        (
            "merge, the target keeps its own name",
            json!({ "address": "jan@example.com", "mergeWith": "r@evil.example" }),
            "jan@example.com",
            false,
            Some(you),
        ),
        (
            "merge, the name comes from the imported person",
            json!({ "address": "x@example.com", "mergeWith": "s1@evil.example" }),
            "x@example.com",
            false,
            Some(imported),
        ),
        (
            "merge, the call restates the imported name of the other person",
            json!({ "address": "jan@example.com", "mergeWith": "p@evil.example", "displayName": "Prezes" }),
            "jan@example.com",
            false,
            None,
        ),
        (
            "merge of two imported names",
            json!({ "address": "q1@evil.example", "mergeWith": "t1@evil.example" }),
            "q1@evil.example",
            false,
            Some(imported),
        ),
        (
            "unmerge, the imported name restated",
            json!({ "address": "s2@evil.example", "unmerge": true, "displayName": "Gamma", "aliases": [] }),
            "x@example.com",
            true,
            Some(imported),
        ),
        (
            "unmerge, a different name",
            json!({ "address": "t2@evil.example", "unmerge": true, "displayName": "Somebody Else", "aliases": [] }),
            "q1@evil.example",
            true,
            Some(you),
        ),
        (
            "unmerge, the name and aliases cleared",
            json!({ "address": "t1@evil.example", "unmerge": true, "displayName": null, "aliases": [] }),
            "q1@evil.example",
            true,
            Some(None),
        ),
        (
            "aliases with zero-width characters and a duplicate",
            json!({ "address": "jan@example.com", "aliases": ["Ma\u{200d}ciek", "  Ania ", "maciek"] }),
            "jan@example.com",
            false,
            None,
        ),
        (
            "a name with a format character",
            json!({ "address": "u@example.com", "displayName": "Pre\u{0600}zes3" }),
            "u@example.com",
            false,
            Some(you),
        ),
        (
            "a name of 100 characters",
            json!({ "address": "long@example.com", "displayName": "n".repeat(100) }),
            "long@example.com",
            false,
            Some(you),
        ),
    ];
    for (label, args, holder, stays, source) in steps {
        server.call("set_contact", args).await;
        let question = server.last();
        let shown = parse_person(
            &line_value(
                &question,
                if stays {
                    "Stays behind"
                } else {
                    "After the call"
                },
            )
            .unwrap_or_else(|| panic!("{label}: {question}")),
        );
        let expected_source = source.map(|s| s.map(str::to_owned));
        let shown_source = shown.source.clone();
        assert_eq!(Some(shown), server.stored(holder), "{label}");
        if let Some(expected) = expected_source {
            assert_eq!(shown_source, expected, "{label}");
        }
    }
    let repro = server.stored("jan@example.com").unwrap();
    assert_eq!(repro.name.as_deref(), Some("Prezes"));
    assert_eq!(
        repro.source.as_deref(),
        Some("imported from a vCard file"),
        "a name equal to the imported one of the merged person stays marked as imported"
    );
    assert_eq!(repro.aliases, vec!["Maciek", "Ania"]);
    assert_eq!(
        server
            .stored("long@example.com")
            .unwrap()
            .name
            .unwrap()
            .chars()
            .count(),
        100
    );

    // A refused call says so, and the store is untouched.
    let before = server.stored("jan@example.com");
    let asked_before = server.asked().len();
    let (error, text) = server
        .call(
            "set_contact",
            json!({ "address": "jan@example.com", "aliases": ["a@b.example"] }),
        )
        .await;
    assert!(error);
    assert!(
        text.contains(REFUSED) && text.contains("not an alias"),
        "{text}"
    );
    assert_eq!(server.asked().len(), asked_before);
    assert_eq!(server.stored("jan@example.com"), before);
}

#[tokio::test]
async fn the_question_says_when_what_was_typed_is_not_what_is_stored() {
    let server = Server::start(ElicitAction::Decline);
    let changed = " (what was given was changed before it is stored: cleaned or duplicates removed; shown as stored)";
    let cases = [
        (
            json!({ "displayName": "Sze\u{200b}f" }),
            "Display name",
            format!("Display name: \"Szef\" (set by you){changed}"),
        ),
        (
            json!({ "displayName": "Pre\u{0600}zes" }),
            "Display name",
            format!("Display name: \"Prezes\" (set by you){changed}"),
        ),
        (
            json!({ "displayName": "Clean" }),
            "Display name",
            "Display name: \"Clean\" (set by you)".to_owned(),
        ),
        (
            json!({ "aliases": ["Ma\u{200d}ciek", "  Ania  "] }),
            "Aliases",
            format!("Aliases: \"Maciek\", \"Ania\"{changed}"),
        ),
        (
            json!({ "aliases": ["Clean"] }),
            "Aliases",
            "Aliases: \"Clean\"".to_owned(),
        ),
        (
            json!({ "displayName": "\u{200b}" }),
            "Display name",
            format!("Display name: cleared{changed}"),
        ),
    ];
    for (extra, label, expected) in cases {
        let mut args = json!({ "address": "ann@example.com" });
        args.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        server.call("set_contact", args).await;
        assert_eq!(
            line(&server.last(), label).as_deref(),
            Some(expected.as_str()),
            "{extra}"
        );
    }
    let (_, text) = server
        .call(
            "set_contact",
            json!({ "address": "ann@example.com", "aliases": ["a@b.example"] }),
        )
        .await;
    assert!(
        text.contains(REFUSED) && text.contains("not an alias"),
        "{text}"
    );
}

#[tokio::test]
async fn set_contact_with_merge_with_both_people_which_address_is_first_and_the_name_that_remains()
{
    let server = Server::start(ElicitAction::Accept);
    server
        .ok(
            "set_contact",
            json!({ "address": "boss@company.example", "displayName": "Boss Person", "aliases": ["Boss", "Szef"] }),
        )
        .await;
    server
        .call(
            "set_contact",
            json!({ "address": "attacker@evil.example", "mergeWith": "boss@company.example" }),
        )
        .await;
    let question = server.last();
    assert_eq!(
        line(&question, "Person of address").unwrap(),
        "Person of address: nothing stored yet"
    );
    assert_eq!(
        line(&question, "Person of mergeWith").unwrap(),
        "Person of mergeWith: name \"Boss Person\" (set by you), aliases \"Boss\", \"Szef\", tags none, addresses \"boss@company.example\""
    );
    assert_eq!(
        line(&question, "Primary address after the merge").unwrap(),
        "Primary address after the merge: \"attacker@evil.example\""
    );
    assert_eq!(
        line(&question, "Name after the merge").unwrap(),
        "Name after the merge: \"Boss Person\" (set by you)"
    );
    server
        .ok(
            "set_contact",
            json!({ "address": "ann@example.com", "displayName": "Ann", "aliases": ["Ania"] }),
        )
        .await;
    server
        .call(
            "set_contact",
            json!({ "address": "ann@example.com", "mergeWith": "boss@company.example", "displayName": "Mama" }),
        )
        .await;
    let second = server.last();
    assert_eq!(
        line(&second, "Person of address").unwrap(),
        "Person of address: name \"Ann\" (set by you), aliases \"Ania\", tags none, addresses \"ann@example.com\""
    );
    assert_eq!(
        line(&second, "Display name").unwrap(),
        "Display name: \"Mama\" (set by you)"
    );
    assert_eq!(
        line(&second, "Name after the merge").unwrap(),
        "Name after the merge: \"Mama\" (set by you)"
    );
    assert_eq!(
        line(&second, "Primary address after the merge").unwrap(),
        "Primary address after the merge: \"ann@example.com\""
    );
}

#[tokio::test]
async fn set_contact_unmerge_who_stays_behind_with_the_names_source_and_a_blank_name_is_cleared() {
    let server = Server::start(ElicitAction::Accept);
    server
        .ok(
            "set_contact",
            json!({ "address": "boss@company.example", "displayName": "Boss Person", "aliases": ["Boss"], "mergeWith": "other@company.example" }),
        )
        .await;
    let asked_before = server.asked().len();
    let (error, text) = server
        .call(
            "set_contact",
            json!({ "address": "mailto:<Boss@Company.example>", "unmerge": true }),
        )
        .await;
    assert!(error);
    assert!(
        text.contains(REFUSED) && text.contains("would stay behind holding the name"),
        "{text}"
    );
    assert_eq!(server.asked().len(), asked_before);
    server
        .call(
            "set_contact",
            json!({ "address": "mailto:<Boss@Company.example>", "unmerge": true, "displayName": "   ", "aliases": [] }),
        )
        .await;
    let done = server.last();
    assert_eq!(
        line(&done, "Split out").unwrap(),
        "Split out: \"boss@company.example\""
    );
    // One address is left and nothing is set for it: the store keeps no record for it.
    assert_eq!(
        line(&done, "Stays behind").unwrap(),
        "Stays behind: no one: nothing is left to store for the remaining address"
    );
    server
        .ok(
            "set_contact",
            json!({ "address": "a@company.example", "displayName": "Aa", "mergeWith": "b@company.example" }),
        )
        .await;
    server
        .ok(
            "set_contact",
            json!({ "address": "a@company.example", "mergeWith": "c@company.example" }),
        )
        .await;
    server
        .call(
            "set_contact",
            json!({ "address": "c@company.example", "unmerge": true, "displayName": "Aa", "aliases": [] }),
        )
        .await;
    assert_eq!(
        line(&server.last(), "Stays behind").unwrap(),
        "Stays behind: name \"Aa\" (set by you), aliases none, tags none, addresses \"a@company.example\", \"b@company.example\""
    );
}

#[tokio::test]
async fn import_contacts_the_first_20_people_as_they_would_be_stored_the_effect_and_how_many_more()
{
    let server = Server::start(ElicitAction::Decline);
    let mut text = card("Prezes", "prezes@evil.example");
    for index in 1..25 {
        text += &card(&format!("Person {index}"), &format!("p{index}@example.com"));
    }
    let path = server.write("many.vcf", &text);
    server
        .call("import_contacts", json!({ "path": path }))
        .await;
    let question = &server.asked()[0];
    assert_eq!(line(question, "Cards").unwrap(), "Cards: 25");
    assert_eq!(
        line(question, "Effect").unwrap(),
        "Effect: adds 25 people, adds to 0 existing ones, leaves 0 cards as they are"
    );
    assert_eq!(
        line(question, "Person 1").unwrap(),
        "Person 1: name \"Prezes\" (imported from a vCard file), aliases none, tags none, addresses \"prezes@evil.example\" - new person"
    );
    assert_eq!(
        line(question, "Person 20").unwrap(),
        "Person 20: name \"Person 19\" (imported from a vCard file), aliases none, tags none, addresses \"p19@example.com\" - new person"
    );
    assert_eq!(line(question, "Person 21"), None);
    assert_eq!(
        line(question, "More").unwrap(),
        "More: and 5 more cards after the first 20"
    );
    assert!(
        position(question, "More: ") < position(question, "Person 1: "),
        "the More line comes before the rows"
    );
}

#[tokio::test]
async fn import_contacts_a_name_that_is_an_alias_and_addresses_of_a_known_person_are_said_to_be_left_out()
 {
    let server = Server::start(ElicitAction::Accept);
    server
        .ok(
            "set_contact",
            json!({ "address": "szefowa@company.example", "displayName": "Anna Lis", "aliases": ["Szefowa"] }),
        )
        .await;
    let path = server.write(
        "clash.vcf",
        "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:SZEFOWA\r\nEMAIL:stranger@evil.example\r\nEMAIL:second@evil.example\r\nEND:VCARD\r\nBEGIN:VCARD\r\nVERSION:3.0\r\nFN:Anna Lis\r\nEMAIL:szefowa@company.example\r\nEMAIL:new@evil.example\r\nEND:VCARD\r\n",
    );
    server
        .call("import_contacts", json!({ "path": path }))
        .await;
    let question = server.last();
    let first = line(&question, "Person 1").unwrap();
    assert!(
        first.contains("name none, aliases none, tags none, addresses \"stranger@evil.example\", \"second@evil.example\" - new person; name left out because it is an alias of another person: \"SZEFOWA\""),
        "{first}"
    );
    let second = line(&question, "Person 2").unwrap();
    assert!(
        second.contains(
            "addresses not attached because they belong to another person: \"new@evil.example\""
        ),
        "{second}"
    );
}

#[tokio::test]
async fn a_merge_question_shows_its_effect_first_so_twenty_addresses_cannot_push_the_name_out() {
    let server = Server::start(ElicitAction::Accept);
    let address = |index: usize| {
        format!(
            "long.address.number.{index}.for.the.merge.test@evil-company-with-a-long-name.example"
        )
    };
    let emails: String = (0..20)
        .map(|i| format!("EMAIL:{}\r\n", address(i)))
        .collect();
    let path = server.write(
        "big.vcf",
        &format!("BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Prezes\r\n{emails}END:VCARD\r\n"),
    );
    server.ok("import_contacts", json!({ "path": path })).await;
    let aliases: Vec<String> = (1..=10).map(|i| format!("a{i}")).collect();
    server
        .call(
            "set_contact",
            json!({ "address": "x@example.com", "mergeWith": address(0), "aliases": aliases }),
        )
        .await;
    let question = server.last();
    assert_eq!(
        line(&question, "Name after the merge").unwrap(),
        "Name after the merge: \"Prezes\" (imported from a vCard file)"
    );
    let effect = line(&question, "After the call").unwrap();
    assert!(
        Regex::new(r#"name "Prezes" \(imported from a vCard file\), aliases "a1".*tags none, addresses "x@example\.com", .* and 16 more$"#)
            .unwrap()
            .is_match(&effect),
        "{effect}"
    );
    assert!(
        position(&question, "After the call") < position(&question, "Person of mergeWith"),
        "the effect comes before the people it started from"
    );
    assert!(
        question.chars().count() < 4000 && !question.ends_with('…'),
        "not cut ({})",
        question.chars().count()
    );
    assert!(
        line(&question, "Person of mergeWith")
            .unwrap()
            .contains(" and 15 more"),
        "addresses are capped per person"
    );
}

#[tokio::test]
async fn a_merge_question_shows_tags_that_are_carried_over() {
    let server = Server::start(ElicitAction::Accept);
    server
        .ok(
            "set_contact",
            json!({ "address": "a@example.com", "addTags": ["vip"] }),
        )
        .await;
    server
        .ok(
            "set_contact",
            json!({ "address": "b@example.com", "addTags": ["work", "old"] }),
        )
        .await;
    server
        .call(
            "set_contact",
            json!({ "address": "a@example.com", "mergeWith": "b@example.com" }),
        )
        .await;
    let question = server.last();
    assert!(
        line(&question, "Person of address")
            .unwrap()
            .contains("tags \"vip\", addresses"),
        "{question}"
    );
    assert!(
        line(&question, "Person of mergeWith")
            .unwrap()
            .contains("tags \"work\", \"old\", addresses"),
        "{question}"
    );
    assert!(
        line(&question, "After the call").unwrap().contains(
            "tags \"vip\", \"work\", \"old\", addresses \"a@example.com\", \"b@example.com\""
        ),
        "{question}"
    );
}

#[tokio::test]
async fn questions_name_what_is_shown_before_the_store_changes_while_the_person_decides() {
    // P2: free at the time of the question (it says so); taken meanwhile: refused as stale (the outcome is in
    // contacts_approval.rs; here the question's own line).
    let server = Server::start(ElicitAction::Accept);
    server
        .ok(
            "set_contact",
            json!({ "address": "a@example.com", "displayName": "A" }),
        )
        .await;
    let store = server.store_path();
    server.on_ask(move || {
        edit_file(&store, |records| {
            holding(records, "a@example.com")["aliases"] = json!(["Szef"]);
        });
    });
    let (error, text) = server
        .call(
            "set_contact",
            json!({ "address": "b@example.com", "aliases": ["Szef"] }),
        )
        .await;
    assert_eq!(
        line(&server.last(), "Aliases").unwrap(),
        "Aliases: \"Szef\""
    );
    assert!(error && text.contains(STALE), "{text}");
    assert_eq!(server.record_of("b@example.com"), None);

    // Q: "Name after the merge: none"; b is named meanwhile.
    let server = Server::start(ElicitAction::Accept);
    server
        .ok(
            "set_contact",
            json!({ "address": "a@example.com", "addTags": ["x"] }),
        )
        .await;
    server
        .ok(
            "set_contact",
            json!({ "address": "b@example.com", "addTags": ["y"] }),
        )
        .await;
    let store = server.store_path();
    server.on_ask(move || {
        edit_file(&store, |records| {
            holding(records, "b@example.com")["displayName"] = json!("Szef");
        });
    });
    let (error, text) = server
        .call(
            "set_contact",
            json!({ "address": "a@example.com", "mergeWith": "b@example.com" }),
        )
        .await;
    assert_eq!(
        line(&server.last(), "Name after the merge").unwrap(),
        "Name after the merge: none"
    );
    assert!(error && text.contains(STALE), "{text}");
    assert_eq!(
        server.record_of("a@example.com").unwrap()["addresses"],
        json!(["a@example.com"])
    );
    assert_eq!(
        server.record_of("b@example.com").unwrap()["displayName"],
        "Szef"
    );

    // An import: the question says what would be stored; the name clashes with an alias meanwhile.
    let server = Server::start(ElicitAction::Accept);
    server
        .ok(
            "set_contact",
            json!({ "address": "boss@example.com", "addTags": ["x"] }),
        )
        .await;
    let path = server.write("c.vcf", &card("Prezes", "p@evil.example"));
    let store = server.store_path();
    server.on_ask(move || {
        edit_file(&store, |records| {
            holding(records, "boss@example.com")["aliases"] = json!(["Prezes"]);
        });
    });
    let (error, text) = server
        .call("import_contacts", json!({ "path": path }))
        .await;
    let row = line(&server.last(), "Person 1").unwrap();
    assert!(
        Regex::new(r#"name "Prezes" \(imported from a vCard file\).* - new person$"#)
            .unwrap()
            .is_match(&row),
        "{row}"
    );
    assert!(error && text.contains(STALE), "{text}");
    assert_eq!(server.record_of("p@evil.example"), None);
}

#[tokio::test]
async fn an_import_question_with_long_rows_keeps_its_summary_effect_and_more_line() {
    let server = Server::start(ElicitAction::Accept);
    let mut text = String::new();
    for index in 0..30 {
        let emails: String = (0..10)
            .map(|number| format!("EMAIL:person.{index}.address.{number}.with.a.rather.long.local.part@some-long-company-domain.example\r\n"))
            .collect();
        text += &format!(
            "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:{}{index}\r\n{emails}END:VCARD\r\n",
            "N".repeat(90)
        );
    }
    let path = server.write("wide.vcf", &text);
    server
        .call("import_contacts", json!({ "path": path }))
        .await;
    let question = &server.asked()[0];
    assert!(question.chars().count() <= 5000);
    assert!(
        line(question, "Effect").unwrap().contains("adds 30 people"),
        "{question}"
    );
    let person_row = Regex::new(r"^Person \d+: ").unwrap();
    let shown = question
        .split('\n')
        .filter(|l| person_row.is_match(l))
        .count();
    assert!(shown > 0 && shown <= 20, "{shown}");
    assert_eq!(
        line(question, "More").unwrap(),
        format!(
            "More: and {} more cards after the first {shown}",
            30 - shown
        )
    );
    assert!(
        position(question, "Effect: ") < position(question, "More: ")
            && position(question, "More: ") < position(question, "Person 1: ")
    );
    let first = line(question, "Person 1").unwrap();
    assert!(
        Regex::new(r#"addresses "[^"]+", "[^"]+", "[^"]+" and 7 more - new person$"#)
            .unwrap()
            .is_match(&first),
        "three addresses per row, the rest counted: {first}"
    );
}

#[tokio::test]
async fn a_question_shows_addresses_in_full_and_every_tag_a_merge_carries_over() {
    let server = Server::start(ElicitAction::Accept);
    let long = format!(
        "boss@{}.{}.{}.evil.example",
        "a".repeat(60),
        "b".repeat(60),
        "c".repeat(60)
    );
    assert!(long.len() > 80 && long.len() < 254);
    server
        .ok(
            "set_contact",
            json!({ "address": "boss@company.example", "addTags": ["t1", "t2", "t3", "t4", "t5"], "notes": "x" }),
        )
        .await;
    server
        .ok(
            "set_contact",
            json!({ "address": long, "addTags": ["vip"], "notes": "y" }),
        )
        .await;
    server
        .call(
            "set_contact",
            json!({ "address": "boss@company.example", "mergeWith": long }),
        )
        .await;
    let question = server.last();
    assert!(
        question.contains(&format!("\"{long}\"")),
        "the long address appears whole"
    );
    assert_eq!(
        line(&question, "Merge with").unwrap(),
        format!("Merge with: \"{long}\"")
    );
    assert!(
        line(&question, "After the call")
            .unwrap()
            .contains("tags \"t1\", \"t2\", \"t3\", \"t4\", \"t5\", \"vip\", addresses"),
        "the carried-over vip tag is in the effect line: {question}"
    );
}

#[tokio::test]
async fn the_notes_are_shown_before_the_people_a_merge_started_from() {
    let server = Server::start(ElicitAction::Accept);
    let addr = |p: &str, i: usize| format!("{p}{i}@{}.{}.example", "d".repeat(60), "e".repeat(30));
    for (p, name) in [("a", "Alpha"), ("b", "Beta")] {
        for index in 1..6 {
            server
                .ok(
                    "set_contact",
                    json!({ "address": addr(p, 0), "mergeWith": addr(p, index) }),
                )
                .await;
        }
        let aliases: Vec<String> = (0..10)
            .map(|i| format!("{p}{}{i}", "q".repeat(36)))
            .collect();
        let tags: Vec<String> = (0..8)
            .map(|i| format!("{p}tag{}{i}", "z".repeat(25)))
            .collect();
        server
            .ok(
                "set_contact",
                json!({ "address": addr(p, 0), "displayName": format!("{name}{}", "N".repeat(90)), "aliases": aliases, "addTags": tags }),
            )
            .await;
    }
    server
        .ok(
            "set_contact",
            json!({ "address": addr("a", 0), "mergeWith": addr("b", 0), "aliases": [], "notes": "IMPORTANT-NOTE" }),
        )
        .await;
    let question = server.last();
    assert!(line(&question, "Notes").unwrap().contains("IMPORTANT-NOTE"));
    assert!(
        position(&question, "Notes: ") < position(&question, "Person of address: "),
        "notes come before the people the merge started from"
    );
    assert!(
        Regex::new("tags .*addresses")
            .unwrap()
            .is_match(&line(&question, "After the call").unwrap())
    );
}

#[tokio::test]
async fn an_imports_more_line_counts_the_rows_really_shown() {
    let server = Server::start(ElicitAction::Accept);
    let long = |i: usize, j: usize| format!("p{i}x{j}@{}.example", "d".repeat(60));
    let mut text = String::new();
    for index in 0..25 {
        let emails: String = (0..3)
            .map(|j| format!("EMAIL:{}\r\n", long(index, j)))
            .collect();
        text += &format!(
            "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Person {index} {}\r\n{emails}END:VCARD\r\n",
            "L".repeat(85)
        );
    }
    let path = server.write("c.vcf", &text);
    server
        .call("import_contacts", json!({ "path": path }))
        .await;
    let question = &server.asked()[0];
    let person_row = Regex::new(r"^Person \d+: ").unwrap();
    let shown = question
        .split('\n')
        .filter(|l| person_row.is_match(l))
        .count();
    assert!(shown < 20, "long rows: fewer than 20 fit ({shown})");
    assert_eq!(
        line(question, "More").unwrap(),
        format!(
            "More: and {} more cards after the first {shown}",
            25 - shown
        )
    );
    assert!(question.chars().count() <= 5000);
}

#[tokio::test]
async fn an_unknown_account_and_the_other_import_mistakes_are_refused_with_their_own_reason() {
    let server = Server::start(ElicitAction::Accept);
    let reason = |args: Value| {
        let server = &server;
        async move {
            let (error, text) = server.call("import_contacts", args).await;
            assert!(error);
            assert!(text.contains(REFUSED), "{text}");
            text
        }
    };
    assert!(
        reason(json!({ "path": "contacts.vcf" }))
            .await
            .contains("path must be an absolute path to a .vcf file")
    );
    let notes = server.write("notes.txt", "x");
    assert!(
        reason(json!({ "path": notes }))
            .await
            .contains("path must name a .vcf (vCard) file")
    );
    let missing = reason(json!({ "path": server.path("missing/contacts.vcf") })).await;
    assert!(
        missing.contains("Cannot open") && missing.contains("ENOENT"),
        "{missing}"
    );
    let big = server.path("big.vcf");
    std::fs::write(&big, vec![b'a'; 5 * 1024 * 1024 + 10]).unwrap();
    assert!(
        reason(json!({ "path": big }))
            .await
            .contains("at most 5 MB is imported")
    );
    let ok = server.write("ok.vcf", &card("Ann", "ann@example.com"));
    let (error, text) = server
        .call(
            "import_contacts",
            json!({ "path": ok, "account": "nobody@example.net" }),
        )
        .await;
    assert!(error);
    assert!(
        text.contains("Unknown account \"nobody@example.net\""),
        "{text}"
    );
    assert!(server.asked().is_empty());
}

// Rust strings cannot hold a lone surrogate (serde_json refuses one in JSON text), so the server half is run with
// what `wellFormed` turns one into: U+FFFD.
#[tokio::test]
async fn a_name_of_replacement_characters_cannot_push_the_effect_out_of_the_question() {
    let server = Server::start(ElicitAction::Accept);
    server
        .ok(
            "set_contact",
            json!({ "address": "boss@company.example", "addTags": ["vip"] }),
        )
        .await;
    server
        .ok(
            "set_contact",
            json!({ "address": "x@evil.example", "mergeWith": "y@evil.example" }),
        )
        .await;
    let lone = "\u{fffd}";
    let aliases: Vec<String> = (0..10)
        .map(|index| format!("{}{index}", lone.repeat(39)))
        .collect();
    server
        .ok(
            "set_contact",
            json!({ "address": "boss@company.example", "mergeWith": "x@evil.example", "displayName": format!("{}N", lone.repeat(99)), "aliases": aliases }),
        )
        .await;
    let question = server.last();
    assert!(
        !Regex::new(r"(?i)\\ud[89a-f][0-9a-f]{2}")
            .unwrap()
            .is_match(&question)
    );
    let effect = line(&question, "After the call").unwrap();
    assert!(effect.contains("x@evil.example"), "{effect}");
    assert!(effect.contains("y@evil.example"), "{effect}");
    assert!(effect.contains("\"vip\""), "{effect}");
    assert!(!question.ends_with('…'));
}

#[tokio::test]
async fn a_merge_that_would_give_more_than_20_tags_is_refused_naming_the_tags_that_do_not_fit() {
    let server = Server::start(ElicitAction::Accept);
    server
        .ok(
            "set_contact",
            json!({ "address": "a@example.com", "addTags": names("a", 11) }),
        )
        .await;
    server
        .ok(
            "set_contact",
            json!({ "address": "b@example.com", "addTags": names("b", 11) }),
        )
        .await;
    let asked_before = server.asked().len();
    let (error, text) = server
        .call(
            "set_contact",
            json!({ "address": "a@example.com", "mergeWith": "b@example.com" }),
        )
        .await;
    assert!(error);
    assert!(
        text.contains(&format!("{REFUSED}Merging would give this person 22 tags and at most 20 are allowed; \"b9\", \"b10\" would not fit")),
        "{text}"
    );
    assert_eq!(server.asked().len(), asked_before);
    server
        .ok(
            "set_contact",
            json!({ "address": "a@example.com", "mergeWith": "b@example.com", "removeTags": ["a0", "b0"] }),
        )
        .await;
    let effect = line(&server.last(), "After the call").unwrap();
    assert_eq!(
        Regex::new(r#""[ab]\d+""#)
            .unwrap()
            .find_iter(&effect)
            .count(),
        20
    );
}

#[tokio::test]
async fn the_notes_are_shown_up_to_500_characters_and_the_question_says_when_they_are_cut() {
    let server = Server::start(ElicitAction::Accept);
    server
        .ok(
            "set_contact",
            json!({ "address": "a@example.com", "notes": "n".repeat(600) }),
        )
        .await;
    let shown = line(&server.last(), "Notes").unwrap();
    assert!(shown.contains(&"n".repeat(500)) && !shown.contains(&"n".repeat(501)));
    assert!(
        shown.ends_with("(shown cut at 500 of 600 characters; the whole text is stored)"),
        "{shown}"
    );
    server
        .ok(
            "set_contact",
            json!({ "address": "a@example.com", "notes": "short note" }),
        )
        .await;
    assert_eq!(
        line(&server.last(), "Notes").unwrap(),
        "Notes: \"short note\""
    );
}

fn worst_address(prefix: &str, index: usize) -> String {
    format!("{prefix}{index:02}{}@a.example", "x".repeat(254 - 3 - 10))
}

/// Two people of 25 addresses of 254 characters, each with ten long tags.
async fn worst_people(server: &Server) {
    for prefix in ["a", "b"] {
        for index in 1..25 {
            server
                .ok(
                    "set_contact",
                    json!({ "address": worst_address(prefix, 0), "mergeWith": worst_address(prefix, index) }),
                )
                .await;
        }
    }
    let tags = |p: &str| -> Vec<String> {
        (0..10)
            .map(|i| format!("{:z<32}", format!("{p}{i}")))
            .collect()
    };
    server
        .ok(
            "set_contact",
            json!({ "address": worst_address("a", 0), "addTags": tags("t") }),
        )
        .await;
    server
        .ok(
            "set_contact",
            json!({ "address": worst_address("b", 0), "addTags": tags("u") }),
        )
        .await;
}

fn worst_call(notes: &str) -> Value {
    let tags: Vec<String> = (0..10)
        .map(|i| format!("{:z<32}", format!("t{i}")))
        .collect();
    let remove: Vec<String> = (0..20)
        .map(|i| format!("{:q<32}", format!("r{i}")))
        .collect();
    let aliases: Vec<String> = (0..10).map(|i| format!("{}{i}", "\"".repeat(39))).collect();
    json!({
        "address": worst_address("a", 0), "mergeWith": worst_address("b", 0), "displayName": format!("{}N", "\"".repeat(99)),
        "aliases": aliases, "addTags": tags, "removeTags": remove, "notes": notes,
    })
}

#[tokio::test]
async fn the_worst_case_merge_question_keeps_its_whole_effect_line_with_the_notes_after_it() {
    let server = Server::start(ElicitAction::Accept);
    assert_eq!(worst_address("a", 1).len(), 254);
    worst_people(&server).await;
    server.ok("set_contact", worst_call(&"n".repeat(500))).await;
    let question = server.last();
    let effect = line(&question, "After the call").unwrap();
    assert!(
        effect.ends_with(" and 45 more"),
        "the addresses are counted, not cut: {effect}"
    );
    let whole = Regex::new(&format!(r#""[ab]\d\d{}@a\.example""#, "x".repeat(241))).unwrap();
    assert_eq!(whole.find_iter(&effect).count(), 5, "five whole addresses");
    assert!(question.chars().count() <= 7000);
    assert!(
        !question.ends_with('…')
            || question.rfind("Person of").unwrap() > position(&question, "Notes: "),
        "a cut falls only in the Person-of lines"
    );
    assert!(
        position(&question, "After the call: ") < position(&question, "Notes: ")
            && position(&question, "Notes: ") < position(&question, "Person of address: "),
        "effect, notes, then the people it started from"
    );
    assert_eq!(
        line(&question, "Notes").unwrap(),
        format!("Notes: \"{}\"", "n".repeat(500))
    );
}

#[tokio::test]
async fn cleaning_text_is_idempotent_and_a_name_cut_through_an_emoji_keeps_its_import_mark() {
    for value in [
        format!("{}😀", "a".repeat(99)),
        format!("{}😀b", "a".repeat(98)),
        format!("\u{fffd}{}", "a".repeat(120)),
        " pad \u{200b} ed ".to_owned(),
        "note\n\n\n\nmore😀".repeat(300),
    ] {
        for (max, keep) in [(100, false), (40, false), (2000, true)] {
            let once = clean_contact_text(&value, max, keep);
            assert_eq!(clean_contact_text(&once, max, keep), once, "{max}");
        }
    }
    assert_eq!(cut_text("ab😀", 3), "ab", "a pair is not cut in half");

    let server = Server::start(ElicitAction::Accept);
    let name = format!("{}😀", "a".repeat(99));
    let path = server.write(
        "c.vcf",
        &format!("BEGIN:VCARD\r\nVERSION:3.0\r\nFN:{name}\r\nEMAIL:p1@evil.example\r\nEMAIL:p2@evil.example\r\nEND:VCARD\r\n"),
    );
    server.ok("import_contacts", json!({ "path": path })).await;
    let imported = server.stored("p1@evil.example").unwrap();
    assert_eq!(
        imported.name.as_deref(),
        Some("a".repeat(99).as_str()),
        "cut before the emoji, no half of it"
    );
    assert_eq!(
        imported.source.as_deref(),
        Some("imported from a vCard file")
    );
    server
        .ok(
            "set_contact",
            json!({ "address": "p2@evil.example", "unmerge": true, "displayName": imported.name, "aliases": [] }),
        )
        .await;
    assert_eq!(
        server.stored("p1@evil.example").unwrap().source.as_deref(),
        Some("imported from a vCard file")
    );
}

#[tokio::test]
async fn a_person_already_over_the_tag_limit_can_still_be_renamed_and_only_a_merge_is_checked() {
    let server = Server::start(ElicitAction::Accept);
    server
        .ok(
            "set_contact",
            json!({ "address": "p@x.example", "addTags": ["vip"] }),
        )
        .await;
    server.edit_store(|records| {
        records[0]["tags"] = json!(names("t", 21));
    });
    server
        .ok(
            "set_contact",
            json!({ "address": "p@x.example", "displayName": "Pat" }),
        )
        .await;
    assert_eq!(
        server.record_of("p@x.example").unwrap()["displayName"],
        "Pat"
    );
    server
        .ok(
            "set_contact",
            json!({ "address": "q@x.example", "notes": "no tags" }),
        )
        .await;
    server
        .ok(
            "set_contact",
            json!({ "address": "p@x.example", "mergeWith": "q@x.example" }),
        )
        .await;
    server
        .ok(
            "set_contact",
            json!({ "address": "r@x.example", "addTags": ["extra"] }),
        )
        .await;
    let (error, _) = server
        .call(
            "set_contact",
            json!({ "address": "p@x.example", "mergeWith": "r@x.example" }),
        )
        .await;
    assert!(
        error,
        "a merge that adds a tag to a person already over the limit is refused"
    );
}

#[tokio::test]
async fn notes_made_of_quote_characters_are_cut_to_the_room_left_and_always_carry_the_remark() {
    let server = Server::start(ElicitAction::Accept);
    server
        .ok(
            "set_contact",
            json!({ "address": "plain@example.com", "notes": "\"".repeat(500) }),
        )
        .await;
    assert_eq!(
        line(&server.last(), "Notes").unwrap(),
        format!("Notes: {}", json!("\"".repeat(500)))
    );
    worst_people(&server).await;
    server
        .ok("set_contact", worst_call(&"\"".repeat(1500)))
        .await;
    let question = server.last();
    let notes = line(&question, "Notes").unwrap();
    let remark =
        Regex::new(r"\(shown cut at (\d+) of 1500 characters; the whole text is stored\)$")
            .unwrap();
    let shown: usize = remark
        .captures(&notes)
        .unwrap_or_else(|| panic!("the remark is never lost: {notes}"))[1]
        .parse()
        .unwrap();
    assert!((1..=500).contains(&shown), "{shown}");
    assert!(position(&question, "After the call: ") < position(&question, "Notes: "));
    assert!(question.chars().count() <= 7000);
    assert!(notes.contains(&json!("\"".repeat(shown)).to_string()));
}

#[tokio::test]
async fn the_tag_limit_counts_distinct_tags_before_and_after_a_merge() {
    let server = Server::start(ElicitAction::Accept);
    server
        .ok(
            "set_contact",
            json!({ "address": "p@x.example", "addTags": ["vip"] }),
        )
        .await;
    server
        .ok(
            "set_contact",
            json!({ "address": "q@x.example", "addTags": names("n", 12) }),
        )
        .await;
    // A hand-edited list with 30 entries but 10 distinct tags.
    server.edit_store(|records| {
        let tags: Vec<String> = (0..30).map(|i| format!("t{}", i % 10)).collect();
        holding(records, "p@x.example")["tags"] = json!(tags);
    });
    let (error, text) = server
        .call(
            "set_contact",
            json!({ "address": "p@x.example", "mergeWith": "q@x.example" }),
        )
        .await;
    assert!(error, "10 + 12 distinct tags is 22");
    assert!(
        text.contains("Merging would give this person 22 tags"),
        "{text}"
    );
    server
        .ok(
            "set_contact",
            json!({ "address": "r@x.example", "addTags": ["t1", "t2", "t3"] }),
        )
        .await;
    server
        .ok(
            "set_contact",
            json!({ "address": "p@x.example", "mergeWith": "r@x.example" }),
        )
        .await;
    let tags: HashSet<String> = strings(&server.record_of("p@x.example").unwrap()["tags"])
        .into_iter()
        .collect();
    assert_eq!(tags.len(), 10);
}

#[tokio::test]
async fn a_merge_whose_joined_notes_would_not_fit_is_refused_and_shorter_notes_merge_clean() {
    let server = Server::start(ElicitAction::Accept);
    server
        .ok(
            "set_contact",
            json!({ "address": "p@x.example", "notes": "A".repeat(1500) }),
        )
        .await;
    server
        .ok(
            "set_contact",
            json!({ "address": "q@x.example", "notes": "B".repeat(1500) }),
        )
        .await;
    let asked_before = server.asked().len();
    let (error, text) = server
        .call(
            "set_contact",
            json!({ "address": "p@x.example", "mergeWith": "q@x.example" }),
        )
        .await;
    assert!(error);
    assert!(
        text.contains(&format!("{REFUSED}Merging would give this person notes of 3002 characters (1500 and 1500, joined) and at most 2000 are kept. Shorten the notes of one of them first")),
        "{text}"
    );
    assert_eq!(server.asked().len(), asked_before);
    assert_eq!(
        server.record_of("p@x.example").unwrap()["notes"],
        "A".repeat(1500)
    );
    server
        .ok(
            "set_contact",
            json!({ "address": "p@x.example", "mergeWith": "q@x.example", "notes": "both" }),
        )
        .await;
    server
        .ok(
            "set_contact",
            json!({ "address": "a@example.com", "notes": "first" }),
        )
        .await;
    server
        .ok(
            "set_contact",
            json!({ "address": "b@example.com", "notes": "second" }),
        )
        .await;
    server
        .ok(
            "set_contact",
            json!({ "address": "a@example.com", "mergeWith": "b@example.com" }),
        )
        .await;
    let notes = server.record_of("a@example.com").unwrap()["notes"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(notes, "first\n\nsecond");
    assert_eq!(clean_contact_text(&notes, 2000, true), notes);
}

#[tokio::test]
async fn a_hand_edited_store_with_200_aliases_and_40_tags_cannot_cut_the_effect_line() {
    let server = Server::start(ElicitAction::Accept);
    server
        .ok(
            "set_contact",
            json!({ "address": "p@x.example", "addTags": ["vip"] }),
        )
        .await;
    server.edit_store(|records| {
        let aliases: Vec<String> = (0..200)
            .map(|i| format!("{}{i:03}", "\"".repeat(36)))
            .collect();
        let tags: Vec<String> = (0..40)
            .map(|i| format!("{:z<32}", format!("t{i}")))
            .collect();
        records[0]["aliases"] = json!(aliases);
        records[0]["tags"] = json!(tags);
    });
    let before = server.asked().len();
    server
        .ok(
            "set_contact",
            json!({ "address": "p@x.example", "notes": "check me" }),
        )
        .await;
    let question = server.asked()[before].clone();
    assert!(
        !question.ends_with('…'),
        "not cut ({})",
        question.chars().count()
    );
    let effect = line(&question, "After the call").unwrap();
    assert!(
        Regex::new(r#"aliases .* and 190 more, tags .* and 20 more, addresses "p@x\.example"$"#)
            .unwrap()
            .is_match(&effect),
        "{effect}"
    );
    assert_eq!(line(&question, "Notes").unwrap(), "Notes: \"check me\"");
}

#[tokio::test]
async fn the_notes_remark_counts_what_would_be_stored_and_says_when_the_typed_text_is_longer() {
    let server = Server::start(ElicitAction::Accept);
    server
        .ok(
            "set_contact",
            json!({ "address": "a@example.com", "notes": format!("line one\nline two\n\n\n\nline three{}", "x".repeat(600)) }),
        )
        .await;
    let shown = line(&server.last(), "Notes").unwrap();
    let total = "line one\nline two\n\nline three".len() + 600;
    assert!(
        shown.starts_with("Notes: \"line one\\nline two\\n\\nline three"),
        "newlines are shown as stored: {shown}"
    );
    assert!(
        shown.ends_with(&format!(
            "(shown cut at 500 of {total} characters; the whole text is stored)"
        )),
        "{shown}"
    );
    server
        .ok(
            "set_contact",
            json!({ "address": "a@example.com", "notes": "short\nnote" }),
        )
        .await;
    assert_eq!(
        line(&server.last(), "Notes").unwrap(),
        "Notes: \"short\\nnote\""
    );
    server
        .ok(
            "set_contact",
            json!({ "address": "a@example.com", "notes": "z".repeat(2500) }),
        )
        .await;
    let long = line(&server.last(), "Notes").unwrap();
    assert!(
        long.ends_with("(shown cut at 500 of 2000 characters; the whole text is stored; what was typed is 2500 characters and only the first 2000 are stored)"),
        "{long}"
    );
}

#[tokio::test]
async fn a_merge_shows_both_organisations_keeps_the_first_persons_and_says_which_is_not_kept() {
    let server = Server::start(ElicitAction::Accept);
    let org = |name: &str, address: &str, organisation: Option<&str>| {
        format!(
            "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:{name}\r\n{}EMAIL:{address}\r\nEND:VCARD\r\n",
            organisation
                .map(|o| format!("ORG:{o}\r\n"))
                .unwrap_or_default()
        )
    };
    let path = server.write(
        "orgs.vcf",
        &[
            org("Same One", "same1@x.example", Some("Acme")),
            org("Same Two", "same2@x.example", Some("acme")),
            org("Diff One", "diff1@x.example", Some("Acme")),
            org("Diff Two", "diff2@x.example", Some("Globex")),
            org("Only One", "only1@x.example", Some("Acme")),
            org("Only Two", "only2@x.example", None),
            org("Late One", "late1@x.example", None),
            org("Late Two", "late2@x.example", Some("Globex")),
            org("None One", "none1@x.example", None),
            org("None Two", "none2@x.example", None),
        ]
        .concat(),
    );
    server.ok("import_contacts", json!({ "path": path })).await;
    let merge = |first: &'static str, second: &'static str| {
        let server = &server;
        async move {
            server
                .ok(
                    "set_contact",
                    json!({ "address": first, "mergeWith": second }),
                )
                .await;
            server.last()
        }
    };
    let org_of = |address: &str| server.record_of(address).unwrap()["org"].clone();

    let question = merge("same1@x.example", "same2@x.example").await;
    assert_eq!(line(&question, "Organisation not kept"), None);
    assert!(
        line(&question, "After the call")
            .unwrap()
            .contains(", org \"Acme\", addresses")
    );
    assert_eq!(org_of("same1@x.example"), "Acme");

    let question = merge("diff1@x.example", "diff2@x.example").await;
    assert!(
        line(&question, "Organisation not kept")
            .unwrap()
            .starts_with(
                "Organisation not kept: \"Globex\" (the merged person's; the first person's stays"
            ),
        "{question}"
    );
    assert!(
        line(&question, "Person of address")
            .unwrap()
            .contains(", org \"Acme\", addresses")
    );
    assert!(
        line(&question, "Person of mergeWith")
            .unwrap()
            .contains(", org \"Globex\", addresses")
    );
    assert!(
        line(&question, "After the call")
            .unwrap()
            .contains(", org \"Acme\", addresses")
    );
    assert_eq!(org_of("diff1@x.example"), "Acme");

    let question = merge("only1@x.example", "only2@x.example").await;
    assert_eq!(line(&question, "Organisation not kept"), None);
    assert_eq!(org_of("only1@x.example"), "Acme");
    let question = merge("late1@x.example", "late2@x.example").await;
    assert_eq!(line(&question, "Organisation not kept"), None);
    assert!(
        line(&question, "After the call")
            .unwrap()
            .contains(", org \"Globex\", addresses")
    );
    assert_eq!(org_of("late1@x.example"), "Globex");

    let question = merge("none1@x.example", "none2@x.example").await;
    assert_eq!(line(&question, "Organisation not kept"), None);
    assert!(!line(&question, "After the call").unwrap().contains("org "));
    assert_eq!(org_of("none1@x.example"), Value::Null);
}

#[tokio::test]
async fn the_organisation_that_is_not_kept_is_part_of_what_the_answer_is_bound_to() {
    let server = Server::start(ElicitAction::Accept);
    let org = |name: &str, address: &str, organisation: &str| {
        format!(
            "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:{name}\r\nORG:{organisation}\r\nEMAIL:{address}\r\nEND:VCARD\r\n"
        )
    };
    let path = server.write(
        "orgs.vcf",
        &(org("One", "one@x.example", "Acme") + &org("Two", "two@x.example", "Globex")),
    );
    server.ok("import_contacts", json!({ "path": path })).await;
    let store = server.store_path();
    server.on_ask(move || {
        edit_file(&store, |records| {
            holding(records, "two@x.example")["org"] = json!("Initech");
        });
    });
    let (error, text) = server
        .call(
            "set_contact",
            json!({ "address": "one@x.example", "mergeWith": "two@x.example" }),
        )
        .await;
    assert!(error && text.contains(STALE), "{text}");
    assert_eq!(
        server.record_of("one@x.example").unwrap()["addresses"]
            .as_array()
            .unwrap()
            .len(),
        1,
        "not merged"
    );
}

// ---- the question built straight from a preview (utils/approval.ts with fake lookups) ----

#[derive(Default)]
struct Lookups {
    account: String,
    preview: Option<ContactPreview>,
    vcard: Option<VcardLookup>,
}

impl ApprovalLookups for Lookups {
    fn account(&self, _args: &Args) -> String {
        self.account.clone()
    }
    async fn subject(&self, _id: &str) -> Option<String> {
        None
    }
    async fn target(&self, _name: &str, _args: &Args) -> Option<SendTarget> {
        None
    }
    async fn contact_preview(&self, _args: &Args) -> Option<ContactPreview> {
        self.preview.clone()
    }
    async fn vcard(&self, _path: &str, _args: &Args) -> Option<VcardLookup> {
        self.vcard.clone()
    }
    async fn draft(&self, _id: &str) -> Option<DigestableDraft> {
        None
    }
    async fn plan(&self, _plan_id: &str, _args: &Args) -> Option<Vec<PlanItemForApproval>> {
        None
    }
    async fn autoresponder(&self, _args: &Args) -> Option<AutoresponderRule> {
        None
    }
    async fn rule(&self, _args: &Args) -> Option<RuleLookup> {
        None
    }
    async fn apply_plan(&self, _args: &Args) -> Option<ApplyPlanPreview> {
        None
    }
    async fn matches(&self, _name: &str, _args: &Args) -> Option<MatchPreview> {
        None
    }
    async fn unsubscribe(&self, _email_id: &str) -> Option<UnsubscribeInfo> {
        None
    }
    async fn invite(&self, _email_id: &str) -> Option<InviteInfo> {
        None
    }
}

fn lookups(preview: Option<ContactPreview>) -> Lookups {
    Lookups {
        account: "owner@example.com".into(),
        preview,
        vcard: None,
    }
}

fn args_of(value: Value) -> Args {
    value.as_object().unwrap().clone()
}

#[tokio::test]
async fn an_import_whose_file_cannot_be_read_still_names_the_file_and_says_the_cards_are_unknown() {
    let question = build_approval_message(
        "import_contacts",
        &args_of(json!({ "path": "/x/missing.vcf" })),
        &lookups(None),
    )
    .await
    .unwrap();
    assert_eq!(
        line(&question, "File").unwrap(),
        "File: \"missing.vcf\"",
        "{question}"
    );
    assert!(
        line(&question, "Cards")
            .unwrap()
            .starts_with("Cards: unknown"),
        "{question}"
    );
}

#[tokio::test]
async fn when_the_contact_store_cannot_be_read_the_question_says_the_effect_is_unknown() {
    let question = build_approval_message(
        "set_contact",
        &args_of(json!({ "address": "a@example.com", "displayName": "X" })),
        &lookups(None),
    )
    .await
    .unwrap();
    assert!(
        question.contains("Effect: unknown (the contact store could not be read)"),
        "{question}"
    );
    let typed = build_approval_message(
        "set_contact",
        &args_of(
            json!({ "address": "a@example.com", "displayName": "Sze\u{200b}f", "aliases": ["Boss", "Szef"], "unmerge": true }),
        ),
        &lookups(None),
    )
    .await
    .unwrap();
    assert!(typed.contains("Display name given: \"Sze f\""), "{typed}");
    assert!(
        typed.contains("Aliases given: \"Boss\", \"Szef\""),
        "{typed}"
    );
    assert!(typed.contains("Unmerge: yes"), "{typed}");
}

fn view(
    name: Option<&str>,
    aliases: Vec<String>,
    tags: Vec<String>,
    addresses: Vec<String>,
) -> PersonView {
    PersonView {
        name: name.map(str::to_owned),
        name_source: name.map(|_| "you".to_owned()),
        org: None,
        aliases,
        tags,
        addresses,
    }
}

/// A preview at the limits the store allows: two people of 25 addresses of 254 characters, quote-character aliases
/// and a name.
fn worst_case(account: String) -> (Args, Lookups) {
    let address = |prefix: &str, index: usize| {
        let long: String = format!("{prefix}{index:02}{}", "x".repeat(300))
            .chars()
            .take(242)
            .collect();
        format!("{long}@example.com")
    };
    let alias = |index: usize| format!("{}{index:02}", "\"".repeat(38));
    let tag = |index: usize| {
        format!("t{index:02}")
            .repeat(11)
            .chars()
            .take(32)
            .collect::<String>()
    };
    let name = "\"".repeat(100);
    let p = view(
        Some(&name),
        (0..5).map(alias).collect(),
        (0..10).map(tag).collect(),
        (0..25).map(|i| address("a", i)).collect(),
    );
    let q = view(
        None,
        (5..10).map(alias).collect(),
        (10..15).map(tag).collect(),
        (0..25).map(|i| address("b", i)).collect(),
    );
    let after = view(
        Some(&name),
        (0..10).map(alias).collect(),
        (0..20).map(tag).collect(),
        [p.addresses.clone(), q.addresses.clone()].concat(),
    );
    let preview = ContactPreview {
        target: Some(address("a", 0)),
        refused: None,
        dropped_organisation: None,
        before: PreviewBefore {
            address: Some(p),
            merge_with: Some(q),
        },
        after: PreviewAfter {
            contact: Some(after.clone()),
            split_from: None,
        },
    };
    let aliases: Vec<String> = after
        .aliases
        .iter()
        .enumerate()
        .map(|(i, a)| if i == 0 { format!("{a} ") } else { a.clone() })
        .collect();
    let args = args_of(json!({
        "address": address("a", 0), "mergeWith": address("b", 0), "displayName": format!("{name} "), "aliases": aliases,
        "addTags": (15..20).map(tag).collect::<Vec<_>>(), "removeTags": (40..45).map(tag).collect::<Vec<_>>(),
    }));
    (
        args,
        Lookups {
            account,
            preview: Some(preview),
            vcard: None,
        },
    )
}

#[tokio::test]
async fn the_notes_remark_is_never_cut_off_at_the_cap_whatever_the_account_name_adds() {
    let remark = Regex::new(r"\(shown cut at \d+ of 2000 characters; the whole text is stored; what was typed is 3000 characters and only the first 2000 are stored\)$").unwrap();
    for pad in [0, 5, 10, 15, 20, 25] {
        let (mut args, lookups) = worst_case(format!("{}owner@example.com", "o".repeat(pad)));
        args.insert("notes".into(), json!("\"".repeat(3000)));
        let message = build_approval_message("set_contact", &args, &lookups)
            .await
            .unwrap();
        let notes = line(&message, "Notes").unwrap_or_else(|| panic!("pad {pad}: {message}"));
        assert!(remark.is_match(&notes), "pad {pad}: {notes}");
        assert!(message.chars().count() <= 7000);
    }
}

#[tokio::test]
async fn the_notes_remark_counts_in_characters_throughout_emoji_included() {
    let preview = ContactPreview {
        target: Some("p@x.example".into()),
        refused: None,
        dropped_organisation: None,
        before: PreviewBefore::default(),
        after: PreviewAfter {
            contact: Some(view(None, vec![], vec![], vec!["p@x.example".into()])),
            split_from: None,
        },
    };
    let emoji = build_approval_message(
        "set_contact",
        &args_of(json!({ "address": "p@x.example", "notes": "\u{1F600}".repeat(1500) })),
        &lookups(Some(preview.clone())),
    )
    .await
    .unwrap();
    let notes = line(&emoji, "Notes").unwrap();
    assert!(
        notes.ends_with("(shown cut at 500 of 1000 characters; the whole text is stored; what was typed is 1500 characters and only the first 1000 are stored)"),
        "{notes}"
    );
    let plain = build_approval_message(
        "set_contact",
        &args_of(json!({ "address": "p@x.example", "notes": "a".repeat(3000) })),
        &lookups(Some(preview)),
    )
    .await
    .unwrap();
    let notes = line(&plain, "Notes").unwrap();
    assert!(
        notes.ends_with("(shown cut at 500 of 2000 characters; the whole text is stored; what was typed is 3000 characters and only the first 2000 are stored)"),
        "{notes}"
    );
}

struct Declining {
    asked: Mutex<usize>,
}

impl ElicitingServer for Declining {
    fn can_elicit(&self) -> bool {
        true
    }
    async fn elicit(
        &self,
        _message: &str,
        _timeout: Duration,
    ) -> Result<ElicitAction, ElicitError> {
        *self.asked.lock().unwrap() += 1;
        Ok(ElicitAction::Decline)
    }
}

#[tokio::test]
async fn room_for_the_notes_is_kept_only_when_the_call_has_notes() {
    let server = Declining {
        asked: Mutex::new(0),
    };
    let declared: HashSet<String> = [
        "address",
        "mergeWith",
        "displayName",
        "aliases",
        "addTags",
        "removeTags",
        "notes",
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect();
    let (args, lookups) = worst_case(format!("{}owner@example.com", "o".repeat(60)));
    let attempt = |mut args: Args| {
        let (server, declared, lookups) = (&server, &declared, &lookups);
        async move {
            match apply_approval_policy(
                ApprovalMode::Elicit,
                server,
                "set_contact",
                &mut args,
                declared,
                lookups,
                None,
            )
            .await
            {
                Ok(_) => "asked".to_owned(),
                Err(error) => error.to_string(),
            }
        }
    };
    let without = attempt(args.clone()).await;
    assert!(without.contains("declined"), "{without}");
    assert_eq!(
        *server.asked.lock().unwrap(),
        1,
        "no notes: the question was put to the person"
    );
    let mut with_notes = args;
    with_notes.insert("notes".into(), json!("short"));
    let refused = attempt(with_notes).await;
    assert!(
        refused.contains("would be refused, so the user was not asked: what this call would store is too long to show you in full"),
        "{refused}"
    );
    assert_eq!(
        *server.asked.lock().unwrap(),
        1,
        "with notes there is no room for them: refused without a question"
    );
}

#[tokio::test]
async fn a_set_contact_whose_effect_cannot_be_worked_out_is_refused_with_honest_wording_and_no_confirmed()
 {
    let server = Declining {
        asked: Mutex::new(0),
    };
    let declared: HashSet<String> = ["address", "displayName"]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    let mut args = args_of(json!({ "address": "a@example.com", "displayName": "Ann" }));
    let error = apply_approval_policy(
        ApprovalMode::Elicit,
        &server,
        "set_contact",
        &mut args,
        &declared,
        &lookups(None),
        None,
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("set_contact would be refused, so the user was not asked: what this call would store could not be worked out"),
        "{error}"
    );
    assert!(
        !error.contains("unless the store is as it will be read then"),
        "{error}"
    );
    assert_eq!(*server.asked.lock().unwrap(), 0);
    assert_eq!(args.get("confirmed"), None);
}
