//! The folder tools (reference test/folder-account, multi-account-search-tools count/stats, local-index labels,
//! tool-errors folder parts) against fake Bridges.
#![allow(clippy::unwrap_used)]

mod common;

use common::{Rig, inbox, message, runtime};
use pmb_mail::testing::fake_bridge::FakeFolder;
use serde_json::json;

const W: &str = "work@example.com";

fn folders() -> Vec<(String, FakeFolder)> {
    let mut list = inbox(vec![
        message(1, "One", "a@x.com"),
        message(2, "Two", "b@x.com"),
    ]);
    list.push((
        "Folders/a".into(),
        FakeFolder::new(7, vec![message(1, "In a", "a@x.com")]),
    ));
    list
}

async fn two() -> Rig {
    Rig::start(vec![("owner@example.com", folders()), (W, folders())]).await
}

#[tokio::test]
async fn get_folders_lists_one_account_as_is_and_tags_the_others() {
    let rig = Rig::start(vec![("owner@example.com", folders())]).await;
    let answer = rig.call("get_folders", json!({})).await;
    assert!(!answer.error, "{}", answer.text);
    let paths: Vec<String> = answer
        .json
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["path"].as_str().unwrap().to_owned())
        .collect();
    assert!(paths.contains(&"INBOX".to_owned()) && paths.contains(&"Folders/a".to_owned()));

    let rig = two().await;
    let all = rig.call("get_folders", json!({})).await.json.unwrap();
    let slug = rig.slug(1);
    let tagged: Vec<&serde_json::Value> = all
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f.get("account").is_some())
        .collect();
    assert!(tagged.iter().all(|f| {
        f["account"] == slug.as_str()
            && f["path"]
                .as_str()
                .unwrap()
                .starts_with(&format!("{slug}::"))
    }));
    assert!(
        all.as_array()
            .unwrap()
            .iter()
            .any(|f| f["path"] == "INBOX" && f.get("account").is_none())
    );
    let only = rig
        .call("get_folders", json!({ "account": W }))
        .await
        .json
        .unwrap();
    assert!(
        only.as_array()
            .unwrap()
            .iter()
            .all(|f| f["account"] == slug.as_str())
    );
}

#[tokio::test]
async fn a_folder_path_with_an_account_prefix_acts_on_that_account_with_the_bare_path() {
    let rig = two().await;
    let slug = rig.slug(1);
    for (name, args) in [
        (
            "create_folder",
            json!({ "path": format!("{slug}::Folders/Zażółć") }),
        ),
        (
            "rename_folder",
            json!({ "path": format!("{slug}::Folders/a"), "newPath": "Folders/b" }),
        ),
        (
            "delete_folder",
            json!({ "path": format!("{slug}::Folders/b"), "confirmed": true }),
        ),
    ] {
        let answer = rig.call(name, args).await;
        assert!(!answer.error, "{name}: {}", answer.text);
    }
    assert!(rig.commands(0, &["CREATE", "RENAME", "DELETE"]).is_empty());
    let commands = rig.commands(1, &["CREATE", "RENAME", "DELETE"]);
    assert_eq!(commands.len(), 3, "{commands:?}");
    assert!(commands[0].contains("Folders/Za") && !commands[0].contains("::"));
    assert!(commands[1].contains("Folders/a") && commands[1].contains("Folders/b"));
}

#[tokio::test]
async fn the_account_argument_picks_the_account_and_without_either_the_primary_is_used() {
    let rig = two().await;
    rig.call(
        "create_folder",
        json!({ "path": "Folders/x", "account": W }),
    )
    .await;
    rig.call("create_folder", json!({ "path": "Folders/y" }))
        .await;
    rig.call(
        "create_folder",
        json!({ "path": "Folders/z", "account": rig.slug(1) }),
    )
    .await;
    let primary = rig.commands(0, &["CREATE"]);
    let work = rig.commands(1, &["CREATE"]);
    assert!(
        primary.len() == 1 && primary[0].contains("Folders/y"),
        "{primary:?}"
    );
    assert!(
        work.len() == 2 && work[0].contains("Folders/x") && work[1].contains("Folders/z"),
        "{work:?}"
    );
}

#[tokio::test]
async fn a_prefix_and_an_account_argument_that_disagree_are_refused_and_nothing_is_touched() {
    let rig = Rig::start(vec![
        ("owner@example.com", folders()),
        (W, folders()),
        ("third@example.com", folders()),
    ])
    .await;
    let answer = rig.call("create_folder", json!({ "path": format!("{}::Folders/x", rig.slug(1)), "account": "third@example.com" })).await;
    assert!(answer.error);
    assert!(
        answer.text.contains("different accounts"),
        "{}",
        answer.text
    );
    let answer = rig
        .call("rename_folder", json!({ "path": format!("{}::Folders/a", rig.slug(1)), "newPath": format!("{}::Folders/b", rig.slug(2)) }))
        .await;
    assert!(answer.error);
    for index in 0..3 {
        assert!(rig.commands(index, &["CREATE", "RENAME"]).is_empty());
    }
}

#[tokio::test]
async fn text_that_only_looks_like_a_prefix_stays_part_of_the_path_on_the_primary() {
    let rig = two().await;
    rig.call(
        "create_folder",
        json!({ "path": "no-such-account::Folders/x" }),
    )
    .await;
    let primary = rig.commands(0, &["CREATE"]);
    assert!(
        primary.len() == 1 && primary[0].contains("no-such-account::Folders/x"),
        "{primary:?}"
    );
}

#[tokio::test]
async fn an_unknown_account_is_a_clear_error() {
    let rig = two().await;
    for tool in [
        "get_folders",
        "get_labels",
        "count_messages",
        "folder_stats",
        "create_folder",
    ] {
        let answer = rig
            .call(
                tool,
                json!({ "account": "nobody@example.com", "path": "Folders/x" }),
            )
            .await;
        assert!(answer.error, "{tool}");
        assert!(answer.text.starts_with("Unknown account \"nobody@example.com\". Configured accounts: owner@example.com (owner-example-com), work@example.com (work-example-com)."), "{tool}: {}", answer.text);
    }
}

#[tokio::test]
async fn folder_stats_and_count_messages_sum_accounts_and_report_one_that_lacks_the_folder() {
    let mut other = inbox(vec![message(1, "One", "a@x.com")]);
    other.retain(|(name, _)| name != "Folders/a");
    let rig = Rig::start(vec![("owner@example.com", folders()), (W, other)]).await;
    let stats = rig.call("folder_stats", json!({})).await.json.unwrap();
    assert_eq!(stats["folder"], "INBOX");
    assert_eq!(stats["total"], 3);
    assert_eq!(stats["byAccount"].as_array().unwrap().len(), 2);
    assert_eq!(stats["byAccount"][1]["slug"], "work-example-com");

    let stats = rig
        .call("folder_stats", json!({ "folder": "Folders/a" }))
        .await
        .json
        .unwrap();
    assert_eq!(stats["total"], 1);
    assert_eq!(stats["failedAccounts"][0]["account"], "work-example-com");

    // A prefix names the account: only it is asked.
    let stats = rig
        .call(
            "folder_stats",
            json!({ "folder": "work-example-com::INBOX" }),
        )
        .await
        .json
        .unwrap();
    assert_eq!(stats["byAccount"].as_array().unwrap().len(), 1);
    assert_eq!(stats["total"], 1);

    let counted = rig
        .call("count_messages", json!({ "folder": "Folders/a" }))
        .await
        .json
        .unwrap();
    assert_eq!(counted["count"], 1);
    assert_eq!(counted["failedAccounts"][0]["account"], "work-example-com");
    let counted = rig.call("count_messages", json!({})).await.json.unwrap();
    assert_eq!(counted["count"], 3);
    assert_eq!(counted["folder"], "INBOX");

    // Every account failing still fails.
    let answer = rig
        .call("count_messages", json!({ "folder": "Nowhere" }))
        .await;
    assert!(answer.error);
}

#[tokio::test]
async fn single_account_counts_and_stats_come_straight_from_the_service() {
    let rig = Rig::start(vec![("owner@example.com", folders())]).await;
    let counted = rig
        .call("count_messages", json!({ "from": "a@x.com" }))
        .await
        .json
        .unwrap();
    assert_eq!(counted["count"], 1);
    assert!(counted.get("byAccount").is_none());
    let stats = rig
        .call("folder_stats", json!({ "folder": "Folders/a" }))
        .await
        .json
        .unwrap();
    assert_eq!(stats["total"], 1);
    let bad = rig
        .call("count_messages", json!({ "isRead": "maybe" }))
        .await;
    assert!(bad.error);
    assert_eq!(bad.text, "Expected true or false but got \"maybe\".");
}

#[tokio::test]
async fn empty_folder_is_off_by_default_previews_then_deletes() {
    let rig = Rig::start(vec![("owner@example.com", folders())]).await;
    let off = rig
        .call("empty_folder", json!({ "folder": "Folders/a" }))
        .await;
    assert!(off.error);
    assert_eq!(
        off.text,
        "empty_folder is disabled. Set PROTONMAIL_ALLOW_EMPTY_FOLDER=true to enable."
    );

    let mut on = runtime();
    on.allow_empty_folder = true;
    let rig = Rig::start_with(vec![("owner@example.com", folders())], on).await;
    let preview = rig
        .call("empty_folder", json!({ "folder": "Folders/a" }))
        .await
        .json
        .unwrap();
    assert_eq!(preview["preview"], true);
    assert_eq!(preview["wouldDelete"], 1);
    assert_eq!(
        preview["message"],
        "This would permanently delete 1 messages from \"Folders/a\". Call again with confirmed:true to execute."
    );
    assert_eq!(
        rig.bridges[0].folder("Folders/a").unwrap().messages.len(),
        1
    );
    let done = rig
        .call(
            "empty_folder",
            json!({ "folder": "Folders/a", "confirmed": true }),
        )
        .await;
    assert!(!done.error, "{}", done.text);
    assert!(
        rig.bridges[0]
            .folder("Folders/a")
            .unwrap()
            .messages
            .is_empty()
    );
}

#[tokio::test]
async fn destructive_folder_tools_need_confirmation_when_the_policy_says_so() {
    let mut strict = runtime();
    strict.confirm_destructive = true;
    let rig = Rig::start_with(vec![("owner@example.com", folders())], strict).await;
    let answer = rig
        .call("delete_folder", json!({ "path": "Folders/a" }))
        .await;
    assert!(answer.error);
    assert!(answer.text.starts_with(
        "Confirmation required: Permanently delete folder and all messages in it: Folders/a"
    ));
    let answer = rig.call("delete_label", json!({ "name": "Work" })).await;
    assert!(
        answer
            .text
            .starts_with("Confirmation required: Permanently delete label: Labels/Work"),
        "{}",
        answer.text
    );
    assert!(rig.commands(0, &["DELETE"]).is_empty());
}

#[tokio::test]
async fn labels_get_their_prefix_and_empty_names_are_refused() {
    let rig = Rig::start(vec![("owner@example.com", folders())]).await;
    assert!(
        !rig.call("create_label", json!({ "name": "Work" }))
            .await
            .error
    );
    assert!(
        !rig.call(
            "rename_label",
            json!({ "name": "Labels/Work", "newName": "Jobs" })
        )
        .await
        .error
    );
    assert!(
        !rig.call("delete_label", json!({ "name": "Jobs", "confirmed": true }))
            .await
            .error
    );
    let commands = rig.commands(0, &["CREATE", "RENAME", "DELETE"]);
    assert!(commands[0].contains("Labels/Work"), "{commands:?}");
    assert!(commands[1].contains("Labels/Work") && commands[1].contains("Labels/Jobs"));
    assert!(commands[2].contains("Labels/Jobs"));
    let empty = rig.call("create_label", json!({ "name": "  " })).await;
    assert!(empty.error);
    assert_eq!(empty.text, "name must be a non-empty string.");
}

#[tokio::test]
async fn read_only_mode_refuses_folder_writes_and_audits_successful_ones() {
    let mut read_only = runtime();
    read_only.read_only = true;
    let rig = Rig::start_with(vec![("owner@example.com", folders())], read_only).await;
    let answer = rig
        .call("create_folder", json!({ "path": "Folders/x" }))
        .await;
    assert!(answer.error);
    assert_eq!(
        answer.text,
        "Mailbox write operations are disabled because the server is running in read-only mode."
    );

    let rig = Rig::start(vec![("owner@example.com", folders())]).await;
    rig.call("create_folder", json!({ "path": "Folders/new" }))
        .await;
    let log = std::fs::read_to_string(rig.dirs[0].path().join("audit.log")).unwrap();
    assert!(
        log.contains("\"tool\":\"create_folder\"") && log.contains("\"status\":\"success\""),
        "{log}"
    );
}

#[tokio::test]
async fn get_labels_merges_same_named_labels_across_accounts() {
    let rig = two().await;
    for index in 0..2 {
        let args = if index == 0 {
            json!({})
        } else {
            json!({ "account": W })
        };
        let synced = rig.call("search_indexed_emails", args).await;
        assert!(!synced.error, "{}", synced.text);
    }
    let labels = rig.call("get_labels", json!({})).await.json.unwrap();
    let inbox = labels["labels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["name"] == "Inbox" && l["type"] == "folder")
        .unwrap()
        .clone();
    assert_eq!(inbox["messageCount"], 4);
    let one = rig
        .call("get_labels", json!({ "account": W }))
        .await
        .json
        .unwrap();
    let inbox = one["labels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["name"] == "Inbox" && l["type"] == "folder")
        .unwrap()
        .clone();
    assert_eq!(inbox["messageCount"], 2);
}
