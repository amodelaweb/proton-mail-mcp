//! The process's resident set, checked every minute (ADR-034): a WARN above `WARN_BYTES`, and above `SHED_BYTES` the
//! in-memory caches every account keeps (message summaries, label membership) are dropped. Both refill on use.

use std::sync::Weak;
use std::time::Duration;

use pmb_core::logger::logger;
use pmb_mail::SimpleImapService;
use serde_json::json;

/// What the server should stay under; above it, a WARN.
pub const WARN_BYTES: u64 = 800 << 20;
/// Above it, the caches go: below the 1.5 GB hard cap with room to spare.
pub const SHED_BYTES: u64 = 1200 << 20;
pub const CHECK_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Debug, PartialEq, Eq)]
pub enum Pressure {
    Normal,
    Warn,
    Shed,
}

pub fn pressure(resident: u64) -> Pressure {
    if resident > SHED_BYTES {
        Pressure::Shed
    } else if resident > WARN_BYTES {
        Pressure::Warn
    } else {
        Pressure::Normal
    }
}

/// This process's resident set in bytes: /proc on Linux, `ps` elsewhere. `None` when neither answers.
pub fn resident_bytes() -> Option<u64> {
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        return status
            .lines()
            .find_map(|line| line.strip_prefix("VmRSS:"))
            .and_then(|rest| {
                rest.trim()
                    .trim_end_matches("kB")
                    .trim()
                    .parse::<u64>()
                    .ok()
            })
            .map(|kb| kb * 1024);
    }
    let out = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<u64>()
        .ok()
        .map(|kb| kb * 1024)
}

/// One check: what the resident set calls for, done. Returns what was found.
pub fn check(accounts: &[Weak<SimpleImapService>], resident: u64) -> Pressure {
    let level = pressure(resident);
    let mb = resident >> 20;
    match level {
        Pressure::Normal => {}
        Pressure::Warn => logger().warn(
            "Memory above target",
            "MemoryGuard",
            Some(json!({ "residentMb": mb, "targetMb": WARN_BYTES >> 20 })),
        ),
        Pressure::Shed => {
            let dropped: usize = accounts
                .iter()
                .filter_map(Weak::upgrade)
                .map(|imap| imap.drop_memory_caches())
                .sum();
            logger().warn(
                "Memory high: in-memory caches dropped",
                "MemoryGuard",
                Some(json!({ "residentMb": mb, "limitMb": SHED_BYTES >> 20, "droppedEntries": dropped })),
            );
        }
    }
    level
}

/// Checks every `CHECK_INTERVAL` until every account is gone.
pub fn start(accounts: Vec<Weak<SimpleImapService>>) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(CHECK_INTERVAL).await;
            if accounts.iter().all(|a| a.strong_count() == 0) {
                break;
            }
            if let Some(resident) = resident_bytes() {
                check(&accounts, resident);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_follow_the_thresholds() {
        assert_eq!(pressure(100 << 20), Pressure::Normal);
        assert_eq!(pressure(WARN_BYTES), Pressure::Normal);
        assert_eq!(pressure(WARN_BYTES + 1), Pressure::Warn);
        assert_eq!(pressure(SHED_BYTES + 1), Pressure::Shed);
    }

    #[test]
    fn the_resident_set_is_read() {
        let resident = resident_bytes().unwrap();
        assert!(resident > 1 << 20, "{resident}");
    }
}
