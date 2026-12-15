//! Ported from test/analytics-service.test.mjs.
#![allow(clippy::unwrap_used)]

use chrono::{Duration, Utc};
use pmb_core::js::iso_string;
use pmb_core::types::{EmailAddress, EmailSummary, FolderInfo};
use pmb_services::analytics::AnalyticsService;

const OWNER: &str = "owner@example.com";

fn addr(address: &str) -> EmailAddress {
    EmailAddress {
        address: Some(address.into()),
        ..Default::default()
    }
}

fn named(address: &str, name: &str) -> EmailAddress {
    EmailAddress {
        name: Some(name.into()),
        address: Some(address.into()),
    }
}

fn email(
    id: &str,
    from: Vec<EmailAddress>,
    to: Vec<EmailAddress>,
    internal_date: Option<&str>,
) -> EmailSummary {
    EmailSummary {
        id: id.into(),
        folder: "INBOX".into(),
        uid: 1,
        seq: 1,
        subject: "Subject".into(),
        from,
        to,
        is_read: true,
        internal_date: internal_date.map(str::to_owned),
        ..Default::default()
    }
}

#[test]
fn get_contacts_counts_incoming_outgoing_separately_and_excludes_the_owner() {
    let mut sent = email(
        "Sent::3",
        vec![addr(OWNER)],
        vec![addr("alice@example.com")],
        Some("2026-03-03T10:00:00.000Z"),
    );
    sent.folder = "Sent".into();
    let emails = vec![
        email(
            "INBOX::1",
            vec![named("alice@example.com", "Alice")],
            vec![addr(OWNER)],
            Some("2026-03-01T10:00:00.000Z"),
        ),
        email(
            "INBOX::2",
            vec![addr("alice@example.com")],
            vec![addr(OWNER)],
            Some("2026-03-02T10:00:00.000Z"),
        ),
        sent,
    ];
    let contacts = AnalyticsService.get_contacts(emails, 100, Some(OWNER));
    assert_eq!(contacts.len(), 1);
    assert_eq!(contacts[0].address, "alice@example.com");
    assert_eq!(contacts[0].incoming, 2);
    assert_eq!(contacts[0].outgoing, 1);
    assert_eq!(contacts[0].total_messages, 3);
    assert_eq!(
        contacts[0].last_contact_at.as_deref(),
        Some("2026-03-03T10:00:00.000Z")
    );
}

#[test]
fn get_contacts_counts_one_email_once_when_an_address_appears_in_several_fields() {
    let mut message = email(
        "INBOX::1",
        vec![named("alice@example.com", "Alice")],
        vec![addr(OWNER), addr("alice@example.com")],
        Some("2026-03-01T10:00:00.000Z"),
    );
    message.reply_to = vec![addr("alice@example.com")];
    message.cc = vec![addr("alice@example.com")];
    let contacts = AnalyticsService.get_contacts(vec![message], 100, Some(OWNER));
    assert_eq!(contacts.len(), 1);
    assert_eq!(contacts[0].total_messages, 1);
    assert_eq!(contacts[0].incoming, 1);
}

#[test]
fn a_self_sent_message_from_a_plus_alias_is_not_a_contact() {
    let emails = vec![email(
        "INBOX::1",
        vec![addr("owner+newsletter@example.com")],
        vec![addr(OWNER)],
        Some("2026-03-01T10:00:00.000Z"),
    )];
    assert!(
        AnalyticsService
            .get_contacts(emails, 100, Some(OWNER))
            .is_empty()
    );
}

#[test]
fn get_contacts_ranks_by_total_then_recency_and_respects_limit() {
    let emails = vec![
        email(
            "1",
            vec![addr("frequent@example.com")],
            vec![addr(OWNER)],
            Some("2026-01-01T00:00:00.000Z"),
        ),
        email(
            "2",
            vec![addr("frequent@example.com")],
            vec![addr(OWNER)],
            Some("2026-01-02T00:00:00.000Z"),
        ),
        email(
            "3",
            vec![addr("rare@example.com")],
            vec![addr(OWNER)],
            Some("2026-01-03T00:00:00.000Z"),
        ),
    ];
    let contacts = AnalyticsService.get_contacts(emails, 1, Some(OWNER));
    assert_eq!(contacts.len(), 1);
    assert_eq!(contacts[0].address, "frequent@example.com");
}

#[test]
fn volume_trends_bucket_by_local_day_and_count_flags() {
    let now = Utc::now();
    let today = now
        .with_timezone(&chrono::Local)
        .format("%Y-%m-%d")
        .to_string();
    let at = iso_string(now);
    let mut a = email(
        "1",
        vec![addr("sender@example.com")],
        vec![addr(OWNER)],
        Some(&at),
    );
    a.is_read = false;
    a.is_starred = true;
    a.has_attachments = true;
    let b = email(
        "2",
        vec![addr("sender@example.com")],
        vec![addr(OWNER)],
        Some(&at),
    );
    let trends = AnalyticsService.get_volume_trends(&[a, b], 7);
    assert_eq!(trends.len(), 7);
    let point = trends.iter().find(|p| p.date == today).unwrap();
    assert_eq!(
        (
            point.count,
            point.unread_count,
            point.starred_count,
            point.attachment_count
        ),
        (2, 1, 1, 1)
    );
}

#[test]
fn volume_trends_ignore_mail_outside_the_window() {
    let far = iso_string(Utc::now() - Duration::days(365));
    let trends = AnalyticsService.get_volume_trends(&[email("1", vec![], vec![], Some(&far))], 7);
    assert_eq!(trends.iter().map(|p| p.count).sum::<u64>(), 0);
}

#[test]
fn email_analytics_excludes_the_owner_and_gives_insights() {
    let emails = vec![
        email(
            "1",
            vec![addr("vendor@shop.com")],
            vec![],
            Some("2026-03-01T09:00:00.000Z"),
        ),
        email(
            "2",
            vec![addr("vendor@shop.com")],
            vec![],
            Some("2026-03-01T09:30:00.000Z"),
        ),
        email(
            "3",
            vec![addr(OWNER)],
            vec![],
            Some("2026-03-01T09:00:00.000Z"),
        ),
    ];
    let analytics = AnalyticsService.get_email_analytics(emails, Some(OWNER), 30);
    assert!(!analytics.top_senders.iter().any(|s| s.address == OWNER));
    assert_eq!(analytics.top_senders[0].address, "vendor@shop.com");
    assert_eq!(analytics.top_senders[0].count, 2);
    assert_eq!(analytics.top_domains[0].domain, "shop.com");
    assert_eq!(analytics.sample_size, 3);
    assert_eq!(analytics.insights.len(), 3);
    assert_eq!(analytics.busiest_hours[0].hour, "09:00Z");
}

#[test]
fn email_stats_sum_folder_totals_and_use_the_deduplicated_sample() {
    let folder = |path: &str, messages, unseen| FolderInfo {
        path: path.into(),
        name: path.into(),
        delimiter: "/".into(),
        listed: true,
        subscribed: true,
        messages: Some(messages),
        unseen: Some(unseen),
        ..Default::default()
    };
    let mut a = email(
        "1",
        vec![addr("sender@example.com")],
        vec![addr(OWNER)],
        None,
    );
    a.is_starred = true;
    a.has_attachments = true;
    let b = email(
        "2",
        vec![addr("sender@example.com")],
        vec![addr(OWNER)],
        None,
    );
    let stats = AnalyticsService.get_email_stats(
        vec![a, b],
        &[folder("INBOX", 10, 3), folder("Archive", 5, 0)],
        Some(OWNER),
    );
    assert_eq!(stats.mailbox.total_messages, 15);
    assert_eq!(stats.mailbox.unread_messages, 3);
    assert_eq!(stats.mailbox.folder_count, 2);
    assert_eq!(stats.sample.size, 2);
    assert_eq!(stats.sample.starred_messages, 1);
    assert_eq!(stats.sample.messages_with_attachments, 1);
}

#[test]
fn the_busiest_day_is_found_inside_the_requested_window() {
    let days_ago = |n| iso_string(Utc::now() - Duration::days(n));
    let mut emails: Vec<EmailSummary> = (0..5)
        .map(|i| {
            let mut e = email(
                &format!("INBOX::{}", i + 1),
                vec![],
                vec![],
                Some(&days_ago(60)),
            );
            e.uid = i + 1;
            e.message_id = Some(format!("<old{i}@x>"));
            e
        })
        .collect();
    let mut recent = email("INBOX::99", vec![], vec![], Some(&days_ago(2)));
    recent.message_id = Some("<new@x>".into());
    emails.push(recent);
    let service = AnalyticsService;
    assert_eq!(
        service
            .get_email_analytics(emails.clone(), Some(OWNER), 30)
            .busiest_day
            .unwrap()
            .count,
        1
    );
    assert_eq!(
        service
            .get_email_analytics(emails, Some(OWNER), 90)
            .busiest_day
            .unwrap()
            .count,
        5
    );
}
