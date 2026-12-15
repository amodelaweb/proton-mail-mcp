//! Helpers for the draft, template and event-log store tests.
#![allow(dead_code)]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use pmb_core::types::{ProtonConnectionConfig, ProtonMailConfig, ProtonRuntimeConfig};

pub fn config(dir: &Path, user: &str) -> ProtonMailConfig {
    let connection = |port| ProtonConnectionConfig {
        host: "127.0.0.1".into(),
        port,
        secure: false,
        secure_explicit: None,
        username: user.into(),
        password: "secret".into(),
    };
    ProtonMailConfig {
        smtp: connection(1025),
        imap: connection(1143),
        data_dir: dir.display().to_string(),
        debug: false,
        cache_enabled: true,
        analytics_enabled: true,
        auto_sync: false,
        sync_interval: 5,
        runtime: ProtonRuntimeConfig::default(),
        accounts: vec![],
    }
}

pub fn owner(dir: &Path) -> ProtonMailConfig {
    config(dir, "owner@example.com")
}

/// Makes `path` unreadable; false when that cannot work (running as root).
pub fn make_unreadable(path: &Path) -> bool {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read(path).is_ok() {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
        return false;
    }
    true
}

pub fn make_readable(path: &Path) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

pub fn is_permission_denied(error: &pmb_services::ServiceError) -> bool {
    use pmb_core::regular_file::RegularFileError;
    use pmb_services::ServiceError;
    matches!(error, ServiceError::Read(RegularFileError::Io(e)) | ServiceError::Io(e) if e.kind() == std::io::ErrorKind::PermissionDenied)
}

pub fn files(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}
