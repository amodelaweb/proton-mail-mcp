//! What a user would otherwise find out by noticing that the answers are old: each problem names itself and what to
//! do about it. Read from the state the server already keeps; it checks nothing on the network.

use serde::{Deserialize, Serialize};

use crate::dates::parse_js_date;
use crate::types::{BackgroundSyncStatus, FailureKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthCode {
    AuthenticationFailed,
    BridgeUnreachable,
    SyncStalled,
    IndexStale,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthProblem {
    pub code: HealthCode,
    pub message: String,
    pub fix: String,
}

fn problem(code: HealthCode, message: impl Into<String>, fix: &str) -> HealthProblem {
    HealthProblem {
        code,
        message: message.into(),
        fix: fix.to_owned(),
    }
}

/// `now` is milliseconds since the epoch.
pub fn health_problems(
    sync: &BackgroundSyncStatus,
    is_stale: bool,
    stored_message_count: u64,
    now: i64,
) -> Vec<HealthProblem> {
    if !sync.enabled {
        return Vec::new();
    }
    let mut problems = Vec::new();
    // An instance without the sync lease does not run the sync, so it cannot say why the sync fails; the index check
    // below still applies, because the index is shared.
    let syncs_here = sync.leader != Some(false);
    match sync.last_failure_kind {
        Some(FailureKind::Auth) if syncs_here => problems.push(problem(
            HealthCode::AuthenticationFailed,
            "Background sync cannot log in to Bridge.",
            "The Bridge password probably changed (for example after signing in to Bridge again). Copy the current one from the Bridge app into PROTONMAIL_PASSWORD.",
        )),
        Some(FailureKind::Transient) if syncs_here => problems.push(problem(
            HealthCode::BridgeUnreachable,
            format!("Background sync is failing: {}.", sync.last_failure_message.as_deref().unwrap_or("Bridge did not answer")),
            "Check that the Bridge app is running and that the ports match its settings.",
        )),
        _ => {}
    }
    let last_success = sync
        .last_success_at
        .as_deref()
        .and_then(parse_js_date)
        .map(|at| at.timestamp_millis());
    let window = 3 * i64::from(sync.interval_minutes.max(1)) * 60_000;
    if syncs_here
        && sync.last_run_at.as_deref().is_some_and(|at| !at.is_empty())
        && last_success.is_some_and(|at| now - at > window)
        && problems.is_empty()
    {
        problems.push(problem(
            HealthCode::SyncStalled,
            "Background sync has not completed for a while.",
            "Run run_background_sync, or doctor on the command line, to see why.",
        ));
    }
    if is_stale && stored_message_count > 0 && problems.is_empty() {
        problems.push(problem(
            HealthCode::IndexStale,
            "The local index is older than expected, so indexed searches may be out of date.",
            "Run sync_emails, or check that background sync is enabled.",
        ));
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> BackgroundSyncStatus {
        BackgroundSyncStatus {
            enabled: true,
            interval_minutes: 5,
            ..Default::default()
        }
    }

    fn now() -> i64 {
        parse_js_date("2026-10-18T12:00:00Z")
            .unwrap()
            .timestamp_millis()
    }

    fn codes(sync: &BackgroundSyncStatus, stale: bool, count: u64) -> Vec<HealthCode> {
        health_problems(sync, stale, count, now())
            .into_iter()
            .map(|p| p.code)
            .collect()
    }

    #[test]
    fn a_healthy_or_disabled_sync_reports_no_problem() {
        let healthy = BackgroundSyncStatus {
            last_run_at: Some("2026-10-18T11:58:00Z".into()),
            last_success_at: Some("2026-10-18T11:58:00Z".into()),
            ..base()
        };
        assert!(codes(&healthy, false, 10).is_empty());
        let auth = Some(FailureKind::Auth);
        assert!(
            codes(
                &BackgroundSyncStatus {
                    enabled: false,
                    last_failure_kind: auth,
                    ..base()
                },
                false,
                10
            )
            .is_empty()
        );
        assert!(
            codes(
                &BackgroundSyncStatus {
                    leader: Some(false),
                    last_failure_kind: auth,
                    ..base()
                },
                false,
                10
            )
            .is_empty()
        );
        assert_eq!(
            codes(
                &BackgroundSyncStatus {
                    leader: Some(false),
                    ..base()
                },
                true,
                3
            ),
            [HealthCode::IndexStale]
        );
    }

    #[test]
    fn each_failure_is_named_with_what_to_do() {
        let auth = BackgroundSyncStatus {
            last_failure_kind: Some(FailureKind::Auth),
            ..base()
        };
        assert_eq!(codes(&auth, false, 10), [HealthCode::AuthenticationFailed]);
        let down = BackgroundSyncStatus {
            last_failure_kind: Some(FailureKind::Transient),
            last_failure_message: Some("ECONNREFUSED".into()),
            ..base()
        };
        let problems = health_problems(&down, false, 10, now());
        assert_eq!(problems[0].code, HealthCode::BridgeUnreachable);
        assert!(problems[0].message.contains("ECONNREFUSED"));
        let stalled = BackgroundSyncStatus {
            last_run_at: Some("2026-10-18T11:00:00Z".into()),
            last_success_at: Some("2026-10-18T10:00:00Z".into()),
            ..base()
        };
        assert_eq!(codes(&stalled, false, 10), [HealthCode::SyncStalled]);
        assert_eq!(codes(&base(), true, 3), [HealthCode::IndexStale]);
    }
}
