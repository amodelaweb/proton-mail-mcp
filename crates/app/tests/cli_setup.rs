//! The setup wizard's read-only mailbox check against a fake Bridge. Ported from setup-self-test.
#![allow(clippy::unwrap_used)]

use std::{
    net::TcpListener,
    time::{Duration, Instant},
};

use pmb_mail::testing::{
    fake_bridge::{FakeBridge, FakeBridgeOptions, FakeFolder, MessageOptions, create_message},
    make_certificate,
};
use proton_mail_mcp::setup::{WizardAnswers, build_wizard_env, setup_follow_up};

async fn bridge(login_delay_ms: u64) -> FakeBridge {
    let inbox = (1..=3)
        .map(|uid| create_message(uid, MessageOptions::default()))
        .collect();
    FakeBridge::start(FakeBridgeOptions {
        accounts: vec![("owner@example.com".into(), "bridge-secret".into())],
        folders: vec![("INBOX".into(), FakeFolder::new(7, inbox))],
        certificate: Some(make_certificate()),
        login_delay_ms,
        ..FakeBridgeOptions::default()
    })
    .await
}

fn env_for(port: u16, password: &str) -> proton_mail_mcp::claude_desktop::EnvMap {
    build_wizard_env(
        &WizardAnswers {
            username: "owner@example.com".into(),
            password: password.into(),
            imap_port: Some(port),
            smtp_port: Some(9),
            data_dir: Some("/nonexistent/should-not-be-created".into()),
            ..WizardAnswers::default()
        },
        None,
    )
}

const TIMEOUT: Duration = Duration::from_secs(8);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_check_reports_the_account_and_inbox_count_then_the_next_steps() {
    let bridge = bridge(0).await;
    let text = setup_follow_up(&env_for(bridge.port, "bridge-secret"), false, TIMEOUT).await;
    assert!(
        text.contains("Bridge reachable, signed in as owner@example.com, INBOX has 3 messages."),
        "{text}"
    );
    assert!(text.contains("Quit Claude Desktop completely"));
    assert!(text.contains("Summarise my unread emails"));
    assert!(text.contains("Claude Desktop's own\n     safety check"));
    assert!(!text.contains("bridge-secret"));
    assert!(!std::path::Path::new("/nonexistent/should-not-be-created").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_login_names_the_bridge_password() {
    let bridge = bridge(0).await;
    let text = setup_follow_up(
        &env_for(bridge.port, "proton-account-password"),
        false,
        TIMEOUT,
    )
    .await;
    assert!(text.contains("authentication_failed"), "{text}");
    assert!(text.contains("Bridge password"));
    assert!(!text.contains("proton-account-password"));
    assert!(text.contains("Quit Claude Desktop completely"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_listening_is_reported_as_unreachable() {
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let text = setup_follow_up(&env_for(port, "x"), false, Duration::from_secs(5)).await;
    assert!(text.contains("bridge_unreachable"), "{text}");
    assert!(text.contains("Bridge is not reachable"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bridge_that_never_answers_is_given_up_on_within_the_timeout() {
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = silent.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let held: Vec<_> = silent.incoming().collect();
        drop(held);
    });
    let started = Instant::now();
    let text = setup_follow_up(&env_for(port, "x"), false, Duration::from_millis(500)).await;
    // The server never answers, so only the timeout ends this; the margin is for a busy machine.
    assert!(started.elapsed() < Duration::from_secs(30));
    assert!(text.contains("Could not reach your mailbox"), "{text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_check_skips_the_self_test_and_never_contacts_bridge() {
    let spy = TcpListener::bind("127.0.0.1:0").unwrap();
    spy.set_nonblocking(true).unwrap();
    let text = setup_follow_up(
        &env_for(spy.local_addr().unwrap().port(), "x"),
        true,
        TIMEOUT,
    )
    .await;
    assert!(!text.contains("Checking your mailbox"));
    assert!(text.contains("Quit Claude Desktop completely"));
    assert!(text.contains("schedule --job brief"));
    assert!(spy.accept().is_err(), "nobody connected");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connection_that_opens_after_the_timeout_is_closed() {
    // The login answer comes far later than the 400 ms timeout, so a busy machine can't blur the two.
    let bridge = bridge(6000).await;
    let started = Instant::now();
    let text = setup_follow_up(
        &env_for(bridge.port, "bridge-secret"),
        false,
        Duration::from_millis(400),
    )
    .await;
    assert!(
        started.elapsed() < Duration::from_millis(5000),
        "the check gives up at its own timeout"
    );
    assert!(text.contains("Could not reach your mailbox"), "{text}");
    // The late login answer arrives at about 6 s; by then the socket must be gone.
    tokio::time::sleep(Duration::from_millis(6500).saturating_sub(started.elapsed())).await;
    assert_eq!(
        bridge.open_connections(),
        0,
        "a socket to Bridge is still open"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_config_error_becomes_the_could_not_check_message() {
    let mut env = env_for(9, "x");
    env.insert("PROTONMAIL_MODE".into(), "not-a-mode".into());
    let text = setup_follow_up(&env, false, TIMEOUT).await;
    assert!(text.contains("Could not reach your mailbox"), "{text}");
    assert!(text.contains("Quit Claude Desktop completely"));
}
