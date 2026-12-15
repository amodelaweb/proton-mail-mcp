//! Search-query parsing, the per-message search filter and relevance score, and list shaping.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use pmb_core::dates::{InvalidDateError, is_text_in_range, parse_date_range, parse_js_date};
use pmb_core::helpers::{
    extract_domain, fold_search_text, normalize_mailbox_label, search_equals, search_includes,
    search_key, search_needles,
};
use pmb_core::js::{now_millis, utf16_len, utf16_prefix};
use pmb_core::types::{EmailAddress, EmailSummary, SearchEmailsInput};
use serde_json::Value;

pub const THREAD_MAX_PARTICIPANTS: usize = 10;
pub const THREAD_MAX_MESSAGE_IDS: usize = 10;
pub const THREAD_MAX_LABELS: usize = 20;
pub const THREAD_MAX_LATEST_FROM: usize = 5;
pub const THREAD_PREVIEW_MAX_CHARS: usize = 240;

/// JavaScript's `\s` (and what `String.prototype.trim` strips).
pub(crate) fn is_js_space(ch: char) -> bool {
    matches!(
        ch,
        '\t' | '\n' | '\u{0B}' | '\u{0C}' | '\r' | ' ' | '\u{A0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

pub(crate) fn js_trim(value: &str) -> &str {
    value.trim_matches(is_js_space)
}

/// `value.split(/\s+/)` of an already trimmed string ("" gives [""]).
fn split_js_whitespace(value: &str) -> Vec<&str> {
    if value.is_empty() {
        return vec![""];
    }
    value.split(is_js_space).filter(|t| !t.is_empty()).collect()
}

/// A JS `||` over optional strings: an empty string counts as missing.
pub(crate) fn or_js(first: Option<&String>, second: Option<&String>) -> Option<String> {
    first
        .filter(|v| !v.is_empty())
        .or(second.filter(|v| !v.is_empty()))
        .cloned()
}

pub(crate) fn non_empty(value: Option<&str>) -> Option<&str> {
    value.filter(|v| !v.is_empty())
}

/// `new Date(a || b || 0).getTime()`: NaN for an unreadable date.
pub(crate) fn js_time(first: Option<&str>, second: Option<&str>) -> f64 {
    match non_empty(first).or(non_empty(second)) {
        None => 0.0,
        Some(text) => parse_js_date(text).map_or(f64::NAN, |at| at.timestamp_millis() as f64),
    }
}

/// A time for sorting: an unreadable date sorts as the epoch (JS compared NaN as "equal", which is not an order).
pub(crate) fn sort_time(time: f64) -> f64 {
    if time.is_nan() { 0.0 } else { time }
}

/// `Math.round` (halves round up).
pub(crate) fn js_round(value: f64) -> f64 {
    (value + 0.5).floor()
}

/// `a.localeCompare(b)` approximated without ICU: accent- and case-insensitive first, then lower case before upper
/// case, then code points.
pub(crate) fn locale_compare(left: &str, right: &str) -> Ordering {
    fold_search_text(left)
        .cmp(&fold_search_text(right))
        .then_with(|| {
            let flip = |s: &str| -> String {
                s.chars()
                    .map(|c| {
                        if c.is_lowercase() {
                            c.to_uppercase().next().unwrap_or(c)
                        } else {
                            c.to_lowercase().next().unwrap_or(c)
                        }
                    })
                    .collect()
            };
            flip(left).cmp(&flip(right))
        })
        .then_with(|| left.cmp(right))
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedSearchQuery {
    pub residual_terms: Vec<String>,
    pub sender_domain: Option<String>,
    pub label: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub subject: Option<String>,
}

/// Splits `domain:`/`fromdomain:`, `label:`, `from:`, `to:` and `subject:` shortcuts out of a query; every other
/// word stays a residual term.
pub fn parse_search_query(query: Option<&str>) -> ParsedSearchQuery {
    let mut parsed = ParsedSearchQuery::default();
    let Some(query) = query else {
        return parsed;
    };
    for raw_token in split_js_whitespace(js_trim(query)) {
        let separator = match raw_token.find(':') {
            Some(index) if index > 0 => index,
            _ => {
                parsed.residual_terms.push(raw_token.to_owned());
                continue;
            }
        };
        let key = raw_token[..separator].to_lowercase();
        let value = js_trim(&raw_token[separator + 1..]);
        if value.is_empty() {
            continue;
        }
        match key.as_str() {
            "domain" | "fromdomain" => parsed.sender_domain = Some(value.to_lowercase()),
            "label" => parsed.label = Some(value.to_owned()),
            "from" => parsed.from = Some(value.to_owned()),
            "to" => parsed.to = Some(value.to_owned()),
            "subject" => parsed.subject = Some(value.to_owned()),
            _ => parsed.residual_terms.push(raw_token.to_owned()),
        }
    }
    parsed
}

/// The filters with the query's shortcuts folded in (an explicit filter wins) and the query reduced to its residual
/// words. `keep_query: false` drops the residual words too.
pub(crate) fn normalize_filters(
    filters: &SearchEmailsInput,
    keep_query: bool,
) -> SearchEmailsInput {
    let parsed = parse_search_query(filters.query.as_deref());
    let residual = parsed.residual_terms.join(" ");
    SearchEmailsInput {
        query: (keep_query && !residual.is_empty()).then_some(residual),
        sender_domain: or_js(
            filters.sender_domain.as_ref(),
            parsed.sender_domain.as_ref(),
        )
        .map(|d| d.to_lowercase()),
        label: or_js(filters.label.as_ref(), parsed.label.as_ref()),
        from: or_js(filters.from.as_ref(), parsed.from.as_ref()),
        to: or_js(filters.to.as_ref(), parsed.to.as_ref()),
        subject: or_js(filters.subject.as_ref(), parsed.subject.as_ref()),
        ..filters.clone()
    }
}

fn address_text(value: &EmailAddress) -> String {
    format!(
        "{} {}",
        value.name.as_deref().unwrap_or(""),
        value.address.as_deref().unwrap_or("")
    )
}

/// Whether one message passes the search filters. `bodies` holds the longer indexed text by email id, matched
/// against the query but never returned.
pub(crate) fn matches_indexed_search(
    email: &EmailSummary,
    filters: &SearchEmailsInput,
    bodies: &HashMap<String, String>,
) -> Result<bool, InvalidDateError> {
    let f = normalize_filters(filters, true);

    if let Some(folder) = non_empty(f.folder.as_deref())
        && email.folder != folder
    {
        return Ok(false);
    }
    if let Some(wanted) = non_empty(f.label.as_deref()) {
        let folder_match = search_equals(
            &normalize_mailbox_label(Some(&email.folder)).unwrap_or_default(),
            wanted,
        );
        let label_match = email.labels.iter().any(|label| {
            search_equals(
                &normalize_mailbox_label(Some(label)).unwrap_or_default(),
                wanted,
            )
        });
        if !folder_match && !label_match {
            return Ok(false);
        }
    }
    if let Some(thread_id) = non_empty(f.thread_id.as_deref())
        && email.thread_id.as_deref() != Some(thread_id)
    {
        return Ok(false);
    }
    if let Some(role) = non_empty(f.mailbox_role.as_deref()) {
        let needle = role.to_lowercase();
        let roles: HashSet<String> = std::iter::once(&email.folder)
            .chain(email.labels.iter())
            .filter_map(|value| normalize_mailbox_label(Some(value)))
            .filter(|value| !value.is_empty())
            .map(|value| value.to_lowercase())
            .collect();
        if !roles.contains(&needle) {
            return Ok(false);
        }
    }
    if let Some(has) = f.has_attachment
        && email.has_attachments != has
    {
        return Ok(false);
    }
    if let Some(needle) = non_empty(f.attachment_name.as_deref())
        && !email
            .attachments
            .iter()
            .any(|a| search_includes(a.filename.as_deref().unwrap_or(""), needle))
    {
        return Ok(false);
    }
    if let Some(is_read) = f.is_read
        && email.is_read != is_read
    {
        return Ok(false);
    }
    if let Some(is_starred) = f.is_starred
        && email.is_starred != is_starred
    {
        return Ok(false);
    }

    if let Some(query) = non_empty(f.query.as_deref()) {
        let mut haystacks = vec![
            email.subject.clone(),
            email.preview.clone().unwrap_or_default(),
            bodies.get(&email.id).cloned().unwrap_or_default(),
            email.attachment_text.clone().unwrap_or_default(),
            email.folder.clone(),
            email.labels.join(" "),
        ];
        haystacks.extend(
            email
                .from
                .iter()
                .chain(&email.to)
                .chain(&email.cc)
                .map(address_text),
        );
        let haystack_key = search_key(&haystacks.join("\n"));
        // Every word must be found (the FTS query ANDs its terms), in any order.
        let terms = split_js_whitespace(query);
        let terms: Vec<&str> = terms.into_iter().filter(|t| !t.is_empty()).collect();
        if !terms.is_empty()
            && !terms.iter().all(|term| {
                search_needles(term)
                    .iter()
                    .any(|form| haystack_key.contains(form.as_str()))
            })
        {
            return Ok(false);
        }
    }

    if let Some(subject) = non_empty(f.subject.as_deref())
        && !search_includes(&email.subject, subject)
    {
        return Ok(false);
    }
    if let Some(needle) = non_empty(f.from.as_deref())
        && !email
            .from
            .iter()
            .any(|v| search_includes(&address_text(v), needle))
    {
        return Ok(false);
    }
    if let Some(needle) = non_empty(f.to.as_deref())
        && !email
            .to
            .iter()
            .chain(&email.cc)
            .chain(&email.bcc)
            .any(|v| search_includes(&address_text(v), needle))
    {
        return Ok(false);
    }
    if let Some(domain) = non_empty(f.sender_domain.as_deref())
        && !email
            .from
            .iter()
            .any(|v| extract_domain(v.address.as_deref().unwrap_or("")).as_deref() == Some(domain))
    {
        return Ok(false);
    }

    if let Some(email_date) =
        non_empty(email.internal_date.as_deref()).or(non_empty(email.date.as_deref()))
    {
        let range = parse_date_range(f.date_from.as_deref(), f.date_to.as_deref())?;
        if !is_text_in_range(Some(email_date), &range) {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(crate) fn search_relevance_score(email: &EmailSummary, filters: &SearchEmailsInput) -> f64 {
    let parsed = parse_search_query(filters.query.as_deref());
    let residual = parsed.residual_terms.join(" ");
    let full_participants = email
        .from
        .iter()
        .chain(&email.to)
        .chain(&email.cc)
        .chain(&email.bcc)
        .map(|v| address_text(v).trim().to_owned())
        .collect::<Vec<_>>()
        .join("\n");
    let mut score = 0.0;
    if !residual.is_empty() {
        if search_includes(&email.subject, &residual) {
            score += 12.0;
        }
        if search_includes(email.preview.as_deref().unwrap_or(""), &residual) {
            score += 8.0;
        }
        if search_includes(email.attachment_text.as_deref().unwrap_or(""), &residual) {
            score += 5.0;
        }
        if search_includes(&full_participants, &residual) {
            score += 6.0;
        }
    }
    if let Some(domain) = or_js(
        filters.sender_domain.as_ref(),
        parsed.sender_domain.as_ref(),
    ) && email.from.iter().any(|entry| {
        extract_domain(entry.address.as_deref().unwrap_or("")).as_deref() == Some(domain.as_str())
    }) {
        score += 4.0;
    }
    if email.has_attachments {
        score += 1.0;
    }
    if !email.is_read {
        score += 2.0;
    }
    if email.is_starred {
        score += 2.0;
    }
    let timestamp = js_time(email.internal_date.as_deref(), email.date.as_deref());
    if timestamp > 0.0 {
        let age_hours = ((now_millis() as f64 - timestamp) / 3_600_000.0).max(0.0);
        score += (3.0 - age_hours / 48.0).max(0.0);
    }
    score
}

/// A thread as a list row: without its messages, and with participants, message ids, labels, latest senders and the
/// latest preview capped (counts stay exact; a `*Truncated: true` flag marks each cut list).
pub fn shape_thread_for_list(thread: Value) -> Value {
    let Value::Object(mut out) = thread else {
        return thread;
    };
    out.shift_remove("messages");
    let mut cut = |key: &str, max: usize, from_end: bool, flag: Option<&str>| {
        if let Some(Value::Array(items)) = out.get_mut(key)
            && items.len() > max
        {
            if from_end {
                // buildThreads orders oldest to newest; the newest are the ones a caller acts on.
                items.drain(..items.len() - max);
            } else {
                items.truncate(max);
            }
            if let Some(flag) = flag {
                out.insert(flag.to_owned(), Value::Bool(true));
            }
        }
    };
    cut(
        "participants",
        THREAD_MAX_PARTICIPANTS,
        false,
        Some("participantsTruncated"),
    );
    cut(
        "messageIds",
        THREAD_MAX_MESSAGE_IDS,
        true,
        Some("messageIdsTruncated"),
    );
    cut(
        "normalizedLabels",
        THREAD_MAX_LABELS,
        false,
        Some("labelsTruncated"),
    );
    cut("latestFrom", THREAD_MAX_LATEST_FROM, false, None);
    if let Some(Value::String(preview)) = out.get_mut("latestPreview")
        && utf16_len(preview) > THREAD_PREVIEW_MAX_CHARS
    {
        *preview = format!("{}…", utf16_prefix(preview, THREAD_PREVIEW_MAX_CHARS));
    }
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_shortcuts_and_keeps_unknown_keys() {
        let parsed = parse_search_query(Some(
            "  domain:Example.COM label:Work from:ann to:bob subject:hi foo:bar :x plain from: ",
        ));
        assert_eq!(parsed.sender_domain.as_deref(), Some("example.com"));
        assert_eq!(parsed.label.as_deref(), Some("Work"));
        assert_eq!(parsed.from.as_deref(), Some("ann"));
        assert_eq!(parsed.to.as_deref(), Some("bob"));
        assert_eq!(parsed.subject.as_deref(), Some("hi"));
        assert_eq!(parsed.residual_terms, vec!["foo:bar", ":x", "plain"]);
        assert_eq!(parse_search_query(Some("")).residual_terms, vec![""]);
        assert!(parse_search_query(None).residual_terms.is_empty());
    }

    #[test]
    fn shaping_caps_lists_and_preview() {
        let thread = json!({
            "id": "t", "participants": (0..12).collect::<Vec<_>>(), "messageIds": (0..12).collect::<Vec<_>>(),
            "normalizedLabels": (0..3).collect::<Vec<_>>(), "latestFrom": (0..7).collect::<Vec<_>>(),
            "latestPreview": "é".repeat(250), "messages": [1],
        });
        let shaped = shape_thread_for_list(thread);
        assert!(shaped.get("messages").is_none());
        assert_eq!(shaped["participants"].as_array().unwrap().len(), 10);
        assert_eq!(shaped["participantsTruncated"], json!(true));
        assert_eq!(shaped["messageIds"][0], json!(2));
        assert_eq!(shaped["messageIdsTruncated"], json!(true));
        assert!(shaped.get("labelsTruncated").is_none());
        assert_eq!(shaped["latestFrom"].as_array().unwrap().len(), 5);
        assert_eq!(utf16_len(shaped["latestPreview"].as_str().unwrap()), 241);
    }
}
