//! resolve_recipient through the dispatcher (reference recipient-resolution.test.mjs, the tool's own tests): candidates
//! from the contact store only, ranked, flagged when several fit, and always to be confirmed.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{CLOSED_PORT, account, call, config, runtime};
use pmb_tools::Dispatcher;
use serde_json::{Value, json};
use tempfile::TempDir;

struct Server {
    dispatcher: Dispatcher,
    _dir: TempDir,
}

impl Server {
    fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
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
            _dir: dir,
        }
    }

    async fn call(&self, name: &str, args: Value) -> Value {
        let answer = call(&self.dispatcher, name, args).await;
        assert!(!answer.error, "{name}: {}", answer.text);
        answer.json.unwrap()
    }

    async fn person(&self, address: &str, fields: Value) {
        let mut args = fields;
        args["address"] = json!(address);
        self.call("set_contact", args).await;
    }

    async fn resolve(&self, args: Value) -> Value {
        self.call("resolve_recipient", args).await
    }
}

fn field<'a>(result: &'a Value, index: usize, key: &str) -> &'a Value {
    &result["candidates"][index][key]
}

#[tokio::test]
async fn an_exact_alias_or_name_case_and_diacritics_ignored() {
    let server = Server::start();
    server
        .person(
            "lukasz@example.com",
            json!({ "displayName": "Łukasz Żółć", "aliases": ["Łuki"] }),
        )
        .await;
    let by_alias = server.resolve(json!({ "query": "LUKI" })).await;
    assert_eq!(by_alias["candidates"].as_array().unwrap().len(), 1);
    assert_eq!(field(&by_alias, 0, "confidence"), "exact");
    assert_eq!(field(&by_alias, 0, "matchedBy"), "alias");
    assert_eq!(field(&by_alias, 0, "address"), "lukasz@example.com");
    assert_eq!(field(&by_alias, 0, "nameSource"), "saved");
    assert_eq!(by_alias["multipleFits"], false);
    assert_eq!(
        by_alias["askBeforeUse"], true,
        "even a single exact candidate is shown and confirmed"
    );
    assert!(
        by_alias["note"]
            .as_str()
            .unwrap()
            .contains("ask before using it")
    );
    let by_name = server.resolve(json!({ "query": "lukasz zolc" })).await;
    assert_eq!(field(&by_name, 0, "confidence"), "exact");
    assert_eq!(field(&by_name, 0, "matchedBy"), "displayName");
    let by_address = server
        .resolve(json!({ "query": "Lukasz@Example.com" }))
        .await;
    assert_eq!(field(&by_address, 0, "matchedBy"), "address");
    assert_eq!(field(&by_address, 0, "confidence"), "exact");
}

#[tokio::test]
async fn more_than_one_likely_person_is_flagged_as_multiple_fits_and_nothing_is_picked() {
    let server = Server::start();
    server
        .person(
            "jan.k@example.com",
            json!({ "displayName": "Jan Kowalski" }),
        )
        .await;
    server
        .person("jan.n@example.com", json!({ "displayName": "Jan Nowak" }))
        .await;
    server
        .person("janusz@example.com", json!({ "displayName": "Janusz Lis" }))
        .await;
    let result = server.resolve(json!({ "query": "Jan" })).await;
    assert_eq!(result["multipleFits"], true);
    let confidences: Vec<&Value> = result["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| &c["confidence"])
        .collect();
    assert_eq!(
        confidences,
        [&json!("likely"), &json!("likely"), &json!("possible")]
    );
    let mut addresses: Vec<&str> = result["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["address"].as_str().unwrap())
        .collect();
    addresses.sort_unstable();
    assert_eq!(
        addresses,
        [
            "jan.k@example.com",
            "jan.n@example.com",
            "janusz@example.com"
        ]
    );
    let one = server.resolve(json!({ "query": "Jan", "limit": 1 })).await;
    assert_eq!(one["candidates"].as_array().unwrap().len(), 1);
    assert_eq!(
        server.resolve(json!({ "query": "Kowalski" })).await["multipleFits"],
        false,
        "one Kowalski"
    );
    server
        .person(
            "anna.k@example.com",
            json!({ "displayName": "Anna Kowalski" }),
        )
        .await;
    assert_eq!(
        server.resolve(json!({ "query": "Kowalski" })).await["multipleFits"],
        true,
        "two Kowalskis"
    );
}

#[tokio::test]
async fn an_address_with_a_typo_is_matched_against_saved_addresses_only() {
    let server = Server::start();
    server
        .person(
            "anna.kowalska@example.com",
            json!({ "displayName": "Anna Kowalska" }),
        )
        .await;
    let swapped = server
        .resolve(json!({ "query": "anna.kowalksa@example.com" }))
        .await;
    assert_eq!(swapped["candidates"].as_array().unwrap().len(), 1);
    assert_eq!(
        field(&swapped, 0, "confidence"),
        "possible",
        "a swap is two edits, and the query is a valid address"
    );
    assert_eq!(field(&swapped, 0, "matchedBy"), "typo-of-address");
    assert_eq!(field(&swapped, 0, "address"), "anna.kowalska@example.com");
    assert!(
        swapped["note"]
            .as_str()
            .unwrap()
            .contains("valid address that is not saved")
    );
    assert_eq!(swapped["askBeforeUse"], true);
    let broken = server
        .resolve(json!({ "query": "anna.kowalska@@example.com" }))
        .await;
    assert_eq!(field(&broken, 0, "confidence"), "likely");
    assert!(
        !broken["note"]
            .as_str()
            .unwrap()
            .contains("valid address that is not saved")
    );
    let exact = server
        .resolve(json!({ "query": "Anna.Kowalska@Example.com" }))
        .await;
    assert_eq!(field(&exact, 0, "confidence"), "exact");
    assert_eq!(
        server.resolve(json!({ "query": "bob@example.net" })).await["candidates"],
        json!([]),
        "more than two edits away"
    );
    assert_eq!(
        server.resolve(json!({ "query": "anna.kowalksa" })).await["candidates"],
        json!([]),
        "without an @ no address is guessed at"
    );
}

#[tokio::test]
async fn an_unknown_query_is_an_empty_list_and_a_bad_query_is_refused() {
    let server = Server::start();
    let result = server.resolve(json!({ "query": "Nobody At All" })).await;
    assert_eq!(result["candidates"], json!([]));
    assert_eq!(result["multipleFits"], false);
    assert!(result.get("askBeforeUse").is_none());
    assert!(result["note"].as_str().unwrap().contains("do not guess"));
    let short = call(
        &server.dispatcher,
        "resolve_recipient",
        json!({ "query": "x" }),
    )
    .await;
    assert!(
        short.error
            && short
                .text
                .contains("query must be 2-200 characters: a name, a nickname"),
        "{}",
        short.text
    );
    let echoed = server
        .resolve(json!({ "query": "Ann\u{202E} Lee\u{200B}" }))
        .await;
    assert_eq!(
        echoed["query"], "Ann Lee",
        "the query is echoed as clean text"
    );
}
