//! Reference test/simple-imap-sync.test.mjs: sync planning, the header-derived verdicts, error classification, and the
//! service paths that carry them (against the fake Bridge).
#![allow(clippy::unwrap_used)]

mod imap_common;
mod imap_rig;

use std::sync::Arc;

use imap_common::*;
use imap_rig::*;
use pmb_core::types::{GetEmailsInput, MailboxSyncCheckpoint, SyncStrategy};
use pmb_mail::error::MailError;
use pmb_mail::imap_errors::{
    describe_imap_error, is_likely_authentication_error, is_likely_connection_error,
};
use pmb_mail::simple_imap::{
    FolderSyncPlan, ParsedMail, PlanInput, SyncEmailsInput, detect_automated_from_headers,
    next_last_full_sync_at, parse_delivered_to_from_headers, pick_newest_uids, plan_folder_sync,
};
use pmb_mail::testing::fake_bridge::{FakeFolder, MessageOptions};
use serde_json::Value;

fn checkpoint(folder: &str, uid_validity: &str) -> MailboxSyncCheckpoint {
    MailboxSyncCheckpoint {
        folder: folder.into(),
        uid_validity: Some(uid_validity.into()),
        ..MailboxSyncCheckpoint::default()
    }
}

fn input<'a>(
    folder: &'a str,
    exists: u32,
    uid_next: u32,
    uid_validity: &'a str,
    full: bool,
    limit: u32,
    checkpoint: Option<&'a MailboxSyncCheckpoint>,
) -> PlanInput<'a> {
    PlanInput {
        folder,
        exists,
        uid_next: Some(uid_next),
        uid_validity: Some(uid_validity),
        full,
        limit,
        checkpoint,
        now: None,
    }
}

fn ms(iso: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(iso)
        .unwrap()
        .timestamp_millis()
}

// ---- planFolderSync ----------------------------------------------------------------------------------------------

#[test]
fn plan_folder_sync_uses_incremental_strategy_with_overlap_when_checkpoint_matches() {
    let cp = MailboxSyncCheckpoint {
        uid_next: Some(141),
        highest_uid: Some(140),
        last_sync_at: Some("2026-03-24T12:00:00.000Z".into()),
        ..checkpoint("INBOX", "999")
    };
    let plan = plan_folder_sync(&input("INBOX", 120, 151, "999", false, 50, Some(&cp)));
    assert_eq!(plan.strategy, SyncStrategy::Incremental);
    assert!(plan.changed);
    assert_eq!(plan.start_uid, Some(116));
    assert_eq!(plan.end_uid, Some(150));
}

#[test]
fn plan_folder_sync_falls_back_to_recent_when_uid_validity_changed() {
    let cp = MailboxSyncCheckpoint {
        uid_next: Some(91),
        highest_uid: Some(90),
        last_sync_at: Some("2026-03-24T12:00:00.000Z".into()),
        ..checkpoint("INBOX", "111")
    };
    let plan = plan_folder_sync(&input("INBOX", 80, 101, "222", false, 25, Some(&cp)));
    assert_eq!(plan.strategy, SyncStrategy::Recent);
    assert_eq!(plan.start_uid, Some(76));
    assert_eq!(plan.end_uid, Some(100));
}

#[test]
fn plan_folder_sync_treats_mailbox_count_drift_as_a_changed_incremental_window() {
    let cp = MailboxSyncCheckpoint {
        uid_next: Some(151),
        highest_uid: Some(150),
        total: Some(141),
        last_sync_at: Some("2026-03-24T12:00:00.000Z".into()),
        ..checkpoint("INBOX", "999")
    };
    let plan = plan_folder_sync(&input("INBOX", 140, 151, "999", false, 50, Some(&cp)));
    assert_eq!(plan.strategy, SyncStrategy::Incremental);
    assert!(plan.changed);
    assert_eq!(plan.start_uid, Some(126));
    assert_eq!(plan.end_uid, Some(150));
}

#[test]
fn plan_folder_sync_marks_folder_observed_empty_when_the_server_genuinely_reports_exists_0() {
    let plan = plan_folder_sync(&PlanInput {
        folder: "INBOX",
        exists: 0,
        uid_next: Some(1),
        limit: 50,
        ..PlanInput::default()
    });
    assert_eq!(plan.strategy, SyncStrategy::Empty);
    assert_eq!(
        plan.folder_observed_empty,
        Some(true),
        "a real exists === 0 must be flagged so the local index can purge stale messages"
    );
}

#[test]
fn plan_folder_sync_does_not_mark_folder_observed_empty_when_only_highest_known_uid_is_0() {
    let plan = plan_folder_sync(&PlanInput {
        folder: "INBOX",
        exists: 5,
        uid_next: None,
        limit: 50,
        ..PlanInput::default()
    });
    assert_eq!(plan.strategy, SyncStrategy::Empty);
    assert_eq!(
        plan.folder_observed_empty,
        Some(false),
        "no genuine exists === 0 observation means cleanup must not be signaled"
    );
}

#[test]
fn plan_folder_sync_full_true_with_no_prior_backfill_starts_at_the_newest_window() {
    let plan = plan_folder_sync(&input("Archive", 22871, 45750, "999", true, 500, None));
    assert_eq!(plan.strategy, SyncStrategy::Full);
    assert_eq!(plan.start_uid, Some(45250));
    assert_eq!(plan.end_uid, Some(45749));
    assert_eq!(plan.backfilled_to_uid, Some(45250));
}

#[test]
fn plan_folder_sync_full_true_continues_backfilling_older_than_the_last_window_instead_of_refetching_it()
 {
    let cp = MailboxSyncCheckpoint {
        backfilled_to_uid: Some(45250),
        ..checkpoint("Archive", "999")
    };
    let plan = plan_folder_sync(&input("Archive", 22871, 45750, "999", true, 500, Some(&cp)));
    assert_eq!(plan.strategy, SyncStrategy::Full);
    assert_eq!(plan.start_uid, Some(44750));
    assert_eq!(plan.end_uid, Some(45249));
    assert_eq!(plan.backfilled_to_uid, Some(44750));
}

#[test]
fn plan_folder_sync_incremental_sync_keeps_the_backfill_floor_of_a_running_full_true_backfill() {
    let cp = MailboxSyncCheckpoint {
        uid_next: Some(96613),
        highest_uid: Some(96612),
        total: Some(96610),
        last_sync_at: Some("2026-10-14T04:00:00.000Z".into()),
        backfilled_to_uid: Some(93613),
        ..checkpoint("INBOX", "999")
    };
    let window = plan_folder_sync(&input("INBOX", 96610, 96613, "999", false, 100, Some(&cp)));
    assert_eq!(window.strategy, SyncStrategy::IncrementalWindow);
    assert_eq!(window.backfilled_to_uid, Some(93613));

    let new_mail = plan_folder_sync(&input("INBOX", 96612, 96615, "999", false, 100, Some(&cp)));
    assert_eq!(new_mail.strategy, SyncStrategy::Incremental);
    assert_eq!(new_mail.backfilled_to_uid, Some(93613));
}

#[test]
fn plan_folder_sync_bounded_incremental_catch_up_keeps_the_backfill_floor() {
    let cp = MailboxSyncCheckpoint {
        uid_next: Some(1001),
        highest_uid: Some(1000),
        last_sync_at: Some("2026-10-14T04:00:00.000Z".into()),
        backfilled_to_uid: Some(400),
        ..checkpoint("INBOX", "999")
    };
    let plan = plan_folder_sync(&input("INBOX", 2000, 5001, "999", false, 50, Some(&cp)));
    assert_eq!(plan.strategy, SyncStrategy::Incremental);
    assert!(plan.incremental_resume_uid.is_some());
    assert_eq!(plan.backfilled_to_uid, Some(400));
}

#[test]
fn plan_folder_sync_full_true_backfill_continues_below_the_floor_after_an_incremental_tick_in_between()
 {
    let to_checkpoint = |plan: &FolderSyncPlan| MailboxSyncCheckpoint {
        uid_next: Some(96613),
        highest_uid: Some(plan.highest_known_uid),
        total: Some(96610),
        last_sync_at: Some("2026-10-14T04:00:00.000Z".into()),
        last_full_sync_at: Some("2026-10-14T04:00:00.000Z".into()),
        backfilled_to_uid: plan.backfilled_to_uid,
        ..checkpoint("INBOX", "999")
    };
    let first = plan_folder_sync(&input("INBOX", 96610, 96613, "999", true, 500, None));
    let first_cp = to_checkpoint(&first);
    let tick = plan_folder_sync(&input(
        "INBOX",
        96610,
        96613,
        "999",
        false,
        100,
        Some(&first_cp),
    ));
    let tick_cp = to_checkpoint(&tick);
    let second = plan_folder_sync(&input(
        "INBOX",
        96610,
        96613,
        "999",
        true,
        500,
        Some(&tick_cp),
    ));
    assert_eq!(first.start_uid, Some(96113));
    assert_eq!(
        second.end_uid,
        Some(96112),
        "the next backfill window must continue right below the previous one"
    );
    assert_eq!(second.start_uid, Some(95613));
}

#[test]
fn plan_folder_sync_full_true_reports_no_more_work_once_backfilled_to_uid_1_and_no_new_mail_arrived()
 {
    let cp = MailboxSyncCheckpoint {
        backfilled_to_uid: Some(1),
        highest_uid: Some(45749),
        ..checkpoint("Archive", "999")
    };
    let plan = plan_folder_sync(&input("Archive", 22871, 45750, "999", true, 500, Some(&cp)));
    assert_eq!(plan.strategy, SyncStrategy::Full);
    assert!(!plan.changed);
    assert_eq!(plan.start_uid, None);
    assert_eq!(plan.backfilled_to_uid, Some(1));
}

#[test]
fn plan_folder_sync_full_true_tops_up_new_mail_after_backfill_has_completed() {
    let cp = MailboxSyncCheckpoint {
        backfilled_to_uid: Some(1),
        highest_uid: Some(45749),
        ..checkpoint("Archive", "999")
    };
    let plan = plan_folder_sync(&input("Archive", 22873, 45752, "999", true, 500, Some(&cp)));
    assert_eq!(plan.strategy, SyncStrategy::Full);
    assert!(plan.changed);
    assert_eq!(plan.start_uid, Some(45750));
    assert_eq!(plan.end_uid, Some(45751));
    assert_eq!(
        plan.backfilled_to_uid,
        Some(1),
        "backfill floor must stay at 1 — this is a top-up, not further backfill"
    );
}

#[test]
fn plan_folder_sync_full_true_restarts_backfill_from_the_newest_window_when_uid_validity_changed() {
    let cp = MailboxSyncCheckpoint {
        backfilled_to_uid: Some(1),
        ..checkpoint("Archive", "old-uidvalidity")
    };
    let plan = plan_folder_sync(&input(
        "Archive",
        22871,
        45750,
        "new-uidvalidity",
        true,
        500,
        Some(&cp),
    ));
    assert_eq!(plan.strategy, SyncStrategy::Full);
    assert!(plan.changed);
    assert_eq!(plan.start_uid, Some(45250));
    assert_eq!(plan.end_uid, Some(45749));
    assert_eq!(plan.backfilled_to_uid, Some(45250));
}

#[test]
fn plan_folder_sync_bounds_a_large_incremental_gap_to_the_configured_limit_instead_of_fetching_the_whole_backlog()
 {
    let cp = MailboxSyncCheckpoint {
        uid_next: Some(1001),
        highest_uid: Some(1000),
        ..checkpoint("INBOX", "999")
    };
    let plan = plan_folder_sync(&input(
        "INBOX",
        100_000,
        100_001,
        "999",
        false,
        50,
        Some(&cp),
    ));
    assert_eq!(plan.strategy, SyncStrategy::Incremental);
    assert!(plan.changed);
    assert_eq!(plan.start_uid, Some(976));
    assert_eq!(plan.end_uid, Some(1025));
    assert!(
        plan.end_uid.unwrap() - plan.start_uid.unwrap() < 50,
        "planned range must not exceed the configured limit"
    );
    assert_eq!(plan.incremental_resume_uid, Some(1025));
}

#[test]
fn plan_folder_sync_continues_a_large_incremental_gap_forward_from_the_persisted_resume_cursor_without_re_fetching_or_skipping()
 {
    let first_batch_end_uid = 1025;
    let cp = MailboxSyncCheckpoint {
        uid_next: Some(1001),
        highest_uid: Some(1000),
        incremental_resume_uid: Some(first_batch_end_uid),
        ..checkpoint("INBOX", "999")
    };
    let plan = plan_folder_sync(&input(
        "INBOX",
        100_000,
        100_001,
        "999",
        false,
        50,
        Some(&cp),
    ));
    assert_eq!(plan.strategy, SyncStrategy::Incremental);
    assert_eq!(
        plan.start_uid,
        Some(first_batch_end_uid + 1),
        "must continue right after the last resume cursor, not skip or re-fetch"
    );
    assert_eq!(plan.end_uid, Some(first_batch_end_uid + 50));
    assert_eq!(plan.incremental_resume_uid, Some(first_batch_end_uid + 50));
}

#[test]
fn plan_folder_sync_eventually_catches_up_a_large_incremental_gap_after_enough_sequential_bounded_calls()
 {
    let highest_uid = 100_000;
    let limit = 50;
    let mut cp = MailboxSyncCheckpoint {
        uid_next: Some(1001),
        highest_uid: Some(1000),
        ..checkpoint("INBOX", "999")
    };
    let mut seen: Vec<(u32, u32)> = Vec::new();
    let mut iterations = 0;
    loop {
        iterations += 1;
        assert!(
            iterations < 10_000,
            "must converge without an unbounded/infinite loop"
        );
        let plan = plan_folder_sync(&input(
            "INBOX",
            highest_uid,
            highest_uid + 1,
            "999",
            false,
            limit,
            Some(&cp),
        ));
        let (start, end) = (plan.start_uid.unwrap(), plan.end_uid.unwrap());
        assert!(
            end - start < limit,
            "every intermediate call must stay bounded by limit"
        );
        seen.push((start, end));
        let reaches_top = end == highest_uid;
        cp = MailboxSyncCheckpoint {
            highest_uid: if reaches_top {
                Some(highest_uid)
            } else {
                cp.highest_uid
            },
            incremental_resume_uid: plan.incremental_resume_uid,
            ..cp
        };
        if reaches_top {
            break;
        }
    }
    assert_eq!(seen[0].0, 976);
    for pair in seen.windows(2) {
        assert_eq!(
            pair[1].0,
            pair[0].1 + 1,
            "no gap or overlap between successive catch-up batches"
        );
    }
    assert_eq!(seen.last().unwrap().1, highest_uid);
}

#[test]
fn plan_folder_sync_full_true_after_backfill_walks_a_large_arrival_forward_in_bounded_windows_without_gaps()
 {
    let mut cp = MailboxSyncCheckpoint {
        backfilled_to_uid: Some(1),
        highest_uid: Some(100),
        ..checkpoint("INBOX", "1")
    };
    let mut covered = std::collections::HashSet::new();
    for _ in 0..100 {
        let plan = plan_folder_sync(&input("INBOX", 1100, 1101, "1", true, 50, Some(&cp)));
        if !plan.changed {
            break;
        }
        let (start, end) = (plan.start_uid.unwrap(), plan.end_uid.unwrap());
        assert!(end - start < 50, "window bounded by limit");
        covered.extend(start..=end);
        let reaches_top = end == plan.highest_known_uid;
        cp = MailboxSyncCheckpoint {
            highest_uid: if reaches_top {
                Some(plan.highest_known_uid)
            } else {
                cp.highest_uid
            },
            incremental_resume_uid: plan.incremental_resume_uid,
            total: Some(1100),
            ..cp
        };
    }
    for uid in 101..=1100 {
        assert!(covered.contains(&uid), "UID {uid} must be fetched");
    }
}

#[test]
fn plan_folder_sync_full_true_after_backfill_reconciles_history_when_the_message_count_changed() {
    let cp = MailboxSyncCheckpoint {
        backfilled_to_uid: Some(1),
        highest_uid: Some(100),
        total: Some(100),
        ..checkpoint("INBOX", "1")
    };
    let plan = plan_folder_sync(&input("INBOX", 99, 101, "1", true, 50, Some(&cp)));
    assert!(plan.changed);
    // Flags and presence of the window, no bodies; the history floor stays at 1 (ADR-031).
    assert_eq!(plan.reconcile, Some((1, 100)));
    assert_eq!((plan.start_uid, plan.end_uid), (None, None));
    assert_eq!(plan.backfilled_to_uid, Some(1), "history stays covered");
    assert_eq!(plan.reconcile_resume_uid, None, "one window covers it");
}

#[test]
fn a_reconcile_of_a_big_folder_walks_down_on_its_own_cursor_and_lets_new_mail_through_first() {
    let base = MailboxSyncCheckpoint {
        backfilled_to_uid: Some(1),
        highest_uid: Some(12_000),
        total: Some(12_000),
        ..checkpoint("INBOX", "1")
    };
    let window = pmb_mail::simple_imap::RECONCILE_WINDOW_UIDS as u32;
    let first = plan_folder_sync(&input("INBOX", 11_999, 12_001, "1", true, 100, Some(&base)));
    assert_eq!(first.reconcile, Some((12_000 - window + 1, 12_000)));
    assert_eq!(first.reconcile_resume_uid, Some(12_000 - window + 1));
    assert_eq!(first.backfilled_to_uid, Some(1));
    // Continued from its cursor, the count now matching.
    let walking = MailboxSyncCheckpoint {
        total: Some(11_999),
        reconcile_resume_uid: first.reconcile_resume_uid,
        ..base.clone()
    };
    let second = plan_folder_sync(&input(
        "INBOX",
        11_999,
        12_001,
        "1",
        true,
        100,
        Some(&walking),
    ));
    assert_eq!(
        second.reconcile,
        Some((12_000 - 2 * window + 1, 12_000 - window))
    );
    // New mail first: a catch-up that keeps the reconcile cursor.
    let catch_up = plan_folder_sync(&input(
        "INBOX",
        12_000,
        12_002,
        "1",
        true,
        100,
        Some(&walking),
    ));
    assert!(catch_up.catch_up && catch_up.reconcile.is_none());
    assert_eq!(catch_up.reconcile_resume_uid, first.reconcile_resume_uid);
    // The last window reaches UID 1 and ends the reconcile.
    let last = MailboxSyncCheckpoint {
        reconcile_resume_uid: Some(2_001),
        ..walking
    };
    let done = plan_folder_sync(&input("INBOX", 11_999, 12_001, "1", true, 100, Some(&last)));
    assert_eq!(done.reconcile, Some((1, 2_000)));
    assert_eq!(done.reconcile_resume_uid, None);
}

#[test]
fn plan_folder_sync_full_true_after_backfill_re_walks_history_once_the_last_full_pass_is_over_a_day_old_not_before()
 {
    let cp = MailboxSyncCheckpoint {
        backfilled_to_uid: Some(1),
        highest_uid: Some(100),
        total: Some(100),
        last_full_sync_at: Some("2026-09-01T00:00:00.000Z".into()),
        ..checkpoint("INBOX", "1")
    };
    let at = |now: &str| PlanInput {
        now: Some(ms(now)),
        ..input("INBOX", 100, 101, "1", true, 50, Some(&cp))
    };
    assert!(!plan_folder_sync(&at("2026-09-01T12:00:00.000Z")).changed);
    assert!(plan_folder_sync(&at("2026-09-02T01:00:00.000Z")).changed);
}

#[test]
fn a_new_mail_catch_up_does_not_reset_the_history_reconcile_clock_a_history_walk_does() {
    let previous = "2026-09-01T00:00:00.000Z";
    let now = "2026-09-05T00:00:00.000Z";
    let at = ms("2026-09-01T12:00:00.000Z");
    let cp = MailboxSyncCheckpoint {
        backfilled_to_uid: Some(1),
        highest_uid: Some(100),
        total: Some(100),
        last_full_sync_at: Some(previous.into()),
        ..checkpoint("INBOX", "1")
    };

    let catch_up = plan_folder_sync(&PlanInput {
        now: Some(at),
        ..input("INBOX", 101, 102, "1", true, 50, Some(&cp))
    });
    assert!(catch_up.catch_up);
    assert_eq!(
        next_last_full_sync_at(&catch_up, Some(previous), now).as_deref(),
        Some(previous)
    );

    let walk = plan_folder_sync(&PlanInput {
        now: Some(at),
        ..input("INBOX", 99, 101, "1", true, 50, Some(&cp))
    });
    assert!(!walk.catch_up);
    assert_eq!(
        next_last_full_sync_at(&walk, Some(previous), now).as_deref(),
        Some(now)
    );

    let no_clock = MailboxSyncCheckpoint {
        last_full_sync_at: None,
        ..cp.clone()
    };
    let noop = plan_folder_sync(&PlanInput {
        now: Some(at),
        ..input("INBOX", 100, 101, "1", true, 50, Some(&no_clock))
    });
    assert_eq!(
        next_last_full_sync_at(&noop, Some(previous), now).as_deref(),
        Some(previous)
    );
}

#[test]
fn with_a_new_uid_arriving_every_hour_the_history_reconcile_still_comes_due_after_a_day() {
    let hour = 3_600_000i64;
    let start = ms("2026-09-01T00:00:00.000Z");
    let mut cp = MailboxSyncCheckpoint {
        backfilled_to_uid: Some(1),
        highest_uid: Some(100),
        total: Some(100),
        last_full_sync_at: Some(pmb_core::js::iso_string(
            chrono::DateTime::from_timestamp_millis(start).unwrap(),
        )),
        ..checkpoint("INBOX", "1")
    };
    let mut reconciled = false;
    for h in 1..=30u32 {
        let now = start + i64::from(h) * hour;
        let uid_next = 101 + h;
        let plan = plan_folder_sync(&PlanInput {
            now: Some(now),
            ..input("INBOX", 100 + h, uid_next, "1", true, 50, Some(&cp))
        });
        if !plan.catch_up && plan.changed {
            reconciled = true;
            break;
        }
        let now_iso =
            pmb_core::js::iso_string(chrono::DateTime::from_timestamp_millis(now).unwrap());
        cp = MailboxSyncCheckpoint {
            highest_uid: Some(uid_next - 1),
            total: Some(u64::from(100 + h)),
            last_full_sync_at: next_last_full_sync_at(
                &plan,
                cp.last_full_sync_at.as_deref(),
                &now_iso,
            ),
            incremental_resume_uid: plan.incremental_resume_uid,
            ..cp
        };
    }
    assert!(
        reconciled,
        "a history re-walk must be scheduled despite continuous new mail"
    );
}

// ---- pure helpers ------------------------------------------------------------------------------------------------

#[test]
fn pick_newest_uids_picks_by_date_not_by_uid_order_github_issue_6() {
    let now = pmb_core::js::now_millis();
    let day = 24 * 60 * 60 * 1000;
    let dated = [
        (1, now),
        (2, now - 1_000),
        (3, now - 2_000),
        (10_600, now - 365 * day),
        (10_601, now - 366 * day),
    ];
    let mut picked = pick_newest_uids(&dated, 3);
    picked.sort_unstable();
    assert_eq!(picked, [1, 2, 3]);
}

fn headers(lines: &[&str]) -> Vec<u8> {
    let mut all: Vec<&str> = lines.to_vec();
    all.push("");
    all.join("\r\n").into_bytes()
}

#[test]
fn detect_automated_from_headers_flags_each_bulk_automated_header_signal_and_clears_plain_human_mail()
 {
    let detect = |lines: &[&str]| detect_automated_from_headers(Some(&headers(lines)));
    assert_eq!(
        detect_automated_from_headers(None),
        None,
        "no header data must stay unknown, not 'human'"
    );
    assert_eq!(detect(&[]), Some(false));
    assert_eq!(
        detect(&[
            "From: alice@example.com",
            "Subject: lunch?",
            "Precedence: first-class"
        ]),
        Some(false),
        "a non-bulk Precedence value is not an automation signal"
    );
    assert_eq!(detect(&["Auto-Submitted: no"]), Some(false));

    assert_eq!(
        detect(&["List-Unsubscribe: <mailto:unsub@shop.example>"]),
        Some(true)
    );
    assert_eq!(
        detect(&["List-ID: Orders <orders.shop.example>"]),
        Some(true)
    );
    assert_eq!(
        detect(&["precedence: BULK"]),
        Some(true),
        "Precedence is case-insensitive"
    );
    assert_eq!(detect(&["Precedence: list"]), Some(true));
    assert_eq!(detect(&["Precedence: junk"]), Some(true));
    assert_eq!(detect(&["Auto-Submitted: auto-generated"]), Some(true));
    assert_eq!(detect(&["X-Auto-Response-Suppress: All"]), Some(true));
    assert_eq!(
        detect(&[
            "List-Unsubscribe: <https://shop.example/u?x=1>,",
            "\t<mailto:unsub@shop.example>"
        ]),
        Some(true),
        "folded header continuation lines must still be recognised"
    );
}

#[test]
fn parse_delivered_to_from_headers_extracts_the_account_address_a_message_was_delivered_to() {
    let parse = |lines: &[&str]| parse_delivered_to_from_headers(Some(&headers(lines)));
    assert_eq!(
        parse_delivered_to_from_headers(None),
        None,
        "no header data must stay undefined, not a guess"
    );
    assert_eq!(parse(&[]), None, "no Delivered-To header present");
    assert_eq!(
        parse(&["From: alice@example.com", "Delivered-To: dawid@pm.me"]).as_deref(),
        Some("dawid@pm.me")
    );
    assert_eq!(
        parse(&["Delivered-To: Dawid@Odysseia-Publishing.COM"]).as_deref(),
        Some("dawid@odysseia-publishing.com"),
        "must be lowercased for consistent comparison"
    );
    assert_eq!(
        parse(&[
            "Delivered-To: first-hop@example.com",
            "Delivered-To: dawid@proton.me"
        ])
        .as_deref(),
        Some("first-hop@example.com"),
        "a relayed message's first (topmost) Delivered-To line is the account's own delivery hop"
    );
    assert_eq!(
        parse(&["Delivered-To:", "\t dawid@proton.me"]).as_deref(),
        Some("dawid@proton.me"),
        "folded header continuation lines must still be recognised"
    );
}

#[test]
fn is_likely_authentication_error_and_is_likely_connection_error_classify_errors_correctly() {
    let auth = MailError::failed("Incorrect login credentials.");
    assert!(is_likely_authentication_error(&auth));
    assert!(!is_likely_connection_error(&auth));

    let connection = MailError::imap("connect ECONNREFUSED 127.0.0.1:1143", Some("ECONNREFUSED"));
    assert!(is_likely_connection_error(&connection));
    assert!(!is_likely_authentication_error(&connection));

    let unrelated = MailError::failed("Folder does not exist");
    assert!(!is_likely_authentication_error(&unrelated));
    assert!(!is_likely_connection_error(&unrelated));

    // undefined in the reference: no error text at all.
    assert!(!is_likely_authentication_error(""));
    assert!(!is_likely_connection_error(""));
}

#[test]
fn describe_imap_error_recovers_imapflows_real_failure_reason_from_response_text() {
    let reason =
        "422 POST https://mail-api.proton.me/core/v4/labels: Invalid name (Code=2011, Status=422)";
    let failed = MailError::imap("Command failed", None).with_response_text(Some(reason.into()));
    assert_eq!(
        describe_imap_error(&failed).as_deref(),
        Some(format!("Command failed: {reason}").as_str())
    );

    assert_eq!(
        describe_imap_error(&MailError::failed("Folder does not exist")).as_deref(),
        Some("Folder does not exist")
    );

    let already = MailError::imap("Command failed: Invalid name", None)
        .with_response_text(Some("Invalid name".into()));
    assert_eq!(
        describe_imap_error(&already).as_deref(),
        Some("Command failed: Invalid name")
    );

    assert_eq!(describe_imap_error("just a string"), None);
}

/// mapHeaderValue has no Rust twin: the headers map of a parsed message is where its guarantee lives.
#[test]
fn map_header_value_never_produces_the_literal_string_object_object() {
    let source = [
        "From: Alice <alice@example.com>",
        "To: owner@example.com",
        "Subject: plain-string",
        "Date: Tue, 24 Mar 2026 10:00:00 +0000",
        "Received: from a",
        "Received: from b",
        "DKIM-Signature: v=1; a=rsa-sha256",
        "List-Unsubscribe: <https://example.com/unsub>, <mailto:unsub@example.com>",
        "List-ID: <list.example.com>",
        "MIME-Version: 1.0",
        "Content-Type: text/html; charset=utf-8",
        "",
        "<p>hi</p>",
    ]
    .join("\r\n");
    let parsed = ParsedMail::parse(source.as_bytes()).unwrap();
    let h = &parsed.headers;
    // The reference fixture handed in its own `text`; mailparser's text for this header quotes the name.
    let from = h["from"].as_str().unwrap();
    assert!(
        from.contains("Alice") && from.ends_with("<alice@example.com>"),
        "{from}"
    );
    assert_eq!(h["content-type"], "text/html; charset=utf-8");
    assert!(!h["dkim-signature"].to_string().contains("[object Object]"));
    assert_eq!(h["list"]["unsubscribe"]["url"], "https://example.com/unsub");
    assert!(
        !Value::Object(h.clone())
            .to_string()
            .contains("[object Object]")
    );
    assert_eq!(h["subject"], "plain-string");
    assert_eq!(h["received"], serde_json::json!(["from a", "from b"]));
    assert!(h["date"].is_string());
}

// ---- service paths -----------------------------------------------------------------------------------------------

#[tokio::test]
async fn empty_folder_rejects_inbox_before_making_imap_calls() {
    let bridge = bridge().await;
    let error = service(&bridge).empty_folder("INBOX").await.unwrap_err();
    assert!(
        error
            .message
            .to_lowercase()
            .contains("cannot be used on inbox"),
        "{error:?}"
    );
    assert_eq!(bridge.logins(), 0);
    assert!(bridge.commands().is_empty());
}

/// Reference: toSummary with and without header data. The index fetch carries the headers; a listing does not.
#[tokio::test]
async fn to_summary_carries_the_header_derived_is_automated_verdict_and_leaves_it_undefined_without_header_data()
 {
    let header = |name: &str, value: &str| MessageOptions {
        headers: vec![(name.into(), value.into())],
        ..MessageOptions::default()
    };
    let bridge = bridge_with(vec![(
        "INBOX".into(),
        FakeFolder::new(
            7,
            vec![
                with(1, header("List-Unsubscribe", "<mailto:u@netart.pl>")),
                with(2, header("Precedence", "first-class")),
            ],
        ),
    )])
    .await;
    let service = service(&bridge);
    let indexed = service
        .collect_emails_for_index(SyncEmailsInput {
            folder: Some("INBOX".into()),
            limit_per_folder: Some(50),
            ..SyncEmailsInput::default()
        })
        .await
        .unwrap();
    let verdict = |uid: u32| {
        indexed
            .emails
            .iter()
            .find(|e| e.uid == uid)
            .unwrap()
            .is_automated
    };
    assert_eq!(verdict(1), Some(true));
    assert_eq!(verdict(2), Some(false));

    let listed = service
        .get_emails(&GetEmailsInput {
            folder: Some("INBOX".into()),
            ..GetEmailsInput::default()
        })
        .await
        .unwrap();
    assert!(
        listed.emails.iter().all(|e| e.is_automated.is_none()),
        "a fetch path without headers must not guess"
    );
}

#[tokio::test]
async fn to_summary_does_not_throw_on_an_unparseable_date_header() {
    // The fake Bridge builds the envelope date from INTERNALDATE: the front swaps in a broken one and a missing one.
    fn good(uid: u32) -> chrono::DateTime<chrono::Utc> {
        utc(2026, 3, 24, 10, uid)
    }
    let wire = |uid: u32| {
        format!(
            "ENVELOPE (\"{}\"",
            good(uid).format("%a, %d %b %Y %H:%M:%S GMT")
        )
    };
    let rewrite: Rewrite = Arc::new(move |line: &str| match fetch_uid(line) {
        Some(1) => line.replace(&wire(1), "ENVELOPE (\"Thu, 32 Foo 2024 25:61:00 +9900\""),
        Some(3) => line.replace(&wire(3), "ENVELOPE (NIL"),
        _ => line.to_owned(),
    });
    let rig = rig(
        inbox(vec![
            with(
                1,
                MessageOptions {
                    date: Some(good(1)),
                    ..MessageOptions::default()
                },
            ),
            with(
                2,
                MessageOptions {
                    date: Some(utc(2026, 3, 1, 12, 0)),
                    ..MessageOptions::default()
                },
            ),
            with(
                3,
                MessageOptions {
                    date: Some(good(3)),
                    ..MessageOptions::default()
                },
            ),
        ]),
        rewrite,
    )
    .await;
    let page = rig
        .service
        .get_emails(&GetEmailsInput {
            folder: Some("INBOX".into()),
            ..GetEmailsInput::default()
        })
        .await
        .unwrap();
    let date = |uid: u32| {
        page.emails
            .iter()
            .find(|e| e.uid == uid)
            .unwrap()
            .date
            .clone()
    };
    assert_eq!(date(1), None);
    assert_eq!(
        date(2).as_deref(),
        Some("2026-03-01T12:00:00.000Z"),
        "a real date must still work exactly as before"
    );
    assert_eq!(date(3), None);
}
