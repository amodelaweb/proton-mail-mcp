//! Shared by the background-sync, delivery-queue and snooze tests.
#![allow(dead_code, clippy::unwrap_used)]

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use chrono::{Duration, Utc};
use pmb_core::js::iso_string;
use pmb_core::types::{ProtonConnectionConfig, ProtonMailConfig, ProtonRuntimeConfig};

pub fn runtime() -> ProtonRuntimeConfig {
    ProtonRuntimeConfig {
        allow_send: true,
        allow_remote_draft_sync: true,
        auto_sync_folder: Some("INBOX".into()),
        auto_sync_limit_per_folder: 25,
        idle_max_seconds: 30,
        max_inline_bytes: 40960,
        ..ProtonRuntimeConfig::default()
    }
}

pub fn config_for(dir: &Path, user: &str, imap_port: u16, smtp_port: u16) -> ProtonMailConfig {
    let connection = |port| ProtonConnectionConfig {
        host: "127.0.0.1".into(),
        port,
        secure: false,
        secure_explicit: None,
        username: user.into(),
        password: "secret".into(),
    };
    ProtonMailConfig {
        smtp: connection(smtp_port),
        imap: connection(imap_port),
        data_dir: dir.display().to_string(),
        debug: false,
        cache_enabled: true,
        analytics_enabled: true,
        auto_sync: false,
        sync_interval: 5,
        runtime: runtime(),
        accounts: vec![],
    }
}

pub fn config(dir: &Path) -> ProtonMailConfig {
    config_for(dir, "owner@example.com", 1143, 1025)
}

/// An ISO time `ms` from now (negative: in the past).
pub fn in_ms(ms: i64) -> String {
    iso_string(Utc::now() + Duration::milliseconds(ms))
}

pub fn write(dir: &Path, file: &str, value: &serde_json::Value) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join(file), serde_json::to_string_pretty(value).unwrap()).unwrap();
}

pub fn read_json(dir: &Path, file: &str) -> serde_json::Value {
    serde_json::from_str(&std::fs::read_to_string(dir.join(file)).unwrap()).unwrap()
}

/// Makes `dir` unwritable (no new lock or temp file); false when that cannot work (running as root).
#[cfg(unix)]
pub fn make_read_only(dir: &Path) -> bool {
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o500)).unwrap();
    if std::fs::write(dir.join(".probe"), "x").is_ok() {
        let _ = std::fs::remove_file(dir.join(".probe"));
        make_writable(dir);
        return false;
    }
    true
}

#[cfg(unix)]
pub fn make_writable(dir: &Path) {
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
}

/// Windows' read-only attribute does not stop new files in a directory, so the tests that need it skip.
#[cfg(not(unix))]
pub fn make_read_only(_dir: &Path) -> bool {
    false
}

#[cfg(not(unix))]
pub fn make_writable(_dir: &Path) {}

pub fn fixture(store: &str, file: &str) -> String {
    std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(store)
            .join(file),
    )
    .unwrap()
}

pub const DEAD_PID: u32 = 999_999;
