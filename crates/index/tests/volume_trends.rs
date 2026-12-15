//! Ported from test/volume-trends.test.mjs: get_volume_trends counted from a sample of the newest 3000 messages, so on
//! a mailbox with more mail than that in the window the oldest days came out too low with no sign that anything was
//! cut.
#![allow(clippy::unwrap_used)]

mod common;

use std::collections::HashMap;

use common::{service, snapshot, temp_dir};
use pmb_core::dates::{instant_of, local_day, wall_clock};
use pmb_core::js::{iso_from_millis, now_iso, now_millis};
use pmb_core::types::VolumeTrendPoint;
use pmb_index::LocalIndexService;
use serde_json::{Value, json};

const HOUR: i64 = 60 * 60 * 1000;
const DAY: i64 = 24 * HOUR;

/// `n` days ago at `hour`:00 local time (the reference's `setHours(hour, 0, 0, 0)`), in ms.
fn day_ago(n: i64, hour: i64) -> i64 {
    let wall = wall_clock(now_millis() - n * DAY, None);
    instant_of(wall - wall.rem_euclid(DAY) + hour * HOUR, None)
}

fn iso(ms: i64) -> String {
    iso_from_millis(ms).unwrap()
}

fn key(ms: i64) -> String {
    local_day(ms, None)
}

fn mail(uid: u32, date: i64) -> Value {
    let date = iso(date);
    json!({
        "id": format!("INBOX::{uid}"), "folder": "INBOX", "uid": uid, "seq": uid, "messageId": format!("<v{uid}@x.example>"),
        "subject": format!("S{uid}"), "from": [{ "address": "a@x.example" }], "to": [{ "address": "owner@example.com" }],
        "date": date, "internalDate": date, "isRead": true, "preview": "p",
    })
}

fn with_extra(mut value: Value, extra: Value) -> Value {
    for (k, v) in extra.as_object().unwrap() {
        value[k] = v.clone();
    }
    value
}

fn folder(path: &str, special_use: &str, messages: usize) -> Value {
    json!({ "path": path, "name": path, "delimiter": "/", "specialUse": special_use, "listed": true, "subscribed": true,
        "flags": [], "messages": messages, "unseen": 0 })
}

fn with_index(emails: Vec<Value>, f: impl FnOnce(&LocalIndexService)) {
    let dir = temp_dir();
    let service = service(dir.path());
    let count = emails.len();
    service
        .record_snapshot(&snapshot(json!({
            "syncedAt": now_iso(),
            "folders": [folder("INBOX", "\\Inbox", count)],
            "folderStats": [{ "folder": "INBOX", "fetched": count, "total": count, "strategy": "recent" }],
            "emails": emails,
        })))
        .unwrap();
    f(&service);
    service.close();
}

fn find(points: &[VolumeTrendPoint], date: &str) -> VolumeTrendPoint {
    points.iter().find(|p| p.date == date).unwrap().clone()
}

#[test]
fn daily_volume_counts_every_message_in_the_window_not_a_sample_of_the_newest_3000() {
    let old = day_ago(5, 12);
    let mut emails: Vec<Value> = (0..3500)
        .map(|i| mail(i + 1, day_ago(1, 8 + i64::from(i % 4))))
        .collect();
    emails.extend((0..130).map(|i| mail(4000 + i, old)));
    with_index(emails, |service| {
        let points = service.get_daily_volume(30).unwrap();
        let by_day: HashMap<&str, &VolumeTrendPoint> =
            points.iter().map(|p| (p.date.as_str(), p)).collect();
        assert_eq!(by_day[key(day_ago(1, 12)).as_str()].count, 3500);
        assert_eq!(
            by_day[key(old).as_str()].count,
            130,
            "the older day is not cut by a sample limit"
        );
    });
}

#[test]
fn daily_volume_has_one_point_per_day_zero_filled_oldest_first_for_the_requested_number_of_days() {
    with_index(vec![mail(1, day_ago(2, 12))], |service| {
        let points = service.get_daily_volume(7).unwrap();
        assert_eq!(points.len(), 7);
        let dates: Vec<&str> = points.iter().map(|p| p.date.as_str()).collect();
        let mut sorted = dates.clone();
        sorted.sort_unstable();
        assert_eq!(dates, sorted);
        assert_eq!(points.last().unwrap().date, key(now_millis()));
        assert_eq!(points.iter().filter(|p| p.count > 0).count(), 1);
        assert_eq!(find(&points, &key(day_ago(2, 12))).count, 1);
    });
}

#[test]
fn daily_volume_counts_unread_starred_and_attachment_messages() {
    let day = day_ago(1, 12);
    let emails = vec![
        with_extra(mail(1, day), json!({ "isRead": false })),
        with_extra(mail(2, day), json!({ "isRead": false, "isStarred": true })),
        with_extra(
            mail(3, day),
            json!({ "hasAttachments": true, "attachments": [{ "filename": "a.pdf", "contentType": "application/pdf", "kind": "document" }] }),
        ),
        mail(4, day),
    ];
    with_index(emails, |service| {
        let point = find(&service.get_daily_volume(5).unwrap(), &key(day));
        assert_eq!(
            [
                point.count,
                point.unread_count,
                point.starred_count,
                point.attachment_count
            ],
            [4, 2, 1, 1]
        );
    });
}

#[test]
fn a_message_that_appears_in_two_folders_same_message_id_is_counted_once() {
    let day = day_ago(1, 12);
    let first = mail(1, day);
    let copy = with_extra(
        mail(2, day),
        json!({ "messageId": first["messageId"].clone(), "folder": "Archive", "id": "Archive::2" }),
    );
    let dir = temp_dir();
    let service = service(dir.path());
    service
        .record_snapshot(&snapshot(json!({
            "syncedAt": now_iso(),
            "folders": [folder("INBOX", "\\Inbox", 1), folder("Archive", "\\Archive", 1)],
            "folderStats": [
                { "folder": "INBOX", "fetched": 1, "total": 1, "strategy": "recent" },
                { "folder": "Archive", "fetched": 1, "total": 1, "strategy": "recent" },
            ],
            "emails": [first, copy],
        })))
        .unwrap();
    let point = find(&service.get_daily_volume(5).unwrap(), &key(day));
    assert_eq!(point.count, 1);
    service.close();
}

#[test]
fn messages_older_than_the_window_are_not_counted() {
    with_index(
        vec![mail(1, day_ago(40, 12)), mail(2, day_ago(1, 12))],
        |service| {
            let points = service.get_daily_volume(10).unwrap();
            assert_eq!(points.iter().map(|p| p.count).sum::<u64>(), 1);
        },
    );
}
