//! The load/save pattern every JSON store in the data directory shares.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use pmb_core::account_identity::ensure_account_identity_matches;
use pmb_core::atomic_write::write_file_atomic;
use pmb_core::corrupt_store::set_aside_corrupt_store;
use pmb_core::file_lock::with_file_lock;
use pmb_core::logger::logger;
use pmb_core::own_record::own_record;
use pmb_core::regular_file::read_regular_file;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

use crate::error::Result;

/// The parsed store at `path`; `None` when there is no file yet or it was unparseable (then it is set aside as
/// `<file>.corrupt`). Any other read error is returned: starting empty would let the next save destroy the data.
pub(crate) fn read_json_store<T: DeserializeOwned>(path: &Path, source: &str) -> Result<Option<T>> {
    let raw = match read_regular_file(path, None) {
        Ok(raw) => raw,
        Err(error) if error.is_not_found() => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    match serde_json::from_str(&raw) {
        Ok(parsed) => Ok(Some(parsed)),
        Err(error) => {
            set_aside_corrupt_store(path, error.into(), source)?;
            Ok(None)
        }
    }
}

/// Removes `<file>*.tmp` left next to `path` by a crash mid-write.
pub(crate) fn clean_orphaned_temp_files(path: &Path, source: &str) {
    let (Some(dir), Some(base)) = (path.parent(), path.file_name().and_then(|n| n.to_str())) else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(base)
            && name.ends_with(".tmp")
            && let Err(error) = std::fs::remove_file(entry.path())
        {
            logger().warn(
                &format!("Failed to remove orphaned temp file: {name}"),
                source,
                Some(pmb_core::logger::error_data(&error)),
            );
        }
    }
}

/// Creates the parent directory (0700) and writes `value` as two-space-indented JSON, atomically.
pub(crate) fn save_json_store<T: Serialize + ?Sized>(path: &Path, value: &T) -> Result<()> {
    if let Some(dir) = path.parent() {
        create_private_dir(dir)?;
    }
    write_file_atomic(path, serde_json::to_string_pretty(value)?)?;
    Ok(())
}

pub(crate) fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

/// `{version, items}` stores (`delivery-queue.json`, `snoozed.json`), read as `{ ...createEmptyStore(), ...parsed }`:
/// `version` and `items` first, then any other key the file had. Records stay raw JSON and are changed field by field,
/// so keys this version does not know survive a rewrite in place.
pub(crate) struct Items {
    version: Value,
    pub(crate) items: Map<String, Value>,
    rest: Map<String, Value>,
}

impl Items {
    fn empty() -> Self {
        Self {
            version: json!(1),
            items: Map::new(),
            rest: Map::new(),
        }
    }

    /// The record `id`; `None` when absent or not a record this version can read.
    pub(crate) fn record<T: DeserializeOwned>(&self, id: &str) -> Option<T> {
        own_record(&self.items, id).and_then(|value| serde_json::from_value(value.clone()).ok())
    }

    /// Every readable record, in file order.
    pub(crate) fn records<T: DeserializeOwned>(&self) -> Vec<T> {
        self.items
            .values()
            .filter_map(|value| serde_json::from_value(value.clone()).ok())
            .collect()
    }

    /// Every readable record with its key, in file order.
    pub(crate) fn keyed<T: DeserializeOwned>(&self) -> Vec<(String, T)> {
        self.items
            .iter()
            .filter_map(|(key, value)| {
                Some((key.clone(), serde_json::from_value(value.clone()).ok()?))
            })
            .collect()
    }

    pub(crate) fn insert<T: Serialize>(&mut self, id: &str, record: &T) -> Result<()> {
        self.items
            .insert(id.to_owned(), serde_json::to_value(record)?);
        Ok(())
    }

    pub(crate) fn set(&mut self, id: &str, key: &str, value: Value) {
        if let Some(Value::Object(record)) = self.items.get_mut(id) {
            record.insert(key.to_owned(), value);
        }
    }

    pub(crate) fn remove(&mut self, id: &str) {
        self.items.shift_remove(id);
    }

    fn to_json(&self) -> Value {
        let mut out = Map::new();
        out.insert("version".into(), self.version.clone());
        out.insert("items".into(), Value::Object(self.items.clone()));
        for (key, value) in &self.rest {
            out.insert(key.clone(), value.clone());
        }
        Value::Object(out)
    }
}

/// One `{version, items}` store file of an account's data directory: always read from disk under the file lock, so
/// another server process (or the CLI) on the same directory is never invisible and never overwritten from a stale
/// copy.
pub(crate) struct ItemsFile {
    path: PathBuf,
    data_dir: PathBuf,
    account_email: String,
    source: &'static str,
    identity_checked: AtomicBool,
}

impl ItemsFile {
    pub(crate) fn new(
        data_dir: &str,
        file_name: &str,
        account_email: &str,
        source: &'static str,
    ) -> Self {
        let data_dir = PathBuf::from(data_dir);
        Self {
            path: data_dir.join(file_name),
            data_dir,
            account_email: account_email.to_owned(),
            source,
            identity_checked: AtomicBool::new(false),
        }
    }

    /// Runs `f` on the current contents under the file lock. `f` saves what it changed with [`ItemsFile::save`].
    pub(crate) fn locked<T>(&self, f: impl FnOnce(&mut Items) -> Result<T>) -> Result<T> {
        with_file_lock(&self.path, || {
            let mut items = self.load_unlocked()?;
            f(&mut items)
        })
    }

    pub(crate) fn load(&self) -> Result<Items> {
        with_file_lock(&self.path, || self.load_unlocked())
    }

    fn load_unlocked(&self) -> Result<Items> {
        // Refuses a data directory that belongs to another account. Checked once per instance; a mismatch is never
        // remembered as fine.
        if !self.identity_checked.load(Ordering::Acquire) {
            ensure_account_identity_matches(&self.data_dir, &self.account_email)?;
            self.identity_checked.store(true, Ordering::Release);
        }
        clean_orphaned_temp_files(&self.path, self.source);
        let mut items = Items::empty();
        if let Some(Value::Object(parsed)) = read_json_store::<Value>(&self.path, self.source)? {
            for (key, value) in parsed {
                match key.as_str() {
                    "version" => items.version = value,
                    "items" => {
                        if let Value::Object(map) = value {
                            items.items = map;
                        }
                    }
                    _ => {
                        items.rest.insert(key, value);
                    }
                }
            }
        }
        Ok(items)
    }

    pub(crate) fn save(&self, items: &Items) -> Result<()> {
        save_json_store(&self.path, &items.to_json())
    }
}

/// Runs blocking store work off the async runtime.
pub(crate) async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|error| crate::error::ServiceError::message(error.to_string()))?
}
