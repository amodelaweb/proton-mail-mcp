//! The delegation grants of one account (`grants.json`): "this tool may send to these recipients, this many times,
//! until this date". Only the CLI creates or revokes a grant; nothing here is reachable from an MCP tool. The file is
//! not signed, so a model that can write files can still write a grant. A use is spent in one locked step before the
//! mail is sent (at most once: a send that then fails does not give it back).

use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use chrono::{DateTime, Duration, Utc};
use pmb_core::account_identity::ensure_account_identity_matches;
use pmb_core::dates::parse_js_date;
use pmb_core::delegation::{
    GRANTABLE_TOOLS, MAX_GRANT_DAYS, MAX_GRANT_NOTE_CHARS, MAX_GRANT_RECIPIENTS, MAX_GRANT_USES,
    normalize_recipient_pattern, recipients_covered,
};
use pmb_core::file_lock::with_file_lock;
use pmb_core::js::iso_string;
use pmb_core::logger::logger;
use pmb_core::types::ProtonMailConfig;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::approval::{clean_for_prompt, value_text};
use crate::error::{Result, ServiceError};
use crate::store::{create_private_dir, read_json_store, save_json_store};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Grant {
    pub id: String,
    /// Free text from the person who made the grant; cleaned to one line.
    pub note: String,
    /// The account's address, lowercase: a grant file copied to another account's data directory covers nothing there.
    pub account: String,
    pub tools: Vec<String>,
    /// Exact addresses ("a@b.example") and "@domain" entries, lowercase ASCII.
    pub recipients: Vec<String>,
    pub max_uses: u32,
    pub expires_at: String,
    pub used_count: u32,
    pub created_at: String,
    pub revoked: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum GrantStatus {
    #[serde(rename = "active")]
    Active,
    #[serde(rename = "revoked")]
    Revoked,
    #[serde(rename = "expired")]
    Expired,
    #[serde(rename = "used up")]
    UsedUp,
}

impl GrantStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Revoked => "revoked",
            Self::Expired => "expired",
            Self::UsedUp => "used up",
        }
    }
}

#[derive(Serialize)]
struct GrantFile<'a> {
    version: u32,
    grants: &'a [Grant],
}

fn millis(text: &str) -> Option<i64> {
    parse_js_date(text).map(|time| time.timestamp_millis())
}

pub fn grant_status(grant: &Grant, now: DateTime<Utc>) -> GrantStatus {
    if grant.revoked {
        return GrantStatus::Revoked;
    }
    // An unparseable expiry compares false in the reference (NaN <= now), so it is not expired here either.
    if millis(&grant.expires_at).is_some_and(|expires| expires <= now.timestamp_millis()) {
        return GrantStatus::Expired;
    }
    if grant.used_count >= grant.max_uses {
        return GrantStatus::UsedUp;
    }
    GrantStatus::Active
}

fn ascii_lower_address(value: &str) -> String {
    js_trim(value).to_ascii_lowercase()
}

fn js_trim(value: &str) -> &str {
    value.trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}')
}

const DAY_MS: i64 = 86_400_000;

fn is_grant_id(id: &str) -> bool {
    id.len() == 10
        && id.starts_with("g-")
        && id[2..]
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn whole(value: Option<&Value>) -> Option<i64> {
    let number = value?.as_f64()?;
    #[allow(clippy::cast_possible_truncation)]
    (number.fract() == 0.0 && number.abs() < 9e15).then_some(number as i64)
}

/// A stored entry read back with the same rules a new grant is made with; anything doubtful narrows the grant or drops
/// it, never widens it.
fn read_stored_grant(raw: &Value, account: &str) -> Option<Grant> {
    let raw = raw.as_object()?;
    let id = raw.get("id")?.as_str().filter(|id| is_grant_id(id))?;
    if ascii_lower_address(raw.get("account")?.as_str()?) != account {
        return None;
    }
    let listed = |key: &str| raw.get(key).and_then(Value::as_array);
    let tools: Vec<String> = listed("tools").map_or_else(Vec::new, |tools| {
        GRANTABLE_TOOLS
            .iter()
            .filter(|tool| tools.iter().any(|t| t.as_str() == Some(tool)))
            .map(|tool| (*tool).to_owned())
            .collect()
    });
    let mut recipients: Vec<String> = Vec::new();
    for pattern in listed("recipients")
        .into_iter()
        .flatten()
        .filter_map(|entry| normalize_recipient_pattern(&value_text(Some(entry))))
    {
        if !recipients.contains(&pattern) {
            recipients.push(pattern);
        }
    }
    if tools.is_empty() || recipients.is_empty() {
        return None;
    }
    let max_uses =
        whole(raw.get("maxUses")).filter(|n| (1..=i64::from(MAX_GRANT_USES)).contains(n))?;
    let expires_at = raw.get("expiresAt")?.as_str()?;
    let expires = parse_js_date(expires_at)?;
    // The creation-time cap is enforced again on read, so a hand-edited expiry cannot outlive it.
    let created_at = raw.get("createdAt")?.as_str()?;
    let created = millis(created_at)?;
    if expires.timestamp_millis() > created + i64::from(MAX_GRANT_DAYS) * DAY_MS {
        return None;
    }
    // A used count that cannot be read counts as used up.
    let used_count = whole(raw.get("usedCount"))
        .filter(|used| *used >= 0)
        .map_or(max_uses, |used| used.min(max_uses));
    Some(Grant {
        id: id.to_owned(),
        note: clean_for_prompt(&value_text(raw.get("note")), MAX_GRANT_NOTE_CHARS),
        account: account.to_owned(),
        tools,
        recipients,
        // INFALLIBLE: both within 0..=MAX_GRANT_USES, checked above.
        max_uses: u32::try_from(max_uses).unwrap_or(0),
        expires_at: iso_string(expires),
        used_count: u32::try_from(used_count).unwrap_or(0),
        created_at: created_at.to_owned(),
        // Anything but an explicit false counts as revoked.
        revoked: raw.get("revoked") != Some(&Value::Bool(false)),
    })
}

/// What a grant would be made of, from the CLI.
#[derive(Debug, Clone)]
pub struct GrantInput {
    pub note: Option<String>,
    pub tools: Vec<String>,
    pub recipients: Vec<String>,
    /// A number as the CLI read it; must be a whole number from 1 to 50.
    pub max_uses: f64,
    pub expires_at: DateTime<Utc>,
}

/// A grant as `create_grant` would store it, checked and normalised but not written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrantPlan {
    pub note: String,
    pub tools: Vec<String>,
    pub recipients: Vec<String>,
    pub max_uses: u32,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RevokeResult {
    pub id: String,
    pub found: bool,
    pub already_revoked: bool,
}

/// A call a grant may cover: the tool and every recipient the mail would go to.
#[derive(Debug, Clone)]
pub struct GrantCall<'a> {
    pub tool: &'a str,
    pub recipients: &'a [String],
}

pub struct GrantService {
    data_dir: PathBuf,
    store_path: PathBuf,
    account: String,
    account_email: String,
    identity_checked: Mutex<bool>,
}

impl GrantService {
    pub fn new(config: &ProtonMailConfig, account: &str) -> Self {
        let data_dir = PathBuf::from(&config.data_dir);
        Self {
            store_path: data_dir.join("grants.json"),
            data_dir,
            account: ascii_lower_address(account),
            account_email: config.smtp.username.clone(),
            identity_checked: Mutex::new(false),
        }
    }

    pub fn file_path(&self) -> &Path {
        &self.store_path
    }

    /// What `create_grant` would store, so the person can be shown exactly that before confirming.
    pub fn plan_grant(&self, input: &GrantInput, now: DateTime<Utc>) -> Result<GrantPlan> {
        let tools: Vec<String> = GRANTABLE_TOOLS
            .iter()
            .filter(|tool| input.tools.iter().any(|t| t == *tool))
            .map(|tool| (*tool).to_owned())
            .collect();
        let unknown: Vec<&str> = input
            .tools
            .iter()
            .map(String::as_str)
            .filter(|tool| !GRANTABLE_TOOLS.contains(tool))
            .collect();
        if tools.is_empty() || !unknown.is_empty() {
            let not = if unknown.is_empty() {
                String::new()
            } else {
                format!(" (not {})", unknown.join(", "))
            };
            return Err(ServiceError::invalid(format!(
                "A grant can cover only {}{not}.",
                GRANTABLE_TOOLS.join(", ")
            )));
        }
        let patterns: Vec<(&String, Option<String>)> = input
            .recipients
            .iter()
            .map(|entry| (entry, normalize_recipient_pattern(entry)))
            .collect();
        let bad: Vec<String> = patterns
            .iter()
            .filter(|(_, pattern)| pattern.is_none())
            .map(|(entry, _)| clean_for_prompt(entry, 60))
            .collect();
        if !bad.is_empty() || patterns.is_empty() {
            let not = if bad.is_empty() {
                String::new()
            } else {
                format!("; not valid: {}", bad.join(", "))
            };
            return Err(ServiceError::invalid(format!(
                "A recipient must be an exact ASCII address (name@example.com) or @domain (every address at exactly that domain){not}."
            )));
        }
        let mut recipients: Vec<String> = Vec::new();
        for pattern in patterns.into_iter().filter_map(|(_, pattern)| pattern) {
            if !recipients.contains(&pattern) {
                recipients.push(pattern);
            }
        }
        if recipients.len() > MAX_GRANT_RECIPIENTS {
            return Err(ServiceError::invalid(format!(
                "A grant can name at most {MAX_GRANT_RECIPIENTS} recipients."
            )));
        }
        if input.max_uses.fract() != 0.0
            || !(1.0..=f64::from(MAX_GRANT_USES)).contains(&input.max_uses)
        {
            return Err(ServiceError::invalid(format!(
                "Uses must be a whole number from 1 to {MAX_GRANT_USES}."
            )));
        }
        if input.expires_at <= now {
            return Err(ServiceError::invalid("The expiry must be in the future."));
        }
        if input.expires_at > now + Duration::days(i64::from(MAX_GRANT_DAYS)) {
            return Err(ServiceError::invalid(format!(
                "A grant can last at most {MAX_GRANT_DAYS} days."
            )));
        }
        Ok(GrantPlan {
            note: clean_for_prompt(input.note.as_deref().unwrap_or(""), MAX_GRANT_NOTE_CHARS),
            tools,
            recipients,
            // INFALLIBLE: a whole number from 1 to MAX_GRANT_USES, checked above.
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            max_uses: input.max_uses as u32,
            expires_at: input.expires_at,
        })
    }

    /// Makes a grant. Called by the CLI only, after the person confirmed it at a terminal.
    pub fn create_grant(&self, input: &GrantInput, now: DateTime<Utc>) -> Result<Grant> {
        let plan = self.plan_grant(input, now)?;
        self.with_lock(|| {
            let mut grants = self.load_unlocked()?;
            let id = loop {
                let bytes = uuid::Uuid::new_v4();
                let id = format!("g-{}", hex::encode(&bytes.as_bytes()[..4]));
                if !grants.iter().any(|grant| grant.id == id) {
                    break id;
                }
            };
            let grant = Grant {
                id,
                note: plan.note,
                account: self.account.clone(),
                tools: plan.tools,
                recipients: plan.recipients,
                max_uses: plan.max_uses,
                expires_at: iso_string(plan.expires_at),
                used_count: 0,
                created_at: iso_string(now),
                revoked: false,
            };
            grants.push(grant.clone());
            self.save(&grants)?;
            Ok(grant)
        })
    }

    /// Revokes a grant (the entry stays, marked, so the history reads true). Called by the CLI only.
    pub fn revoke_grant(&self, id: &str) -> Result<RevokeResult> {
        self.with_lock(|| {
            let mut grants = self.load_unlocked()?;
            let result = |found, already_revoked| RevokeResult {
                id: id.to_owned(),
                found,
                already_revoked,
            };
            let Some(grant) = grants.iter_mut().find(|grant| grant.id == id) else {
                return Ok(result(false, false));
            };
            if grant.revoked {
                return Ok(result(true, true));
            }
            grant.revoked = true;
            self.save(&grants)?;
            Ok(result(true, false))
        })
    }

    /// Every grant in the store, active or not (see `grant_status`).
    pub fn list(&self) -> Result<Vec<Grant>> {
        self.with_lock(|| self.load_unlocked())
    }

    /// The grant that would cover this call, if any; nothing is spent.
    pub fn find(&self, call: &GrantCall<'_>, now: DateTime<Utc>) -> Result<Option<Grant>> {
        self.with_lock(|| {
            let grants = self.load_unlocked()?;
            Ok(pick(&grants, call, now).map(|index| grants[index].clone()))
        })
    }

    /// Spends one use of the grant that covers this call, in one locked step, and returns it with the uses left. The
    /// grant is re-checked here, whatever an earlier `find` said.
    pub fn claim(&self, call: &GrantCall<'_>, now: DateTime<Utc>) -> Result<Option<(Grant, u32)>> {
        self.with_lock(|| {
            let mut grants = self.load_unlocked()?;
            let Some(index) = pick(&grants, call, now) else {
                return Ok(None);
            };
            grants[index].used_count += 1;
            self.save(&grants)?;
            let grant = grants[index].clone();
            let remaining = grant.max_uses - grant.used_count;
            Ok(Some((grant, remaining)))
        })
    }

    fn with_lock<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        create_private_dir(&self.data_dir)?;
        with_file_lock(&self.store_path, f)
    }

    fn load_unlocked(&self) -> Result<Vec<Grant>> {
        {
            let mut checked = self
                .identity_checked
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !*checked {
                ensure_account_identity_matches(&self.data_dir, &self.account_email)?;
                *checked = true;
            }
        }
        // An unreadable store covers nothing: no grant is honoured until the person has looked at the file.
        let Some(parsed) = read_json_store::<Value>(&self.store_path, "GrantService")? else {
            return Ok(Vec::new());
        };
        let entries = parsed
            .get("grants")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let grants: Vec<Grant> = entries
            .iter()
            .filter_map(|entry| read_stored_grant(entry, &self.account))
            .collect();
        if grants.len() < entries.len() {
            logger().warn(
                "Ignored grants that are not valid for this account",
                "GrantService",
                Some(json!({ "ignored": entries.len() - grants.len() })),
            );
        }
        Ok(grants)
    }

    fn save(&self, grants: &[Grant]) -> Result<()> {
        save_json_store(&self.store_path, &GrantFile { version: 1, grants })
    }
}

// The earliest-expiring cover, then the one with the fewest uses left, so a call spends the grant most likely to lapse.
fn pick(grants: &[Grant], call: &GrantCall<'_>, now: DateTime<Utc>) -> Option<usize> {
    grants
        .iter()
        .enumerate()
        .filter(|(_, grant)| {
            grant_status(grant, now) == GrantStatus::Active
                && grant.tools.iter().any(|tool| tool == call.tool)
                && recipients_covered(&grant.recipients, call.recipients)
        })
        .min_by(|(_, left), (_, right)| {
            millis(&left.expires_at)
                .cmp(&millis(&right.expires_at))
                .then((left.max_uses - left.used_count).cmp(&(right.max_uses - right.used_count)))
                .then(left.id.cmp(&right.id))
        })
        .map(|(index, _)| index)
}
