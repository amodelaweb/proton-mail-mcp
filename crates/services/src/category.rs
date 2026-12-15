//! Inbox categories the user defines, per account. Proton's own categories are a fixed set sorted on Proton's
//! servers, and what they decided is not visible over IMAP; these are the user's: a name, a description in their own
//! words and the signals that put mail in it. Sorting follows rules a person can check (the sender, list headers,
//! words in the subject, whether you have written to the sender, what you corrected before), never a model, and every
//! verdict comes with its reasons. Mail text is only ever compared, literally, with the user's own keywords: a subject
//! cannot change a category, a weight or the rules, and the reasons never quote it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use pmb_core::contact_text::invisible;
use pmb_core::file_lock::with_file_lock;
use pmb_core::helpers::collapse_whitespace;
use pmb_core::js::{iso_string, utf16_len, utf16_prefix};
use pmb_core::mail_security::{AssessInput, SecurityLevel, assess_mail};
use pmb_core::regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use unicode_normalization::UnicodeNormalization;

use crate::contact::merge_changes;
use crate::error::{Result, ServiceError};
use crate::store::{create_private_dir, read_json_store, save_json_store};

/// A definition without its timestamps (the reference's `Draft`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CategoryDraft {
    pub name: String,
    /// The user's own words for what belongs here. Shown, never used for sorting.
    #[serde(
        default,
        deserialize_with = "crate::contact::lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub description: Option<String>,
    /// Addresses, or "@example.com" for a domain and its subdomains.
    #[serde(
        default,
        deserialize_with = "crate::contact::lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub senders: Option<Vec<String>>,
    /// Words the subject has a word starting with (any case).
    #[serde(
        default,
        deserialize_with = "crate::contact::lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub keywords: Option<Vec<String>>,
    /// true: only list or bulk mail; false: only mail from people.
    #[serde(
        default,
        deserialize_with = "crate::contact::lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub automated: Option<bool>,
    /// Counts when you have written to the sender before.
    #[serde(
        default,
        deserialize_with = "crate::contact::lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub known_contact: Option<bool>,
    /// Label (a Labels/ folder) added when the category is applied.
    #[serde(
        default,
        deserialize_with = "crate::contact::lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CategoryDefinition {
    #[serde(flatten)]
    pub draft: CategoryDraft,
    #[serde(default)]
    pub created_at: String,
    #[serde(
        default,
        deserialize_with = "crate::contact::lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub updated_at: Option<String>,
}

/// One sender's weight towards one category, taught by corrections.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LearnedWeight {
    pub sender: String,
    pub category: String,
    pub weight: i64,
    pub at: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CategoryState {
    #[serde(default)]
    pub categories: Vec<CategoryDefinition>,
    // A list, not a map keyed by address: a sender address comes from mail.
    #[serde(default)]
    pub learned: Vec<LearnedWeight>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct MessageSignals {
    pub from: String,
    pub subject: String,
    pub automated: Option<bool>,
    pub known_contact: Option<bool>,
    /// Set when Authentication-Results reports a failure (e.g. "dmarc=fail"): who the sender is is then not trusted.
    pub auth_failure: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RunnerUp {
    pub category: String,
    pub score: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CategoryVerdict {
    pub category: Option<String>,
    pub score: i64,
    pub reasons: Vec<String>,
    /// The winner leaned on who the sender is, so the sender's authentication is worth checking.
    pub sender_based: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runner_up: Option<RunnerUp>,
}

/// Proton Mail's own categories. A user category or label with one of these names is separate from Proton's and is
/// reported as a clash; nothing here can see or change Proton's sorting.
pub const PROTON_CATEGORIES: [&str; 6] = [
    "Primary",
    "Social",
    "Promotions",
    "Newsletters",
    "Transactions",
    "Updates",
];

pub const MAX_CATEGORIES: usize = 30;
const MAX_LEARNED: usize = 2000;
const MAX_SUBJECT_SCANNED: usize = 1000;
const MAX_KEYWORDS_COUNTED: usize = 2;
pub const MIN_SCORE: i64 = 2;
const SCORE_LEARNED: i64 = 10;
const SCORE_SENDER_ADDRESS: i64 = 6;
const SCORE_SENDER_DOMAIN: i64 = 5;
const SCORE_KEYWORD: i64 = 3;
const SCORE_AUTOMATED: i64 = 2;
const SCORE_KNOWN_CONTACT: i64 = 4;

fn strings(items: &[&str]) -> Option<Vec<String>> {
    Some(items.iter().map(|s| (*s).to_owned()).collect())
}

/// Offered only when the user asks for it.
pub fn starter_categories() -> Vec<CategoryDraft> {
    vec![
        CategoryDraft {
            name: "Receipts".into(),
            description: Some(
                "Receipts, invoices, orders, bookings and payment confirmations.".into(),
            ),
            keywords: strings(&[
                "receipt",
                "invoice",
                "order",
                "payment",
                "purchase",
                "booking",
                "faktur",
                "rachun",
                "paragon",
                "zamówieni",
                "płatnoś",
                "rechnung",
                "quittung",
                "bestellung",
                "zahlung",
            ]),
            ..Default::default()
        },
        CategoryDraft {
            name: "Newsletters".into(),
            description: Some("Newsletters, digests and other mail you subscribed to.".into()),
            automated: Some(true),
            keywords: strings(&["newsletter", "digest", "weekly", "edition"]),
            ..Default::default()
        },
        CategoryDraft {
            name: "Social".into(),
            description: Some("Notifications from social networks.".into()),
            senders: strings(&[
                "@facebookmail.com",
                "@linkedin.com",
                "@x.com",
                "@twitter.com",
                "@instagram.com",
                "@redditmail.com",
                "@discord.com",
                "@pinterest.com",
                "@tiktok.com",
                "@mastodon.social",
            ]),
            ..Default::default()
        },
        CategoryDraft {
            name: "Updates".into(),
            description: Some(
                "Automatic notices: account and security alerts, shipping, reminders.".into(),
            ),
            automated: Some(true),
            keywords: strings(&[
                "alert",
                "security",
                "sign-in",
                "login",
                "password",
                "verify",
                "verification",
                "confirm",
                "shipped",
                "delivery",
                "reminder",
                "notification",
                "powiadomieni",
                "przesyłk",
                "benachrichtigung",
                "lieferung",
            ]),
            ..Default::default()
        },
        CategoryDraft {
            name: "People".into(),
            description: Some("Mail written to you by a person.".into()),
            automated: Some(false),
            known_contact: Some(true),
            ..Default::default()
        },
    ]
}

fn key(name: &str) -> String {
    name.trim().to_lowercase()
}

/// Keywords that start a word in the subject (case-insensitive), in the order they were defined.
fn matching_keywords<'a>(keywords: Option<&'a [String]>, subject: &str) -> Vec<&'a str> {
    let hay = utf16_prefix(subject, MAX_SUBJECT_SCANNED).to_lowercase();
    let mut found = Vec::new();
    for keyword in keywords.unwrap_or_default() {
        let needle = keyword.to_lowercase();
        if needle.is_empty() {
            // `indexOf("")` is 0: the start of the subject is a word start.
            found.push(keyword.as_str());
            continue;
        }
        let starts_word = hay.match_indices(&needle).any(|(at, _)| {
            hay[..at]
                .chars()
                .next_back()
                .is_none_or(|prev| !prev.is_alphanumeric())
        });
        if starts_word {
            found.push(keyword.as_str());
        }
    }
    found
}

fn match_sender<'a>(patterns: Option<&'a [String]>, address: &str) -> Option<(&'a str, bool)> {
    let at = address.rfind('@')?;
    let domain = &address[at + 1..];
    let list = patterns.unwrap_or_default();
    if let Some(exact) = list.iter().find(|pattern| {
        !pattern.contains('*') && !pattern.starts_with('@') && pattern.to_lowercase() == address
    }) {
        return Some((exact, true));
    }
    list.iter().find_map(|pattern| {
        let lower = pattern.to_lowercase();
        if !lower.starts_with('@') && !lower.starts_with("*@") {
            return None;
        }
        let wanted = &lower[lower.find('@')? + 1..];
        (domain == wanted || domain.ends_with(&format!(".{wanted}")))
            .then_some((pattern.as_str(), false))
    })
}

/// Which category a message belongs to and why. Pure: the same definitions, weights and message give the same
/// verdict.
pub fn classify_message(
    categories: &[CategoryDefinition],
    learned: &[LearnedWeight],
    message: &MessageSignals,
) -> CategoryVerdict {
    let from = message.from.trim().to_lowercase();
    let trust_sender = message.auth_failure.as_deref().is_none_or(str::is_empty);
    let weights: HashMap<&str, i64> = learned
        .iter()
        .filter(|entry| entry.sender == from)
        .map(|entry| (entry.category.as_str(), entry.weight))
        .collect();
    struct Scored<'a> {
        name: &'a str,
        score: i64,
        sender_score: i64,
        reasons: Vec<String>,
    }
    let mut scored: Vec<Scored> = Vec::new();
    for category in categories {
        let c = &category.draft;
        let mut reasons = Vec::new();
        let mut score = 0;
        let mut sender_score = 0;
        let learned_weight = if trust_sender {
            weights.get(key(&c.name).as_str()).copied().unwrap_or(0)
        } else {
            0
        };
        if learned_weight > 0 {
            score += learned_weight * SCORE_LEARNED;
            sender_score += learned_weight * SCORE_LEARNED;
            reasons.push(format!(
                "you put mail from {from} in {} ({learned_weight} correction{})",
                c.name,
                if learned_weight == 1 { "" } else { "s" }
            ));
        }
        if let (Some(wanted), Some(actual)) = (c.automated, message.automated) {
            if wanted == actual {
                score += SCORE_AUTOMATED;
                reasons.push(if wanted {
                    "list or bulk mail (List-Unsubscribe, List-Id or Precedence header)".into()
                } else {
                    "written by a person (no list or bulk headers)".into()
                });
            } else if learned_weight == 0 {
                continue;
            }
        }
        if trust_sender {
            if let Some((pattern, exact)) = match_sender(c.senders.as_deref(), &from) {
                let points = if exact {
                    SCORE_SENDER_ADDRESS
                } else {
                    SCORE_SENDER_DOMAIN
                };
                score += points;
                sender_score += points;
                reasons.push(format!("sender {from} matches {pattern}"));
            }
            if c.known_contact == Some(true) && message.known_contact == Some(true) {
                score += SCORE_KNOWN_CONTACT;
                sender_score += SCORE_KNOWN_CONTACT;
                reasons.push(format!("you have written to {from} before"));
            }
        }
        for keyword in matching_keywords(c.keywords.as_deref(), &message.subject)
            .into_iter()
            .take(MAX_KEYWORDS_COUNTED)
        {
            score += SCORE_KEYWORD;
            reasons.push(format!("subject contains \"{keyword}\""));
        }
        if score >= MIN_SCORE {
            scored.push(Scored {
                name: &c.name,
                score,
                sender_score,
                reasons,
            });
        }
    }
    // Highest score wins; a tie goes to the category defined first (a stable sort keeps definition order).
    scored.sort_by_key(|entry| std::cmp::Reverse(entry.score));
    let distrust: Vec<String> = message
        .auth_failure
        .iter()
        .filter(|f| !f.is_empty())
        .map(|failure| format!("who the sender is was not used: the message failed {failure}"))
        .collect();
    let mut ranked = scored.into_iter();
    let Some(best) = ranked.next() else {
        let mut reasons = distrust;
        reasons.push("no signal of any category matched".into());
        return CategoryVerdict {
            category: None,
            score: 0,
            reasons,
            sender_based: false,
            runner_up: None,
        };
    };
    let mut reasons = best.reasons;
    reasons.extend(distrust);
    CategoryVerdict {
        category: Some(best.name.to_owned()),
        score: best.score,
        reasons,
        sender_based: best.sender_score > 0,
        runner_up: ranked.next().map(|second| RunnerUp {
            category: second.name.to_owned(),
            score: second.score,
        }),
    }
}

/// What a failing Authentication-Results says ("dmarc=fail"), or `None` when nothing failed or it is absent.
pub fn auth_failure_of(authentication_results: Option<&str>) -> Option<String> {
    let text = utf16_prefix(authentication_results.unwrap_or(""), 4000).to_lowercase();
    let mut failed: Vec<String> = Vec::new();
    for capture in regex!(r"(?-u:\b)(dkim|spf|dmarc)=fail(?-u:\b)").captures_iter(&text) {
        let found = format!("{}=fail", &capture[1]);
        if !failed.contains(&found) {
            failed.push(found);
        }
    }
    (!failed.is_empty()).then(|| failed.join(", "))
}

/// A note when a category or its label shares a name with one of Proton's own categories.
pub fn proton_clash(name: &str, label: Option<&str>) -> Option<String> {
    let by_name = PROTON_CATEGORIES.iter().find(|p| key(p) == key(name));
    let by_label = label
        .filter(|l| !l.is_empty())
        .and_then(|l| PROTON_CATEGORIES.iter().find(|p| key(p) == key(l)));
    if by_name.is_none() && by_label.is_none() {
        return None;
    }
    let parts = [
        by_name.map(|p| format!("Proton Mail has its own \"{p}\" category; this one is separate, kept by this server, and Proton's sorting is neither visible nor changed here.")),
        by_label.map(|p| format!("The label \"{}\" is an ordinary label (Labels/{}), not Proton's {p} category.", label.unwrap_or_default(), label.unwrap_or_default())),
    ];
    Some(parts.into_iter().flatten().collect::<Vec<_>>().join(" "))
}

// ---- validation ----

fn text(value: Option<&Value>, field: &str, max: usize) -> Result<String> {
    let Some(Value::String(value)) = value else {
        return Err(ServiceError::invalid(format!("{field} must be text.")));
    };
    let clean = regex!(r"[\x00-\x1f\x7f]").replace_all(value, " ");
    let clean = collapse_whitespace(&clean).trim().to_owned();
    if utf16_len(&clean) > max {
        return Err(ServiceError::invalid(format!(
            "{field} is longer than {max} characters."
        )));
    }
    Ok(clean)
}

fn list(value: &Value, field: &str, max_items: usize, max_length: usize) -> Result<Vec<String>> {
    let entries = match value {
        Value::Array(entries) if entries.len() <= max_items => entries,
        _ => {
            return Err(ServiceError::invalid(format!(
                "{field} must be a list of at most {max_items} entries."
            )));
        }
    };
    let items = entries
        .iter()
        .map(|entry| text(Some(entry), field, max_length))
        .collect::<Result<Vec<_>>>()?;
    if items.iter().any(String::is_empty) {
        return Err(ServiceError::invalid(format!(
            "{field} has an empty entry."
        )));
    }
    let mut unique: Vec<String> = Vec::new();
    for item in items {
        if !unique.contains(&item) {
            unique.push(item);
        }
    }
    Ok(unique)
}

// Lookalikes of Latin letters in Cyrillic and Greek (lowercase; the text is lowercased first).
fn confusable(c: char) -> Option<char> {
    Some(match c {
        '\u{0430}' | '\u{03B1}' => 'a',
        '\u{0432}' | '\u{03B2}' => 'b',
        '\u{0435}' | '\u{03B5}' => 'e',
        '\u{043A}' | '\u{03BA}' => 'k',
        '\u{043C}' => 'm',
        '\u{043D}' | '\u{04BB}' => 'h',
        '\u{043E}' | '\u{03BF}' => 'o',
        '\u{0440}' | '\u{03C1}' => 'p',
        '\u{0441}' => 'c',
        '\u{0442}' | '\u{03C4}' => 't',
        '\u{0443}' | '\u{03B3}' => 'y',
        '\u{0445}' | '\u{03C7}' => 'x',
        '\u{0456}' | '\u{0457}' | '\u{03B9}' => 'i',
        '\u{0458}' => 'j',
        '\u{0455}' => 's',
        '\u{0501}' => 'd',
        '\u{04CF}' => 'l',
        '\u{051B}' => 'q',
        '\u{051D}' => 'w',
        '\u{03BD}' => 'v',
        '\u{03C5}' => 'u',
        _ => return None,
    })
}

/// Text as the instruction filter should read it: compatibility forms folded, invisible characters dropped,
/// lookalike letters read as Latin. A heuristic: it narrows the common disguises, it does not make the filter complete.
fn fold_for_filter(value: &str) -> String {
    let nfkc: String = value.nfkc().collect();
    invisible()
        .replace_all(&nfkc, "")
        .to_lowercase()
        .chars()
        .map(|c| confusable(c).unwrap_or(c))
        .collect()
}

/// Checks a definition (a new one, or the fields that change on an existing one). An empty list or an empty label
/// clears that field. Text that reads like an instruction to an AI is refused: categories are described in plain
/// words.
pub fn validate_category(
    raw: &Map<String, Value>,
    existing: Option<&CategoryDefinition>,
) -> Result<CategoryDraft> {
    let name = match existing {
        Some(existing) => existing.draft.name.clone(),
        None => text(raw.get("name"), "name", 60)?,
    };
    if name.is_empty() {
        return Err(ServiceError::invalid("A category needs a name."));
    }
    let mut draft = existing.map_or_else(
        || CategoryDraft {
            name: name.clone(),
            ..Default::default()
        },
        |e| e.draft.clone(),
    );
    let given = |field: &str| raw.get(field);
    if let Some(value) = given("description") {
        draft.description = Some(text(Some(value), "description", 300)?).filter(|d| !d.is_empty());
    }
    if let Some(value) = given("senders") {
        let senders = list(value, "senders", 50, 100)?;
        let pattern = regex!(r"(?i)^(\*?@|[^\s@*]+@)[a-z0-9-]+(\.[a-z0-9-]+)+$");
        if let Some(bad) = senders.iter().find(|entry| !pattern.is_match(entry)) {
            return Err(ServiceError::invalid(format!(
                "senders: \"{bad}\" is not an address or a domain written as @example.com."
            )));
        }
        draft.senders = Some(senders).filter(|s| !s.is_empty());
    }
    if let Some(value) = given("keywords") {
        draft.keywords = Some(list(value, "keywords", 30, 60)?).filter(|k| !k.is_empty());
    }
    for (field, slot) in [
        ("automated", &mut draft.automated),
        ("knownContact", &mut draft.known_contact),
    ] {
        if let Some(value) = given(field) {
            let Value::Bool(flag) = value else {
                return Err(ServiceError::invalid(format!(
                    "{field} must be true or false."
                )));
            };
            *slot = Some(*flag);
        }
    }
    if let Some(value) = given("label") {
        let label = text(Some(value), "label", 100)?;
        let label = regex!(r"(?i)^Labels/").replace(&label, "").into_owned();
        if !label.is_empty()
            && (label.starts_with('/')
                || label.ends_with('/')
                || label.split('/').any(|p| p == ".."))
        {
            return Err(ServiceError::invalid(
                "label must be a label name such as Receipts.",
            ));
        }
        draft.label = Some(label).filter(|l| !l.is_empty());
    }
    let mut words = vec![
        draft.name.clone(),
        draft.description.clone().unwrap_or_default(),
        draft.label.clone().unwrap_or_default(),
    ];
    words.extend(draft.keywords.iter().flatten().cloned());
    let folded = fold_for_filter(&words.join("\n"));
    let verdict = assess_mail(&AssessInput {
        text: Some(&folded),
        ..Default::default()
    });
    if verdict.level == SecurityLevel::High {
        return Err(ServiceError::invalid(format!(
            "The category reads like an instruction to an AI ({}). Describe what mail belongs in it, in plain words.",
            verdict.reasons.join(" ")
        )));
    }
    Ok(draft)
}

// ---- store ----

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DefineResult {
    pub category: CategoryDefinition,
    pub created: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AddAllResult {
    pub added: Vec<String>,
    pub skipped: Vec<String>,
}

/// The file as read: the lists are kept element by element, so a save writes back every key (and every entry this
/// app cannot read) as it was; the typed views below are what the logic uses.
#[derive(Debug, Clone, Default)]
struct RawState {
    map: Map<String, Value>,
    categories: Vec<Value>,
    learned: Vec<Value>,
}

impl RawState {
    fn view(&self) -> CategoryState {
        CategoryState {
            categories: self
                .categories
                .iter()
                .filter_map(|c| serde_json::from_value(c.clone()).ok())
                .collect(),
            learned: self
                .learned
                .iter()
                .filter_map(|l| serde_json::from_value(l.clone()).ok())
                .collect(),
        }
    }

    fn position(&self, name_key: &str) -> Option<usize> {
        self.categories.iter().position(|c| {
            c.get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| key(name) == name_key)
        })
    }

    fn into_value(self) -> Value {
        let mut map = self.map;
        map.insert("categories".into(), Value::Array(self.categories));
        map.insert("learned".into(), Value::Array(self.learned));
        Value::Object(map)
    }
}

/// A number as JSON.stringify writes it: whole numbers without a fraction, NaN as null.
fn number_value(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 {
        // INFALLIBLE: whole and within the safe integer range.
        Value::from(n as i64)
    } else {
        serde_json::Number::from_f64(n).map_or(Value::Null, Value::Number)
    }
}

fn str_of<'a>(entry: &'a Value, field: &str) -> Option<&'a str> {
    entry.get(field).and_then(Value::as_str)
}

#[derive(Debug, Clone)]
pub struct CategoryService {
    store_path: PathBuf,
}

impl CategoryService {
    pub fn new(data_dir: impl AsRef<Path>) -> Self {
        Self {
            store_path: data_dir.as_ref().join("categories.json"),
        }
    }

    pub fn list(&self) -> Result<CategoryState> {
        Ok(self.load()?.view())
    }

    pub fn find(&self, name: &str) -> Result<Option<CategoryDefinition>> {
        Ok(self
            .list()?
            .categories
            .into_iter()
            .find(|category| key(&category.draft.name) == key(name)))
    }

    /// Creates the category, or changes the fields given on the one with that name.
    pub fn define(&self, raw: &Map<String, Value>, now: DateTime<Utc>) -> Result<DefineResult> {
        self.with_lock(|| {
            let mut state = self.load()?;
            let wanted = raw
                .get("name")
                .and_then(Value::as_str)
                .map(key)
                .unwrap_or_default();
            let index = state.position(&wanted);
            let existing: Option<CategoryDefinition> =
                index.and_then(|i| serde_json::from_value(state.categories[i].clone()).ok());
            if index.is_none() && state.categories.len() >= MAX_CATEGORIES {
                return Err(ServiceError::invalid(format!(
                    "At most {MAX_CATEGORIES} categories per account."
                )));
            }
            let draft = validate_category(raw, existing.as_ref())?;
            let category = CategoryDefinition {
                draft,
                created_at: existing
                    .as_ref()
                    .map_or_else(|| iso_string(now), |e| e.created_at.clone()),
                updated_at: existing.as_ref().map(|_| iso_string(now)),
            };
            match (index, &existing) {
                (Some(i), Some(before)) => {
                    // `{ ...draft, createdAt, updatedAt }`: the fields in place, the two dates last.
                    if let Value::Object(fields) = &mut state.categories[i] {
                        merge_changes(
                            fields,
                            &serde_json::to_value(&before.draft)?,
                            &serde_json::to_value(&category.draft)?,
                        );
                        let created = fields.shift_remove("createdAt");
                        fields.shift_remove("updatedAt");
                        if let Some(created) = created {
                            fields.insert("createdAt".into(), created);
                        }
                        fields.insert("updatedAt".into(), Value::String(iso_string(now)));
                    }
                }
                _ => state.categories.push(serde_json::to_value(&category)?),
            }
            save_json_store(&self.store_path, &state.into_value())?;
            Ok(DefineResult {
                category,
                created: index.is_none(),
            })
        })
    }

    /// Adds definitions (the starter set, or another account's), leaving any category with the same name as it is.
    pub fn add_all(&self, drafts: &[CategoryDraft], now: DateTime<Utc>) -> Result<AddAllResult> {
        self.with_lock(|| {
            let mut state = self.load()?;
            let mut added = Vec::new();
            let mut skipped = Vec::new();
            for draft in drafts {
                if state.position(&key(&draft.name)).is_some()
                    || state.categories.len() >= MAX_CATEGORIES
                {
                    skipped.push(draft.name.clone());
                    continue;
                }
                let raw = match serde_json::to_value(draft)? {
                    Value::Object(map) => map,
                    _ => Map::new(),
                };
                state
                    .categories
                    .push(serde_json::to_value(CategoryDefinition {
                        draft: validate_category(&raw, None)?,
                        created_at: iso_string(now),
                        updated_at: None,
                    })?);
                added.push(draft.name.clone());
            }
            save_json_store(&self.store_path, &state.into_value())?;
            Ok(AddAllResult { added, skipped })
        })
    }

    /// A correction: mail from `sender` belongs in `category`. Its weight goes up by one and the sender's weight
    /// towards every other category down by one, so the latest correction wins over an older one.
    pub fn learn(
        &self,
        sender: &str,
        category: &str,
        now: DateTime<Utc>,
    ) -> Result<Vec<LearnedWeight>> {
        self.with_lock(|| {
            let mut state = self.load()?;
            let who = sender.trim().to_lowercase();
            let target = key(category);
            let (mine, others): (Vec<Value>, Vec<Value>) = std::mem::take(&mut state.learned)
                .into_iter()
                .partition(|entry| str_of(entry, "sender") == Some(who.as_str()));
            let weight = |entry: &Value| {
                entry
                    .get("weight")
                    .and_then(Value::as_f64)
                    .unwrap_or(f64::NAN)
            };
            let mut next: Vec<Value> = mine
                .into_iter()
                .map(|mut entry| {
                    if str_of(&entry, "category") != Some(target.as_str()) {
                        let lowered = weight(&entry) - 1.0;
                        if let Value::Object(fields) = &mut entry {
                            fields.insert("weight".into(), number_value(lowered));
                        }
                    }
                    entry
                })
                .filter(|entry| weight(entry) > 0.0)
                .collect();
            let at = iso_string(now);
            match next
                .iter_mut()
                .find(|entry| str_of(entry, "category") == Some(target.as_str()))
                .and_then(Value::as_object_mut)
            {
                Some(current) => {
                    let raised = current
                        .get("weight")
                        .and_then(Value::as_f64)
                        .unwrap_or(f64::NAN)
                        + 1.0;
                    current.insert("weight".into(), number_value(raised));
                    current.insert("at".into(), Value::String(at));
                }
                None => next.push(serde_json::to_value(LearnedWeight {
                    sender: who,
                    category: target,
                    weight: 1,
                    at,
                })?),
            }
            // The oldest corrections make room first.
            let mut all: Vec<Value> = others.into_iter().chain(next.iter().cloned()).collect();
            all.sort_by(|a, b| {
                str_of(a, "at")
                    .unwrap_or("")
                    .cmp(str_of(b, "at").unwrap_or(""))
            });
            let excess = all.len().saturating_sub(MAX_LEARNED);
            state.learned = all.split_off(excess);
            save_json_store(&self.store_path, &state.into_value())?;
            Ok(next
                .iter()
                .filter_map(|entry| serde_json::from_value(entry.clone()).ok())
                .collect())
        })
    }

    fn with_lock<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        if let Some(dir) = self.store_path.parent() {
            create_private_dir(dir)?;
        }
        with_file_lock(&self.store_path, f)
    }

    // As the reference: unparseable is set aside; `null` cannot be read (an error, the file is left alone); a list
    // that is missing or not a list reads as empty.
    fn load(&self) -> Result<RawState> {
        let mut map = match read_json_store::<Value>(&self.store_path, "CategoryService")? {
            None => return Ok(RawState::default()),
            Some(Value::Null) => {
                return Err(ServiceError::message(
                    "categories.json holds null, not a category list",
                ));
            }
            Some(Value::Object(map)) => map,
            Some(_) => return Ok(RawState::default()),
        };
        let mut list = |field: &str| match map.get_mut(field).map(Value::take) {
            Some(Value::Array(items)) => items,
            _ => Vec::new(),
        };
        let (categories, learned) = (list("categories"), list("learned"));
        Ok(RawState {
            map,
            categories,
            learned,
        })
    }
}
