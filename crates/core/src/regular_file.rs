//! Reads a file from the data directory only if it is a regular file within the size cap. A plain read on a FIFO
//! blocks forever, so a planted FIFO would hang the server: the file is opened non-blocking and its type is checked on
//! the opened handle (no race between a check and the open). A missing file is `NotFound`, but a dangling symlink is
//! not: something is there, it just leads nowhere, so callers do not treat it as "no file yet".

use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::path::Path;

pub const DEFAULT_MAX_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum RegularFileError {
    #[error(transparent)]
    Io(#[from] io::Error),
    /// ENOTREG in the reference.
    #[error("{path}: {why}")]
    NotRegular { path: String, why: &'static str },
    /// EFBIG in the reference.
    #[error("{path}: larger than {max_bytes} bytes")]
    TooLarge { path: String, max_bytes: u64 },
}

impl RegularFileError {
    /// True only for a path where nothing exists at all.
    pub fn is_not_found(&self) -> bool {
        matches!(self, Self::Io(error) if error.kind() == io::ErrorKind::NotFound)
    }
}

fn open_nonblocking(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    }
    options.open(path)
}

/// The bytes of `path` (at most `max_bytes`, default 256 MiB).
pub fn read_regular_file_bytes(
    path: &Path,
    max_bytes: Option<u64>,
) -> Result<Vec<u8>, RegularFileError> {
    let max_bytes = max_bytes.unwrap_or(DEFAULT_MAX_BYTES);
    let shown = path.display().to_string();
    let file = match open_nonblocking(path) {
        Ok(file) => file,
        Err(error)
            if error.kind() == io::ErrorKind::NotFound && path.symlink_metadata().is_ok() =>
        {
            return Err(RegularFileError::NotRegular {
                path: shown,
                why: "a symlink to nothing is in the place of this file",
            });
        }
        Err(error) => return Err(error.into()),
    };
    let info = file.metadata()?;
    if !info.is_file() {
        return Err(RegularFileError::NotRegular {
            path: shown,
            why: "not a regular file",
        });
    }
    let too_large = || RegularFileError::TooLarge {
        path: shown.clone(),
        max_bytes,
    };
    if info.len() > max_bytes {
        return Err(too_large());
    }
    let mut data = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut data)?;
    if data.len() as u64 > max_bytes {
        return Err(too_large());
    }
    Ok(data)
}

/// The text of `path`, decoded as UTF-8 (invalid bytes become U+FFFD, as Node's `toString("utf8")` does).
pub fn read_regular_file(path: &Path, max_bytes: Option<u64>) -> Result<String, RegularFileError> {
    read_regular_file_bytes(path, max_bytes).map(|data| String::from_utf8_lossy(&data).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regular_missing_size_cap_and_symlink_to_regular() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        std::fs::write(&a, "hello").unwrap();
        assert_eq!(read_regular_file(&a, None).unwrap(), "hello");
        assert_eq!(read_regular_file_bytes(&a, None).unwrap().len(), 5);
        assert!(
            read_regular_file(&dir.path().join("none"), None)
                .unwrap_err()
                .is_not_found()
        );
        assert!(matches!(
            read_regular_file(&a, Some(3)),
            Err(RegularFileError::TooLarge { .. })
        ));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&a, dir.path().join("ok-link")).unwrap();
            assert_eq!(
                read_regular_file(&dir.path().join("ok-link"), None).unwrap(),
                "hello"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn fifo_directory_dangling_symlink_and_symlink_to_fifo_are_rejected_without_hanging() {
        use std::time::{Duration, Instant};

        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        assert!(
            std::process::Command::new("mkfifo")
                .arg(path("f"))
                .status()
                .unwrap()
                .success()
        );
        std::fs::create_dir(path("d")).unwrap();
        std::os::unix::fs::symlink(path("missing"), path("dangling")).unwrap();
        std::os::unix::fs::symlink(path("f"), path("to-fifo")).unwrap();
        for name in ["f", "d", "dangling", "to-fifo"] {
            let started = Instant::now();
            let error = read_regular_file(&path(name), None).unwrap_err();
            assert!(!error.is_not_found(), "{name}: {error}");
            assert!(
                matches!(error, RegularFileError::NotRegular { .. }),
                "{name}: {error}"
            );
            // A hang is forever; the margin is for a busy machine.
            assert!(started.elapsed() < Duration::from_secs(30), "{name} hung");
        }
    }
}
