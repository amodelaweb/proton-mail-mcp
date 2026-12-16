//! Mail watches of one account (docs/DECISIONS.md ADR-022), in `mail-watches.json` of its data directory: a named
//! search (the filters of search_mail) that new mail is checked against, `once` (done after its first match or when
//! it expires) or `every` (each match, until it expires or is deleted). Each watch keeps its newest matches. The file is
//! the `{version, items}` layout of the other stores: read under the file lock every time, written atomically, so
//! several server processes on one data directory record a match once.

use pmb_core::contact_text::{clean_contact_text, fold_text};
use pmb_core::dates::parse_js_date;
use pmb_core::js::{iso_from_millis, utf16_len};
use pmb_core::types::ProtonMailConfig;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::{Result, ServiceError};
use crate::store::{Items, ItemsFile};

/// The search_mail filters a watch can hold.
pub const WATCH_FILTERS: [&str; 16] = [
    "query",
    "from",
    "to",
    "senderDomain",
    "subject",
    "bodyText",
    "folder",
    "label",
    "mailboxRole",
    "hasAttachment",
    "attachmentName",
    "linkRole",
    "linkHost",
    "hasEntity",
    "headers",
    "entities",
];
pub const MAX_WATCHES: usize = 100;
/// The newest matches each watch keeps.
pub const MATCH_HISTORY: usize = 50;
pub const WATCH_NAME_MAX: usize = 100;
/// A `once` watch given no expiry ends after a day.
pub const DEFAULT_ONCE_TTL_MINUTES: i64 = 24 * 60;
pub const MAX_TTL_MINUTES: i64 = 366 * 24 * 60;
/// A watch that ended this long ago is dropped when another is created.
const ENDED_KEEP_MS: i64 = 7 * 24 * 60 * 60 * 1000;
const SOURCE: &str = "MailWatchService";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WatchMode {
    Once,
    Every,
}

impl WatchMode {
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_lowercase().as_str() {
            "once" => Some(Self::Once),
            "every" => Some(Self::Every),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WatchMatch {
    /// The account's own email id (no account prefix).
    pub email_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(default)]
    pub subject: String,
    /// When the message arrived (its INTERNALDATE).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arrived_at: Option<String>,
    pub matched_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailWatch {
    pub id: String,
    pub name: String,
    /// search_mail filters (`WATCH_FILTERS`).
    pub query: Map<String, Value>,
    pub mode: WatchMode,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    /// Set when a `once` watch matched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fired_at: Option<String>,
    #[serde(default)]
    pub match_count: u64,
    /// Newest last, at most `MATCH_HISTORY`.
    #[serde(default)]
    pub matches: Vec<WatchMatch>,
}

fn millis(text: Option<&str>) -> Option<i64> {
    text.and_then(parse_js_date).map(|at| at.timestamp_millis())
}

impl MailWatch {
    pub fn expired(&self, now: i64) -> bool {
        millis(self.expires_at.as_deref()).is_some_and(|at| at <= now)
    }

    /// New mail is still checked against it.
    pub fn is_active(&self, now: i64) -> bool {
        self.fired_at.is_none() && !self.expired(now)
    }

    /// "active", "fired" (a `once` watch that matched) or "expired".
    pub fn status(&self, now: i64) -> &'static str {
        if self.fired_at.is_some() {
            "fired"
        } else if self.expired(now) {
            "expired"
        } else {
            "active"
        }
    }

    fn ended_at(&self, now: i64) -> Option<i64> {
        millis(self.fired_at.as_deref())
            .or_else(|| millis(self.expires_at.as_deref()).filter(|at| *at <= now))
    }
}

/// What a new watch is made of. The query is checked by the caller against the search filters.
#[derive(Debug, Clone, PartialEq)]
pub struct NewWatch {
    pub name: String,
    pub query: Map<String, Value>,
    pub mode: WatchMode,
    /// Minutes until it expires; `None` is the mode's default (a day for `once`, never for `every`).
    pub expires_in_minutes: Option<i64>,
}

pub struct MailWatchService {
    file: ItemsFile,
}

fn find(items: &Items, wanted: &str) -> Option<MailWatch> {
    let wanted = wanted.trim();
    if let Some(watch) = items.record::<MailWatch>(wanted) {
        return Some(watch);
    }
    let folded = fold_text(wanted);
    items
        .records::<MailWatch>()
        .into_iter()
        .find(|watch| fold_text(&watch.name) == folded)
}

fn not_found(wanted: &str) -> ServiceError {
    ServiceError::invalid(format!(
        "No mail watch named or with id {wanted} (see list_mail_watches)."
    ))
}

impl MailWatchService {
    pub fn new(config: &ProtonMailConfig) -> Self {
        Self {
            file: ItemsFile::new(
                &config.data_dir,
                "mail-watches.json",
                &config.smtp.username,
                SOURCE,
            ),
        }
    }

    pub fn list(&self) -> Result<Vec<MailWatch>> {
        Ok(self.file.load()?.records())
    }

    /// The watch with this id or name.
    pub fn get(&self, wanted: &str) -> Result<MailWatch> {
        find(&self.file.load()?, wanted).ok_or_else(|| not_found(wanted))
    }

    pub fn create(&self, new: NewWatch, now: i64) -> Result<MailWatch> {
        let name = clean_contact_text(&new.name, usize::MAX, false);
        if name.is_empty() || utf16_len(&name) > WATCH_NAME_MAX {
            return Err(ServiceError::invalid(format!(
                "name must be 1-{WATCH_NAME_MAX} characters."
            )));
        }
        if new.query.is_empty() {
            return Err(ServiceError::invalid(format!(
                "A watch needs at least one filter: {}.",
                WATCH_FILTERS.join(", ")
            )));
        }
        let ttl = match (new.expires_in_minutes, new.mode) {
            (Some(minutes), _) if !(1..=MAX_TTL_MINUTES).contains(&minutes) => {
                return Err(ServiceError::invalid(format!(
                    "expiresInMinutes must be 1-{MAX_TTL_MINUTES}."
                )));
            }
            (Some(minutes), _) => Some(minutes),
            (None, WatchMode::Once) => Some(DEFAULT_ONCE_TTL_MINUTES),
            (None, WatchMode::Every) => None,
        };
        self.file.locked(|items| {
            // Watches that ended a week ago make room.
            let stale: Vec<String> = items
                .records::<MailWatch>()
                .into_iter()
                .filter(|watch| {
                    watch
                        .ended_at(now)
                        .is_some_and(|at| now - at >= ENDED_KEEP_MS)
                })
                .map(|watch| watch.id)
                .collect();
            for id in &stale {
                items.remove(id);
            }
            let existing = items.records::<MailWatch>();
            if existing.len() >= MAX_WATCHES {
                return Err(ServiceError::invalid(format!(
                    "There are already {MAX_WATCHES} mail watches; delete one first."
                )));
            }
            let folded = fold_text(&name);
            if existing
                .iter()
                .any(|watch| fold_text(&watch.name) == folded)
            {
                return Err(ServiceError::invalid(format!(
                    "A mail watch named {name} already exists."
                )));
            }
            let watch = MailWatch {
                id: format!("w-{}", uuid::Uuid::new_v4().simple()),
                name: name.clone(),
                query: new.query.clone(),
                mode: new.mode,
                created_at: iso_from_millis(now).unwrap_or_default(),
                expires_at: ttl.and_then(|minutes| iso_from_millis(now + minutes * 60_000)),
                fired_at: None,
                match_count: 0,
                matches: Vec::new(),
            };
            items.insert(&watch.id, &watch)?;
            self.file.save(items)?;
            Ok(watch)
        })
    }

    pub fn delete(&self, wanted: &str) -> Result<MailWatch> {
        self.file.locked(|items| {
            let watch = find(items, wanted).ok_or_else(|| not_found(wanted))?;
            items.remove(&watch.id);
            self.file.save(items)?;
            Ok(watch)
        })
    }

    /// Records what matched watch `id`, oldest first, and returns what was new to it: a message already recorded is
    /// skipped, a `once` watch takes only the first and is then done, a watch that is no longer active takes nothing.
    pub fn record(&self, id: &str, found: Vec<WatchMatch>, now: i64) -> Result<Vec<WatchMatch>> {
        if found.is_empty() {
            return Ok(Vec::new());
        }
        self.file.locked(|items| {
            let Some(mut watch) = items.record::<MailWatch>(id) else {
                return Ok(Vec::new());
            };
            let mut added = Vec::new();
            for found in found {
                if !watch.is_active(now)
                    || watch.matches.iter().any(|m| m.email_id == found.email_id)
                {
                    continue;
                }
                watch.match_count += 1;
                watch.matches.push(found.clone());
                if watch.mode == WatchMode::Once {
                    watch.fired_at = Some(found.matched_at.clone());
                }
                added.push(found);
            }
            if added.is_empty() {
                return Ok(added);
            }
            let excess = watch.matches.len().saturating_sub(MATCH_HISTORY);
            watch.matches.drain(..excess);
            items.insert(&watch.id, &watch)?;
            self.file.save(items)?;
            Ok(added)
        })
    }
}
