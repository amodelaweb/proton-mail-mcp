//! Ported from test/reply-reminders.test.mjs (the parts on the store itself).
#![allow(clippy::unwrap_used)]

use std::path::Path;

use chrono::{Duration, Utc};
use pmb_core::types::{ProtonConnectionConfig, ProtonMailConfig};
use pmb_services::reply_reminder::{ReminderInput, ReplyReminderService};

fn config(dir: &Path) -> ProtonMailConfig {
    let conn = ProtonConnectionConfig {
        host: "x".into(),
        port: 1,
        secure: false,
        secure_explicit: None,
        username: "o@example.com".into(),
        password: "x".into(),
    };
    ProtonMailConfig {
        smtp: conn.clone(),
        imap: conn,
        data_dir: dir.display().to_string(),
        debug: false,
        cache_enabled: true,
        analytics_enabled: true,
        auto_sync: false,
        sync_interval: 5,
        runtime: Default::default(),
        accounts: vec![],
    }
}

fn input(message_id: &str, days: i64) -> ReminderInput {
    ReminderInput {
        email_id: "INBOX::1".into(),
        message_id: message_id.into(),
        subject: "s".into(),
        to: vec!["x@y.z".into()],
        remind_at: Utc::now() + Duration::days(days),
        note: None,
        now: None,
    }
}

#[test]
fn the_service_survives_a_damaged_file_and_cleans_up() {
    let dir = tempfile::tempdir().unwrap();
    let service = ReplyReminderService::new(&config(dir.path()));
    std::fs::write(dir.path().join("reply-reminders.json"), "{ not json").unwrap();
    assert!(service.list().unwrap().is_empty());
    let record = service.set(input("<a@b>", 1)).unwrap();
    assert_eq!(service.list().unwrap().len(), 1);
    assert!(std::fs::read_dir(dir.path()).unwrap().any(|e| {
        e.unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("reply-reminders.json.corrupt")
    }));
    let canceled = service.cancel(&record.id).unwrap();
    assert!(canceled.canceled);
}

#[test]
fn setting_again_moves_the_reminder_and_cancel_says_what_happened() {
    let dir = tempfile::tempdir().unwrap();
    let service = ReplyReminderService::new(&config(dir.path()));
    let mut first = input("<m1@example.com>", 5);
    first.note = Some(" ask about the budget ".into());
    let set = service.set(first).unwrap();
    assert_eq!(set.note.as_deref(), Some("ask about the budget"));
    let again = service.set(input("<m1@example.com>", 10)).unwrap();
    assert_eq!(again.id, set.id, "same message, same reminder");
    assert_eq!(again.created_at, set.created_at);
    assert_eq!(service.list().unwrap().len(), 1);
    assert!(!service.cancel("constructor").unwrap().canceled);
    assert!(service.cancel(&set.id).unwrap().canceled);
    assert!(!service.cancel(&set.id).unwrap().canceled);
    assert!(service.list().unwrap().is_empty());
}

#[test]
fn bad_dates_and_notes_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let service = ReplyReminderService::new(&config(dir.path()));
    let error = service.set(input("<a@b>", -1)).unwrap_err().to_string();
    assert_eq!(error, "The reminder date must be in the future.");
    let mut long = input("<a@b>", 1);
    long.note = Some("ż".repeat(501));
    assert!(
        service
            .set(long)
            .unwrap_err()
            .to_string()
            .contains("at most 500")
    );
    assert!(service.list().unwrap().is_empty());
}

#[test]
fn a_due_reminder_is_taken_once() {
    let dir = tempfile::tempdir().unwrap();
    let service = ReplyReminderService::new(&config(dir.path()));
    let record = service.set(input("<a@b>", 1)).unwrap();
    let ids = [record.id.clone(), "nope".to_owned()];
    assert_eq!(service.take_due(&ids, Utc::now()).unwrap().len(), 1);
    assert!(service.take_due(&ids, Utc::now()).unwrap().is_empty());
    assert!(service.list().unwrap()[0].due_notified_at.is_some());
}
