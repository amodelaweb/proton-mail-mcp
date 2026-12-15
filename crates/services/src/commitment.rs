//! What was promised, by you or to you: a small local ledger. An entry is open until it is closed; whether the
//! thread moved on since is worked out from the index each time the list is read (see the tool), not stored here.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use pmb_core::file_lock::with_file_lock;
use pmb_core::helpers::collapse_whitespace;
use pmb_core::js::{iso_string, utf16_prefix};
use pmb_core::regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::{Result, ServiceError};
use crate::store::{create_private_dir, read_json_store, save_json_store};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CommitmentDirection {
    Mine,
    Theirs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CommitmentStatus {
    Open,
    Done,
    Dismissed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Commitment {
    pub id: String,
    pub direction: CommitmentDirection,
    pub text: String,
    /// YYYY-MM-DD
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due: Option<String>,
    /// The other party's address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub with: Option<String>,
    /// The message the promise was made in (own email id) and its Message-ID header, to follow the thread.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    pub created_at: String,
    pub status: CommitmentStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_at: Option<String>,
}

/// The file as read: every key kept as it was, so a store written by either app survives a save by the other.
/// Items are read leniently, as the reference did: one that does not read as a commitment is kept but not listed.
#[derive(Debug, Clone, Default)]
struct CommitmentFile {
    rest: Map<String, Value>,
    items: Vec<Value>,
}

impl CommitmentFile {
    fn into_value(self) -> Value {
        let mut map = self.rest;
        map.insert("items".into(), Value::Array(self.items));
        Value::Object(map)
    }
}

fn text_of<'a>(item: &'a Value, key: &str) -> Option<&'a str> {
    item.get(key).and_then(Value::as_str)
}

fn view(item: &Value) -> Option<Commitment> {
    serde_json::from_value(item.clone()).ok()
}

#[derive(Debug, Clone, Default)]
pub struct CommitmentInput {
    /// `None` stands for a value that is neither "mine" nor "theirs".
    pub direction: Option<CommitmentDirection>,
    pub text: String,
    pub due: Option<String>,
    pub with: Option<String>,
    pub email_id: Option<String>,
    pub message_id: Option<String>,
}

const MAX_ITEMS: usize = 2000;
const SOURCE: &str = "CommitmentService";

#[derive(Debug, Clone)]
pub struct CommitmentService {
    store_path: PathBuf,
}

impl CommitmentService {
    pub fn new(data_dir: impl AsRef<Path>) -> Self {
        Self {
            store_path: data_dir.as_ref().join("commitments.json"),
        }
    }

    pub fn add(&self, input: CommitmentInput, now: DateTime<Utc>) -> Result<Commitment> {
        let text = collapse_whitespace(&input.text).trim().to_owned();
        if text.is_empty() {
            return Err(ServiceError::invalid("A commitment needs text."));
        }
        let Some(direction) = input.direction else {
            return Err(ServiceError::invalid(
                "direction must be \"mine\" or \"theirs\".",
            ));
        };
        if input
            .due
            .as_deref()
            .is_some_and(|due| !regex!(r"^[0-9]{4}-[0-9]{2}-[0-9]{2}$").is_match(due))
        {
            return Err(ServiceError::invalid("due must be a date like 2026-11-05."));
        }
        let text = utf16_prefix(&text, 300).to_owned();
        self.with_lock(|| {
            let mut state = self.load()?;
            if let Some(duplicate) = state
                .items
                .iter()
                .find(|item| {
                    text_of(item, "status") == Some("open")
                        && text_of(item, "messageId").is_some_and(|m| !m.is_empty())
                        && text_of(item, "messageId") == input.message_id.as_deref()
                        && text_of(item, "text") == Some(text.as_str())
                })
                .and_then(view)
            {
                return Ok(duplicate);
            }
            let id = uuid::Uuid::new_v4().to_string();
            let item = Commitment {
                id: format!("c-{}", &id[..8]),
                direction,
                text,
                due: input.due.filter(|due| !due.is_empty()),
                with: input
                    .with
                    .filter(|with| !with.is_empty())
                    .map(|with| utf16_prefix(&with.to_lowercase(), 320).to_owned()),
                email_id: input.email_id.filter(|v| !v.is_empty()),
                message_id: input.message_id.filter(|v| !v.is_empty()),
                created_at: iso_string(now),
                status: CommitmentStatus::Open,
                closed_at: None,
            };
            state.items.push(serde_json::to_value(&item)?);
            // At the cap the oldest closed entries go first; an open promise is the point of the ledger.
            while state.items.len() > MAX_ITEMS {
                let closed = state
                    .items
                    .iter()
                    .position(|c| text_of(c, "status") != Some("open"));
                state.items.remove(closed.unwrap_or(0));
            }
            save_json_store(&self.store_path, &state.into_value())?;
            Ok(item)
        })
    }

    pub fn close(
        &self,
        id: &str,
        status: CommitmentStatus,
        now: DateTime<Utc>,
    ) -> Result<Option<Commitment>> {
        self.with_lock(|| {
            let mut state = self.load()?;
            let Some(item) = state
                .items
                .iter_mut()
                .find(|c| text_of(c, "id") == Some(id))
                .and_then(Value::as_object_mut)
            else {
                return Ok(None);
            };
            item.insert("status".into(), serde_json::to_value(status)?);
            item.insert("closedAt".into(), Value::String(iso_string(now)));
            let item = view(&Value::Object(item.clone()));
            save_json_store(&self.store_path, &state.into_value())?;
            Ok(item)
        })
    }

    pub fn list(&self) -> Result<Vec<Commitment>> {
        Ok(self.load()?.items.iter().filter_map(view).collect())
    }

    /// Message-IDs already turned into commitments, so a scan does not offer them again.
    pub fn known_message_ids(&self) -> Result<BTreeSet<String>> {
        Ok(self
            .load()?
            .items
            .iter()
            .filter_map(|item| text_of(item, "messageId").filter(|m| !m.is_empty()))
            .map(str::to_owned)
            .collect())
    }

    fn with_lock<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        if let Some(dir) = self.store_path.parent() {
            create_private_dir(dir)?;
        }
        with_file_lock(&self.store_path, f)
    }

    // As the reference: unparseable is set aside; `null` cannot be read (an error, the file is left alone); a
    // missing or non-list `items` is an empty list.
    fn load(&self) -> Result<CommitmentFile> {
        match read_json_store::<Value>(&self.store_path, SOURCE)? {
            None => Ok(CommitmentFile::default()),
            Some(Value::Null) => Err(ServiceError::message(
                "commitments.json holds null, not a commitment list",
            )),
            Some(Value::Object(mut rest)) => {
                // Taken out in place: the key keeps its position when the file is written back.
                let items = match rest.get_mut("items").map(Value::take) {
                    Some(Value::Array(items)) => items,
                    _ => Vec::new(),
                };
                Ok(CommitmentFile { rest, items })
            }
            Some(_) => Ok(CommitmentFile::default()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ledger_adds_does_not_duplicate_and_closes() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = CommitmentService::new(dir.path());
        let input = || CommitmentInput {
            direction: Some(CommitmentDirection::Mine),
            text: "send the offer".into(),
            due: Some("2026-11-05".into()),
            message_id: Some("<a@x>".into()),
            ..Default::default()
        };
        let a = ledger.add(input(), Utc::now()).unwrap();
        let again = ledger.add(input(), Utc::now()).unwrap();
        assert_eq!(again.id, a.id);
        let bad = ledger.add(
            CommitmentInput {
                direction: Some(CommitmentDirection::Mine),
                text: "x".into(),
                due: Some("5 Nov".into()),
                ..Default::default()
            },
            Utc::now(),
        );
        assert!(bad.unwrap_err().to_string().contains("due must be a date"));
        assert_eq!(
            ledger
                .known_message_ids()
                .unwrap()
                .into_iter()
                .collect::<Vec<_>>(),
            ["<a@x>"]
        );
        let closed = ledger
            .close(&a.id, CommitmentStatus::Done, Utc::now())
            .unwrap();
        assert_eq!(closed.unwrap().status, CommitmentStatus::Done);
        assert!(
            ledger
                .close("c-nope", CommitmentStatus::Done, Utc::now())
                .unwrap()
                .is_none()
        );
    }
}
