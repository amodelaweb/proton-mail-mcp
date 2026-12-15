//! What a JSON store does when reading it failed with something other than "file does not exist".
//!
//! Only unparseable content means the file is unusable: it is kept as `<file>.corrupt` (never over an earlier
//! backup) so it can be recovered by hand, and the caller starts an empty store. Any other error (EACCES, EIO,
//! EMFILE...) says nothing about what the file holds, and starting empty would let the next save overwrite the real
//! data, so it is returned. The same goes for a failed backup: the unreadable file is the only copy left.

use std::io;
use std::path::Path;

use serde_json::json;

use crate::js::now_iso;
use crate::logger::logger;

/// Reading a JSON store failed: the read itself, or the parse.
#[derive(Debug, thiserror::Error)]
pub enum StoreLoadError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

pub fn is_file_not_found(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound
}

/// Backs up the unparseable store at `path` and returns Ok (start empty), or returns the error to raise.
pub fn set_aside_corrupt_store(
    path: &Path,
    error: StoreLoadError,
    source: &str,
) -> Result<(), StoreLoadError> {
    let parse_error = match error {
        StoreLoadError::Json(parse) if !parse.is_io() => parse,
        other => return Err(other),
    };
    let shown = path.display();
    let mut backup = format!("{shown}.corrupt");
    if Path::new(&backup).exists() {
        backup = format!("{shown}.corrupt-{}", now_iso().replace([':', '.'], "-"));
    }
    if let Err(backup_error) = std::fs::copy(path, &backup) {
        logger().error(
            &format!("Could not back up the unreadable {shown}; leaving it untouched"),
            source,
            Some(json!({ "parseError": parse_error.to_string(), "backupError": backup_error.to_string() })),
        );
        return Err(backup_error.into());
    }
    logger().error(
        &format!("Unreadable {shown} backed up to {backup} — starting with an empty store"),
        source,
        Some(json!({ "name": "SyntaxError", "message": parse_error.to_string() })),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_error() -> StoreLoadError {
        serde_json::from_str::<serde_json::Value>("{oops")
            .unwrap_err()
            .into()
    }

    #[test]
    fn rethrows_anything_that_is_not_a_parse_error() {
        for kind in [io::ErrorKind::PermissionDenied, io::ErrorKind::Other] {
            let error = set_aside_corrupt_store(
                Path::new("/nonexistent/file.json"),
                io::Error::from(kind).into(),
                "test",
            );
            assert!(matches!(error, Err(StoreLoadError::Io(e)) if e.kind() == kind));
        }
    }

    #[test]
    fn fails_instead_of_carrying_on_when_the_backup_cannot_be_written() {
        let dir = tempfile::tempdir().unwrap();
        let error =
            set_aside_corrupt_store(&dir.path().join("missing.json"), parse_error(), "test");
        assert!(matches!(error, Err(StoreLoadError::Io(e)) if e.kind() == io::ErrorKind::NotFound));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn keeps_the_content_in_the_backup_and_never_overwrites_an_earlier_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.json");
        std::fs::write(&path, "{oops").unwrap();
        set_aside_corrupt_store(&path, parse_error(), "test").unwrap();
        let first = dir.path().join("x.json.corrupt");
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "{oops");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{oops",
            "the original is left in place"
        );
        std::fs::write(&path, "{second").unwrap();
        set_aside_corrupt_store(&path, parse_error(), "test").unwrap();
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "{oops");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 3);
    }
}
