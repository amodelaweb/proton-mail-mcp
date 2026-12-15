//! Replaces a file so that a crash or power loss leaves either the old content or the new, never an empty or
//! half-written file: write `<path>.tmp`, fsync it, rename it over `path`, then fsync the directory so the rename is
//! durable. The temp name is the one the stores already clean up after a crash. The file is created owner-only: it
//! holds private mail data.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

// Another process (a second server on the same data directory, a virus scanner on Windows) can hold the target for a
// moment; that passes in milliseconds, so the rename is retried a few times.
const RENAME_ATTEMPTS: u32 = 5;
const RENAME_RETRY_MS: u64 = 50;

/// EPERM, EACCES or EBUSY: the target is held for a moment.
pub(crate) fn is_busy(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::PermissionDenied | io::ErrorKind::ResourceBusy
    )
}

fn rename_with_retry(
    rename: &dyn Fn(&Path, &Path) -> io::Result<()>,
    from: &Path,
    to: &Path,
) -> io::Result<()> {
    let mut attempt = 1;
    loop {
        match rename(from, to) {
            Ok(()) => return Ok(()),
            Err(error) if is_busy(&error) && attempt < RENAME_ATTEMPTS => {
                attempt += 1;
                std::thread::sleep(Duration::from_millis(RENAME_RETRY_MS));
            }
            Err(error) => return Err(error),
        }
    }
}

pub(crate) fn temp_path(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn owner_only_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
}

/// Replaces `path` with `data` atomically and durably.
pub fn write_file_atomic(path: &Path, data: impl AsRef<[u8]>) -> io::Result<()> {
    write_file_atomic_with(path, data.as_ref(), &|from, to| std::fs::rename(from, to))
}

// `rename` is injectable for tests only.
fn write_file_atomic_with(
    path: &Path,
    data: &[u8],
    rename: &dyn Fn(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    let temp = temp_path(path, ".tmp");
    {
        let mut file = owner_only_options().open(&temp)?;
        file.write_all(data)?;
        file.sync_all()?;
    }
    if let Err(error) = rename_with_retry(rename, &temp, path) {
        // e.g. a directory in the place of `path`: do not leave the temp file behind on every attempt.
        let _ = std::fs::remove_file(&temp);
        return Err(error);
    }
    sync_directory(path.parent().unwrap_or(Path::new(".")));
    Ok(())
}

fn sync_directory(directory: &Path) {
    // Directories cannot be opened or flushed on every platform (Windows): the file itself is already flushed.
    let directory = if directory.as_os_str().is_empty() {
        Path::new(".")
    } else {
        directory
    };
    if let Ok(handle) = File::open(directory) {
        let _ = handle.sync_all();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::cell::Cell;

    use super::*;

    fn listing(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn busy(code: rustix::io::Errno) -> io::Error {
        io::Error::from_raw_os_error(code.raw_os_error())
    }

    #[test]
    fn writes_content_leaves_no_temp_file_and_is_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.json");
        write_file_atomic(&path, r#"{"a":1}"#).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), r#"{"a":1}"#);
        assert_eq!(listing(dir.path()), ["store.json"]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn retries_a_rename_that_fails_with_eperm_twice_then_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.json");
        std::fs::write(&path, "old").unwrap();
        let calls = Cell::new(0);
        let flaky = |from: &Path, to: &Path| {
            calls.set(calls.get() + 1);
            if calls.get() <= 2 {
                Err(busy(rustix::io::Errno::PERM))
            } else {
                std::fs::rename(from, to)
            }
        };
        write_file_atomic_with(&path, b"new", &flaky).unwrap();
        assert_eq!(calls.get(), 3);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        assert_eq!(listing(dir.path()), ["store.json"]);
    }

    #[test]
    fn gives_up_after_the_retry_cap_and_removes_the_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.json");
        std::fs::write(&path, "old").unwrap();
        let calls = Cell::new(0);
        let error = write_file_atomic_with(&path, b"new", &|_: &Path, _: &Path| {
            calls.set(calls.get() + 1);
            Err(busy(rustix::io::Errno::BUSY))
        })
        .unwrap_err();
        assert_eq!(
            error.raw_os_error(),
            Some(rustix::io::Errno::BUSY.raw_os_error())
        );
        assert_eq!(calls.get(), 5);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old");
        assert_eq!(listing(dir.path()), ["store.json"]);
    }

    #[test]
    fn does_not_retry_an_error_that_is_not_contention() {
        let dir = tempfile::tempdir().unwrap();
        let calls = Cell::new(0);
        let error = write_file_atomic_with(
            &dir.path().join("store.json"),
            b"x",
            &|_: &Path, _: &Path| {
                calls.set(calls.get() + 1);
                Err(busy(rustix::io::Errno::NOENT))
            },
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn replaces_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.json");
        std::fs::write(&path, "old").unwrap();
        write_file_atomic(&path, "new").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
    }

    #[test]
    fn a_directory_in_the_place_of_the_target_fails_and_leaves_no_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.head");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("inside"), "x").unwrap();
        assert!(write_file_atomic(&path, "new").is_err());
        assert_eq!(listing(dir.path()), ["audit.head"]);
    }
}
