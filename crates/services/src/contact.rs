//! What the user said about the people they write with, for one account: a display name, tags (such as vip), notes,
//! and which addresses are one person. Message counts, dates and names from headers are not stored: they come from
//! the local index each time. A record that no longer says anything (one address, nothing set) is removed.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use indexmap::IndexMap;
use pmb_core::account_identity::ensure_account_identity_matches;
use pmb_core::contact_text::{clean_contact_text, fold_text, normalize_contact_address};
use pmb_core::file_lock::with_file_lock;
use pmb_core::js::{now_iso, utf16_len, utf16_prefix};
use pmb_core::regex;
use pmb_core::regular_file::read_regular_file;
use pmb_core::types::ProtonMailConfig;
use pmb_core::vcard::{CONTACT_NAME_MAX, CONTACT_NOTES_MAX, CONTACT_ORG_MAX, ParsedVCard};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::error::{Result, ServiceError};
use crate::store::{clean_orphaned_temp_files, save_json_store};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContactRecord {
    pub id: String,
    /// Lowercased; an address belongs to at most one record.
    pub addresses: Vec<String>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub display_name: Option<String>,
    /// "import" when the name came from an imported vCard file (text someone else wrote), absent when the user set it.
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub display_name_from: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub org: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub tags: Option<Vec<String>>,
    /// Nicknames and other ways the user refers to this person; unique across the store (case and diacritics ignored).
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub aliases: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub notes: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// A change to one person. `Some(None)` is the reference's `null` (clear it).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ContactPatch {
    /// null or "" clears it.
    pub display_name: Option<Option<String>>,
    pub notes: Option<Option<String>>,
    pub add_tags: Option<Vec<String>>,
    pub remove_tags: Option<Vec<String>>,
    /// Replaces the list of aliases; an empty list clears it.
    pub aliases: Option<Vec<String>>,
    /// Another address of the same person: its record (if any) is merged into this one.
    pub merge_with: Option<String>,
    /// Split this address out of the person it was merged into.
    pub unmerge: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContactImportOutcome {
    pub added: u64,
    pub updated: u64,
    pub unchanged: u64,
    /// Addresses of a card that names a known person but are not that person's yet (or belong to another one); left
    /// out. A file never attaches an address to a person. First 20; `conflict_count` is the total.
    pub conflicts: Vec<String>,
    pub conflict_count: u64,
    /// Names of cards left out because the name is an alias of another person. First 20; `name_conflict_count` is
    /// the total.
    pub name_conflicts: Vec<String>,
    pub name_conflict_count: u64,
    /// Cards not imported because the store is full.
    pub over_limit: u64,
}

/// The store: typed records for the logic, and the file as read, so that a save writes back every key it does not
/// change (keys this app does not know, values of the wrong type, records it cannot read) in its place.
#[derive(Debug, Clone, Default)]
struct ContactFile {
    /// The top-level keys, `items` included (its value is rebuilt on save).
    map: Map<String, Value>,
    /// The records as read (after the reference's cleaning of names and aliases).
    raw: Map<String, Value>,
    /// What each typed record serialized to when read: only fields that differ from it are written.
    read_as: HashMap<String, Value>,
    items: IndexMap<String, ContactRecord>,
}

fn empty_store() -> ContactFile {
    let mut map = Map::new();
    map.insert("version".into(), Value::from(1));
    map.insert("items".into(), Value::Null);
    ContactFile {
        map,
        ..Default::default()
    }
}

impl ContactFile {
    fn to_value(&self) -> Result<Value> {
        let mut items = Map::new();
        for (id, raw) in &self.raw {
            match (self.items.get(id), self.read_as.get(id)) {
                (Some(record), Some(before)) => {
                    let mut raw = raw.clone();
                    if let Value::Object(fields) = &mut raw {
                        merge_changes(fields, before, &serde_json::to_value(record)?);
                    }
                    items.insert(id.clone(), raw);
                }
                // Read, then removed by this call.
                (None, Some(_)) => {}
                // Never typed (a record this app cannot read): kept as it was.
                _ => {
                    items.insert(id.clone(), raw.clone());
                }
            }
        }
        for (id, record) in &self.items {
            if !self.raw.contains_key(id) {
                items.insert(id.clone(), serde_json::to_value(record)?);
            }
        }
        let mut map = self.map.clone();
        map.insert("items".into(), Value::Object(items));
        Ok(Value::Object(map))
    }
}

/// Writes into `raw` the fields whose value differs between `before` and `after` (two serialized forms of one
/// record): changed or new ones are set (a new key goes last, as in JS), dropped ones removed. Everything else in
/// `raw` stays as it was, in its place.
pub(crate) fn merge_changes(raw: &mut Map<String, Value>, before: &Value, after: &Value) {
    let empty = Map::new();
    let before = before.as_object().unwrap_or(&empty);
    let after = after.as_object().unwrap_or(&empty);
    for (key, value) in after {
        if before.get(key) != Some(value) {
            raw.insert(key.clone(), value.clone());
        }
    }
    for key in before.keys() {
        if !after.contains_key(key) {
            raw.shift_remove(key);
        }
    }
}

/// For an optional field the reference read leniently: a value of the wrong type reads as absent (and, through
/// `merge_changes`, stays in the file untouched).
pub(crate) fn lenient<'de, D, T>(deserializer: D) -> std::result::Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let value = Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).ok())
}

pub const MAX_CONTACTS: usize = 10_000;
const MAX_ADDRESSES: usize = 50;
const MAX_TAGS: usize = 20;
pub const MAX_ALIASES: usize = 10;
pub const ALIAS_MAX: usize = 40;
const SOURCE: &str = "ContactService";

pub fn require_contact_address(value: &str, field: &str) -> Result<String> {
    normalize_contact_address(value)
        .ok_or_else(|| ServiceError::invalid(format!("{field} must be an e-mail address.")))
}

fn normalize_tag(value: &str) -> Result<String> {
    let tag = value.trim().to_lowercase();
    if !regex!(r"^[\p{L}\p{N}_-]{1,32}$").is_match(&tag) {
        return Err(ServiceError::invalid(format!(
            "\"{}\" is not a tag: use 1-32 letters, digits, \"-\" or \"_\", for example vip.",
            utf16_prefix(value, 40)
        )));
    }
    Ok(tag)
}

/// The aliases as they are stored: cleaned, trimmed, case/accent duplicates dropped. An alias that is not allowed is
/// an InvalidArgument error.
pub fn normalize_aliases(values: &[String]) -> Result<Vec<String>> {
    let mut seen = HashSet::new();
    let mut aliases = Vec::new();
    for value in values {
        let alias = clean_contact_text(value, 1000, false);
        if alias.is_empty() {
            return Err(ServiceError::invalid("An alias cannot be empty."));
        }
        if alias.contains('@') {
            return Err(ServiceError::invalid(format!(
                "\"{}\" is not an alias: an alias is a name or nickname, not an address (no \"@\").",
                utf16_prefix(&alias, 40)
            )));
        }
        if utf16_len(&alias) > ALIAS_MAX {
            return Err(ServiceError::invalid(format!(
                "\"{}...\" is too long for an alias: use at most {ALIAS_MAX} characters.",
                utf16_prefix(&alias, 40)
            )));
        }
        if seen.insert(fold_text(&alias)) {
            aliases.push(alias);
        }
    }
    if aliases.len() > MAX_ALIASES {
        return Err(ServiceError::invalid(format!(
            "A person can have at most {MAX_ALIASES} aliases."
        )));
    }
    Ok(aliases)
}

fn non_empty(value: Option<&String>) -> bool {
    value.is_some_and(|v| !v.is_empty())
}

fn says(record: &ContactRecord) -> bool {
    record.addresses.len() > 1
        || non_empty(record.display_name.as_ref())
        || non_empty(record.org.as_ref())
        || non_empty(record.notes.as_ref())
        || record.tags.as_ref().is_some_and(|t| !t.is_empty())
        || record.aliases.as_ref().is_some_and(|a| !a.is_empty())
}

fn person_label(record: &ContactRecord) -> String {
    let first = record.addresses.first().map_or("", String::as_str);
    match record.display_name.as_deref().filter(|n| !n.is_empty()) {
        Some(name) => format!("{name} ({first})"),
        None => first.to_owned(),
    }
}

// Aliases and display names of two people must not collide (either way round): a nickname that is another person's
// name would send mail meant for them to someone else.
fn assert_aliases_free(store: &ContactFile, record_id: &str, aliases: &[String]) -> Result<()> {
    let others = || store.items.values().filter(|entry| entry.id != record_id);
    for alias in aliases {
        let key = fold_text(alias);
        if let Some(owner) = others().find(|entry| {
            entry
                .aliases
                .iter()
                .flatten()
                .any(|used| fold_text(used) == key)
        }) {
            return Err(ServiceError::invalid(format!(
                "The alias \"{alias}\" is already used by {}. Remove it there first, or pick another alias.",
                person_label(owner)
            )));
        }
        if let Some(named) = others().find(|entry| {
            entry
                .display_name
                .as_deref()
                .is_some_and(|name| !name.is_empty() && fold_text(name) == key)
        }) {
            return Err(ServiceError::invalid(format!(
                "The alias \"{alias}\" is the name of {}; an alias that is another person's name would send mail meant for them to this person. Pick another alias.",
                person_label(named)
            )));
        }
    }
    Ok(())
}

fn assert_name_free(store: &ContactFile, record_id: &str, name: &str) -> Result<()> {
    let key = fold_text(name);
    if let Some(owner) = store.items.values().find(|entry| {
        entry.id != record_id
            && entry
                .aliases
                .iter()
                .flatten()
                .any(|used| fold_text(used) == key)
    }) {
        return Err(ServiceError::invalid(format!(
            "The name \"{name}\" is an alias of {}; a name that is another person's alias would send mail meant for them to this person. Pick another name, or remove the alias there first.",
            person_label(owner)
        )));
    }
    Ok(())
}

fn record_of<'a>(store: &'a ContactFile, address: &str) -> Option<&'a ContactRecord> {
    store
        .items
        .values()
        .find(|record| record.addresses.iter().any(|a| a == address))
}

/// A person as the store holds them, for showing: the name and where it came from, the aliases and every address.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersonView {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// "imported": the name came from an imported vCard file; "you": the user set it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name_source: Option<String>,
    /// The organisation (only an import sets one).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org: Option<String>,
    pub aliases: Vec<String>,
    pub tags: Vec<String>,
    pub addresses: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewBefore {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<PersonView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_with: Option<PersonView>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewAfter {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contact: Option<PersonView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub split_from: Option<PersonView>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContactPreview {
    /// The address the call is about, as the store would read it (lowercased, mailto: and brackets removed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Why the call would be refused (the error it would raise); nothing else is meaningful then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused: Option<String>,
    /// The organisation of the merged-in person that the merge does not keep.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dropped_organisation: Option<String>,
    /// The people the call names, as stored now.
    pub before: PreviewBefore,
    /// What would be stored: the person holding `address` afterwards and, after an unmerge, the person who stays.
    pub after: PreviewAfter,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportRow {
    /// "new person", "adds to an existing person", "nothing new to store", "nothing to store" or
    /// "not stored: the store is full".
    pub status: String,
    /// Addresses of the card that are not attached because they belong to another person (or to the known person
    /// the card names).
    pub addresses_left_out: Vec<String>,
    /// The card's name, left out because it is an alias of another person.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name_left_out: Option<String>,
    /// The person the card ends up as in the store, none when nothing is stored for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub person: Option<PersonView>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportPreview {
    pub outcome: ContactImportOutcome,
    pub rows: Vec<ImportRow>,
}

/// What `update` stores (or would store).
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContactUpdate {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contact: Option<ContactRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub split_from: Option<ContactRecord>,
}

/// How many cards an import question lists (and so how many rows its digest covers).
pub const IMPORT_PREVIEW_ROWS: usize = 20;

fn digest_of<T: Serialize>(value: &T) -> String {
    // INFALLIBLE: these previews are plain data (strings, numbers, lists), which always serialize.
    let json = serde_json::to_string(value).unwrap_or_default();
    hex::encode(Sha256::digest(json.as_bytes()))
}

/// A digest of what a set_contact would store (and of the people it starts from). The approval binds to it;
/// `update` recomputes it inside the store lock.
pub fn contact_preview_digest(preview: &ContactPreview) -> String {
    digest_of(preview)
}

/// The same for an import: its outcome and the rows its question lists.
pub fn import_preview_digest(preview: &ImportPreview) -> String {
    digest_of(preview)
}

/// The text of the reference's StaleContactError: the contact store is no longer what the person was shown when
/// they were asked (or it could not be shown).
pub const STALE_CONTACT_MESSAGE: &str = "The contact store changed after the person was asked, or what the call would do could not be shown to them.";

/// Whether `error` is the reference's StaleContactError.
pub fn is_stale_contact_error(error: &ServiceError) -> bool {
    matches!(error, ServiceError::Message(text) if text == STALE_CONTACT_MESSAGE)
}

pub fn person_view(record: Option<&ContactRecord>) -> Option<PersonView> {
    let record = record?;
    let name = record.display_name.clone().filter(|n| !n.is_empty());
    Some(PersonView {
        name_source: name.as_ref().map(|_| {
            if record.display_name_from.as_deref() == Some("import") {
                "imported".into()
            } else {
                "you".into()
            }
        }),
        name,
        org: record.org.clone().filter(|o| !o.is_empty()),
        aliases: record.aliases.clone().unwrap_or_default(),
        tags: record.tags.clone().unwrap_or_default(),
        addresses: record.addresses.clone(),
    })
}

fn preview_on(store: &ContactFile, address: &str, patch: &ContactPatch) -> Result<ContactPreview> {
    let target = normalize_contact_address(address);
    let other = patch
        .merge_with
        .as_deref()
        .filter(|m| !m.is_empty())
        .and_then(normalize_contact_address);
    let before = PreviewBefore {
        address: person_view(target.as_deref().and_then(|t| record_of(store, t))),
        merge_with: person_view(other.as_deref().and_then(|o| record_of(store, o))),
    };
    let mut copy = store.clone();
    match apply_patch(&mut copy, address, patch, &now_iso()) {
        Ok(result) => {
            // A merge keeps the first person's organisation; the merged-in person's, when it differs, is lost.
            let theirs = before.merge_with.as_ref().and_then(|p| p.org.clone());
            let dropped = theirs.filter(|theirs| {
                non_empty(patch.merge_with.as_ref())
                    && result.contact.as_ref().is_some_and(|c| {
                        fold_text(c.org.as_deref().unwrap_or("")) != fold_text(theirs)
                    })
            });
            Ok(ContactPreview {
                target,
                refused: None,
                dropped_organisation: dropped,
                before,
                after: PreviewAfter {
                    contact: person_view(result.contact.as_ref()),
                    split_from: person_view(result.split_from.as_ref()),
                },
            })
        }
        Err(ServiceError::InvalidArgument(error)) => Ok(ContactPreview {
            target,
            refused: Some(error.0),
            dropped_organisation: None,
            before,
            after: PreviewAfter::default(),
        }),
        Err(error) => Err(error),
    }
}

fn preview_import_on(store: &ContactFile, cards: &[ParsedVCard], rows: usize) -> ImportPreview {
    let mut trace = Vec::new();
    let outcome = apply_cards(
        &mut store.clone(),
        cards,
        &now_iso(),
        Some((&mut trace, rows)),
    );
    ImportPreview {
        outcome,
        rows: trace,
    }
}

fn dedupe(items: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in items {
        if !out.contains(&item) {
            out.push(item);
        }
    }
    out
}

fn imported_names_of(record: Option<&ContactRecord>) -> Vec<String> {
    record
        .filter(|r| r.display_name_from.as_deref() == Some("import"))
        .and_then(|r| r.display_name.clone())
        .filter(|n| !n.is_empty())
        .into_iter()
        .collect()
}

// Sets (or clears) a display name. The name keeps its "imported" mark only when it is exactly a name that came from
// an imported file and is part of this call (the person's own or the one merged in); any other name is the user's.
fn set_display_name(
    store: &ContactFile,
    record: &mut ContactRecord,
    value: Option<&str>,
    imported_names: &[String],
) -> Result<()> {
    let name = value.map_or_else(String::new, |v| {
        clean_contact_text(v, CONTACT_NAME_MAX, false)
    });
    if !name.is_empty() {
        assert_name_free(store, &record.id, &name)?;
    }
    record.display_name_from =
        (!name.is_empty() && imported_names.contains(&name)).then(|| "import".to_owned());
    record.display_name = Some(name).filter(|n| !n.is_empty());
    Ok(())
}

// The one place a set_contact is carried out: update() stores its result, preview() shows it without storing.
fn apply_patch(
    store: &mut ContactFile,
    address: &str,
    patch: &ContactPatch,
    now: &str,
) -> Result<ContactUpdate> {
    let target = require_contact_address(address, "address")?;
    let add_tags = patch
        .add_tags
        .iter()
        .flatten()
        .map(|t| normalize_tag(t))
        .collect::<Result<Vec<_>>>()?;
    let remove_tags = patch
        .remove_tags
        .iter()
        .flatten()
        .map(|t| normalize_tag(t))
        .collect::<Result<Vec<_>>>()?;
    let aliases = patch
        .aliases
        .as_deref()
        .map(normalize_aliases)
        .transpose()?;
    let merge_with = patch
        .merge_with
        .as_deref()
        .map(|m| require_contact_address(m, "mergeWith"))
        .transpose()?;
    if merge_with.as_deref() == Some(target.as_str()) {
        return Err(ServiceError::invalid(
            "mergeWith must be another address than address.",
        ));
    }
    if patch.unmerge
        && (merge_with.is_some()
            || !add_tags.is_empty()
            || !remove_tags.is_empty()
            || patch.notes.is_some())
    {
        return Err(ServiceError::invalid(
            "unmerge is done on its own; only displayName and aliases may be given with it (see below). Change the other fields in a second call.",
        ));
    }
    let existing = record_of(store, &target).cloned();

    if patch.unmerge {
        let Some(mut existing) = existing.filter(|e| e.addresses.len() >= 2) else {
            return Err(ServiceError::invalid(format!(
                "{target} is not merged with another address."
            )));
        };
        let staying: Vec<String> = existing
            .addresses
            .iter()
            .filter(|a| **a != target)
            .cloned()
            .collect();
        // The name and aliases stay with the addresses that remain in the record. Splitting one address out must not
        // leave them quietly on whoever is left: the call has to say what the remaining person is called, or clear it.
        let has_name = non_empty(existing.display_name.as_ref());
        let has_aliases = existing.aliases.as_ref().is_some_and(|a| !a.is_empty());
        if (has_name && patch.display_name.is_none()) || (has_aliases && aliases.is_none()) {
            let held = [
                existing
                    .display_name
                    .as_ref()
                    .filter(|_| has_name)
                    .map(|n| format!("the name \"{n}\"")),
                existing.aliases.as_ref().filter(|_| has_aliases).map(|a| {
                    format!(
                        "the aliases {}",
                        a.iter()
                            .map(|x| format!("\"{x}\""))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                }),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" and ");
            let staying = staying.join(", ");
            return Err(ServiceError::invalid(format!(
                "{staying} would stay behind holding {held}. Check whose they are: the name and aliases may belong to the address you are splitting out, or to no one you know. Clear them by passing displayName: null and aliases: [] in the same call, then set them again where they belong (passing the same values only keeps them with {staying})."
            )));
        }
        if let Some(name) = &patch.display_name {
            let imported = imported_names_of(Some(&existing));
            set_display_name(store, &mut existing, name.as_deref(), &imported)?;
        }
        if let Some(aliases) = aliases {
            assert_aliases_free(store, &existing.id, &aliases)?;
            existing.aliases = Some(aliases).filter(|a| !a.is_empty());
        }
        existing.addresses = staying;
        existing.updated_at = now.to_owned();
        let kept = says(&existing);
        if kept {
            store.items.insert(existing.id.clone(), existing.clone());
        } else {
            store.items.shift_remove(&existing.id);
        }
        return Ok(ContactUpdate {
            contact: None,
            split_from: kept.then_some(existing),
        });
    }

    let mut record = existing.clone().unwrap_or_else(|| ContactRecord {
        id: uuid::Uuid::new_v4().to_string(),
        addresses: vec![target.clone()],
        display_name: None,
        display_name_from: None,
        org: None,
        tags: None,
        aliases: None,
        notes: None,
        created_at: now.to_owned(),
        updated_at: now.to_owned(),
    });
    // Names that came from an imported file and are part of this call: the person's own and the merged-in one's.
    let mut imported = imported_names_of(existing.as_ref());
    let mut did_merge = false;
    // Distinct tags: a hand-edited list may repeat one.
    let tags_before = existing
        .as_ref()
        .and_then(|e| e.tags.as_ref())
        .map_or(0, |t| t.iter().collect::<HashSet<_>>().len());
    if let Some(merge_with) = merge_with
        .as_ref()
        .filter(|m| !record.addresses.contains(m))
    {
        let other = record_of(store, merge_with).cloned();
        let addresses = dedupe(
            record.addresses.iter().cloned().chain(
                other
                    .as_ref()
                    .map_or_else(|| vec![merge_with.clone()], |o| o.addresses.clone()),
            ),
        );
        if addresses.len() > MAX_ADDRESSES {
            return Err(ServiceError::invalid(format!(
                "A person can have at most {MAX_ADDRESSES} addresses."
            )));
        }
        record.addresses = addresses;
        if let Some(other) = other {
            did_merge = true;
            imported.extend(imported_names_of(Some(&other)));
            if !non_empty(record.display_name.as_ref()) && non_empty(other.display_name.as_ref()) {
                record.display_name = other.display_name.clone();
                if other.display_name_from.is_some() {
                    record.display_name_from = other.display_name_from.clone();
                }
            }
            // The first person's organisation stays; the other's is kept only when the first has none.
            if record.org.is_none() {
                record.org = other.org.clone();
            }
            let tags = dedupe(
                record
                    .tags
                    .iter()
                    .flatten()
                    .chain(other.tags.iter().flatten())
                    .cloned(),
            );
            // More than the store allows is refused after the call's own tag changes, never cut quietly.
            if !tags.is_empty() {
                record.tags = Some(tags);
            }
            // Keyed on the folded alias: the first position wins, the last spelling wins (a JS Map).
            let mut merged: IndexMap<String, String> = IndexMap::new();
            for alias in record
                .aliases
                .iter()
                .flatten()
                .chain(other.aliases.iter().flatten())
            {
                merged.insert(fold_text(alias), alias.clone());
            }
            let merged: Vec<String> = merged.into_values().collect();
            // A merge never drops an alias quietly.
            if merged.len() > MAX_ALIASES && aliases.is_none() {
                let overflow = merged[MAX_ALIASES..]
                    .iter()
                    .map(|a| format!("\"{a}\""))
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(ServiceError::invalid(format!(
                    "Merging would give this person {} aliases and at most {MAX_ALIASES} are allowed; {overflow} would not fit. Remove aliases from one of them first (or pass aliases in this call to set the list yourself).",
                    merged.len()
                )));
            }
            if !merged.is_empty() {
                record.aliases = Some(merged.into_iter().take(MAX_ALIASES).collect());
            }
            // Notes are not cut quietly either.
            let joined = [record.notes.as_ref(), other.notes.as_ref()]
                .into_iter()
                .flatten()
                .filter(|n| !n.is_empty())
                .cloned()
                .collect::<Vec<_>>()
                .join("\n\n");
            if utf16_len(&joined) > CONTACT_NOTES_MAX && patch.notes.is_none() {
                return Err(ServiceError::invalid(format!(
                    "Merging would give this person notes of {} characters ({} and {}, joined) and at most {CONTACT_NOTES_MAX} are kept. Shorten the notes of one of them first (or pass notes in this call to set them yourself).",
                    utf16_len(&joined),
                    record.notes.as_deref().map_or(0, utf16_len),
                    other.notes.as_deref().map_or(0, utf16_len)
                )));
            }
            if !joined.is_empty() {
                record.notes = Some(joined);
            }
            store.items.shift_remove(&other.id);
        }
    }
    if let Some(name) = &patch.display_name {
        set_display_name(store, &mut record, name.as_deref(), &imported)?;
    }
    if let Some(notes) = &patch.notes {
        let notes = notes.as_deref().map_or_else(String::new, |n| {
            clean_contact_text(n, CONTACT_NOTES_MAX, true)
        });
        record.notes = Some(notes).filter(|n| !n.is_empty());
    }
    if let Some(aliases) = aliases {
        assert_aliases_free(store, &record.id, &aliases)?;
        record.aliases = Some(aliases).filter(|a| !a.is_empty());
    }
    if !add_tags.is_empty() || !remove_tags.is_empty() {
        let tags: Vec<String> = dedupe(record.tags.iter().flatten().cloned().chain(add_tags))
            .into_iter()
            .filter(|tag| !remove_tags.contains(tag))
            .collect();
        if tags.len() > MAX_TAGS {
            return Err(ServiceError::invalid(format!(
                "A person can have at most {MAX_TAGS} tags."
            )));
        }
        record.tags = Some(tags).filter(|t| !t.is_empty());
    }
    // Only a merge can push a person over the limit here; a person already over it is left alone by other edits.
    let tags_after = record
        .tags
        .as_ref()
        .map_or(0, |t| t.iter().collect::<HashSet<_>>().len());
    if did_merge && tags_after > MAX_TAGS && tags_after > tags_before {
        let overflow = record
            .tags
            .iter()
            .flatten()
            .skip(MAX_TAGS)
            .map(|t| format!("\"{t}\""))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(ServiceError::invalid(format!(
            "Merging would give this person {tags_after} tags and at most {MAX_TAGS} are allowed; {overflow} would not fit. Remove tags from one of them first (or pass removeTags in this call)."
        )));
    }
    record.updated_at = now.to_owned();
    if says(&record) {
        if existing.is_none() && store.items.len() >= MAX_CONTACTS {
            return Err(ServiceError::invalid(format!(
                "The contact store is full ({MAX_CONTACTS} people)."
            )));
        }
        store.items.insert(record.id.clone(), record.clone());
        Ok(ContactUpdate {
            contact: Some(record),
            split_from: None,
        })
    } else {
        store.items.shift_remove(&record.id);
        Ok(ContactUpdate::default())
    }
}

// The one place a vCard import is carried out: import_cards() stores its result, preview_import() shows it.
fn apply_cards(
    store: &mut ContactFile,
    cards: &[ParsedVCard],
    now: &str,
    mut trace: Option<(&mut Vec<ImportRow>, usize)>,
) -> ContactImportOutcome {
    let mut outcome = ContactImportOutcome::default();
    // Thousands of cards against thousands of records: looked up in a map, not by scanning the store per address.
    let mut by_address: HashMap<String, String> = HashMap::new();
    let mut alias_owners: HashMap<String, String> = HashMap::new();
    for record in store.items.values() {
        for address in &record.addresses {
            by_address.insert(address.clone(), record.id.clone());
        }
        for alias in record.aliases.iter().flatten() {
            alias_owners.insert(fold_text(alias), record.id.clone());
        }
    }
    for card in cards {
        let mut row = ImportRow {
            status: "nothing to store".into(),
            addresses_left_out: Vec::new(),
            name_left_out: None,
            person: None,
        };
        let mut note = |row: &ImportRow, status: &str, record: Option<&ContactRecord>| {
            if let Some((rows, limit)) = trace.as_mut()
                && rows.len() < *limit
            {
                rows.push(ImportRow {
                    status: status.to_owned(),
                    person: record.and_then(|r| person_view(Some(r))),
                    ..row.clone()
                });
            }
        };
        let owners: Vec<Option<&String>> = card.emails.iter().map(|a| by_address.get(a)).collect();
        let existing_id = owners.iter().flatten().next().map(|id| (*id).clone());
        if existing_id.is_none() && store.items.len() >= MAX_CONTACTS {
            outcome.over_limit += 1;
            note(&row, "not stored: the store is full", None);
            continue;
        }
        let existing = existing_id
            .as_ref()
            .and_then(|id| store.items.get(id))
            .cloned();
        let mut record = existing.clone().unwrap_or_else(|| ContactRecord {
            id: uuid::Uuid::new_v4().to_string(),
            addresses: Vec::new(),
            display_name: None,
            display_name_from: None,
            org: None,
            tags: None,
            aliases: None,
            notes: None,
            created_at: now.to_owned(),
            updated_at: now.to_owned(),
        });
        for (index, address) in card.emails.iter().enumerate() {
            if existing.is_some() && owners[index] != Some(&record.id) {
                outcome.conflict_count += 1;
                row.addresses_left_out.push(address.clone());
                if outcome.conflicts.len() < 20 {
                    outcome.conflicts.push(address.clone());
                }
            } else if !record.addresses.contains(address) && record.addresses.len() < MAX_ADDRESSES
            {
                record.addresses.push(address.clone());
            }
        }
        if let Some(card_name) = card.name.as_deref().filter(|n| !n.is_empty())
            && !non_empty(record.display_name.as_ref())
        {
            let name = clean_contact_text(card_name, CONTACT_NAME_MAX, false);
            // The same rule as set_contact: a name that is another person's alias would send their mail here.
            let owner = (!name.is_empty())
                .then(|| alias_owners.get(&fold_text(&name)))
                .flatten();
            if owner.is_some_and(|owner| *owner != record.id) {
                outcome.name_conflict_count += 1;
                if outcome.name_conflicts.len() < 20 {
                    outcome.name_conflicts.push(name.clone());
                }
                row.name_left_out = Some(name);
            } else if !name.is_empty() {
                record.display_name = Some(name);
                record.display_name_from = Some("import".into());
            }
        }
        if let Some(org) = card.org.as_deref().filter(|o| !o.is_empty())
            && !non_empty(record.org.as_ref())
        {
            record.org = Some(clean_contact_text(org, CONTACT_ORG_MAX, false));
        }
        if let Some(text) = card.note.as_deref().filter(|n| !n.is_empty())
            && !non_empty(record.notes.as_ref())
        {
            record.notes = Some(clean_contact_text(text, CONTACT_NOTES_MAX, true));
        }
        // The reference changed a known person in place; that is kept even when nothing new is stored.
        if existing.is_some() {
            store.items.insert(record.id.clone(), record.clone());
        }
        if record.addresses.is_empty() || !says(&record) {
            outcome.unchanged += 1;
            note(&row, "nothing to store", None);
            continue;
        }
        if existing.as_ref() == Some(&record) {
            outcome.unchanged += 1;
            note(&row, "nothing new to store", Some(&record));
            continue;
        }
        record.updated_at = now.to_owned();
        for address in &record.addresses {
            by_address.insert(address.clone(), record.id.clone());
        }
        store.items.insert(record.id.clone(), record.clone());
        if existing.is_some() {
            outcome.updated += 1;
        } else {
            outcome.added += 1;
        }
        note(
            &row,
            if existing.is_some() {
                "adds to an existing person"
            } else {
                "new person"
            },
            Some(&record),
        );
    }
    outcome
}

#[derive(Debug)]
pub struct ContactService {
    data_dir: PathBuf,
    account_email: String,
    store_path: PathBuf,
    identity_checked: AtomicBool,
}

impl ContactService {
    pub fn new(config: &ProtonMailConfig) -> Self {
        let data_dir = PathBuf::from(&config.data_dir);
        Self {
            store_path: data_dir.join("contacts.json"),
            data_dir,
            account_email: config.smtp.username.clone(),
            identity_checked: AtomicBool::new(false),
        }
    }

    pub fn list(&self) -> Result<Vec<ContactRecord>> {
        Ok(self.load()?.items.into_values().collect())
    }

    /// The person an address belongs to, if the store has one.
    pub fn record_for(&self, address: &str) -> Result<Option<ContactRecord>> {
        let Some(normalized) = normalize_contact_address(address) else {
            return Ok(None);
        };
        Ok(record_of(&self.load()?, &normalized).cloned())
    }

    pub fn tags_for(&self, address: &str) -> Result<Vec<String>> {
        Ok(self
            .record_for(address)?
            .and_then(|record| record.tags)
            .unwrap_or_default())
    }

    /// Applies the patch to the person `address` belongs to. `approved_digest`: `None` when not asked about,
    /// `Some(None)` when what it would do could not be shown, `Some(Some(digest))` for what the person approved.
    pub fn update(
        &self,
        address: &str,
        patch: &ContactPatch,
        approved_digest: Option<Option<&str>>,
    ) -> Result<ContactUpdate> {
        self.locked(|| {
            let mut store = self.load_unlocked()?;
            // Asked about: it must still do what the person was shown, checked inside the lock.
            if let Some(approved) = approved_digest
                && approved
                    != Some(contact_preview_digest(&preview_on(&store, address, patch)?).as_str())
            {
                return Err(ServiceError::message(STALE_CONTACT_MESSAGE));
            }
            let result = apply_patch(&mut store, address, patch, &now_iso())?;
            save_json_store(&self.store_path, &store.to_value()?)?;
            Ok(result)
        })
    }

    /// What `update(address, patch)` would store, without storing anything: it runs the very same code on a copy of
    /// the store. The approval question is built from this and nothing else.
    pub fn preview(&self, address: &str, patch: &ContactPatch) -> Result<ContactPreview> {
        preview_on(&self.load()?, address, patch)
    }

    /// Adds the people of a vCard file. Fills only what is not set yet. A card that names a known person never adds
    /// an address to them: a file could otherwise give its own address that person's tags.
    pub fn import_cards(
        &self,
        cards: &[ParsedVCard],
        approved_digest: Option<Option<&str>>,
    ) -> Result<ContactImportOutcome> {
        self.locked(|| {
            let mut store = self.load_unlocked()?;
            if let Some(approved) = approved_digest
                && approved
                    != Some(
                        import_preview_digest(&preview_import_on(
                            &store,
                            cards,
                            IMPORT_PREVIEW_ROWS,
                        ))
                        .as_str(),
                    )
            {
                return Err(ServiceError::message(STALE_CONTACT_MESSAGE));
            }
            let outcome = apply_cards(&mut store, cards, &now_iso(), None);
            if outcome.added > 0 || outcome.updated > 0 {
                save_json_store(&self.store_path, &store.to_value()?)?;
            }
            Ok(outcome)
        })
    }

    /// What `import_cards(cards)` would store, card by card (the first `rows`), on a copy of the store.
    pub fn preview_import(&self, cards: &[ParsedVCard], rows: usize) -> Result<ImportPreview> {
        Ok(preview_import_on(&self.load()?, cards, rows))
    }

    fn locked<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        with_file_lock(&self.store_path, f)
    }

    fn load(&self) -> Result<ContactFile> {
        self.locked(|| self.load_unlocked())
    }

    fn load_unlocked(&self) -> Result<ContactFile> {
        if !self.identity_checked.load(Ordering::Acquire) {
            ensure_account_identity_matches(&self.data_dir, &self.account_email)?;
            self.identity_checked.store(true, Ordering::Release);
        }
        clean_orphaned_temp_files(&self.store_path, SOURCE);
        let raw = match read_regular_file(&self.store_path, None) {
            Ok(raw) => raw,
            Err(error) if error.is_not_found() => return Ok(empty_store()),
            Err(error) => return Err(error.into()),
        };
        let parsed: Value = match serde_json::from_str(&raw) {
            Ok(parsed) => parsed,
            Err(error) => {
                pmb_core::corrupt_store::set_aside_corrupt_store(
                    &self.store_path,
                    error.into(),
                    SOURCE,
                )?;
                return Ok(empty_store());
            }
        };
        let Some(Value::Object(parsed)) =
            Some(parsed).filter(|p| p.get("items").is_some_and(Value::is_object))
        else {
            return Err(ServiceError::message("contacts.json has no items object"));
        };
        let (map, items) = crate::reply_reminder::spread_over_empty_store(parsed);
        let mut store = ContactFile {
            map,
            ..Default::default()
        };
        for (id, record) in items {
            // A record without a list of addresses would break every lookup: it is left out (and so not written back).
            let Value::Object(mut record) = record else {
                continue;
            };
            if !record.get("addresses").is_some_and(Value::is_array) {
                continue;
            }
            // A hand-edited store: a name or alias is cleaned like one set through the tools, and an alias is dropped
            // when it is not text, is empty after that, or is too long. Changed in place, as the reference did.
            if let Some(name) = record.get("displayName") {
                let name = name
                    .as_str()
                    .map(|n| clean_contact_text(n, CONTACT_NAME_MAX, false))
                    .unwrap_or_default();
                if name.is_empty() {
                    record.shift_remove("displayName");
                } else {
                    record.insert("displayName".into(), Value::String(name));
                }
            }
            if let Some(aliases) = record.get("aliases") {
                let usable: Vec<Value> = aliases
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|alias| {
                        let cleaned = clean_contact_text(alias.as_str()?, 1000, false);
                        (!cleaned.is_empty()
                            && utf16_len(&cleaned) <= ALIAS_MAX
                            && !cleaned.contains('@'))
                        .then_some(Value::String(cleaned))
                    })
                    .collect();
                if usable.is_empty() {
                    record.shift_remove("aliases");
                } else {
                    record.insert("aliases".into(), Value::Array(usable));
                }
            }
            let record = Value::Object(record);
            // One whose id, addresses or dates are not text is kept in the file as it is, but not used.
            if let Ok(typed) = serde_json::from_value::<ContactRecord>(record.clone()) {
                store
                    .read_as
                    .insert(id.clone(), serde_json::to_value(&typed)?);
                store.items.insert(id.clone(), typed);
            }
            store.raw.insert(id, record);
        }
        Ok(store)
    }
}
