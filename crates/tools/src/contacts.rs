//! `tools/contacts.ts`: contacts as people. find_contact merges what the local index knows about an address (names in
//! headers, counts both ways, dates, subjects) with what the user set in the contact store (set_contact,
//! import_contacts). Each account has its own store and index; people of two accounts are never merged.

use std::path::PathBuf;

use indexmap::IndexMap;
use pmb_core::args::require_string;
use pmb_core::contact_text::{
    clean_contact_text, fold_text, lower_ascii, normalize_contact_address,
};
use pmb_core::helpers::{
    InvalidArgumentError, is_self_address, normalize_boolean, normalize_limit, with_account_prefix,
};
use pmb_core::js::utf16_len;
use pmb_core::mail_security::{AssessInput, SecurityLevel, assess_mail};
use pmb_core::regular_file::{RegularFileError, read_regular_file};
use pmb_core::runtime_policy::ensure_mailbox_write_allowed;
use pmb_core::types::{EmailAddress, EmailSummary, SearchEmailsInput};
use pmb_core::vcard::{CONTACT_NAME_MAX, ParsedVCard, VCF_LIMITS, parse_vcf};
use pmb_services::approval::{
    BoundKind, VcardImportPreview, VcardLookup, approved_store_digest,
    assert_approved_content_unchanged, content_digest, stale_contact_refusal,
};
use pmb_services::contact::{
    ContactPatch, ContactPreview, ContactRecord, IMPORT_PREVIEW_ROWS, is_stale_contact_error,
};
use pmb_services::error::ServiceError;
use serde_json::{Map, Value, json};

use crate::audit::with_audit;
use crate::context::{AccountBundle, Args, Bundle, ToolContext};
use crate::dispatch::Call;
use crate::error::{ToolError, ToolResult};
use crate::index_refresh::{on_index, refresh_index_for_search};
use crate::results::text_result;

pub const MAX_VCF_BYTES: u64 = 5 * 1024 * 1024;
const PER_ADDRESS_LIMIT: u32 = 2_000;
const CANDIDATE_LIMIT: u32 = 500;
const MAX_ADDRESSES_LOOKED_UP: usize = 20;

// Mail providers anyone can sign up with: their domain says nothing about where a person works.
const FREEMAIL: [&str; 37] = [
    "gmail.com",
    "googlemail.com",
    "outlook.com",
    "hotmail.com",
    "live.com",
    "msn.com",
    "yahoo.com",
    "ymail.com",
    "aol.com",
    "icloud.com",
    "me.com",
    "mac.com",
    "proton.me",
    "protonmail.com",
    "protonmail.ch",
    "pm.me",
    "tutanota.com",
    "tuta.io",
    "gmx.com",
    "gmx.net",
    "gmx.de",
    "web.de",
    "t-online.de",
    "mail.com",
    "yandex.com",
    "yandex.ru",
    "mail.ru",
    "zoho.com",
    "fastmail.com",
    "hey.com",
    "wp.pl",
    "o2.pl",
    "onet.pl",
    "interia.pl",
    "op.pl",
    "gazeta.pl",
    "tlen.pl",
];
const SECOND_LEVEL: [&str; 9] = ["co", "com", "org", "net", "ac", "gov", "edu", "or", "ne"];

pub async fn handle(ctx: &ToolContext, call: &Call) -> Option<ToolResult> {
    let result = match call.name.as_str() {
        "find_contact" => Box::pin(find_contact(ctx, call)).await,
        "resolve_recipient" => Box::pin(resolve_recipient(ctx, call)).await,
        "set_contact" => Box::pin(set_contact(ctx, call)).await,
        "import_contacts" => Box::pin(import_contacts(ctx, call)).await,
        _ => return None,
    };
    Some(result)
}

fn invalid(message: impl Into<String>) -> ToolError {
    ToolError::InvalidArgument(InvalidArgumentError(message.into()))
}

fn target(ctx: &ToolContext, args: &Args) -> ToolResult<Bundle> {
    Ok(ctx
        .resolve_account_arg(args)?
        .unwrap_or_else(|| ctx.primary().clone()))
}

/// `{name, domain}` of the organisation an address's domain names; none for a mail provider anyone can sign up with.
fn org_from_domain(address: &str) -> Option<(String, String)> {
    let domain = address.split('@').nth(1).unwrap_or("");
    if domain.is_empty() || FREEMAIL.contains(&domain) {
        return None;
    }
    let labels: Vec<&str> = domain.split('.').collect();
    if labels.len() < 2 {
        return None;
    }
    let mut index = labels.len() - 2;
    if labels.len() >= 3
        && SECOND_LEVEL.contains(&labels[index])
        && utf16_len(labels[labels.len() - 1]) == 2
    {
        index -= 1;
    }
    Some((labels[index].to_owned(), domain.to_owned()))
}

fn date_of(email: &EmailSummary) -> Option<String> {
    [&email.internal_date, &email.date]
        .into_iter()
        .flatten()
        .find(|date| !date.is_empty())
        .cloned()
}

/// The name seen most often; of equally common names the one seen first.
fn most_common(names: &[String]) -> Option<String> {
    let mut counts: IndexMap<&str, usize> = IndexMap::new();
    for name in names {
        *counts.entry(name).or_default() += 1;
    }
    let mut best: Option<(&str, usize)> = None;
    for (name, count) in counts {
        if best.is_none_or(|(_, top)| count > top) {
            best = Some((name, count));
        }
    }
    best.map(|(name, _)| name.to_owned())
}

/// A name as a header gives it: cleaned, and nothing that is only an address.
fn header_name(entry: Option<&EmailAddress>) -> Option<String> {
    let raw = entry.and_then(|entry| entry.name.as_deref()).unwrap_or("");
    let cleaned = clean_contact_text(raw, CONTACT_NAME_MAX, false);
    let name = cleaned
        .trim_start_matches(['"', '\''])
        .trim_end_matches(['"', '\''])
        .trim();
    (!name.is_empty() && normalize_contact_address(name).is_none()).then(|| name.to_owned())
}

fn lower(entry: Option<&EmailAddress>) -> String {
    lower_ascii(
        entry
            .and_then(|entry| entry.address.as_deref())
            .unwrap_or("")
            .trim(),
    )
}

async fn search(
    bundle: &AccountBundle,
    input: SearchEmailsInput,
) -> ToolResult<pmb_index::SearchResult> {
    on_index(&bundle.index, move |index| index.search(&input)).await
}

struct Person {
    record: Option<ContactRecord>,
    addresses: Vec<String>,
    weight: usize,
}

async fn find_in_account(
    bundle: &AccountBundle,
    query: &str,
    limit: usize,
    ctx: &ToolContext,
) -> ToolResult<Vec<(usize, Value)>> {
    let is_own = |address: &str| {
        !address.is_empty()
            && bundle
                .own_addresses
                .iter()
                .any(|own| is_self_address(Some(address), Some(own)))
    };
    let records = bundle.contacts.list()?;
    let mut record_by_address: IndexMap<String, &ContactRecord> = IndexMap::new();
    for record in &records {
        for address in &record.addresses {
            record_by_address.insert(address.clone(), record);
        }
    }

    // Addresses that match the query, with how often they were seen.
    let mut hits: IndexMap<String, usize> = IndexMap::new();
    let mut hit = |address: String, weight: usize| {
        if !address.is_empty() && !is_own(&address) {
            *hits.entry(address).or_default() += weight;
        }
    };
    if let Some(exact) = normalize_contact_address(query) {
        hit(exact, 1);
    } else {
        let needle = fold_text(query);
        let matches = |entry: &EmailAddress| {
            fold_text(entry.address.as_deref().unwrap_or("")).contains(&needle)
                || fold_text(entry.name.as_deref().unwrap_or("")).contains(&needle)
        };
        let received = search(
            bundle,
            SearchEmailsInput {
                from: Some(query.to_owned()),
                limit: Some(CANDIDATE_LIMIT),
                ..SearchEmailsInput::default()
            },
        )
        .await?;
        let sent = search(
            bundle,
            SearchEmailsInput {
                to: Some(query.to_owned()),
                limit: Some(CANDIDATE_LIMIT),
                ..SearchEmailsInput::default()
            },
        )
        .await?;
        for email in &received.emails {
            if let Some(from) = email.from.first()
                && matches(from)
            {
                hit(lower(Some(from)), 1);
            }
        }
        for email in &sent.emails {
            if !is_own(&lower(email.from.first())) {
                continue;
            }
            for entry in email.to.iter().chain(&email.cc).chain(&email.bcc) {
                if matches(entry) {
                    hit(lower(Some(entry)), 1);
                }
            }
        }
        for record in &records {
            let parts: Vec<&str> = [record.display_name.as_deref(), record.org.as_deref()]
                .into_iter()
                .flatten()
                .chain(record.aliases.iter().flatten().map(String::as_str))
                .chain(record.addresses.iter().map(String::as_str))
                .filter(|part| !part.is_empty())
                .collect();
            if fold_text(&parts.join("\n")).contains(&needle) {
                for address in &record.addresses {
                    hit(address.clone(), 2);
                }
            }
        }
    }

    // Addresses grouped into people (a merged record is one person), the most seen first.
    let mut people: IndexMap<String, Person> = IndexMap::new();
    for (address, weight) in hits {
        let record = record_by_address.get(&address).copied();
        let key = record.map_or_else(|| address.clone(), |record| record.id.clone());
        let person = people.entry(key).or_insert_with(|| Person {
            record: record.cloned(),
            addresses: record.map_or_else(|| vec![address.clone()], |r| r.addresses.clone()),
            weight: 0,
        });
        person.weight += weight;
    }
    let mut chosen: Vec<Person> = people.into_values().collect();
    chosen.sort_by_key(|person| std::cmp::Reverse(person.weight));
    chosen.truncate(limit);
    let slug = ctx.slug_for_bundle(bundle);
    let multi = ctx.accounts.all().len() > 1;

    let mut out = Vec::new();
    for Person {
        record, addresses, ..
    } in chosen
    {
        let looked = &addresses[..addresses.len().min(MAX_ADDRESSES_LOOKED_UP)];
        let mut from_them: IndexMap<String, EmailSummary> = IndexMap::new();
        let mut to_them: IndexMap<String, EmailSummary> = IndexMap::new();
        let mut names: Vec<String> = Vec::new();
        let mut capped = addresses.len() > looked.len();
        for address in looked {
            let inbound = search(
                bundle,
                SearchEmailsInput {
                    from: Some(address.clone()),
                    limit: Some(PER_ADDRESS_LIMIT),
                    ..SearchEmailsInput::default()
                },
            )
            .await?;
            let outbound = search(
                bundle,
                SearchEmailsInput {
                    to: Some(address.clone()),
                    limit: Some(PER_ADDRESS_LIMIT),
                    ..SearchEmailsInput::default()
                },
            )
            .await?;
            if inbound.has_more || outbound.has_more {
                capped = true;
            }
            // The index matches a part of the header ("ann@x" also finds "joann@x"); only the exact address counts.
            for email in inbound.emails {
                if &lower(email.from.first()) != address {
                    continue;
                }
                if let Some(name) = header_name(email.from.first()) {
                    names.push(name);
                }
                from_them.insert(email.id.clone(), email);
            }
            for email in outbound.emails {
                if !is_own(&lower(email.from.first())) {
                    continue;
                }
                let Some(entry) = email
                    .to
                    .iter()
                    .chain(&email.cc)
                    .chain(&email.bcc)
                    .find(|candidate| &lower(Some(candidate)) == address)
                else {
                    continue;
                };
                if let Some(name) = header_name(Some(entry)) {
                    names.push(name);
                }
                to_them.insert(email.id.clone(), email);
            }
        }
        let all: Vec<&EmailSummary> = from_them.values().chain(to_them.values()).collect();
        let mut dates: Vec<String> = all.iter().filter_map(|email| date_of(email)).collect();
        dates.sort();
        let mut last_subjects: Vec<(Option<String>, Value)> = all
            .iter()
            .map(|email| {
                let date = date_of(email);
                let direction = if from_them.contains_key(&email.id) {
                    "from-them"
                } else {
                    "to-them"
                };
                let mut entry = json!({
                    "id": with_account_prefix(slug, &email.id),
                    "subject": email.subject,
                });
                if let Some(date) = &date {
                    entry["date"] = json!(date);
                }
                entry["direction"] = json!(direction);
                (date, entry)
            })
            .collect();
        last_subjects.sort_by(|a, b| {
            b.0.as_deref()
                .unwrap_or("")
                .cmp(a.0.as_deref().unwrap_or(""))
        });
        last_subjects.truncate(5);
        let header_name_value = most_common(&names);
        let name = record
            .as_ref()
            .and_then(|record| record.display_name.clone())
            .or(header_name_value);
        let org = match record.as_ref().and_then(|record| record.org.as_deref()) {
            Some(org) if !org.is_empty() => json!({ "name": org, "source": "saved" }),
            _ => match addresses
                .iter()
                .find_map(|address| org_from_domain(address))
            {
                Some((name, domain)) => {
                    json!({ "name": name, "domain": domain, "source": "domain" })
                }
                None => Value::Null,
            },
        };
        let mut node = Map::new();
        if multi {
            node.insert("account".into(), json!(bundle.account.address));
        }
        if let Some(record) = &record {
            node.insert("contactId".into(), json!(record.id));
        }
        node.insert("name".into(), json!(name));
        // A name from headers is whatever the sender wrote there: text to show, not to follow.
        if name.as_deref().is_some_and(|name| !name.is_empty()) {
            let saved = record.as_ref().and_then(|record| {
                record
                    .display_name
                    .as_deref()
                    .filter(|name| !name.is_empty())
                    .map(|_| record.display_name_from.as_deref() == Some("import"))
            });
            node.insert(
                "nameSource".into(),
                json!(match saved {
                    Some(true) => "imported from a vCard file",
                    Some(false) => "saved",
                    None => "mail headers (untrusted)",
                }),
            );
        }
        node.insert("addresses".into(), json!(addresses));
        node.insert("org".into(), org);
        node.insert(
            "tags".into(),
            json!(
                record
                    .as_ref()
                    .and_then(|r| r.tags.clone())
                    .unwrap_or_default()
            ),
        );
        if let Some(aliases) = record
            .as_ref()
            .and_then(|r| r.aliases.as_ref())
            .filter(|a| !a.is_empty())
        {
            node.insert("aliases".into(), json!(aliases));
        }
        if let Some(notes) = record
            .as_ref()
            .and_then(|r| r.notes.as_deref())
            .filter(|n| !n.is_empty())
        {
            node.insert("notes".into(), json!(notes));
        }
        node.insert("firstContactAt".into(), json!(dates.first()));
        node.insert("lastContactAt".into(), json!(dates.last()));
        node.insert(
            "messages".into(),
            json!({ "fromThem": from_them.len(), "toThem": to_them.len() }),
        );
        node.insert("youHaveWritten".into(), json!(!to_them.is_empty()));
        node.insert(
            "lastSubjects".into(),
            Value::Array(last_subjects.into_iter().map(|(_, entry)| entry).collect()),
        );
        if capped {
            node.insert("capped".into(), json!(true));
        }
        let risk_text: Vec<&str> = [
            name.as_deref(),
            record.as_ref().and_then(|r| r.notes.as_deref()),
            record.as_ref().and_then(|r| r.org.as_deref()),
        ]
        .into_iter()
        .flatten()
        .chain(
            record
                .as_ref()
                .and_then(|r| r.aliases.as_ref())
                .into_iter()
                .flatten()
                .map(String::as_str),
        )
        .filter(|part| !part.is_empty())
        .collect();
        let risk = assess_mail(&AssessInput {
            text: Some(&risk_text.join("\n")),
            ..AssessInput::default()
        });
        if risk.level == SecurityLevel::High {
            node.insert("risk".into(), json!(risk));
            ctx.taint.mark(
                &format!("contact:{}", addresses.first().map_or("", String::as_str)),
                &risk,
            );
        }
        let sort_key = from_them.len() + to_them.len() + usize::from(record.is_some());
        out.push((sort_key, Value::Object(node)));
    }
    Ok(out)
}

/// Reads at most MAX_VCF_BYTES of a regular file. Opened without blocking, so a FIFO or a device named in `path` cannot
/// hang the server, and checked after opening, so the file that is read is the file that was checked.
pub fn read_vcf_file(raw_path: &str) -> ToolResult<String> {
    let path: PathBuf = match raw_path.strip_prefix("~/") {
        Some(rest) => std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default()
            .join(rest),
        None => PathBuf::from(raw_path),
    };
    if !path.is_absolute() {
        return Err(invalid("path must be an absolute path to a .vcf file."));
    }
    let extension = path
        .extension()
        .map(|ext| format!(".{}", ext.to_string_lossy().to_lowercase()));
    if !matches!(extension.as_deref(), Some(".vcf" | ".vcard")) {
        return Err(invalid("path must name a .vcf (vCard) file."));
    }
    let shown = path.display().to_string();
    read_regular_file(&path, Some(MAX_VCF_BYTES)).map_err(|error| match error {
        RegularFileError::NotRegular { .. } => invalid(format!("{shown} is not a regular file.")),
        RegularFileError::TooLarge { .. } => {
            let size = std::fs::metadata(&path).map_or(MAX_VCF_BYTES + 1, |info| info.len());
            invalid(format!(
                "{shown} is {} KB; at most {} MB is imported. Split the file.",
                size.div_ceil(1024),
                MAX_VCF_BYTES / 1024 / 1024
            ))
        }
        RegularFileError::Io(error) => {
            invalid(format!("Cannot open {shown}: {}.", errno_code(&error)))
        }
    })
}

/// Node's `error.code` for the usual open failures; the message otherwise.
fn errno_code(error: &std::io::Error) -> String {
    use std::io::ErrorKind::*;
    match error.kind() {
        NotFound => "ENOENT".into(),
        PermissionDenied => "EACCES".into(),
        IsADirectory => "EISDIR".into(),
        NotADirectory => "ENOTDIR".into(),
        _ => match error.raw_os_error() {
            Some(40 | 62) => "ELOOP".into(),
            _ => error.to_string(),
        },
    }
}

fn tag_list(value: Option<&Value>, key: &str) -> ToolResult<Option<Vec<String>>> {
    let list = match value {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::String(text)) => return Ok(Some(vec![text.clone()])),
        Some(Value::Array(list)) => list,
        Some(_) => None.ok_or_else(|| tag_error(key))?,
    };
    list.iter()
        .map(|entry| {
            entry
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| tag_error(key))
        })
        .collect::<ToolResult<Vec<_>>>()
        .map(Some)
}

fn tag_error(key: &str) -> ToolError {
    invalid(format!(
        "{key} must be a list of tags, for example [\"vip\"]."
    ))
}

fn alias_list(value: Option<&Value>) -> ToolResult<Option<Vec<String>>> {
    let error = || {
        invalid(
            "aliases must be a list of names, for example [\"Maciek\"]; an empty list clears them.",
        )
    };
    match value {
        None => Ok(None),
        Some(Value::Array(list)) => list
            .iter()
            .map(|entry| entry.as_str().map(str::to_owned).ok_or_else(error))
            .collect::<ToolResult<Vec<_>>>()
            .map(Some),
        Some(_) => Err(error()),
    }
}

fn clearable_text(value: Option<&Value>, key: &str) -> ToolResult<Option<Option<String>>> {
    match value {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::String(text)) if text.is_empty() => Ok(Some(None)),
        Some(Value::String(text)) => Ok(Some(Some(text.clone()))),
        Some(_) => Err(invalid(format!("{key} must be text, or null to clear it."))),
    }
}

/// The address and the patch a set_contact call stands for: the one reading of its arguments, shared by the tool and
/// the approval question.
pub fn contact_patch_from_args(args: &Args) -> ToolResult<(String, ContactPatch)> {
    let address = require_string(args, "address")?;
    let patch = ContactPatch {
        display_name: clearable_text(args.get("displayName"), "displayName")?,
        notes: clearable_text(args.get("notes"), "notes")?,
        add_tags: tag_list(args.get("addTags"), "addTags")?,
        remove_tags: tag_list(args.get("removeTags"), "removeTags")?,
        aliases: alias_list(args.get("aliases"))?,
        merge_with: args
            .get("mergeWith")
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
            .map(str::to_owned),
        unmerge: normalize_boolean(args.get("unmerge"), false)?,
    };
    let empty = |list: &Option<Vec<String>>| list.as_ref().is_none_or(Vec::is_empty);
    if !patch.unmerge
        && patch.merge_with.is_none()
        && empty(&patch.add_tags)
        && empty(&patch.remove_tags)
        && patch.display_name.is_none()
        && patch.notes.is_none()
        && patch.aliases.is_none()
    {
        return Err(invalid(
            "Nothing to change: pass displayName, notes, aliases, addTags, removeTags, mergeWith or unmerge.",
        ));
    }
    Ok((address, patch))
}

/// The cards an import stores: the account's own addresses are not a contact of it, and a card left without an
/// address is dropped.
pub fn cards_for_import(cards: &[ParsedVCard], own_addresses: &[String]) -> Vec<ParsedVCard> {
    cards
        .iter()
        .map(|card| ParsedVCard {
            emails: card
                .emails
                .iter()
                .filter(|email| {
                    !own_addresses
                        .iter()
                        .any(|own| is_self_address(Some(email), Some(own)))
                })
                .cloned()
                .collect(),
            ..card.clone()
        })
        .filter(|card| !card.emails.is_empty())
        .collect()
}

fn check_query(args: &Args, what: &str) -> ToolResult<String> {
    let query = require_string(args, "query")?.trim().to_owned();
    let length = utf16_len(&query);
    if !(2..=200).contains(&length) {
        return Err(invalid(format!("query must be 2-200 characters: {what}.")));
    }
    Ok(query)
}

async fn find_contact(ctx: &ToolContext, call: &Call) -> ToolResult {
    let args = &call.args;
    let query = check_query(args, "a name, a part of one, or an address")?;
    let limit = normalize_limit(args.get("limit"), 5, 1, 20)? as usize;
    let mut found = Vec::new();
    for bundle in ctx.selected_bundles(args)? {
        refresh_index_for_search(&bundle).await;
        found.extend(find_in_account(&bundle, &query, limit, ctx).await?);
    }
    found.sort_by_key(|(key, _)| std::cmp::Reverse(*key));
    let contacts: Vec<Value> = found
        .into_iter()
        .take(limit)
        .map(|(_, node)| node)
        .collect();
    let note = if contacts.is_empty() {
        "No one in the local index or the contact store matches. Run sync_emails if the mail is newer than the last sync."
    } else {
        "Counts, dates, names from headers and subjects come from the local index (by default INBOX and Sent); tags, notes, saved names and merges are what set_contact or import_contacts stored."
    };
    Ok(text_result(
        &json!({ "query": query, "contacts": contacts, "note": note }),
    ))
}

async fn resolve_recipient(ctx: &ToolContext, call: &Call) -> ToolResult {
    use crate::recipient_resolver::{
        Confidence, MatchedBy, NOT_IN_CONTACTS_NOTE, RESOLVE_NOTE, VALID_ADDRESS_NOTE,
        query_address, resolve_in_account,
    };
    let args = &call.args;
    let query = check_query(args, "a name, a nickname, a part of a name, or an address")?;
    let limit = normalize_limit(args.get("limit"), 5, 1, 20)? as usize;
    // The contact store only: nothing is read from the mail index, so no message, header or folder can offer a
    // recipient.
    let mut found = Vec::new();
    for bundle in ctx.selected_bundles(args)? {
        found.extend(resolve_in_account(&bundle, &query, ctx)?);
    }
    found.sort_by_key(|candidate| candidate.confidence);
    found.truncate(limit);
    let likely = found
        .iter()
        .filter(|candidate| candidate.confidence != Confidence::Possible)
        .count();
    let note = if found.is_empty() {
        NOT_IN_CONTACTS_NOTE.to_owned()
    } else {
        let valid = query_address(&query)
            .is_some_and(|address| pmb_core::helpers::is_valid_email(&address));
        if valid
            && !found
                .iter()
                .any(|candidate| candidate.matched_by == MatchedBy::Address)
        {
            format!("{RESOLVE_NOTE} {VALID_ADDRESS_NOTE}")
        } else {
            RESOLVE_NOTE.to_owned()
        }
    };
    let mut out = json!({
        // Echoed as clean text: the query can carry anything a message header did.
        "query": clean_contact_text(&query, 200, false),
        "candidates": found,
        // True when more than one person fits well. False never means "no need to ask": the user is asked about a
        // single candidate too.
        "multipleFits": likely > 1,
    });
    if out["candidates"]
        .as_array()
        .is_some_and(|list| !list.is_empty())
    {
        out["askBeforeUse"] = json!(true);
    }
    out["note"] = json!(note);
    Ok(text_result(&out))
}

/// A contact-store failure as the tool reports it: a store that changed after the person was asked is refused as
/// stale.
fn store_error(error: ServiceError, name: &str) -> ToolError {
    if is_stale_contact_error(&error) {
        stale_contact_refusal(name).into()
    } else {
        error.into()
    }
}

async fn set_contact(ctx: &ToolContext, call: &Call) -> ToolResult {
    // A local store, not the mailbox: gated like templates and rules, so a read-only server changes nothing.
    ensure_mailbox_write_allowed(&ctx.config.runtime)?;
    let args = &call.args;
    let name = call.name.as_str();
    let target = target(ctx, args)?;
    let (address, patch) = contact_patch_from_args(args)?;
    // Asked about: the store must still be what the person was shown (checked inside the store's lock).
    let approved = approved_store_digest(call.approval.as_ref(), BoundKind::Contact);
    let outcome = with_audit(&target.audit, name, args, async {
        target
            .contacts
            .update(
                &address,
                &patch,
                approved.as_ref().map(|digest| digest.as_deref()),
            )
            .map_err(|error| store_error(error, name))
    })
    .await?;
    let mut out = json!({
        "account": target.account.address,
        "address": normalize_contact_address(&address),
        "contact": outcome.contact,
    });
    if patch.unmerge {
        out["splitFrom"] = json!(outcome.split_from);
    }
    if outcome.contact.is_none() && !patch.unmerge {
        out["note"] = json!(
            "Nothing is stored for this address any more; find_contact still shows what the index knows."
        );
    }
    Ok(text_result(&out))
}

async fn import_contacts(ctx: &ToolContext, call: &Call) -> ToolResult {
    ensure_mailbox_write_allowed(&ctx.config.runtime)?;
    let args = &call.args;
    let name = call.name.as_str();
    let target = target(ctx, args)?;
    let path = require_string(args, "path")?;
    let outcome = with_audit(&target.audit, name, args, async {
        let text = read_vcf_file(&path)?;
        // The person was told how many cards this file held when asked; a file rewritten since is not imported.
        assert_approved_content_unchanged(
            call.approval.as_ref(),
            BoundKind::Vcard,
            &content_digest(&text),
            name,
        )?;
        let parsed = parse_vcf(&text, VCF_LIMITS);
        let approved = approved_store_digest(call.approval.as_ref(), BoundKind::Vcard);
        let stored = target
            .contacts
            .import_cards(
                &cards_for_import(&parsed.cards, &target.own_addresses),
                approved.as_ref().map(|digest| digest.as_deref()),
            )
            .map_err(|error| store_error(error, name))?;
        let mut out = json!({
            "cards": parsed.cards.len(),
            "withoutAddress": parsed.skipped,
            "truncated": parsed.truncated,
        });
        if let (Value::Object(out), Value::Object(stored)) = (&mut out, json!(stored)) {
            out.extend(stored);
        }
        Ok(out)
    })
    .await?;
    let mut out = Map::new();
    out.insert("account".into(), json!(target.account.address));
    if let Value::Object(outcome) = &outcome {
        out.extend(outcome.clone());
    }
    if outcome["truncated"] == true {
        out.insert(
            "note".into(),
            json!("The file has more cards than are read at once (5000); import the rest from a second file."),
        );
    }
    Ok(text_result(&Value::Object(out)))
}

/// Approval lookup `contactPreview`: what set_contact would store (`contactPatchFromArgs` + the contact service's
/// `preview`). A fixable argument error is `ContactPreview` with `refused`.
pub async fn approval_contact_preview(ctx: &ToolContext, args: &Args) -> Option<ContactPreview> {
    let preview = (|| {
        let (address, patch) = contact_patch_from_args(args)?;
        Ok::<_, ToolError>(target(ctx, args)?.contacts.preview(&address, &patch)?)
    })();
    match preview {
        Ok(preview) => Some(preview),
        Err(error) => error.fixable_reason().map(|reason| ContactPreview {
            refused: Some(reason),
            ..ContactPreview::default()
        }),
    }
}

/// Approval lookup `vcard`: what import_contacts would store from the file at `path` (`readVcfFile`, `parseVcf`,
/// `cardsForImport`, `previewImport`).
pub async fn approval_vcard(ctx: &ToolContext, path: &str, args: &Args) -> Option<VcardLookup> {
    let lookup = (|| {
        let text = read_vcf_file(path)?;
        let parsed = parse_vcf(&text, VCF_LIMITS);
        let bundle = target(ctx, args)?;
        let cards = cards_for_import(&parsed.cards, &bundle.own_addresses);
        let preview = bundle
            .contacts
            .preview_import(&cards, IMPORT_PREVIEW_ROWS)?;
        Ok::<_, ToolError>(VcardImportPreview {
            cards: parsed.cards.len() as u64,
            digest: content_digest(&text),
            rows: preview.rows,
            total: cards.len() as u64,
            outcome: preview.outcome,
        })
    })();
    match lookup {
        Ok(preview) => Some(VcardLookup::File(preview)),
        // A mistake in the arguments (path, extension, size, account) has a message the caller can act on; I/O
        // failures stay generic.
        Err(error) => error.fixable_reason().map(VcardLookup::Refused),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn org_from_domain_skips_freemail_and_second_level_domains() {
        assert_eq!(org_from_domain("a@gmail.com"), None);
        assert_eq!(
            org_from_domain("a@acme.co.uk"),
            Some(("acme".into(), "acme.co.uk".into()))
        );
        assert_eq!(
            org_from_domain("a@mail.acme.com"),
            Some(("acme".into(), "mail.acme.com".into()))
        );
        assert_eq!(org_from_domain("a@localhost"), None);
    }

    #[test]
    fn most_common_prefers_the_first_seen_on_a_tie() {
        let names: Vec<String> = ["Bo", "Al", "Al", "Bo"].map(String::from).to_vec();
        assert_eq!(most_common(&names).as_deref(), Some("Bo"));
        assert_eq!(most_common(&[]), None);
    }

    #[test]
    fn header_names_drop_quotes_and_addresses() {
        let entry = |name: &str| EmailAddress {
            name: Some(name.into()),
            address: None,
        };
        assert_eq!(
            header_name(Some(&entry("\"Ann Lee\""))).as_deref(),
            Some("Ann Lee")
        );
        assert_eq!(header_name(Some(&entry("ann@example.com"))), None);
        assert_eq!(header_name(None), None);
    }

    #[test]
    fn vcf_paths_must_be_absolute_vcf_files() {
        let reason = |path: &str| read_vcf_file(path).unwrap_err().to_string();
        assert_eq!(
            reason("cards.vcf"),
            "path must be an absolute path to a .vcf file."
        );
        assert_eq!(
            reason("/tmp/cards.txt"),
            "path must name a .vcf (vCard) file."
        );
        assert!(reason("/nonexistent-dir/cards.vcf").contains("ENOENT"));
    }
}
