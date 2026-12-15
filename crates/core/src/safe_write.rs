//! Writes decrypted mail content to a path without ever following a symbolic link at the final component: the bytes
//! go to a new, exclusively created, owner-only file next to it, which is then renamed over the path. A rename replaces
//! a link instead of writing through it, so a link planted at the path (dangling or not) cannot send the write
//! elsewhere.

use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::Path;
use std::time::Duration;

use crate::atomic_write::{is_busy, temp_path};

// Windows refuses to replace a file another program has open, and antivirus scanners and search indexers hold
// short-lived handles too, so the rename is tried again for about two seconds before giving up.
const RETRY_DELAYS_MS: [u64; 8] = [10, 20, 40, 80, 160, 320, 640, 730];

#[derive(Debug, thiserror::Error)]
pub enum SafeWriteError {
    #[error(transparent)]
    Io(#[from] io::Error),
    /// Names the destination, not the temp file, and keeps the system error as the source.
    #[error(
        "Could not replace {path}: it may be open in another program, read-only, or a directory ({code}). The existing file was left unchanged; close the program using it and try again."
    )]
    Locked {
        path: String,
        code: String,
        source: io::Error,
    },
}

/// The Node-style code of a "locked" error (EPERM, EBUSY, EACCES).
fn locked_code(error: &io::Error) -> String {
    #[cfg(unix)]
    if let Some(raw) = error.raw_os_error() {
        use rustix::io::Errno;
        for (errno, name) in [
            (Errno::PERM, "EPERM"),
            (Errno::BUSY, "EBUSY"),
            (Errno::ACCESS, "EACCES"),
        ] {
            if raw == errno.raw_os_error() {
                return name.to_owned();
            }
        }
    }
    format!("{:?}", error.kind())
}

/// Hooks for tests: the rename, the sleep between attempts and whether a locked rename is retried.
struct Deps<'a> {
    rename: &'a dyn Fn(&Path, &Path) -> io::Result<()>,
    sleep: &'a dyn Fn(u64),
    /// On by default on Windows only (elsewhere those codes are real permission errors).
    retry: bool,
}

/// Writes `data` to `path` through an exclusively created temp file renamed over it.
pub fn write_file_no_follow(path: &Path, data: &[u8]) -> Result<(), SafeWriteError> {
    write_with(
        path,
        data,
        &Deps {
            rename: &|from, to| std::fs::rename(from, to),
            sleep: &|ms| std::thread::sleep(Duration::from_millis(ms)),
            retry: cfg!(windows),
        },
    )
}

fn write_with(path: &Path, data: &[u8], deps: &Deps<'_>) -> Result<(), SafeWriteError> {
    let random = uuid::Uuid::new_v4().simple().to_string();
    let temp = temp_path(path, &format!(".{}.tmp", &random[..12]));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temp)?;
    if let Err(error) = file.write_all(data) {
        drop(file);
        let _ = std::fs::remove_file(&temp);
        return Err(error.into());
    }
    drop(file);
    let mut attempt = 0;
    loop {
        match (deps.rename)(&temp, path) {
            Ok(()) => return Ok(()),
            Err(error) => {
                let locked = is_busy(&error);
                if deps.retry && locked && attempt < RETRY_DELAYS_MS.len() {
                    (deps.sleep)(RETRY_DELAYS_MS[attempt]);
                    attempt += 1;
                    continue;
                }
                let _ = std::fs::remove_file(&temp);
                if !deps.retry || !locked {
                    return Err(error.into());
                }
                return Err(SafeWriteError::Locked {
                    path: path.display().to_string(),
                    code: locked_code(&error),
                    source: error,
                });
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::cell::{Cell, RefCell};

    use rustix::io::Errno;

    use super::*;

    fn listing(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn locked(errno: Errno) -> io::Error {
        io::Error::from_raw_os_error(errno.raw_os_error())
    }

    #[test]
    fn a_dangling_symlink_at_the_target_is_replaced_not_written_through() {
        let root = tempfile::tempdir().unwrap();
        let planted = root.path().join("created-by-the-write");
        let target = root.path().join("offer.pdf");
        std::os::unix::fs::symlink(&planted, &target).unwrap();
        write_file_no_follow(&target, b"private").unwrap();
        assert!(
            !planted.exists(),
            "nothing was created where the link pointed"
        );
        assert!(
            !std::fs::symlink_metadata(&target)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "private");
    }

    #[test]
    fn an_existing_destination_is_replaced_owner_only_without_a_temp_file_left() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("x.txt");
        std::fs::write(&target, "old").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_file_no_follow(&target, b"fresh").unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "fresh");
        assert_eq!(
            std::fs::symlink_metadata(&target)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(listing(dir.path()), ["x.txt"]);
    }

    #[test]
    fn a_destination_locked_for_a_moment_is_replaced_on_a_later_try() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("existing.png");
        std::fs::write(&target, "old").unwrap();
        let delays = RefCell::new(Vec::new());
        let calls = Cell::new(0);
        let deps = Deps {
            retry: true,
            sleep: &|ms| delays.borrow_mut().push(ms),
            rename: &|from, to| {
                calls.set(calls.get() + 1);
                match calls.get() {
                    1 => Err(locked(Errno::PERM)),
                    2 => Err(locked(Errno::BUSY)),
                    3 => Err(locked(Errno::ACCESS)),
                    _ => std::fs::rename(from, to),
                }
            },
        };
        write_with(&target, b"fresh", &deps).unwrap();
        assert_eq!(calls.get(), 4);
        assert_eq!(*delays.borrow(), [10, 20, 40], "the wait grows");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "fresh");
        assert_eq!(
            listing(dir.path()),
            ["existing.png"],
            "no temp file is left"
        );
    }

    #[test]
    fn a_destination_that_stays_locked_gives_a_clear_error_naming_it() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("existing.png");
        std::fs::write(&target, "old").unwrap();
        let delays = RefCell::new(Vec::new());
        let calls = Cell::new(0);
        let deps = Deps {
            retry: true,
            sleep: &|ms| delays.borrow_mut().push(ms),
            rename: &|_, _| {
                calls.set(calls.get() + 1);
                Err(locked(Errno::PERM))
            },
        };
        let failure = write_with(&target, b"fresh", &deps).unwrap_err();
        let message = failure.to_string();
        assert!(
            message.contains(
                "existing.png: it may be open in another program, read-only, or a directory (EPERM)"
            ),
            "{message}"
        );
        // The temp directory itself is named ".tmpXXXX"; only the file name after it matters.
        let after_dir = message.replace(&dir.path().display().to_string(), "");
        assert!(!after_dir.contains(".tmp"), "the temp file is not named");
        let SafeWriteError::Locked { code, source, .. } = &failure else {
            panic!("{failure:?}")
        };
        assert_eq!(code, "EPERM");
        assert_eq!(source.raw_os_error(), Some(Errno::PERM.raw_os_error()));
        let delays = delays.borrow();
        assert!(
            delays.len() >= 5 && delays.iter().sum::<u64>() <= 2000,
            "a bounded wait of about two seconds"
        );
        assert_eq!(calls.get(), delays.len() + 1);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "old");
        assert_eq!(
            listing(dir.path()),
            ["existing.png"],
            "the temp file is removed"
        );
    }

    #[test]
    fn without_the_retry_a_refused_rename_fails_at_once_with_the_original_error() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("existing.png");
        std::fs::write(&target, "old").unwrap();
        let calls = Cell::new(0);
        let deps = Deps {
            retry: false,
            sleep: &|_| {},
            rename: &|_, _| {
                calls.set(calls.get() + 1);
                Err(locked(Errno::ACCESS))
            },
        };
        let failure = write_with(&target, b"fresh", &deps).unwrap_err();
        assert!(
            matches!(&failure, SafeWriteError::Io(e) if e.raw_os_error() == Some(Errno::ACCESS.raw_os_error()))
        );
        assert_eq!(calls.get(), 1);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "old");
    }
}
