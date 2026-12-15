//! get_style_profile against a fake Bridge (reference test/style-profile.test.mjs, the tool part).
#![allow(clippy::unwrap_used)]

mod common;

use common::{Rig, runtime};
use pmb_core::types::ProtonRuntimeConfig;
use pmb_mail::testing::fake_bridge::{FakeFolder, MessageOptions, create_message};
use serde_json::{Value, json};

const OWNER: &str = "owner@example.com";

fn polish(name: &str) -> String {
    format!(
        "Dzień dobry {name},\n\nDziękuję za wiadomość. Proszę o przesłanie umowy, to jest dla nas ważne i nie chcemy tego opóźniać.\n\nPozdrawiam\nDawid\n"
    )
}

fn english(name: &str) -> String {
    format!(
        "Hi {name},\n\nThanks for the note, I will send the file and you can check it with the team for sure!\n\nCheers\nDawid\n"
    )
}

#[tokio::test]
async fn get_style_profile_builds_from_sent_mail_caches_it_and_rebuilds_on_request() {
    let sent = |uid: u32, body: String, to: &str| {
        create_message(
            uid,
            MessageOptions {
                subject: Some(format!("Re: {uid}")),
                from: Some(OWNER.into()),
                to: Some(to.into()),
                flags: vec!["\\Seen".into()],
                body: Some(body),
                ..MessageOptions::default()
            },
        )
    };
    let folders = vec![
        ("INBOX".into(), FakeFolder::new(1, Vec::new())),
        (
            "Sent".into(),
            FakeFolder::new(
                2,
                vec![
                    sent(1, polish("Pat"), "pat@client.example"),
                    sent(2, polish("Pat"), "pat@client.example"),
                    sent(3, english("Sam"), "sam@elsewhere.example"),
                ],
            )
            .special("\\Sent"),
        ),
    ];
    let read_only = ProtonRuntimeConfig {
        read_only: true,
        allow_send: false,
        auto_sync_folder: Some("INBOX,Sent".into()),
        auto_sync_limit_per_folder: 50,
        ..runtime()
    };
    let rig = Rig::start_with(vec![(OWNER, folders)], read_only).await;
    let call = |args: Value| {
        let rig = &rig;
        async move {
            let answer = rig.call("get_style_profile", args).await;
            assert!(!answer.error, "{}", answer.text);
            answer.json.unwrap()
        }
    };
    let first = call(json!({ "recipient": "pat@client.example" })).await;
    assert_eq!(first["rebuilt"], true);
    assert_eq!(first["basedOn"], 3);
    assert_eq!(first["account"], OWNER);
    let hints = first["hints"].to_string();
    assert!(hints.contains("to pat@client.example in Polish"), "{first}");
    assert!(first["forRecipient"].is_object(), "{first}");
    let cached = call(json!({})).await;
    assert_eq!(cached["rebuilt"], false, "the second call uses the cache");
    assert_eq!(cached.get("forRecipient"), None);
    let unknown = call(json!({ "recipient": "nobody@nowhere.example" })).await;
    assert_eq!(unknown["forRecipient"], Value::Null);
    let refreshed = call(json!({ "refresh": true })).await;
    assert_eq!(refreshed["rebuilt"], true);
    let on_disk = std::fs::read_to_string(rig.dirs[0].path().join("style-profile.json")).unwrap();
    let scrubbed = on_disk
        .replace("pat@client", "")
        .replace("sam@elsewhere", "");
    assert!(
        !scrubbed.contains("Pat") && !scrubbed.contains("Sam"),
        "no names on disk"
    );
}

#[tokio::test]
async fn a_profile_older_than_a_week_is_rebuilt_and_bad_arguments_are_refused() {
    let rig = Rig::start(vec![(OWNER, common::inbox(Vec::new()))]).await;
    let path = rig.dirs[0].path().join("style-profile.json");
    let first = rig.call("get_style_profile", json!({})).await.json.unwrap();
    assert_eq!(first["rebuilt"], true);
    assert_eq!(first["hints"], json!(["Not enough sent mail to tell yet."]));
    let mut stored: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    stored["generatedAt"] = json!("2020-01-01T00:00:00.000Z");
    std::fs::write(&path, stored.to_string()).unwrap();
    let stale = rig.call("get_style_profile", json!({})).await.json.unwrap();
    assert_eq!(stale["rebuilt"], true, "older than a week");
    assert!(
        rig.call("get_style_profile", json!({ "refresh": "maybe" }))
            .await
            .error
    );
    assert!(
        rig.call(
            "get_style_profile",
            json!({ "account": "nobody@example.com" })
        )
        .await
        .error
    );
}
