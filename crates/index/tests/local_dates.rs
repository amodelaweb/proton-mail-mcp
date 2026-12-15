//! Ported from test/local-dates.test.mjs (the LocalIndexService part, "F6 and F9"): a date without a UTC offset, a
//! date and "today" mean this computer's local time.
//!
//! The reference pins `process.env.TZ` per test. Here the zone comes from chrono's `Local`, which reads `TZ`, and
//! setting it in-process needs `unsafe` (forbidden in this workspace) and would leak into tests running alongside.
//! So each test re-runs itself, alone, in a child copy of this test binary started with `TZ` set.
#![allow(clippy::unwrap_used)]

mod common;

use std::process::Command;

use common::{service, snapshot, temp_dir};
use pmb_core::dates::{Tz, instant_of, local_day, parse_js_date, wall_clock};
use pmb_core::js::{iso_from_millis, now_iso, now_millis};
use pmb_core::types::SearchEmailsInput;
use serde_json::{Value, json};

const CHILD: &str = "PMB_INDEX_LOCAL_DATES_ZONE";
const HOUR: i64 = 60 * 60 * 1000;
const DAY: i64 = 24 * HOUR;

/// Runs `body` with the process in `zone`: in the parent, starts this one test in a child with `TZ=zone`.
fn in_zone(test: &str, zone: &str, body: fn()) {
    if let Ok(child_zone) = std::env::var(CHILD) {
        assert_eq!(child_zone, zone);
        let now = now_millis();
        let tz: Tz = zone.parse().unwrap();
        assert_eq!(
            wall_clock(now, None),
            wall_clock(now, Some(tz)),
            "the child runs in {zone}"
        );
        body();
        return;
    }
    let output = Command::new(std::env::current_exe().unwrap())
        .args([test, "--exact", "--nocapture", "--test-threads=1"])
        .env("TZ", zone)
        .env(CHILD, zone)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "{test} [{zone}] failed:\n{stdout}\n{stderr}"
    );
    assert!(
        stdout.contains("1 passed"),
        "{test} [{zone}] did not run:\n{stdout}"
    );
}

macro_rules! in_zone {
    ($zone:literal, $name:ident, $body:path) => {
        #[test]
        fn $name() {
            in_zone(stringify!($name), $zone, $body);
        }
    };
}

fn mail(uid: u32, at: &str) -> Value {
    json!({
        "id": format!("INBOX::1::{uid}"), "folder": "INBOX", "uid": uid, "seq": uid, "messageId": format!("<{uid}@x>"),
        "subject": format!("m{uid}"), "references": [], "from": [{ "address": "alice@example.com" }],
        "to": [{ "address": "owner@example.com" }], "date": at, "internalDate": at, "isRead": false,
        "isAutomated": false, "preview": "", "size": 1,
    })
}

fn snap(emails: Vec<Value>) -> pmb_index::SnapshotInput {
    snapshot(json!({
        "emails": emails, "folders": [], "syncedAt": now_iso(),
        "folderStats": [{ "folder": "INBOX", "strategy": "recent", "lastSyncAt": now_iso() }],
    }))
}

/// `new Date(2026, 2, day, hour).toISOString()`: a local wall-clock time.
fn local_march(day: u32, hour: u32) -> String {
    let wall = parse_js_date(&format!("2026-03-{day:02}T{hour:02}:00:00Z"))
        .unwrap()
        .timestamp_millis();
    iso_from_millis(instant_of(wall, None)).unwrap()
}

fn date_filters() {
    let dir = temp_dir();
    let index = service(dir.path());
    index
        .record_snapshot(&snap(vec![
            mail(1, &local_march(4, 23)),
            mail(2, &local_march(5, 0)),
            mail(3, &local_march(5, 23)),
            mail(4, &local_march(6, 1)),
        ]))
        .unwrap();
    let uids = |date_from: Option<String>, date_to: Option<&str>| {
        let input = SearchEmailsInput {
            folder: Some("INBOX".into()),
            limit: Some(10),
            date_from,
            date_to: date_to.map(str::to_owned),
            ..SearchEmailsInput::default()
        };
        let mut uids: Vec<u32> = index
            .search(&input)
            .unwrap()
            .emails
            .iter()
            .map(|e| e.uid)
            .collect();
        uids.sort_unstable();
        uids
    };
    assert_eq!(uids(Some("2026-03-05".into()), Some("2026-03-05")), [2, 3]);
    assert_eq!(uids(None, Some("2026-03-05T00:00:00")), [1, 2]);
    assert_eq!(uids(Some(local_march(5, 23)), None), [3, 4]);
    index.close();
}

fn volume_local_day() {
    // Two days before today on the local calendar, at 01:00 and 23:00.
    let today = wall_clock(now_millis(), None);
    let start = today - today.rem_euclid(DAY) - 2 * DAY;
    let when: Vec<i64> = [1, 23]
        .iter()
        .map(|hour| instant_of(start + hour * HOUR, None))
        .collect();
    let emails: Vec<Value> = when
        .iter()
        .zip(1..)
        .map(|(t, uid)| mail(uid, &iso_from_millis(*t).unwrap()))
        .collect();
    let expected = vec![(local_day(when[0], None), 2)];
    let dir = temp_dir();
    let index = service(dir.path());
    index.record_snapshot(&snap(emails)).unwrap();
    let points = index.get_daily_volume(7).unwrap();
    let days: Vec<(String, u64)> = points
        .iter()
        .filter(|p| p.count > 0)
        .map(|p| (p.date.clone(), p.count))
        .collect();
    assert_eq!(days, expected);
    assert_eq!(
        index.get_daily_volume(7).unwrap().last().unwrap().date,
        local_day(now_millis(), None)
    );
    index.close();
}

in_zone!(
    "Pacific/Kiritimati",
    local_index_date_filters_are_local_days_with_inclusive_bounds_kiritimati,
    date_filters
);
in_zone!(
    "America/Los_Angeles",
    local_index_date_filters_are_local_days_with_inclusive_bounds_los_angeles,
    date_filters
);
in_zone!(
    "Pacific/Kiritimati",
    volume_trends_count_a_message_on_its_local_day_kiritimati,
    volume_local_day
);
in_zone!(
    "America/Los_Angeles",
    volume_trends_count_a_message_on_its_local_day_los_angeles,
    volume_local_day
);
