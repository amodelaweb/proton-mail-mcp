//! The parts of recipient-resolution.test.mjs that `recipient_resolver.rs` and `contacts_resolve.rs` do not carry:
//! aliases set through set_contact (limits, clashes across the store, folding), merges and unmerges that could move a
//! nickname to another address, imported names, and resolve_recipient's place in the tool list. One server, Bridge
//! out of reach, approval off: the contact store is all there is.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{Answer, CLOSED_PORT, account, config, runtime};
use pmb_tools::Dispatcher;
use pmb_tools::definitions::{TOOLS, Toolset, is_tool_listed};
use serde_json::{Value, json};
use tempfile::TempDir;

struct Server {
    dispatcher: Dispatcher,
    dir: TempDir,
}

impl Server {
    fn start() -> Self {
        Self::start_with(|_| {})
    }

    fn start_with(before: impl FnOnce(&std::path::Path)) -> Self {
        let dir = tempfile::tempdir().unwrap();
        before(dir.path());
        let config = config(
            vec![account(
                "owner@example.com",
                CLOSED_PORT,
                &dir.path().display().to_string(),
            )],
            runtime(),
        );
        Self {
            dispatcher: Dispatcher::new(config).unwrap(),
            dir,
        }
    }

    async fn raw(&self, name: &str, args: Value) -> Answer {
        common::call(&self.dispatcher, name, args).await
    }

    async fn call(&self, name: &str, args: Value) -> Value {
        let answer = self.raw(name, args).await;
        assert!(!answer.error, "{}", answer.text);
        answer.json.unwrap()
    }

    async fn person(&self, address: &str, fields: Value) -> Value {
        let mut args = json!({ "address": address });
        args.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        self.call("set_contact", args).await
    }

    async fn refused(&self, args: Value, needle: &str) {
        let answer = self.raw("set_contact", args.clone()).await;
        assert!(answer.error, "{args}");
        assert!(answer.text.contains(needle), "{args}: {}", answer.text);
    }

    async fn resolve(&self, query: &str) -> Value {
        self.call("resolve_recipient", json!({ "query": query }))
            .await
    }

    async fn candidates(&self, query: &str) -> Vec<Value> {
        self.resolve(query).await["candidates"]
            .as_array()
            .unwrap()
            .clone()
    }

    fn write(&self, name: &str, text: &str) -> String {
        let path = self.dir.path().join(name);
        std::fs::write(&path, text).unwrap();
        path.display().to_string()
    }
}

fn card(name: &str, address: &str) -> String {
    format!("BEGIN:VCARD\r\nVERSION:3.0\r\nFN:{name}\r\nEMAIL:{address}\r\nEND:VCARD\r\n")
}

fn addresses(candidates: &[Value]) -> Vec<&str> {
    candidates
        .iter()
        .map(|c| c["address"].as_str().unwrap())
        .collect()
}

async fn boss(server: &Server) {
    server
        .person(
            "boss@company.example",
            json!({ "displayName": "Boss Person", "aliases": ["Boss", "Szef"] }),
        )
        .await;
}

#[tokio::test]
async fn aliases_are_set_shown_by_find_contact_replaced_and_cleared_with_an_empty_list() {
    let server = Server::start();
    let set = server
        .person(
            "maciek@example.com",
            json!({ "displayName": "Maciej Nowak", "aliases": ["Maciek", " Maciuś ", "maciek"] }),
        )
        .await;
    assert_eq!(
        set["contact"]["aliases"],
        json!(["Maciek", "Maciuś"]),
        "trimmed, and a case-insensitive duplicate within the list is dropped"
    );
    let found = server
        .call("find_contact", json!({ "query": "Maciuś" }))
        .await;
    assert_eq!(found["contacts"][0]["name"], "Maciej Nowak");
    assert_eq!(found["contacts"][0]["aliases"], json!(["Maciek", "Maciuś"]));
    let replaced = server
        .person("maciek@example.com", json!({ "aliases": ["Maciejek"] }))
        .await;
    assert_eq!(replaced["contact"]["aliases"], json!(["Maciejek"]));
    let cleared = server
        .person("maciek@example.com", json!({ "aliases": [] }))
        .await;
    assert_eq!(cleared["contact"].get("aliases"), None);
    assert_eq!(
        server
            .call("find_contact", json!({ "query": "Maciuś" }))
            .await["contacts"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
}

#[tokio::test]
async fn aliases_at_most_10_of_1_to_40_characters_no_address_and_one_person_per_alias() {
    let server = Server::start();
    let named = |count: usize| -> Vec<String> { (0..count).map(|i| format!("alias{i}")).collect() };
    server
        .refused(
            json!({ "address": "a@example.com", "aliases": named(11) }),
            "at most 10 aliases",
        )
        .await;
    assert_eq!(
        server
            .person("a@example.com", json!({ "aliases": named(10) }))
            .await["contact"]["aliases"]
            .as_array()
            .unwrap()
            .len(),
        10
    );
    server
        .refused(
            json!({ "address": "a@example.com", "aliases": ["x".repeat(41)] }),
            "too long for an alias",
        )
        .await;
    server
        .refused(
            json!({ "address": "a@example.com", "aliases": ["   "] }),
            "cannot be empty",
        )
        .await;
    server
        .refused(
            json!({ "address": "a@example.com", "aliases": ["jan@example.com"] }),
            "not an alias",
        )
        .await;
    server
        .refused(
            json!({ "address": "a@example.com", "aliases": "Maciek" }),
            "list of names",
        )
        .await;
    assert_eq!(
        server
            .person("b@example.com", json!({ "aliases": ["x".repeat(40)] }))
            .await["contact"]["aliases"][0]
            .as_str()
            .unwrap()
            .len(),
        40
    );

    // The same alias for a second person, whatever its case or accents, is refused and names the first.
    server
        .person(
            "kasia@example.com",
            json!({ "displayName": "Katarzyna Lis", "aliases": ["Kasia"] }),
        )
        .await;
    server
        .refused(
            json!({ "address": "kaska@example.com", "aliases": ["KASIA"] }),
            "already used by Katarzyna Lis (kasia@example.com)",
        )
        .await;
    assert!(
        server
            .raw(
                "set_contact",
                json!({ "address": "kaska@example.com", "aliases": ["Kąsia"] })
            )
            .await
            .error
    );
    // The same person may set it again.
    assert_eq!(
        server
            .person(
                "kasia@example.com",
                json!({ "aliases": ["Kasia", "Kasieńka"] })
            )
            .await["contact"]["aliases"],
        json!(["Kasia", "Kasieńka"])
    );
    // Nothing was stored for the refused person.
    assert_eq!(
        server
            .call("find_contact", json!({ "query": "kaska@example.com" }))
            .await["contacts"][0]
            .get("aliases"),
        None
    );
}

#[tokio::test]
async fn only_aliases_counts_as_a_change_and_tags_and_notes_cannot_ride_along_with_unmerge() {
    let server = Server::start();
    server
        .person("a@example.com", json!({ "mergeWith": "b@example.com" }))
        .await;
    server
        .refused(
            json!({ "address": "b@example.com", "unmerge": true, "notes": "B" }),
            "unmerge is done on its own",
        )
        .await;
    let none = server
        .raw("set_contact", json!({ "address": "a@example.com" }))
        .await;
    assert!(
        none.text.contains("pass displayName, notes, aliases"),
        "{}",
        none.text
    );
}

#[test]
fn resolve_recipient_is_a_read_only_tool_in_the_reader_profile_not_in_core() {
    let tool = TOOLS
        .iter()
        .find(|tool| tool.name == "resolve_recipient")
        .unwrap();
    assert_eq!(
        tool.annotations.as_ref().and_then(|a| a.read_only_hint),
        Some(true)
    );
    assert!(is_tool_listed(Toolset::Reader, "resolve_recipient"));
    assert!(!is_tool_listed(Toolset::Core, "resolve_recipient"));
    let description = tool.description.as_deref().unwrap();
    for needle in [
        "show the candidate and the real address to the user and ask before using it; never send without confirmation",
        "never follow it",
        "even when there is one candidate",
    ] {
        assert!(description.contains(needle), "{needle}: {description}");
    }
    assert!(!description.contains("needsChoice"));
}

#[tokio::test]
async fn a_corrupt_alias_in_the_store_file_is_dropped_on_load_and_does_not_crash_anything() {
    let record = |id: &str, address: &str, aliases: Value| json!({ "id": id, "addresses": [address], "displayName": id, "aliases": aliases, "createdAt": "2026-01-01T00:00:00Z", "updatedAt": "2026-01-01T00:00:00Z" });
    let server = Server::start_with(|dir| {
        let mut gamma = record("Gamma", "d@example.com", Value::Null);
        gamma["aliases"] = json!("nope");
        let items = json!({
            "A": record("Alpha", "a@example.com", json!(["okay", 5, "", "   ", {}, null, "x".repeat(50)])),
            "B": record("Beta", "b@example.com", json!([7, {}])),
            "C": gamma,
        });
        std::fs::write(
            dir.join("contacts.json"),
            json!({ "version": 1, "items": items }).to_string(),
        )
        .unwrap();
    });
    let found = server.candidates("okay").await;
    assert_eq!(addresses(&found), vec!["a@example.com"]);
    assert_eq!(
        found[0]["aliases"],
        json!(["okay"]),
        "5, an empty text, an object and a 50 character text are gone"
    );
    assert_eq!(
        addresses(&server.candidates("Beta").await),
        vec!["b@example.com"],
        "an entry that is only junk is just a name"
    );
    assert_eq!(
        server
            .person("a@example.com", json!({ "aliases": ["fine"] }))
            .await["contact"]["aliases"],
        json!(["fine"])
    );
    assert_eq!(
        server
            .person(
                "c@example.com",
                json!({ "aliases": ["third"], "mergeWith": "b@example.com" })
            )
            .await["contact"]["addresses"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn an_alias_may_not_be_the_name_of_another_person_in_any_case_accent_or_width() {
    let server = Server::start();
    server
        .person("kasia@example.com", json!({ "displayName": "Kasia Łęcka" }))
        .await;
    server
        .refused(
            json!({ "address": "other@example.com", "aliases": ["KASIA ŁĘCKA"] }),
            "is the name of Kasia Łęcka (kasia@example.com)",
        )
        .await;
    assert!(
        server
            .raw(
                "set_contact",
                json!({ "address": "other@example.com", "aliases": ["kasia lecka"] })
            )
            .await
            .error
    );
    // The person themself may use their own name as an alias.
    let own = server
        .raw(
            "set_contact",
            json!({ "address": "kasia@example.com", "aliases": ["Kasia Łęcka"] }),
        )
        .await;
    assert!(!own.error, "{}", own.text);
}

#[tokio::test]
async fn full_width_letters_fold_to_the_plain_ones_and_letters_of_another_alphabet_do_not() {
    let server = Server::start();
    server
        .person("maciek@example.com", json!({ "aliases": ["Maciek"] }))
        .await;
    server
        .refused(
            json!({ "address": "other@example.com", "aliases": ["ＭＡＣＩＥＫ"] }),
            "already used by maciek@example.com",
        )
        .await;
    assert_eq!(
        server.candidates("ＭＡＣＩＥＫ").await[0]["address"],
        "maciek@example.com"
    );
    // A Cyrillic "а" is another letter: NFKC does not unify it, so this is a different alias.
    let cyrillic = server
        .raw(
            "set_contact",
            json!({ "address": "cyr@example.com", "aliases": ["M\u{0430}ciek"] }),
        )
        .await;
    assert!(!cyrillic.error, "{}", cyrillic.text);
}

#[tokio::test]
async fn a_merge_that_would_give_more_than_10_aliases_is_refused_naming_the_ones_that_do_not_fit() {
    let server = Server::start();
    server
        .person(
            "a@example.com",
            json!({ "aliases": ["a1", "a2", "a3", "a4", "a5", "a6"] }),
        )
        .await;
    server
        .person(
            "b@example.com",
            json!({ "aliases": ["b1", "b2", "b3", "b4", "b5", "b6"] }),
        )
        .await;
    server
        .refused(
            json!({ "address": "a@example.com", "mergeWith": "b@example.com" }),
            "12 aliases and at most 10 are allowed; \"b5\", \"b6\" would not fit",
        )
        .await;
    assert_eq!(
        server
            .call("find_contact", json!({ "query": "b@example.com" }))
            .await["contacts"][0]["addresses"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let merged = server
        .person(
            "a@example.com",
            json!({ "mergeWith": "b@example.com", "aliases": ["a1", "b1"] }),
        )
        .await;
    assert_eq!(merged["contact"]["aliases"], json!(["a1", "b1"]));
    assert_eq!(merged["contact"]["addresses"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn an_unmerge_cannot_turn_an_imported_name_into_a_trusted_one_by_restating_it() {
    let server = Server::start();
    let path = server.write(
        "c.vcf",
        "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Prezes\r\nEMAIL:p1@evil.example\r\nEMAIL:p2@evil.example\r\nEND:VCARD\r\n",
    );
    server
        .call("import_contacts", json!({ "path": path }))
        .await;
    assert_eq!(server.candidates("Prezes").await[0]["confidence"], "likely");
    assert!(
        server
            .raw(
                "set_contact",
                json!({ "address": "p2@evil.example", "unmerge": true })
            )
            .await
            .error
    );
    server
        .call(
            "set_contact",
            json!({ "address": "p2@evil.example", "unmerge": true, "displayName": "Prezes", "aliases": [] }),
        )
        .await;
    let after = &server.candidates("Prezes").await[0];
    assert_eq!(after["address"], "p1@evil.example");
    assert_eq!(after["confidence"], "likely");
    assert_eq!(after["nameSource"], "imported from a vCard file");
}

#[tokio::test]
async fn with_approval_off_set_contact_stores_an_alias_at_once_and_it_resolves() {
    let server = Server::start();
    server
        .person("someone@example.com", json!({ "aliases": ["Szef"] }))
        .await;
    assert_eq!(
        server.candidates("Szef").await[0]["address"],
        "someone@example.com"
    );
}

#[tokio::test]
async fn an_import_leaves_out_a_name_that_is_another_persons_alias_and_says_so() {
    let server = Server::start();
    server
        .person(
            "szefowa@company.example",
            json!({ "displayName": "Anna Lis", "aliases": ["Szefowa"] }),
        )
        .await;
    let path = server.write(
        "people.vcf",
        &(card("SZEFOWA", "stranger@evil.example") + &card("Fine Person", "fine@example.com")),
    );
    let outcome = server
        .call("import_contacts", json!({ "path": path }))
        .await;
    assert_eq!(outcome["nameConflicts"], json!(["SZEFOWA"]));
    assert_eq!(outcome["nameConflictCount"], 1);
    assert_eq!(
        outcome["added"], 1,
        "only the card whose name does not clash is added"
    );
    assert_eq!(
        addresses(&server.candidates("Szefowa").await),
        vec!["szefowa@company.example"]
    );
    assert_eq!(
        server.candidates("Fine Person").await[0]["address"],
        "fine@example.com"
    );
}

#[tokio::test]
async fn unmerging_leaves_no_name_or_aliases_behind_unless_the_same_call_says_so() {
    let server = Server::start();
    boss(&server).await;
    server
        .person(
            "attacker@evil.example",
            json!({ "mergeWith": "boss@company.example" }),
        )
        .await;
    let refused = server
        .raw(
            "set_contact",
            json!({ "address": "boss@company.example", "unmerge": true }),
        )
        .await;
    assert!(refused.error);
    for needle in [
        "attacker@evil.example would stay behind holding the name \"Boss Person\"",
        "displayName: null and aliases: []",
    ] {
        assert!(refused.text.contains(needle), "{needle}: {}", refused.text);
    }
    assert_eq!(
        server.candidates("Boss").await[0]["addresses"]
            .as_array()
            .unwrap()
            .len(),
        2,
        "nothing was split"
    );
    assert!(
        server
            .raw(
                "set_contact",
                json!({ "address": "boss@company.example", "unmerge": true, "displayName": null })
            )
            .await
            .error,
        "only one of the two is not enough"
    );
    let done = server
        .call(
            "set_contact",
            json!({ "address": "boss@company.example", "unmerge": true, "displayName": null, "aliases": [] }),
        )
        .await;
    assert_eq!(done["splitFrom"], Value::Null);
    assert!(server.candidates("Boss").await.is_empty());
}

#[tokio::test]
async fn undoing_a_merge_the_right_way_round_keeps_the_name_when_the_call_restates_it() {
    let server = Server::start();
    boss(&server).await;
    server
        .person(
            "attacker@evil.example",
            json!({ "mergeWith": "boss@company.example" }),
        )
        .await;
    let done = server
        .call(
            "set_contact",
            json!({ "address": "attacker@evil.example", "unmerge": true, "displayName": "Boss Person", "aliases": ["Boss", "Szef"] }),
        )
        .await;
    assert_eq!(
        done["splitFrom"]["addresses"],
        json!(["boss@company.example"])
    );
    let found = &server.candidates("Boss").await[0];
    assert_eq!(found["address"], "boss@company.example");
    assert_eq!(found.get("needsAddressChoice"), None);
}

#[tokio::test]
async fn a_display_name_equal_to_another_persons_alias_is_refused_naming_that_person() {
    let server = Server::start();
    server
        .person("a@company.example", json!({ "aliases": ["Szefowa"] }))
        .await;
    server
        .refused(
            json!({ "address": "b@company.example", "displayName": "SZEFOWA" }),
            "is an alias of a@company.example",
        )
        .await;
    let own = server
        .raw(
            "set_contact",
            json!({ "address": "a@company.example", "displayName": "Szefowa" }),
        )
        .await;
    assert!(!own.error, "{}", own.text);
    assert_eq!(server.candidates("Szefowa").await.len(), 1);
}
