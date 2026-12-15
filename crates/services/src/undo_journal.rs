//! What a bulk operation did, written down before it runs so `undo_plan` can put it back (`undo-journals.json`): where
//! each message was, its flags and labels, and once finished what happened to each. Only reversible changes are
//! undoable; a permanent delete or a forward is recorded as such.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use pmb_core::dates::parse_js_date;
use pmb_core::file_lock::with_file_lock;
use pmb_core::js::{iso_from_millis, iso_string};
use pmb_core::logger::logger;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::{Result, ServiceError};
use crate::store::{create_private_dir, read_json_store};

const SOURCE: &str = "UndoJournalService";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UndoTool {
    BulkMove,
    BulkUpdateFlags,
    BulkDelete,
    ApplyRules,
    FileEmails,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MovedTo {
    pub folder: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email_id: Option<String>,
    /// Keys this version does not know, kept as they were.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JournalItem {
    /// Id of the message before the operation.
    pub email_id: String,
    pub folder: String,
    /// The Message-ID header: finds the message again when a move gave it a new UID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flags_before: Option<Vec<String>>,
    /// Set when the operation finished; absent: the outcome is unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moved_to: Option<MovedTo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flags_added: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flags_removed: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub labels_added: Option<Vec<String>>,
    /// Labels the operation took off (file_emails); undo puts them back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub labels_removed: Option<Vec<String>>,
    /// What was done to this message and cannot be put back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub irreversible: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undone: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undo_error: Option<String>,
    /// Keys this version does not know, kept as they were.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JournalStatus {
    Pending,
    Done,
    Undoing,
    Undone,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UndoJournal {
    pub id: String,
    pub tool: UndoTool,
    pub created_at: String,
    pub status: JournalStatus,
    pub items: Vec<JournalItem>,
    /// Set when the whole operation cannot be undone (a permanent delete).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub irreversible: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undo_started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undone_at: Option<String>,
    /// Keys this version does not know, kept as they were.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct UndoState {
    /// Raw, so a journal this version cannot read (a field of the wrong type) is kept as it is.
    #[serde(default)]
    journals: Vec<Value>,
}

impl UndoState {
    fn position(&self, id: &str) -> Option<usize> {
        self.journals
            .iter()
            .position(|journal| journal.get("id").and_then(Value::as_str) == Some(id))
    }

    fn journal(&self, index: usize) -> Result<UndoJournal> {
        Ok(serde_json::from_value(self.journals[index].clone())?)
    }

    fn put(&mut self, index: usize, journal: &UndoJournal) -> Result<()> {
        self.journals[index] = serde_json::to_value(journal)?;
        Ok(())
    }
}

pub const DEFAULT_UNDO_TTL_MS: i64 = 7 * 24 * 60 * 60 * 1000;
pub const MAX_UNDO_JOURNALS: usize = 100;
// An undo "running" this long was cut short (the process stopped): it may be claimed again.
const STALE_UNDO_MS: i64 = 5 * 60 * 1000;

fn non_empty(list: Option<&Vec<String>>) -> bool {
    list.is_some_and(|list| !list.is_empty())
}

/// Whether undo has something to put back for this item.
pub fn is_reversible(item: &JournalItem) -> bool {
    item.ok == Some(true)
        && item.undone != Some(true)
        && (item.moved_to.is_some()
            || non_empty(item.flags_added.as_ref())
            || non_empty(item.flags_removed.as_ref())
            || non_empty(item.labels_added.as_ref())
            || non_empty(item.labels_removed.as_ref()))
}

fn millis(text: &str) -> Option<i64> {
    parse_js_date(text).map(|time| time.timestamp_millis())
}

pub struct UndoJournalService {
    store_path: PathBuf,
    pub ttl_ms: i64,
}

impl UndoJournalService {
    pub fn new(data_dir: impl AsRef<Path>, ttl_ms: Option<i64>) -> Self {
        Self {
            store_path: data_dir.as_ref().join("undo-journals.json"),
            ttl_ms: ttl_ms.unwrap_or(DEFAULT_UNDO_TTL_MS),
        }
    }

    /// `None` when `createdAt` is not a date (JS throws a RangeError there).
    pub fn expires_at(&self, journal: &UndoJournal) -> Option<String> {
        iso_from_millis(millis(&journal.created_at)? + self.ttl_ms)
    }

    pub fn is_expired(&self, journal: &UndoJournal, now_ms: i64) -> bool {
        millis(&journal.created_at).is_some_and(|created| now_ms > created + self.ttl_ms)
    }

    fn ttl_days(&self) -> i64 {
        (self.ttl_ms as f64 / 86_400_000.0).round() as i64
    }

    /// Stored before the operation runs. Expired journals are dropped, and the oldest beyond the cap.
    pub fn begin(
        &self,
        tool: UndoTool,
        items: Vec<JournalItem>,
        irreversible: Option<String>,
        now: DateTime<Utc>,
    ) -> Result<UndoJournal> {
        self.with_lock(|| {
            let mut state = self.load()?;
            let id = uuid::Uuid::new_v4().simple().to_string();
            let journal = UndoJournal {
                id: format!("undo-{}", &id[..8]),
                tool,
                created_at: iso_string(now),
                status: JournalStatus::Pending,
                items,
                irreversible: irreversible.filter(|text| !text.is_empty()),
                undo_started_at: None,
                undone_at: None,
                extra: Map::new(),
            };
            let now_ms = now.timestamp_millis();
            state.journals.retain(|entry| {
                !entry
                    .get("createdAt")
                    .and_then(Value::as_str)
                    .and_then(millis)
                    .is_some_and(|created| now_ms > created + self.ttl_ms)
            });
            state.journals.push(serde_json::to_value(&journal)?);
            let excess = state.journals.len().saturating_sub(MAX_UNDO_JOURNALS);
            state.journals.drain(..excess);
            self.save(&state)?;
            Ok(journal)
        })
    }

    pub fn complete(&self, id: &str, items: Vec<JournalItem>) -> Result<UndoJournal> {
        self.update(id, |journal| {
            journal.items = items;
            journal.status = JournalStatus::Done;
        })
    }

    pub fn get(&self, id: &str) -> Result<Option<UndoJournal>> {
        let state = self.load()?;
        state
            .position(id)
            .map(|index| state.journal(index))
            .transpose()
    }

    /// The journals this version can read; one with a field of the wrong type is logged and left out.
    pub fn list(&self) -> Result<Vec<UndoJournal>> {
        let state = self.load()?;
        Ok((0..state.journals.len())
            .filter_map(|index| match state.journal(index) {
                Ok(journal) => Some(journal),
                Err(error) => {
                    logger().warn(
                        "Skipping an unreadable undo journal",
                        SOURCE,
                        Some(serde_json::json!({ "error": error.to_string() })),
                    );
                    None
                }
            })
            .collect())
    }

    /// done (or a stale undoing) -> undoing, in one locked step: a retry of the same undo must not run it twice.
    pub fn begin_undo(&self, id: &str, now: DateTime<Utc>) -> Result<UndoJournal> {
        self.with_lock(|| {
            let mut state = self.load()?;
            let days = self.ttl_days();
            let now_ms = now.timestamp_millis();
            let expired = |journal: &UndoJournal| self.is_expired(journal, now_ms);
            let expires_at = |journal: &UndoJournal| self.expires_at(journal).unwrap_or_default();
            let Some(index) = state.position(id) else {
                return Err(ServiceError::message(format!(
                    "No undo journal {id}. Journals are kept for {days} days."
                )));
            };
            let mut journal = state.journal(index)?;
            let journal = &mut journal;
            if let Some(why) = &journal.irreversible {
                return Err(ServiceError::message(format!(
                    "{id} cannot be undone: {why}."
                )));
            }
            if expired(journal) {
                return Err(ServiceError::message(format!(
                    "Undo journal {id} expired at {}: undo data is kept for {days} days.",
                    expires_at(journal)
                )));
            }
            match journal.status {
                JournalStatus::Pending => {
                    return Err(ServiceError::message(format!(
                        "{id} was never finished (the server stopped while the operation ran), so what it did is not known and it cannot be undone safely. Check the folders."
                    )));
                }
                JournalStatus::Undone => {
                    return Err(ServiceError::message(format!("{id} was already undone.")));
                }
                JournalStatus::Undoing => {
                    let started = journal
                        .undo_started_at
                        .as_deref()
                        .unwrap_or(&journal.created_at);
                    // NaN in JS makes the comparison false: an unreadable start time counts as stale.
                    if millis(started).is_some_and(|started| now_ms - started < STALE_UNDO_MS) {
                        return Err(ServiceError::message(format!(
                            "{id} is being undone right now."
                        )));
                    }
                }
                JournalStatus::Done => {}
            }
            journal.status = JournalStatus::Undoing;
            journal.undo_started_at = Some(iso_string(now));
            state.put(index, journal)?;
            self.save(&state)?;
            Ok(journal.clone())
        })
    }

    pub fn finish_undo(
        &self,
        id: &str,
        items: Vec<JournalItem>,
        now: DateTime<Utc>,
    ) -> Result<UndoJournal> {
        self.update(id, |journal| {
            let all_back = !items.iter().any(is_reversible);
            journal.items = items;
            journal.status = if all_back {
                JournalStatus::Undone
            } else {
                JournalStatus::Done
            };
            if all_back {
                journal.undone_at = Some(iso_string(now));
            }
        })
    }

    fn update(&self, id: &str, change: impl FnOnce(&mut UndoJournal)) -> Result<UndoJournal> {
        self.with_lock(|| {
            let mut state = self.load()?;
            let index = state
                .position(id)
                .ok_or_else(|| ServiceError::message(format!("No undo journal {id}.")))?;
            let mut journal = state.journal(index)?;
            change(&mut journal);
            state.put(index, &journal)?;
            self.save(&state)?;
            Ok(journal)
        })
    }

    fn with_lock<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        if let Some(dir) = self.store_path.parent() {
            create_private_dir(dir)?;
        }
        with_file_lock(&self.store_path, f)
    }

    fn load(&self) -> Result<UndoState> {
        // A `journals` that is not a list reads as none, as in the reference.
        let parsed = read_json_store::<serde_json::Value>(&self.store_path, SOURCE)?;
        Ok(
            match parsed.and_then(|file| file.get("journals").cloned()) {
                Some(serde_json::Value::Array(journals)) => UndoState { journals },
                _ => UndoState::default(),
            },
        )
    }

    fn save(&self, state: &UndoState) -> Result<()> {
        pmb_core::atomic_write::write_file_atomic(
            &self.store_path,
            serde_json::to_string_pretty(state)?,
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use chrono::Duration;

    use super::*;

    fn moved(email_id: &str) -> JournalItem {
        JournalItem {
            email_id: email_id.into(),
            folder: "INBOX".into(),
            ok: Some(true),
            moved_to: Some(MovedTo {
                folder: "Archive".into(),
                email_id: None,
                extra: Map::new(),
            }),
            ..JournalItem::default()
        }
    }

    #[test]
    fn begin_complete_undo_and_refusals() {
        let dir = tempfile::tempdir().unwrap();
        let service = UndoJournalService::new(dir.path(), None);
        let now = Utc::now();
        let pending = service
            .begin(UndoTool::BulkMove, vec![JournalItem::default()], None, now)
            .unwrap();
        assert!(pending.id.starts_with("undo-") && pending.id.len() == 13);
        let err = service
            .begin_undo(&pending.id, now)
            .unwrap_err()
            .to_string();
        assert!(err.contains("never finished"), "{err}");
        assert!(
            service
                .begin_undo("undo-00000000", now)
                .unwrap_err()
                .to_string()
                .contains("No undo journal undo-00000000. Journals are kept for 7 days.")
        );

        service
            .complete(&pending.id, vec![moved("INBOX::1")])
            .unwrap();
        let undoing = service.begin_undo(&pending.id, now).unwrap();
        assert_eq!(undoing.status, JournalStatus::Undoing);
        assert!(
            service
                .begin_undo(&pending.id, now)
                .unwrap_err()
                .to_string()
                .contains("being undone right now")
        );
        // A stale undo may be claimed again.
        service
            .begin_undo(&pending.id, now + Duration::minutes(6))
            .unwrap();
        let mut back = moved("INBOX::1");
        back.undone = Some(true);
        let done = service.finish_undo(&pending.id, vec![back], now).unwrap();
        assert_eq!(done.status, JournalStatus::Undone);
        assert!(done.undone_at.is_some());
        assert!(
            service
                .begin_undo(&pending.id, now)
                .unwrap_err()
                .to_string()
                .contains("already undone")
        );
    }

    #[test]
    fn irreversible_and_expired_journals_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let service = UndoJournalService::new(dir.path(), None);
        let now = Utc::now();
        let gone = service
            .begin(
                UndoTool::BulkDelete,
                vec![],
                Some("permanent delete".into()),
                now,
            )
            .unwrap();
        assert_eq!(
            service.begin_undo(&gone.id, now).unwrap_err().to_string(),
            format!("{} cannot be undone: permanent delete.", gone.id)
        );
        let old = service
            .begin(UndoTool::BulkMove, vec![], None, now - Duration::days(8))
            .unwrap();
        service.complete(&old.id, vec![]).unwrap();
        let err = service.begin_undo(&old.id, now).unwrap_err().to_string();
        assert!(
            err.contains("expired at") && err.contains("kept for 7 days"),
            "{err}"
        );
        // Expired journals are dropped by the next begin.
        service
            .begin(UndoTool::BulkMove, vec![], None, now)
            .unwrap();
        assert!(service.get(&old.id).unwrap().is_none());
    }

    #[test]
    fn the_cap_drops_the_oldest_and_reversibility_rules() {
        let dir = tempfile::tempdir().unwrap();
        let service = UndoJournalService::new(dir.path(), None);
        let now = Utc::now();
        let first = service
            .begin(UndoTool::BulkMove, vec![], None, now)
            .unwrap();
        for _ in 0..MAX_UNDO_JOURNALS {
            service
                .begin(UndoTool::BulkMove, vec![], None, now)
                .unwrap();
        }
        let list = service.list().unwrap();
        assert_eq!(list.len(), MAX_UNDO_JOURNALS);
        assert!(list.iter().all(|j| j.id != first.id));

        assert!(is_reversible(&moved("a")));
        let mut flags = JournalItem {
            ok: Some(true),
            flags_added: Some(vec![]),
            ..JournalItem::default()
        };
        assert!(!is_reversible(&flags));
        flags.flags_added = Some(vec!["\\Seen".into()]);
        assert!(is_reversible(&flags));
        flags.ok = None;
        assert!(!is_reversible(&flags));
    }

    #[test]
    fn the_file_keeps_the_reference_layout() {
        let dir = tempfile::tempdir().unwrap();
        let service = UndoJournalService::new(dir.path(), None);
        service
            .begin(
                UndoTool::ApplyRules,
                vec![moved("INBOX::1")],
                None,
                Utc::now(),
            )
            .unwrap();
        let raw: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join("undo-journals.json")).unwrap(),
        )
        .unwrap();
        let journal = &raw["journals"][0];
        assert_eq!(journal["tool"], "apply_rules");
        assert_eq!(journal["status"], "pending");
        assert_eq!(journal["items"][0]["movedTo"]["folder"], "Archive");
        assert_eq!(journal["items"][0]["emailId"], "INBOX::1");
    }
}
