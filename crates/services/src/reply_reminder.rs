//! "Tell me if nobody answers this by <date>": a reminder on a message you sent (or any message). It is only a note
//! kept next to the account's other local stores; whether it has been answered is worked out when it is read, from
//! the local index, so there is nothing to keep in step with the mailbox.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::{DateTime, Utc};
use pmb_core::account_identity::ensure_account_identity_matches;
use pmb_core::file_lock::with_file_lock;
use pmb_core::js::{iso_string, utf16_len, utf16_prefix};
use pmb_core::types::ProtonMailConfig;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::{Result, ServiceError};
use crate::store::{clean_orphaned_temp_files, read_json_store, save_json_store};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplyReminderRecord {
    pub id: String,
    /// The message to be answered, as the account's own email id.
    pub email_id: String,
    /// Its Message-ID header: replies are recognised by it.
    pub message_id: String,
    pub subject: String,
    pub to: Vec<String>,
    pub created_at: String,
    pub remind_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canceled: Option<bool>,
    /// When the "due" event was recorded: it is recorded once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due_notified_at: Option<String>,
}

/// The file as read: every key kept, in its place. Items are kept as written; one that does not read as a reminder
/// stays in the file but is not listed.
#[derive(Debug, Clone)]
struct ReminderFile {
    map: Map<String, Value>,
    items: Map<String, Value>,
}

impl Default for ReminderFile {
    fn default() -> Self {
        let mut map = Map::new();
        map.insert("version".into(), Value::from(1));
        map.insert("items".into(), Value::Object(Map::new()));
        Self {
            map,
            items: Map::new(),
        }
    }
}

impl ReminderFile {
    fn into_value(self) -> Value {
        let mut map = self.map;
        map.insert("items".into(), Value::Object(self.items));
        Value::Object(map)
    }
}

/// `{ version: 1, items: {}, ...parsed, items }`: version and items first, the other keys after them in their order;
/// items that are not an object read as none.
pub(crate) fn spread_over_empty_store(
    parsed: Map<String, Value>,
) -> (Map<String, Value>, Map<String, Value>) {
    let mut map = Map::new();
    map.insert("version".into(), Value::from(1));
    map.insert("items".into(), Value::Null);
    let mut items = Map::new();
    for (key, value) in parsed {
        if key == "items" {
            if let Value::Object(found) = value {
                items = found;
            }
        } else {
            map.insert(key, value);
        }
    }
    (map, items)
}

/// JavaScript truthiness of an optional value.
pub(crate) fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|n| n != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(_) => true,
    }
}

fn open(item: &Value) -> bool {
    !truthy(item.get("canceled"))
}

fn view(item: &Value) -> Option<ReplyReminderRecord> {
    serde_json::from_value(item.clone()).ok()
}

#[derive(Debug, Clone)]
pub struct ReminderInput {
    pub email_id: String,
    pub message_id: String,
    pub subject: String,
    pub to: Vec<String>,
    pub remind_at: DateTime<Utc>,
    pub note: Option<String>,
    pub now: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CancelResult {
    pub id: String,
    pub canceled: bool,
}

const MAX_REMINDERS: usize = 500;
const MAX_NOTE_LENGTH: usize = 500;
const SOURCE: &str = "ReplyReminderService";

#[derive(Debug)]
pub struct ReplyReminderService {
    data_dir: PathBuf,
    account_email: String,
    store_path: PathBuf,
    identity_checked: AtomicBool,
}

impl ReplyReminderService {
    pub fn new(config: &ProtonMailConfig) -> Self {
        let data_dir = PathBuf::from(&config.data_dir);
        Self {
            store_path: data_dir.join("reply-reminders.json"),
            data_dir,
            account_email: config.smtp.username.clone(),
            identity_checked: AtomicBool::new(false),
        }
    }

    /// Sets a reminder for the message, or moves the existing one for the same Message-ID to the new date.
    pub fn set(&self, input: ReminderInput) -> Result<ReplyReminderRecord> {
        let now = input.now.unwrap_or_else(Utc::now);
        if input.remind_at <= now {
            return Err(ServiceError::invalid(
                "The reminder date must be in the future.",
            ));
        }
        let note = input
            .note
            .as_deref()
            .map(str::trim)
            .filter(|note| !note.is_empty())
            .map(str::to_owned);
        if note
            .as_deref()
            .is_some_and(|n| utf16_len(n) > MAX_NOTE_LENGTH)
        {
            return Err(ServiceError::invalid(format!(
                "note must be at most {MAX_NOTE_LENGTH} characters."
            )));
        }
        self.locked(|| {
            let mut store = self.load_unlocked()?;
            let existing = store.items.values().find(|item| {
                item.get("messageId").and_then(Value::as_str) == Some(input.message_id.as_str())
                    && open(item)
            });
            let existing_id = existing
                .and_then(|e| e.get("id"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let existing_created = existing
                .and_then(|e| e.get("createdAt"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let open_count = store.items.values().filter(|item| open(item)).count();
            if existing.is_none() && open_count >= MAX_REMINDERS {
                return Err(ServiceError::invalid(format!(
                    "There are already {MAX_REMINDERS} open reminders; cancel some first."
                )));
            }
            let record = ReplyReminderRecord {
                id: existing_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
                email_id: input.email_id,
                message_id: input.message_id,
                subject: utf16_prefix(&input.subject, 300).to_owned(),
                to: input
                    .to
                    .iter()
                    .take(50)
                    .map(|address| utf16_prefix(address, 320).to_owned())
                    .collect(),
                created_at: existing_created.unwrap_or_else(|| iso_string(now)),
                remind_at: iso_string(input.remind_at),
                note,
                canceled: None,
                due_notified_at: None,
            };
            store
                .items
                .insert(record.id.clone(), serde_json::to_value(&record)?);
            save_json_store(&self.store_path, &store.into_value())?;
            Ok(record)
        })
    }

    /// Marks these reminders as announced and returns the ones that were not yet, in one locked step (two server
    /// processes announce a reminder once).
    pub fn take_due(&self, ids: &[String], now: DateTime<Utc>) -> Result<Vec<ReplyReminderRecord>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        self.locked(|| {
            let mut store = self.load_unlocked()?;
            let mut taken = Vec::new();
            let mut changed = false;
            for id in ids {
                let Some(record) = store.items.get_mut(id).and_then(Value::as_object_mut) else {
                    continue;
                };
                if truthy(record.get("canceled")) || truthy(record.get("dueNotifiedAt")) {
                    continue;
                }
                record.insert("dueNotifiedAt".into(), Value::String(iso_string(now)));
                taken.extend(view(&Value::Object(record.clone())));
                changed = true;
            }
            if changed {
                save_json_store(&self.store_path, &store.into_value())?;
            }
            Ok(taken)
        })
    }

    pub fn list(&self) -> Result<Vec<ReplyReminderRecord>> {
        let store = self.locked(|| self.load_unlocked())?;
        let mut items: Vec<_> = store
            .items
            .values()
            .filter(|item| open(item))
            .filter_map(view)
            .collect();
        items.sort_by(|left, right| left.remind_at.cmp(&right.remind_at));
        Ok(items)
    }

    pub fn cancel(&self, id: &str) -> Result<CancelResult> {
        self.locked(|| {
            let mut store = self.load_unlocked()?;
            let canceled = match store.items.get(id) {
                Some(record) if truthy(Some(record)) && open(record) => {
                    // Dropped rather than kept: a cancelled reminder has nothing left worth showing.
                    store.items.shift_remove(id);
                    save_json_store(&self.store_path, &store.into_value())?;
                    true
                }
                _ => false,
            };
            Ok(CancelResult {
                id: id.to_owned(),
                canceled,
            })
        })
    }

    fn locked<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        with_file_lock(&self.store_path, f)
    }

    fn load_unlocked(&self) -> Result<ReminderFile> {
        if !self.identity_checked.load(Ordering::Acquire) {
            ensure_account_identity_matches(&self.data_dir, &self.account_email)?;
            self.identity_checked.store(true, Ordering::Release);
        }
        clean_orphaned_temp_files(&self.store_path, SOURCE);
        // As the reference: unparseable is set aside; `null` cannot be read (an error, the file is left alone); items
        // that are not an object read as none.
        match read_json_store::<Value>(&self.store_path, SOURCE)? {
            None => Ok(ReminderFile::default()),
            Some(Value::Null) => Err(ServiceError::message(
                "reply-reminders.json holds null, not a reminder store",
            )),
            Some(Value::Object(parsed)) => {
                let (map, items) = spread_over_empty_store(parsed);
                Ok(ReminderFile { map, items })
            }
            Some(_) => Ok(ReminderFile::default()),
        }
    }
}
