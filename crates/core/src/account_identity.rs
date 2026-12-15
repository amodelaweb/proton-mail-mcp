//! PROTONMAIL_DATA_DIR defaults to one path per OS user, not per Proton account. A marker file records which
//! account's data lives in a data directory, so no store opens another account's mail, queue or drafts after the
//! user switches accounts but keeps the directory. The identity is `config.smtp.username`.

use std::fs;
use std::io::Write;
use std::path::Path;

use serde::Serialize;

use crate::file_lock::{FileLockError, with_file_lock};
use crate::helpers::lower_case_address;
use crate::regular_file::{RegularFileError, read_regular_file};

const MARKER_FILENAME: &str = "account.json";

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AccountMarkerFile {
    version: u32,
    account_email: String,
}

#[derive(Debug, thiserror::Error)]
pub enum AccountIdentityError {
    #[error(
        "Data directory \"{data_dir}\" belongs to account \"{on_disk}\", but the server is currently configured for account \"{current}\". Refusing to open this account's data stores under a different account's identity. Set PROTONMAIL_DATA_DIR to a separate directory per account."
    )]
    Mismatch {
        data_dir: String,
        on_disk: String,
        current: String,
    },
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Read(#[from] RegularFileError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Lock(#[from] FileLockError),
}

/// Checks the account marker of `data_dir` against `current_account_email`. No marker yet (a fresh directory, or
/// one from before the marker existed) writes it for the current account; a different account is refused.
pub fn ensure_account_identity_matches(
    data_dir: &Path,
    current_account_email: &str,
) -> Result<(), AccountIdentityError> {
    let current = lower_case_address(Some(current_account_email)).unwrap_or_default();
    let path = data_dir.join(MARKER_FILENAME);
    // Created up front so a fresh data dir gets 0700 before the lock creates it with default permissions.
    create_private_dir(data_dir)?;

    // Under the lock: two first uses racing could otherwise both see "no marker" and both write it.
    with_file_lock(&path, || {
        let existing = match read_regular_file(&path, None) {
            Ok(raw) => Some(serde_json::from_str::<serde_json::Value>(&raw)?),
            Err(error) if error.is_not_found() => None,
            Err(error) => return Err(error.into()),
        };
        if let Some(on_disk) = existing
            .as_ref()
            .and_then(|marker| marker.get("accountEmail"))
            .and_then(serde_json::Value::as_str)
            .filter(|email| !email.is_empty())
            .map(str::to_owned)
        {
            if on_disk != current {
                return Err(AccountIdentityError::Mismatch {
                    data_dir: data_dir.to_string_lossy().into_owned(),
                    on_disk,
                    current,
                });
            }
            return Ok(());
        }
        let marker = AccountMarkerFile {
            version: 1,
            account_email: current.clone(),
        };
        // A temp name unique per call, then rename: the file is never seen half written.
        let temp = data_dir.join(format!(
            "{MARKER_FILENAME}.{}-{}.tmp",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        write_private(&temp, serde_json::to_string_pretty(&marker)?.as_bytes())?;
        fs::rename(&temp, &path)?;
        Ok(())
    })
}

fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)?.write_all(bytes)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn marker(dir: &Path) -> String {
        let raw = fs::read_to_string(dir.join(MARKER_FILENAME)).unwrap();
        serde_json::from_str::<serde_json::Value>(&raw).unwrap()["accountEmail"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    #[test]
    fn first_use_writes_the_marker_and_the_same_account_reopens() {
        let dir = tempfile::tempdir().unwrap();
        ensure_account_identity_matches(dir.path(), "accountA@example.com").unwrap();
        assert_eq!(marker(dir.path()), "accounta@example.com");
        ensure_account_identity_matches(dir.path(), "AccountA@Example.com").unwrap();
    }

    #[test]
    fn a_different_account_is_refused_with_both_names() {
        let dir = tempfile::tempdir().unwrap();
        ensure_account_identity_matches(dir.path(), "accountA@example.com").unwrap();
        let error =
            ensure_account_identity_matches(dir.path(), "accountB@example.com").unwrap_err();
        assert!(matches!(error, AccountIdentityError::Mismatch { .. }));
        let message = error.to_string();
        assert!(
            message.contains("accounta@example.com") && message.contains("accountb@example.com"),
            "{message}"
        );
    }

    #[test]
    fn a_pre_marker_data_dir_gets_a_marker() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("delivery-queue.json"),
            r#"{"version":1,"items":{}}"#,
        )
        .unwrap();
        ensure_account_identity_matches(dir.path(), "upgradedAccount@example.com").unwrap();
        assert_eq!(marker(dir.path()), "upgradedaccount@example.com");
    }

    #[test]
    fn concurrent_first_uses_leave_one_winner() {
        let dir = Arc::new(tempfile::tempdir().unwrap());
        let handles: Vec<_> = (0..10)
            .map(|i| {
                let dir = Arc::clone(&dir);
                let account = if i % 2 == 0 {
                    "accountA@example.com"
                } else {
                    "accountB@example.com"
                };
                std::thread::spawn(move || {
                    (
                        account.to_lowercase(),
                        ensure_account_identity_matches(dir.path(), account),
                    )
                })
            })
            .collect();
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let winner = marker(dir.path());
        for (account, result) in results {
            if account == winner {
                assert!(result.is_ok(), "{result:?}");
            } else {
                match result {
                    Err(AccountIdentityError::Mismatch {
                        on_disk, current, ..
                    }) => {
                        assert_eq!(
                            (on_disk.as_str(), current.as_str()),
                            (winner.as_str(), account.as_str())
                        );
                    }
                    other => panic!("expected a mismatch, got {other:?}"),
                }
            }
        }
    }
}
