//! The brief: what is worth knowing since the last time you looked, in a few lines. This file keeps only when it was
//! last taken (so "new since" means since you were last told); building it is done from the index by the tool.

use std::path::{Path, PathBuf};

use pmb_core::atomic_write::write_file_atomic;
use pmb_core::dates::parse_js_date;
use pmb_core::js::utf16_prefix;
use pmb_core::regular_file::read_regular_file;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::{Result, ServiceError};
use crate::store::create_private_dir;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BriefState {
    /// When a brief covering every account was last marked seen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_at: Option<String>,
    /// When a brief for one account was last marked seen: it must not move the mark of the others.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by_account: Option<Map<String, Value>>,
}

#[derive(Debug, Clone)]
pub struct BriefStore {
    path: PathBuf,
}

fn valid_marks(marks: &Map<String, Value>) -> Map<String, Value> {
    marks
        .iter()
        .filter(|(_, at)| valid_time(at))
        .map(|(slug, at)| (slug.clone(), at.clone()))
        .collect()
}

fn valid_time(value: &Value) -> bool {
    value
        .as_str()
        .is_some_and(|text| parse_js_date(text).is_some())
}

impl BriefStore {
    pub fn new(data_dir: impl AsRef<Path>) -> Self {
        Self {
            path: data_dir.as_ref().join("brief.json"),
        }
    }

    /// The file as written, or an empty object. Unparseable reads as empty (it is only a mark, so it is not set
    /// aside); `null` cannot be read and is an error, as in the reference.
    fn read_raw(&self) -> Result<Map<String, Value>> {
        let raw = match read_regular_file(&self.path, None) {
            Ok(raw) => raw,
            Err(error) if error.is_not_found() => return Ok(Map::new()),
            Err(error) => return Err(error.into()),
        };
        match serde_json::from_str::<Value>(&raw) {
            Ok(Value::Object(parsed)) => Ok(parsed),
            Ok(Value::Null) => Err(ServiceError::message(
                "brief.json holds null, not a brief state",
            )),
            _ => Ok(Map::new()),
        }
    }

    pub fn read(&self) -> Result<BriefState> {
        let parsed = self.read_raw()?;
        Ok(BriefState {
            last_at: parsed
                .get("lastAt")
                .filter(|v| valid_time(v))
                .and_then(Value::as_str)
                .map(str::to_owned),
            by_account: parsed
                .get("byAccount")
                .and_then(Value::as_object)
                .map(valid_marks),
        })
    }

    /// Marks a brief seen: for every account (no slugs), or only for the accounts it covered. Keys this app does not
    /// know stay as they are.
    pub fn mark_seen(&self, at: &str, slugs: Option<&[String]>) -> Result<()> {
        let mut next = self.read_raw()?;
        if !next.get("lastAt").is_some_and(valid_time) {
            next.shift_remove("lastAt");
        }
        match slugs {
            Some(slugs) => {
                let mut by_account = next
                    .get("byAccount")
                    .and_then(Value::as_object)
                    .map(valid_marks)
                    .unwrap_or_default();
                for slug in slugs {
                    by_account.insert(slug.clone(), Value::String(at.to_owned()));
                }
                next.insert("byAccount".into(), Value::Object(by_account));
            }
            None => {
                // A full brief resets every account.
                next.shift_remove("byAccount");
                next.insert("lastAt".into(), Value::String(at.to_owned()));
            }
        }
        if let Some(dir) = self.path.parent() {
            create_private_dir(dir)?;
        }
        write_file_atomic(&self.path, serde_json::to_string_pretty(&next)?)?;
        Ok(())
    }

    /// Where the next brief for an account starts.
    pub fn since_for<'a>(&self, state: &'a BriefState, slug: &str) -> Option<&'a str> {
        state
            .by_account
            .as_ref()
            .and_then(|marks| marks.get(slug))
            .and_then(Value::as_str)
            .or(state.last_at.as_deref())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BriefNeedsReply {
    pub subject: String,
    pub from: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub age_hours: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BriefWaiting {
    pub subject: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub days_overdue: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BriefNewMail {
    pub total: u64,
    pub from_people: u64,
    pub automated: u64,
    pub top_senders: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BriefFlagged {
    pub from: String,
    pub subject: String,
    pub level: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BriefCommitment {
    pub text: String,
    pub direction: crate::commitment::CommitmentDirection,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due: Option<String>,
    pub overdue: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BriefInput {
    pub since: String,
    pub needs_reply: Vec<BriefNeedsReply>,
    pub waiting_on_others: Vec<BriefWaiting>,
    pub new_mail: BriefNewMail,
    pub flagged: Vec<BriefFlagged>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commitments: Option<Vec<BriefCommitment>>,
}

fn first_three<T>(items: &[T], show: impl Fn(&T) -> String) -> String {
    items
        .iter()
        .take(3)
        .map(show)
        .collect::<Vec<_>>()
        .join("; ")
}

/// The brief as a few plain lines, for a notification or a quick read. Empty sections are left out.
pub fn brief_lines(input: &BriefInput) -> Vec<String> {
    use crate::commitment::CommitmentDirection;
    let mut lines = Vec::new();
    let new_mail = &input.new_mail;
    if new_mail.total > 0 {
        let who = if new_mail.top_senders.is_empty() {
            String::new()
        } else {
            format!(" Most from: {}.", new_mail.top_senders.join(", "))
        };
        lines.push(format!(
            "{} new since {} ({} from people, {} automatic).{who}",
            new_mail.total,
            utf16_prefix(&input.since, 16).replacen('T', " ", 1),
            new_mail.from_people,
            new_mail.automated
        ));
    }
    if !input.flagged.is_empty() {
        lines.push(format!(
            "{} suspicious: {}.",
            input.flagged.len(),
            first_three(&input.flagged, |f| format!("{} \"{}\"", f.from, f.subject))
        ));
    }
    if !input.needs_reply.is_empty() {
        lines.push(format!(
            "{} waiting for your reply: {}.",
            input.needs_reply.len(),
            first_three(&input.needs_reply, |t| format!(
                "{} \"{}\"",
                t.from, t.subject
            ))
        ));
    }
    let due: Vec<&BriefCommitment> = input
        .commitments
        .iter()
        .flatten()
        .filter(|c| c.overdue)
        .collect();
    if !due.is_empty() {
        lines.push(format!(
            "{} commitment{} overdue: {}.",
            due.len(),
            if due.len() == 1 { "" } else { "s" },
            first_three(&due, |c| match c.direction {
                CommitmentDirection::Mine => format!("you: {}", c.text),
                CommitmentDirection::Theirs => format!("they: {}", c.text),
            })
        ));
    }
    let waiting = &input.waiting_on_others;
    if !waiting.is_empty() {
        lines.push(format!(
            "{} reply{} you are waiting for are overdue: {}.",
            waiting.len(),
            if waiting.len() == 1 { "" } else { " replies" },
            first_three(waiting, |t| format!("\"{}\"", t.subject))
        ));
    }
    if lines.is_empty() {
        lines.push("Nothing new needs you.".into());
    }
    lines
}
