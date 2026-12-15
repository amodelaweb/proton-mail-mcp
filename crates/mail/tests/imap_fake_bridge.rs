//! Reference test/fake-bridge.test.mjs: the service against a fake Bridge over real TLS sockets.
#![allow(clippy::unwrap_used)]

mod imap_common;

use imap_common::*;
use pmb_core::types::ProtonRuntimeConfig;
use pmb_mail::SimpleImapService;
use pmb_mail::imap_errors::{is_likely_authentication_error, is_likely_certificate_error};
use pmb_mail::simple_imap::{ImportInput, SyncEmailsInput};
use pmb_mail::testing::fake_bridge::{
    FakeBridge, FakeBridgeOptions, FakeFolder, MessageOptions, Mode,
};

fn sync(folder: &str, limit: i64) -> SyncEmailsInput {
    SyncEmailsInput {
        folder: Some(folder.into()),
        limit_per_folder: Some(limit),
        ..SyncEmailsInput::default()
    }
}

#[tokio::test]
async fn the_client_logs_in_and_lists_folders_in_implicit_tls_and_starttls_mode() {
    for mode in [Mode::Implicit, Mode::StartTls] {
        let bridge = FakeBridge::start(FakeBridgeOptions {
            folders: mailbox(),
            mode,
            certificate: Some(CERTIFICATE.clone()),
            ..FakeBridgeOptions::default()
        })
        .await;
        let mut config = config_for(bridge.port, runtime(), "/tmp/pmb-fake-bridge-svc");
        config.imap.secure = mode == Mode::Implicit;
        let service = SimpleImapService::new(config);
        service.ping().await.unwrap();
        let mut paths: Vec<String> = service
            .get_folders(true)
            .await
            .unwrap()
            .into_iter()
            .map(|f| f.path)
            .collect();
        paths.sort();
        assert_eq!(paths, ["Folders/Geek", "INBOX", "Sent"]);
        assert_eq!(bridge.logins(), 1, "{mode:?}");
        service.disconnect().await.unwrap();
    }
}

#[tokio::test]
async fn a_wrong_bridge_password_is_recognised_as_an_authentication_failure() {
    let bridge = bridge().await;
    let mut config = config_for(bridge.port, runtime(), "/tmp/pmb-fake-bridge-svc");
    config.imap.password = "wrong".into();
    let error = SimpleImapService::new(config).ping().await.unwrap_err();
    assert!(is_likely_authentication_error(&error), "{error:?}");
}

#[tokio::test]
async fn an_explicit_folder_list_skips_a_folder_this_account_lacks_and_indexes_the_rest() {
    let bridge = bridge().await;
    let service = service(&bridge);
    let snapshot = service
        .collect_emails_for_index(sync("INBOX,Folders/Gone,Sent", 50))
        .await
        .unwrap();
    assert_eq!(snapshot.skipped_folders, ["Folders/Gone"]);
    let mut folders: Vec<&str> = snapshot
        .folder_stats
        .iter()
        .map(|s| s.folder.as_str())
        .collect();
    folders.sort();
    assert_eq!(folders, ["INBOX", "Sent"]);
    assert_eq!(snapshot.emails.len(), 4);
    assert!(
        snapshot
            .emails
            .iter()
            .find(|e| e.folder == "INBOX" && e.uid == 2)
            .unwrap()
            .is_read
    );
}

#[tokio::test]
async fn flags_changed_and_mail_removed_on_the_server_show_in_the_flag_sweep() {
    let bridge = bridge().await;
    let first = service(&bridge)
        .collect_emails_for_index(sync("INBOX", 50))
        .await
        .unwrap();
    let sweep = first.folder_stats[0].flag_sweep.clone().unwrap();
    assert_eq!(sweep.present, [1, 2, 3]);
    assert_eq!(sweep.unseen, [1, 3]);
    // Elsewhere: uid 1 is read, uid 3 deleted.
    {
        let mut state = bridge.state();
        let inbox = state.folder_mut("INBOX").unwrap();
        inbox.message_mut(1).unwrap().add_flag("\\Seen");
        inbox.messages.retain(|m| m.uid != 3);
    }
    // A new instance: the sweep is throttled per instance.
    let second = service(&bridge)
        .collect_emails_for_index(sync("INBOX", 50))
        .await
        .unwrap();
    let sweep = second.folder_stats[0].flag_sweep.clone().unwrap();
    assert_eq!(sweep.present, [1, 2]);
    assert!(
        sweep.unseen.is_empty(),
        "the unread state follows the server"
    );
    // Throttled: the same instance does not sweep again right away.
    let service = service(&bridge);
    service
        .collect_emails_for_index(sync("INBOX", 50))
        .await
        .unwrap();
    let again = service
        .collect_emails_for_index(sync("INBOX", 50))
        .await
        .unwrap();
    assert!(again.folder_stats[0].flag_sweep.is_none());
}

#[tokio::test]
async fn two_accounts_on_two_bridge_logins_stay_apart() {
    let bridge = FakeBridge::start(FakeBridgeOptions {
        folders: mailbox(),
        accounts: vec![
            ("a@example.com".into(), "pa".into()),
            ("b@example.com".into(), "pb".into()),
        ],
        certificate: Some(CERTIFICATE.clone()),
        ..FakeBridgeOptions::default()
    })
    .await;
    let account = |user: &str, password: &str| {
        let mut config = config_for(bridge.port, runtime(), "/tmp/pmb-fake-bridge-svc");
        config.imap.username = user.into();
        config.imap.password = password.into();
        SimpleImapService::new(config)
    };
    account("a@example.com", "pa").ping().await.unwrap();
    let error = account("b@example.com", "wrong").ping().await.unwrap_err();
    assert!(is_likely_authentication_error(&error));
}

#[tokio::test]
async fn shorten_links_shortens_long_tracking_links_html_only_or_plain_text() {
    let tracking = format!("https://click.example.com/f/a/{}", "x".repeat(200));
    let unsubscribe = format!("https://click.example.com/unsubscribe/{}", "y".repeat(200));
    let folders = || {
        vec![(
            "INBOX".to_owned(),
            FakeFolder::new(
                1,
                vec![
                    with(
                        1,
                        MessageOptions {
                            html: Some(format!(
                                "<p>Hello <a href=\"{tracking}\">Read more</a> or <a href=\"{unsubscribe}\">unsubscribe</a></p>"
                            )),
                            ..Default::default()
                        },
                    ),
                    with(
                        2,
                        MessageOptions {
                            body: Some(format!(
                                "Plain text mail with {tracking} and leave {unsubscribe}\r\n"
                            )),
                            ..Default::default()
                        },
                    ),
                ],
            ),
        )]
    };
    for shorten in [false, true] {
        let bridge = bridge_with(folders()).await;
        let service = service_with(
            &bridge,
            ProtonRuntimeConfig {
                shorten_links: Some(shorten),
                ..runtime()
            },
            "/tmp/pmb-fake-bridge-shorten",
        );
        let snapshot = service
            .collect_emails_for_index(sync("INBOX", 10))
            .await
            .unwrap();
        assert_eq!(snapshot.emails.len(), 2);
        for email in &snapshot.emails {
            let detail = service.get_email_by_id(&email.id).await.unwrap();
            let body = detail.text.unwrap_or_default();
            if shorten {
                assert!(
                    !body.contains(&tracking),
                    "uid {}: the tracking link must be shortened",
                    email.uid
                );
                assert!(body.contains("https://click.example.com/…"), "{body}");
                assert!(
                    body.contains(&unsubscribe),
                    "uid {}: the unsubscribe link must stay whole",
                    email.uid
                );
            } else {
                assert!(
                    body.contains(&tracking),
                    "uid {}: off by default, nothing changes",
                    email.uid
                );
            }
        }
    }
}

#[tokio::test]
async fn the_first_call_after_bridge_drops_the_connection_reconnects_instead_of_failing() {
    let bridge = bridge().await;
    let service = service(&bridge);
    service
        .collect_emails_for_index(sync("INBOX", 10))
        .await
        .unwrap();
    let logins = bridge.logins();
    bridge.drop_connections();
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let again = service
        .collect_emails_for_index(sync("INBOX", 10))
        .await
        .unwrap();
    assert_eq!(
        again.emails.len(),
        3,
        "the first call after the drop succeeds"
    );
    assert!(bridge.logins() > logins, "through a new login");
}

#[tokio::test]
async fn a_bridge_reached_by_another_name_needs_insecure_hosts_or_a_pinned_certificate() {
    let bridge = bridge().await;
    let dir = tempfile::tempdir().unwrap();
    let ca_file = dir.path().join("bridge.pem");
    std::fs::write(&ca_file, &CERTIFICATE.cert_pem).unwrap();
    let make = |runtime: ProtonRuntimeConfig| {
        let mut config = config_for(bridge.port, runtime, "/tmp/pmb-fake-bridge-tls");
        // "localhost." resolves like localhost but is not on the built-in list.
        config.imap.host = "localhost.".into();
        SimpleImapService::new(config)
    };
    let refused = make(runtime()).ping().await.unwrap_err();
    assert!(is_likely_certificate_error(&refused), "{refused:?}");
    make(ProtonRuntimeConfig {
        tls_insecure_hosts: Some(vec!["localhost.".into()]),
        ..runtime()
    })
    .ping()
    .await
    .unwrap();
    make(ProtonRuntimeConfig {
        tls_ca_file: Some(ca_file.to_string_lossy().into_owned()),
        ..runtime()
    })
    .ping()
    .await
    .unwrap();
}

#[tokio::test]
async fn moving_importing_deleting_and_flagging_reach_the_server_and_give_back_usable_ids() {
    let bridge = bridge().await;
    let service = service(&bridge);
    let snapshot = service
        .collect_emails_for_index(sync("INBOX", 10))
        .await
        .unwrap();
    let id = |uid: u32| {
        snapshot
            .emails
            .iter()
            .find(|e| e.uid == uid)
            .unwrap()
            .id
            .clone()
    };

    service.mark_email_read(&id(1), true, None).await.unwrap();
    assert!(
        bridge
            .folder("INBOX")
            .unwrap()
            .message(1)
            .unwrap()
            .has_flag("\\Seen")
    );

    let moved = service
        .move_email(&id(2), "Folders/Geek", None)
        .await
        .unwrap();
    assert_eq!(moved.target_folder, "Folders/Geek");
    assert!(moved.target_email_id.is_some(), "a target id comes back");
    assert!(
        bridge.folder("INBOX").unwrap().message(2).is_none(),
        "gone from the source"
    );
    assert!(
        bridge
            .folder("Folders/Geek")
            .unwrap()
            .message(moved.target_uid.unwrap())
            .is_some()
    );

    service.delete_email(&id(3), None).await.unwrap();
    assert!(
        bridge.folder("INBOX").unwrap().message(3).is_none(),
        "deleted"
    );

    let raw = b"From: Bob <bob@example.com>\r\nTo: owner@example.com\r\nSubject: Imported\r\nMessage-ID: <imp1@x>\r\nDate: Tue, 24 Mar 2026 10:00:00 +0000\r\n\r\nHello\r\n".to_vec();
    let imported = service
        .import_email(&ImportInput {
            raw: raw.clone(),
            target_folder: Some("Sent".into()),
            flags: seen(),
            internal_date: None,
        })
        .await
        .unwrap();
    let uid = imported.uid.unwrap();
    assert!(imported.email_id.is_some());
    let stored = bridge
        .folder("Sent")
        .unwrap()
        .message(uid)
        .cloned()
        .unwrap();
    assert_eq!(stored.subject, "Imported");
    assert!(stored.has_flag("\\Seen"));
    // The Date header became the INTERNALDATE.
    assert_eq!(
        stored.internal_date.to_rfc3339(),
        "2026-03-24T10:00:00+00:00"
    );

    let again = service
        .import_email(&ImportInput {
            raw,
            target_folder: Some("Sent".into()),
            ..ImportInput::default()
        })
        .await
        .unwrap();
    assert_eq!(again.already_exists, Some(true));
    let copies = bridge
        .folder("Sent")
        .unwrap()
        .messages
        .iter()
        .filter(|m| m.message_id == "<imp1@x>")
        .count();
    assert_eq!(copies, 1);
}

#[tokio::test]
async fn reading_opens_a_folder_read_only_and_only_a_change_opens_it_read_write() {
    let bridge = bridge().await;
    let service = service(&bridge);
    let snapshot = service
        .collect_emails_for_index(sync("INBOX", 10))
        .await
        .unwrap();
    service
        .get_email_by_id(&snapshot.emails[0].id)
        .await
        .unwrap();
    let reading: Vec<String> = bridge
        .commands()
        .into_iter()
        .filter(|c| c.starts_with("SELECT") || c.starts_with("EXAMINE"))
        .collect();
    assert!(
        !reading.is_empty() && reading.iter().all(|c| c.starts_with("EXAMINE")),
        "{reading:?}"
    );
    service
        .mark_email_read(&snapshot.emails[0].id, true, None)
        .await
        .unwrap();
    assert!(bridge.commands().iter().any(|c| c.starts_with("SELECT")));
}

#[tokio::test]
async fn implicit_tls_against_a_starttls_port_is_a_tls_mismatch() {
    let bridge = bridge().await;
    let mut config = config_for(bridge.port, runtime(), "/tmp/pmb-fake-bridge-svc");
    config.imap.secure = true;
    let error = SimpleImapService::new(config).ping().await.unwrap_err();
    assert!(
        pmb_mail::imap_errors::is_likely_tls_mismatch_error(&error),
        "{error:?}"
    );
}

#[tokio::test]
async fn a_closed_port_is_a_connection_error() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let error = SimpleImapService::new(config_for(port, runtime(), "/tmp/pmb-fake-bridge-svc"))
        .ping()
        .await
        .unwrap_err();
    assert!(
        pmb_mail::imap_errors::is_likely_connection_error(&error),
        "{error:?}"
    );
}

async fn new_mail_reaches_a_second_sync_on_the_same_instance(idle_between: bool) {
    let bridge = bridge_with(vec![(
        "INBOX".to_owned(),
        FakeFolder::new(7, vec![message(1)]),
    )])
    .await;
    let service = service(&bridge);
    let first = service
        .collect_emails_for_index(sync("INBOX", 50))
        .await
        .unwrap();
    assert_eq!(first.emails.iter().map(|e| e.uid).collect::<Vec<_>>(), [1]);
    let checkpoints: std::collections::HashMap<_, _> = first
        .folder_stats
        .into_iter()
        .map(|c| (c.folder.clone(), c))
        .collect();
    bridge.add_message("INBOX", message(2));
    if idle_between {
        let seen = service
            .wait_for_mailbox_changes(Some("INBOX"), Some(1_000))
            .await
            .unwrap();
        assert!(seen.changed || bridge.commands().contains(&"IDLE".to_owned()));
    }
    let second = service
        .collect_emails_for_index(SyncEmailsInput {
            checkpoints: Some(checkpoints),
            ..sync("INBOX", 50)
        })
        .await
        .unwrap();
    assert!(
        second.emails.iter().any(|e| e.uid == 2),
        "uid 2 must be synced: {:?} / {:?}",
        second.emails.iter().map(|e| e.uid).collect::<Vec<_>>(),
        second.folder_stats
    );
    assert_eq!(second.folder_stats[0].highest_uid, Some(2));
    assert_eq!(second.folder_stats[0].total, Some(2));
}

#[tokio::test]
async fn new_mail_on_a_folder_left_open_reaches_the_next_sync() {
    new_mail_reaches_a_second_sync_on_the_same_instance(false).await;
}

#[tokio::test]
async fn new_mail_seen_during_idle_reaches_the_next_sync() {
    new_mail_reaches_a_second_sync_on_the_same_instance(true).await;
}

#[tokio::test]
async fn the_fake_bridge_announces_changes_made_elsewhere_with_the_next_answer() {
    let bridge = bridge().await;
    let service = service(&bridge);
    service.get_folder_stats(Some("INBOX")).await.unwrap();
    bridge.add_message("INBOX", message(4));
    bridge
        .state()
        .folder_mut("INBOX")
        .unwrap()
        .messages
        .retain(|m| m.uid != 1);
    // The folder stays open: STATUS on it brings the counts up to date either way.
    let stats = service.get_folder_stats(Some("INBOX")).await.unwrap();
    assert_eq!(stats.total, 3);
    assert_eq!(stats.uid_next, Some(5));
}

#[tokio::test]
async fn fetch_sources_peeks_full_sources_and_only_headers_over_the_limit() {
    let big = MessageOptions {
        body: Some("x".repeat(5000)),
        ..Default::default()
    };
    let bridge = bridge_with(vec![(
        "INBOX".into(),
        FakeFolder::new(7, vec![message(1), with(2, big), message(3)]),
    )])
    .await;
    let service = service(&bridge);
    let sources = service
        .fetch_sources("INBOX", &[3, 2, 99, 1], 2000)
        .await
        .unwrap();
    let uids: Vec<u32> = sources.iter().map(|s| s.uid).collect();
    assert_eq!(
        uids,
        [3, 2, 1],
        "in the order asked, the missing UID left out"
    );
    let full = &sources[0];
    assert!(!full.truncated);
    assert!(String::from_utf8_lossy(&full.source).contains("Body of mail 3"));
    let header_only = &sources[1];
    assert!(header_only.truncated);
    let text = String::from_utf8_lossy(&header_only.source);
    assert!(
        text.contains("Subject: Mail 2") && !text.contains("xxxx"),
        "{text}"
    );
    let fetches = bridge
        .commands()
        .into_iter()
        .filter(|c| c.starts_with("UID FETCH"))
        .count();
    assert_eq!(fetches, 3);
    // Nothing was marked read.
    let inbox = bridge.folder("INBOX").unwrap();
    assert!(inbox.messages.iter().all(|m| !m.has_flag("\\Seen")));
}
