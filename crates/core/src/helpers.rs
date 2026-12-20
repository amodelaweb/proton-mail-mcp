//! Email ids, addresses, text previews, HTML to text/Markdown, search folding, argument coercion, attachment
//! classification and listing compaction (reference `utils/helpers.ts`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::LazyLock;

use regex::{Captures, Regex};
use serde::Serialize;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

use crate::contact_text::clean_contact_text;
use crate::dates::parse_js_date;
use crate::js::{decode_uri_component, encode_uri_component, js_number, utf16_len, utf16_prefix};
use crate::types::{
    AttachmentKind, EmailAddress, EmailAttachmentSummary, EmailSummary, SearchEmailsInput,
};

/// JS `\s`: ECMAScript white space and line terminators (Rust's `\s` also takes U+0085 and leaves out U+FEFF).
pub const JS_SPACE: &str = r"[\t\n\x0B\x0C\r \x{A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}]";

fn js_space_run() -> &'static Regex {
    static RE: LazyLock<Regex> =
        // INFALLIBLE: constant pattern.
        LazyLock::new(|| Regex::new(&format!("{JS_SPACE}+")).expect("valid constant regex"));
    &RE
}

/// Collapses runs of JS white space to one space.
pub fn collapse_whitespace(value: &str) -> String {
    js_space_run().replace_all(value, " ").into_owned()
}

/// Strips leading (unless `leading` is false) and trailing slashes.
pub fn trim_slashes(value: &str, leading: bool) -> &str {
    let trimmed = value.trim_end_matches('/');
    if leading {
        trimmed.trim_start_matches('/')
    } else {
        trimmed
    }
}

const EMAIL_ID_SEPARATOR: &str = "::";

// Multi-account ids: an additional account's ids carry its slug and "::" in front; the primary account's ids carry
// no prefix, so every existing single-account id keeps resolving. A folder whose encoded name equals a slug followed
// by "::" would be misread, and then fails safe as "invalid email id".
pub fn slugify_account_address(address: &str) -> String {
    let lower = address.trim().to_lowercase();
    let dashed = regex!(r"[^a-z0-9]+").replace_all(&lower, "-");
    dashed.trim_matches('-').to_owned()
}

pub fn with_account_prefix(account_slug: Option<&str>, email_id: &str) -> String {
    match account_slug.filter(|slug| !slug.is_empty()) {
        Some(slug) => format!("{slug}{EMAIL_ID_SEPARATOR}{email_id}"),
        None => email_id.to_owned(),
    }
}

/// The account slug an id starts with (one of `known_slugs`) and the rest of the id.
pub fn split_account_prefix<'a>(
    email_id: &'a str,
    known_slugs: &[String],
) -> (Option<String>, &'a str) {
    for slug in known_slugs {
        if let Some(rest) = email_id.strip_prefix(&format!("{slug}{EMAIL_ID_SEPARATOR}")) {
            return (Some(slug.clone()), rest);
        }
    }
    (None, email_id)
}

pub fn parse_emails(value: Option<&str>) -> Vec<String> {
    value
        .unwrap_or("")
        .split([';', ','])
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect()
}

pub fn is_valid_email(email: &str) -> bool {
    regex!(
        r"^[a-zA-Z0-9.!#$%&'*+/=?^_`{|}~-]+@[a-zA-Z0-9](?:[a-zA-Z0-9-]{0,61}[a-zA-Z0-9])?(?:\.[a-zA-Z0-9](?:[a-zA-Z0-9-]{0,61}[a-zA-Z0-9])?)*$"
    )
    .is_match(email)
}

/// A recipient field that holds something that is not an address. An entry can be header text, so it is shown as
/// one clean, short line.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("Invalid {field} email address(es): {}", .invalid.iter().map(|entry| clean_contact_text(entry, 100, false)).collect::<Vec<_>>().join(", "))]
pub struct InvalidRecipientError {
    pub field: String,
    pub invalid: Vec<String>,
}

pub fn ensure_valid_emails(
    emails: &[String],
    field_name: &str,
) -> Result<(), InvalidRecipientError> {
    let invalid: Vec<String> = emails
        .iter()
        .filter(|email| !is_valid_email(email))
        .cloned()
        .collect();
    if invalid.is_empty() {
        Ok(())
    } else {
        Err(InvalidRecipientError {
            field: field_name.to_owned(),
            invalid,
        })
    }
}

pub const EMAIL_ID_INVALID_MESSAGE: &str =
    "Invalid emailId. Expected the email identifier returned by get_emails or search_emails.";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{EMAIL_ID_INVALID_MESSAGE}")]
pub struct InvalidEmailIdError;

/// What an email id names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedEmailId {
    pub folder: String,
    pub uid: u32,
    /// Only ids of the newest format carry it.
    pub uid_validity: Option<String>,
}

// A cheap integrity check (not a security boundary) that catches a corrupted or invented id before it resolves to
// some other message. Folder and uid stay readable in the id. The uidValidity is hashed only when present, so an id
// minted without one is identical to one minted before the field existed.
fn email_id_checksum(encoded_folder: &str, uid: u32, uid_validity: Option<&str>) -> String {
    let payload = match uid_validity {
        Some(validity) => {
            format!("{encoded_folder}{EMAIL_ID_SEPARATOR}{validity}{EMAIL_ID_SEPARATOR}{uid}")
        }
        None => format!("{encoded_folder}{EMAIL_ID_SEPARATOR}{uid}"),
    };
    hex::encode(Sha256::digest(payload.as_bytes()))[..8].to_owned()
}

/// `<encodedFolder>::<uidValidity>::<uid>::<checksum>`, or without the uidValidity when none is known.
pub fn create_email_id(folder: &str, uid: u32, uid_validity: Option<&str>) -> String {
    let encoded = encode_uri_component(folder);
    let checksum = email_id_checksum(&encoded, uid, uid_validity);
    match uid_validity {
        Some(validity) => format!("{encoded}::{validity}::{uid}::{checksum}"),
        None => format!("{encoded}::{uid}::{checksum}"),
    }
}

fn positive_uid(text: &str) -> Option<u32> {
    let number = js_number(text);
    (number.fract() == 0.0 && number > 0.0 && number <= f64::from(u32::MAX))
        .then_some(number as u32)
}

/// Three formats, newest first, each falling through to the next: `folder::uidValidity::uid::checksum`,
/// `folder::uid::checksum` (pre-UIDVALIDITY) and `folder::uid` (pre-checksum; these live on in stored drafts,
/// snoozes and queued sends, so they must keep resolving).
pub fn parse_email_id(email_id: &str) -> Result<ParsedEmailId, InvalidEmailIdError> {
    let (payload, trailing) = email_id
        .rsplit_once(EMAIL_ID_SEPARATOR)
        .ok_or(InvalidEmailIdError)?;
    if let Some((before_uid, uid_part)) = payload.rsplit_once(EMAIL_ID_SEPARATOR) {
        let uid = positive_uid(uid_part);
        if let (Some((encoded_folder, uid_validity)), Some(uid)) =
            (before_uid.rsplit_once(EMAIL_ID_SEPARATOR), uid)
            && !uid_validity.is_empty()
            && uid_validity.bytes().all(|byte| byte.is_ascii_digit())
            && email_id_checksum(encoded_folder, uid, Some(uid_validity)) == trailing
        {
            let folder = decode_uri_component(encoded_folder).ok_or(InvalidEmailIdError)?;
            return Ok(ParsedEmailId {
                folder,
                uid,
                uid_validity: Some(uid_validity.to_owned()),
            });
        }
        // The checksum proves the folder and uid, so an empty folder is accepted here.
        if let Some(uid) = uid.filter(|uid| email_id_checksum(before_uid, *uid, None) == trailing) {
            let folder = decode_uri_component(before_uid).ok_or(InvalidEmailIdError)?;
            return Ok(ParsedEmailId {
                folder,
                uid,
                uid_validity: None,
            });
        }
    }
    let folder = decode_uri_component(payload).ok_or(InvalidEmailIdError)?;
    match positive_uid(trailing) {
        Some(uid) if !folder.is_empty() => Ok(ParsedEmailId {
            folder,
            uid,
            uid_validity: None,
        }),
        _ => Err(InvalidEmailIdError),
    }
}

/// How much of a message's text the local index keeps for full-text search (PROTONMAIL_INDEX_BODY_CHARS). The
/// default is the length of the preview.
pub const DEFAULT_INDEX_BODY_CHARS: usize = 220;
pub const MAX_INDEX_BODY_CHARS: usize = 20_000;

/// White space collapsed and trimmed, cut to `max_length` UTF-16 units with "..." (the reference's default is
/// `DEFAULT_INDEX_BODY_CHARS`); `None` when nothing is left.
pub fn preview_text(value: Option<&str>, max_length: usize) -> Option<String> {
    let normalized = collapse_whitespace(value?).trim().to_owned();
    if normalized.is_empty() {
        return None;
    }
    if utf16_len(&normalized) <= max_length {
        return Some(normalized);
    }
    Some(format!(
        "{}...",
        utf16_prefix(&normalized, max_length.saturating_sub(1))
    ))
}

/// Replaces data: URIs in text derived from mail: "[data:...]" (an alt-less image) becomes "[image]", a bare one
/// "[data]". Anchored at a literal "data:" so hostile input stays linear.
pub fn redact_inline_data(value: &str) -> String {
    regex!(r#"(?i)\[?data:[^\s\[\]()"'<>]*\]?"#)
        .replace_all(value, |caps: &Captures| {
            let found = &caps[0];
            if found.starts_with('[') && found.ends_with(']') {
                "[image]"
            } else {
                "[data]"
            }
        })
        .into_owned()
}

// Replaces every <tag ...>...</tag> block with a space, in one forward pass; stops at an opening tag with no
// closing tag after it.
fn remove_html_blocks(value: &str, tag: &str) -> String {
    let lower = value.to_ascii_lowercase();
    let (open, close) = (format!("<{tag}"), format!("</{tag}>"));
    let mut out = String::with_capacity(value.len());
    let mut position = 0;
    while let Some(start) = lower[position..].find(&open).map(|i| i + position) {
        let Some(end) = lower[start..].find(&close).map(|i| i + start) else {
            break;
        };
        out.push_str(&value[position..start]);
        out.push(' ');
        position = end + close.len();
    }
    out.push_str(&value[position..]);
    out
}

// <!-- ... --> including conditional comments. An unclosed comment runs to the end of the text, as in a browser.
fn remove_html_comments(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut position = 0;
    while let Some(start) = value[position..].find("<!--").map(|i| i + position) {
        out.push_str(&value[position..start]);
        out.push(' ');
        match value[start + 4..].find("-->") {
            Some(end) => position = start + 4 + end + 3,
            None => return out,
        }
    }
    out.push_str(&value[position..]);
    out
}

/// Text of an HTML body: comments, styles and scripts dropped, tags replaced by spaces, entities decoded, white
/// space collapsed, at most 10,000 characters.
pub fn strip_html_to_text(value: Option<&str>) -> Option<String> {
    let value = value.filter(|v| !v.is_empty())?;
    let without_blocks = remove_html_blocks(
        &remove_html_blocks(&remove_html_comments(value), "style"),
        "script",
    );
    // `[^<>]*`: an unclosed `<` stops at the next one instead of scanning to the end.
    let without_tags = regex!(r"<[^<>]*>").replace_all(&without_blocks, " ");
    preview_text(Some(&decode_html_entities(&without_tags)), 10_000)
}

// One pass, so "&amp;lt;" stays "&lt;" instead of being decoded twice into "<".
fn decode_html_entities(value: &str) -> String {
    regex!(r"&(?:#([0-9]{1,7})|#[xX]([0-9a-fA-F]{1,6})|([a-zA-Z]+));")
        .replace_all(value, |caps: &Captures| {
            let original = caps[0].to_owned();
            if let Some(name) = caps.get(3) {
                return match name.as_str().to_ascii_lowercase().as_str() {
                    "nbsp" => " ".into(),
                    "amp" => "&".into(),
                    "lt" => "<".into(),
                    "gt" => ">".into(),
                    "quot" => "\"".into(),
                    "apos" => "'".into(),
                    _ => original,
                };
            }
            let code = match (caps.get(1), caps.get(2)) {
                (Some(dec), _) => dec.as_str().parse::<u32>().ok(),
                (_, Some(hex)) => u32::from_str_radix(hex.as_str(), 16).ok(),
                _ => None,
            };
            code.filter(|c| *c >= 1)
                .and_then(char::from_u32)
                .map_or(original, String::from)
        })
        .into_owned()
}

const MARKDOWN_INPUT_LIMIT: usize = 300_000;
const MARKDOWN_DEPTH_LIMIT: usize = 400;
const VOID_HTML_TAGS: [&str; 14] = [
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source",
    "track", "wbr",
];

/// True when more than `limit` elements are open at the same time. One pass: a "<" that never becomes a complete
/// tag is dropped and scanning goes on from the next "<".
pub fn exceeds_html_depth(html: &str, limit: usize) -> bool {
    let bytes = html.as_bytes();
    let length = bytes.len();
    let mut depth = 0usize;
    let mut i = 0;
    while i < length {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        let closing = bytes.get(j) == Some(&b'/');
        if closing {
            j += 1;
        }
        if !bytes.get(j).is_some_and(u8::is_ascii_alphabetic) {
            i += 1;
            continue;
        }
        let name_start = j;
        j += 1;
        while j < length && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'-') {
            j += 1;
        }
        let name = html[name_start..j].to_ascii_lowercase();
        while j < length && bytes[j] != b'<' && bytes[j] != b'>' {
            j += 1;
        }
        if j >= length || bytes[j] == b'<' {
            i = j;
            continue;
        }
        let self_closing = bytes[j - 1] == b'/';
        if !VOID_HTML_TAGS.contains(&name.as_str()) && !self_closing {
            if closing {
                depth = depth.saturating_sub(1);
            } else {
                depth += 1;
                if depth > limit {
                    return true;
                }
            }
        }
        i = j + 1;
    }
    false
}

// Links a reader may really need are never shortened, whatever their length.
fn keep_link() -> &'static Regex {
    regex!(
        r"(?i)unsubscribe|opt[-_]?out|subscribe|confirm|verify|activate|reset|password|invit|calendar|\.ics(?-u:\b)|preferences|manage"
    )
}

fn url_origin(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let origin = parsed.origin();
    origin
        .is_tuple()
        .then(|| format!("{}/…", origin.ascii_serialization()))
}

/// Marketing and bank mail carry tracking links of 100-300 characters; this keeps the link text and the host and
/// drops the rest of the address. Both `[text](url)` and bare addresses, in one pass (reference default 100).
pub fn shorten_long_links(markdown: &str, max_url_length: usize) -> String {
    regex!(r#"\[([^\]]*)\]\((https?://[^\s)]+)([^)]*)\)|https?://[^\s<>\])"']+"#)
        .replace_all(markdown, |caps: &Captures| {
            let found = caps[0].to_owned();
            if let (Some(text), Some(url)) = (caps.get(1), caps.get(2)) {
                let (text, url) = (text.as_str(), url.as_str());
                if utf16_len(url) <= max_url_length
                    || keep_link().is_match(url)
                    || keep_link().is_match(text)
                {
                    return found;
                }
                return url_origin(url).map_or(found, |short| format!("[{text}]({short})"));
            }
            if utf16_len(&found) <= max_url_length || keep_link().is_match(&found) {
                return found;
            }
            url_origin(&found).unwrap_or(found)
        })
        .into_owned()
}

static MARKDOWN_CONVERTER: LazyLock<htmd::HtmlToMarkdown> = LazyLock::new(|| {
    htmd::HtmlToMarkdown::builder()
        // The text inside these is not mail text: a styled newsletter would start with its whole stylesheet.
        .skip_tags(vec!["style", "script"])
        // An image's src is often a long tracking URL: keep the alt text as a marker instead.
        .add_handler(
            vec!["img"],
            |_: &dyn htmd::element_handler::Handlers, element: &htmd::element_handler::Element| {
                let alt = element
                    .node
                    .attr("alt")
                    .map(|alt| alt.to_string())
                    .filter(|alt| !alt.is_empty());
                Some(
                    alt.map_or_else(|| "[image]".to_owned(), |alt| format!("[image: {alt}]"))
                        .into(),
                )
            },
        )
        .build()
});

/// Markdown of an HTML-only body, keeping links, lists and emphasis; at most 10,000 characters plus "...".
pub fn html_to_markdown(value: Option<&str>) -> Option<String> {
    let value = value.filter(|v| !v.is_empty())?;
    // Only the start of a very large message is needed; markup nested thousands deep is hostile, so it takes the
    // linear text stripper.
    let html = utf16_prefix(value, MARKDOWN_INPUT_LIMIT);
    if exceeds_html_depth(html, MARKDOWN_DEPTH_LIMIT) {
        return strip_html_to_text(Some(html));
    }
    let Ok(markdown) = MARKDOWN_CONVERTER.convert(html) else {
        return strip_html_to_text(Some(value));
    };
    let trimmed = redact_inline_data(markdown.trim());
    if trimmed.is_empty() {
        return None;
    }
    Some(if utf16_len(&trimmed) > 10_000 {
        format!("{}...", utf16_prefix(&trimmed, 10_000))
    } else {
        trimmed
    })
}

// Some clients quote with only ">" lines: fold only a run this long, so a one-line inline quote stays.
const MIN_UNMARKED_QUOTE_RUN: usize = 4;

fn find_quote_boundary(lines: &[&str]) -> Option<usize> {
    let boundary = regex!(r"(?i)^>*\s*On .{0,160}(?-u:\b)wrote:\s*$");
    let banner = regex!(r"(?i)^-{2,}\s*Original Message\s*-{2,}$");
    if let Some(index) = lines
        .iter()
        .position(|line| boundary.is_match(line) || banner.is_match(line))
    {
        return Some(index);
    }
    let mut run = 0;
    for (index, line) in lines.iter().enumerate() {
        if line.trim().starts_with('>') {
            run += 1;
            if run >= MIN_UNMARKED_QUOTE_RUN {
                return Some(index + 1 - run);
            }
        } else if !line.trim().is_empty() {
            run = 0;
        }
    }
    None
}

/// Collapses a trailing quoted-reply block ("On <date>, <name> wrote:", an "-----Original Message-----" banner, or
/// a long run of ">" lines, and everything after it) into a short marker.
pub fn fold_quoted_history(text: &str) -> String {
    let lines: Vec<&str> = regex!(r"\r?\n").split(text).collect();
    let Some(boundary) = find_quote_boundary(&lines) else {
        return text.to_owned();
    };
    let kept = lines[..boundary].join("\n").trim_end().to_owned();
    let folded = lines[boundary..]
        .iter()
        .filter(|line| !line.trim().is_empty())
        .count();
    if folded == 0 {
        return text.to_owned();
    }
    let marker = format!(
        "[{folded} line{} of quoted earlier message(s) folded]",
        if folded == 1 { "" } else { "s" }
    );
    if kept.is_empty() {
        marker
    } else {
        format!("{kept}\n\n{marker}")
    }
}

/// The ids in a References-style header as written (Message-IDs are case-sensitive), without duplicates. Join a
/// multi-valued header with spaces first.
pub fn parse_message_ids(value: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    regex!(r"<[^<>]+>")
        .find_iter(value)
        .map(|found| found.as_str().split_whitespace().collect::<String>())
        .filter(|id| seen.insert(id.clone()))
        .collect()
}

pub fn extract_message_id_list(value: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    parse_message_ids(value)
        .iter()
        .filter_map(|id| normalize_message_id(Some(id)))
        .filter(|id| seen.insert(id.clone()))
        .collect()
}

/// One node of a message's MIME structure (BODYSTRUCTURE), as imapflow described it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MessageStructure {
    pub part: Option<String>,
    /// The content type, e.g. "image/png".
    pub content_type: Option<String>,
    pub parameters: HashMap<String, String>,
    pub disposition: Option<String>,
    pub disposition_parameters: HashMap<String, String>,
    /// The Content-ID.
    pub id: Option<String>,
    pub size: Option<u64>,
    pub child_nodes: Vec<MessageStructure>,
}

pub fn extract_attachments(structure: Option<&MessageStructure>) -> Vec<EmailAttachmentSummary> {
    fn visit(node: &MessageStructure, out: &mut Vec<EmailAttachmentSummary>) {
        let filename = node
            .disposition_parameters
            .get("filename")
            .or_else(|| node.parameters.get("name"))
            .or_else(|| node.parameters.get("filename"))
            .cloned();
        let disposition = node.disposition.as_deref().map(str::to_lowercase);
        let has_filename = filename.as_deref().is_some_and(|f| !f.is_empty());
        let looks_like_attachment = disposition.as_deref() == Some("attachment")
            || (disposition.as_deref() == Some("inline") && has_filename);
        // The parsed message counts every part that is not a text body (a nameless cid image too): so does this.
        let content_type = node.content_type.as_deref().unwrap_or("text/plain");
        let non_body_part = !content_type.starts_with("multipart/")
            && !matches!(content_type, "text/plain" | "text/html");
        if looks_like_attachment || has_filename || non_body_part {
            let class = classify_attachment(&AttachmentClassInput {
                filename: filename.as_deref(),
                content_type: node.content_type.as_deref(),
                disposition: node.disposition.as_deref(),
                cid: node.id.as_deref(),
            });
            out.push(EmailAttachmentSummary {
                id: node.part.clone(),
                filename,
                content_type: node.content_type.clone(),
                size: node.size,
                disposition: node.disposition.clone(),
                part: node.part.clone(),
                cid: node.id.clone(),
                checksum: None,
                is_inline: Some(disposition.as_deref() == Some("inline")),
                kind: Some(class.kind),
                is_calendar_invite: Some(class.is_calendar_invite),
                is_signature: Some(class.is_signature),
            });
        }
        for child in &node.child_nodes {
            visit(child, out);
        }
    }
    let mut attachments = Vec::new();
    if let Some(root) = structure {
        visit(root, &mut attachments);
    }
    attachments
}

/// Collapses copies of one message that show up in several folders (a label or All Mail repeats a message in
/// INBOX), keyed on the Message-ID. Two messages in the same folder with one Message-ID are both kept.
pub fn dedupe_emails(emails: Vec<EmailSummary>) -> Vec<EmailSummary> {
    let mut seen_ids = HashSet::new();
    let mut folders_by_message_id: HashMap<String, HashSet<String>> = HashMap::new();
    let mut result = Vec::new();
    for email in emails {
        if !seen_ids.insert(email.id.clone()) {
            continue;
        }
        if let Some(message_id) = email.message_id.as_ref().filter(|id| !id.is_empty()) {
            match folders_by_message_id.get_mut(message_id) {
                Some(folders) if !folders.contains(&email.folder) => continue,
                Some(folders) => {
                    folders.insert(email.folder.clone());
                }
                None => {
                    folders_by_message_id
                        .insert(message_id.clone(), HashSet::from([email.folder.clone()]));
                }
            }
        }
        result.push(email);
    }
    result
}

/// What `sort_emails_by_newest` and `newest_email` read from an item.
pub trait MailTime {
    fn date(&self) -> Option<&str>;
    fn internal_date(&self) -> Option<&str>;
    fn uid(&self) -> u32;
}

impl MailTime for EmailSummary {
    fn date(&self) -> Option<&str> {
        self.date.as_deref()
    }
    fn internal_date(&self) -> Option<&str> {
        self.internal_date.as_deref()
    }
    fn uid(&self) -> u32 {
        self.uid
    }
}

// An unreadable date sorts as the oldest (JS compared NaN, which has no consistent order).
fn email_time<T: MailTime>(email: &T) -> i64 {
    let text = email
        .internal_date()
        .filter(|d| !d.is_empty())
        .or_else(|| email.date().filter(|d| !d.is_empty()));
    match text {
        None => 0,
        Some(text) => parse_js_date(text).map_or(i64::MIN, |at| at.timestamp_millis()),
    }
}

pub fn sort_emails_by_newest<T: MailTime>(emails: Vec<T>) -> Vec<T> {
    let mut keyed: Vec<(i64, T)> = emails
        .into_iter()
        .map(|email| (email_time(&email), email))
        .collect();
    keyed.sort_by(|(left_time, left), (right_time, right)| {
        right_time
            .cmp(left_time)
            .then_with(|| right.uid().cmp(&left.uid()))
    });
    keyed.into_iter().map(|(_, email)| email).collect()
}

/// The first element `sort_emails_by_newest` would return, without sorting everything.
pub fn newest_email<T: MailTime>(emails: &[T]) -> Option<&T> {
    let mut best: Option<(&T, i64)> = None;
    for email in emails {
        let time = email_time(email);
        let better = match best {
            None => true,
            Some((current, best_time)) => {
                time > best_time || (time == best_time && email.uid() > current.uid())
            }
        };
        if better {
            best = Some((email, time));
        }
    }
    best.map(|(email, _)| email)
}

/// A tool argument that could not be read as what it should be; the server maps it to InvalidParams.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct InvalidArgumentError(pub String);

fn is_absent(value: Option<&Value>) -> bool {
    matches!(value, None | Some(Value::Null)) || value.and_then(Value::as_str) == Some("")
}

fn read_number(value: &Value) -> Result<f64, InvalidArgumentError> {
    let number = match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) if regex!(r"^\s*-?[0-9]+(?:\.[0-9]+)?\s*$").is_match(text) => {
            text.trim().parse().ok()
        }
        _ => None,
    };
    number.ok_or_else(|| InvalidArgumentError(format!("Expected a number but got {value}.")))
}

/// An integer argument: a number, or a string holding one ("5"), truncated and clamped to [min, max]. Nothing given
/// (absent, null, "") uses the default; anything else is an error rather than a silent default.
pub fn normalize_limit(
    value: Option<&Value>,
    default: i64,
    min: i64,
    max: i64,
) -> Result<i64, InvalidArgumentError> {
    let Some(value) = value.filter(|_| !is_absent(value)) else {
        return Ok(default);
    };
    let rounded = read_number(value)?.trunc();
    Ok(if rounded < min as f64 {
        min
    } else if rounded > max as f64 {
        max
    } else {
        rounded as i64
    })
}

/// Like `normalize_limit`, but "nothing given" stays `None`, for arguments whose default lives in the service.
pub fn optional_integer(
    value: Option<&Value>,
    min: i64,
    max: i64,
) -> Result<Option<i64>, InvalidArgumentError> {
    if is_absent(value) {
        Ok(None)
    } else {
        normalize_limit(value, min, min, max).map(Some)
    }
}

/// A number argument that may be absent: "1.5" and 1.5 both read as 1.5, kept inside [min, max].
pub fn optional_number(
    value: Option<&Value>,
    min: f64,
    max: f64,
) -> Result<Option<f64>, InvalidArgumentError> {
    match value.filter(|_| !is_absent(value)) {
        None => Ok(None),
        Some(value) => Ok(Some(read_number(value)?.max(min).min(max))),
    }
}

/// A boolean argument that may be absent.
pub fn optional_boolean(value: Option<&Value>) -> Result<Option<bool>, InvalidArgumentError> {
    if is_absent(value) {
        Ok(None)
    } else {
        normalize_boolean(value, false).map(Some)
    }
}

/// Reads a boolean argument: clients send "true" and 1 too. A value that is none of the recognised spellings is an
/// error, never a silent default.
pub fn normalize_boolean(
    value: Option<&Value>,
    default: bool,
) -> Result<bool, InvalidArgumentError> {
    match value {
        None | Some(Value::Null) => return Ok(default),
        Some(Value::Bool(flag)) => return Ok(*flag),
        Some(Value::Number(number)) => match number.as_f64() {
            Some(1.0) => return Ok(true),
            Some(0.0) => return Ok(false),
            _ => {}
        },
        Some(Value::String(text)) => match text.trim().to_lowercase().as_str() {
            "" => return Ok(default),
            "true" | "yes" | "1" | "on" => return Ok(true),
            "false" | "no" | "0" | "off" => return Ok(false),
            _ => {}
        },
        _ => {}
    }
    let shown = value.map(Value::to_string).unwrap_or_default();
    Err(InvalidArgumentError(format!(
        "Expected true or false but got {shown}."
    )))
}

// ---- Non-ASCII search criteria ----
// Proton Bridge's IMAP SEARCH never matches a non-ASCII value, so such a criterion narrows the IMAP query to its
// longest ASCII run (a superset) and each candidate is verified locally, ignoring accents and case.

pub fn has_non_ascii(value: Option<&str>) -> bool {
    value.is_some_and(|v| !v.is_ascii())
}

/// Lowercase, combining accents stripped, and the letters Unicode does not decompose spelled out.
pub fn fold_search_text(value: &str) -> String {
    if value.is_ascii() {
        return value.to_ascii_lowercase();
    }
    let stripped: String = value
        .nfkd()
        .filter(|ch| !('\u{0300}'..='\u{036f}').contains(ch))
        .collect();
    let mut out = String::with_capacity(stripped.len());
    for ch in stripped.to_lowercase().chars() {
        match ch {
            'ß' => out.push_str("ss"),
            'æ' => out.push_str("ae"),
            'œ' => out.push_str("oe"),
            'ø' => out.push('o'),
            'ł' => out.push('l'),
            'đ' | 'ð' => out.push('d'),
            'þ' => out.push_str("th"),
            'ı' => out.push('i'),
            other => out.push(other),
        }
    }
    out
}

// Letters also written as a pair when they cannot be typed: Müller/Mueller, Søren/Soeren, Åre/Aare.
fn spelled_out_text(value: &str) -> Option<String> {
    if value.is_ascii() {
        return None;
    }
    let lower = value.nfc().collect::<String>().to_lowercase();
    if !lower.contains(['ä', 'ö', 'ü', 'ø', 'å']) {
        return None;
    }
    let mut spelled = String::with_capacity(lower.len());
    for ch in lower.chars() {
        match ch {
            'ä' => spelled.push_str("ae"),
            'ö' | 'ø' => spelled.push_str("oe"),
            'ü' => spelled.push_str("ue"),
            'å' => spelled.push_str("aa"),
            other => spelled.push(other),
        }
    }
    Some(fold_search_text(&spelled))
}

/// What a stored text is searched as: its folded form, plus (after a newline, so a multi-word term cannot match
/// across the join) the spelled-out form when it has such letters.
pub fn search_key(value: &str) -> String {
    let folded = fold_search_text(value);
    match spelled_out_text(value) {
        Some(spelled) if spelled != folded => format!("{folded}\n{spelled}"),
        _ => folded,
    }
}

/// What a search term is looked for as; empty when the term has nothing searchable (only combining marks).
pub fn search_needles(value: &str) -> Vec<String> {
    let folded = fold_search_text(value);
    let mut forms = vec![folded.clone()];
    if let Some(spelled) = spelled_out_text(value).filter(|spelled| *spelled != folded) {
        forms.push(spelled);
    }
    forms.retain(|form| !form.is_empty());
    forms
}

/// Accent-, case- and spelling-insensitive "contains".
pub fn search_includes(haystack: &str, needle: &str) -> bool {
    let key = search_key(haystack);
    search_needles(needle)
        .iter()
        .any(|candidate| key.contains(candidate.as_str()))
}

/// Accent-, case- and spelling-insensitive equality (labels, folder names).
pub fn search_equals(a: &str, b: &str) -> bool {
    let key = search_key(a);
    let keys: Vec<&str> = key.split('\n').collect();
    search_needles(b)
        .iter()
        .any(|form| keys.contains(&form.as_str()))
}

/// Longest run of ASCII letters/digits ("Pelcová" -> "Pelcov"), or "" when shorter than 2.
pub fn ascii_narrowing(value: &str) -> String {
    let mut longest = "";
    for run in regex!(r"[A-Za-z0-9]+").find_iter(value) {
        if run.as_str().len() > longest.len() {
            longest = run.as_str();
        }
    }
    if longest.len() >= 2 {
        longest.to_owned()
    } else {
        String::new()
    }
}

/// The criteria Bridge could not evaluate, verified locally.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NonAsciiCriteria {
    pub query: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub cc: Option<String>,
    pub bcc: Option<String>,
    pub subject: Option<String>,
}

/// Splits the input into what Bridge can evaluate (non-ASCII values replaced by their ASCII narrowing, or removed)
/// and the criteria to verify locally (`None` when nothing needs it).
pub fn split_non_ascii_criteria(
    input: &SearchEmailsInput,
) -> (SearchEmailsInput, Option<NonAsciiCriteria>) {
    let mut imap = input.clone();
    let mut criteria = NonAsciiCriteria::default();
    let mut any = false;
    let fields: [(&mut Option<String>, &mut Option<String>); 6] = [
        (&mut imap.query, &mut criteria.query),
        (&mut imap.from, &mut criteria.from),
        (&mut imap.to, &mut criteria.to),
        (&mut imap.cc, &mut criteria.cc),
        (&mut imap.bcc, &mut criteria.bcc),
        (&mut imap.subject, &mut criteria.subject),
    ];
    for (imap_field, local) in fields {
        let Some(value) = imap_field.clone().filter(|v| !v.is_ascii()) else {
            continue;
        };
        let narrowed = ascii_narrowing(&value);
        *imap_field = (!narrowed.is_empty()).then_some(narrowed);
        *local = Some(value);
        any = true;
    }
    (imap, any.then_some(criteria))
}

fn address_text(entries: &[EmailAddress]) -> String {
    entries
        .iter()
        .map(|entry| {
            format!(
                "{} {}",
                entry.name.as_deref().unwrap_or(""),
                entry.address.as_deref().unwrap_or("")
            )
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Local check of the criteria Bridge could not evaluate. `body_text` is only needed for a non-ASCII `query`.
pub fn matches_non_ascii_criteria(
    email: &EmailSummary,
    criteria: &NonAsciiCriteria,
    body_text: Option<&str>,
) -> bool {
    let check = |field: &Option<String>, text: &str| {
        field
            .as_deref()
            .filter(|v| !v.is_empty())
            .is_none_or(|v| search_includes(text, v))
    };
    if !check(&criteria.from, &address_text(&email.from))
        || !check(&criteria.to, &address_text(&email.to))
        || !check(&criteria.cc, &address_text(&email.cc))
        || !check(&criteria.bcc, &address_text(&email.bcc))
        || !check(&criteria.subject, &email.subject)
    {
        return false;
    }
    if criteria.query.as_deref().is_none_or(str::is_empty) {
        return true;
    }
    let everything = [
        email.subject.clone(),
        address_text(&email.from),
        address_text(&email.to),
        address_text(&email.cc),
        email.preview.clone().unwrap_or_default(),
        body_text.unwrap_or("").to_owned(),
    ]
    .into_iter()
    .filter(|part| !part.is_empty())
    .collect::<Vec<_>>()
    .join(" ");
    check(&criteria.query, &everything)
}

pub fn matches_local_search_filters(email: &EmailSummary, filters: &SearchEmailsInput) -> bool {
    if filters
        .has_attachment
        .is_some_and(|wanted| email.has_attachments != wanted)
    {
        return false;
    }
    if let Some(thread_id) = filters.thread_id.as_deref().filter(|t| !t.is_empty())
        && email.thread_id.as_deref() != Some(thread_id)
    {
        return false;
    }
    if let Some(label) = filters.label.as_deref().filter(|l| !l.is_empty()) {
        let needle = label.to_lowercase();
        if !label_matches_folder(&email.folder, label)
            && !email.labels.iter().any(|l| l.to_lowercase() == needle)
        {
            return false;
        }
    }
    if let Some(name) = filters.attachment_name.as_deref().filter(|n| !n.is_empty()) {
        let needle = name.to_lowercase();
        if !email.attachments.iter().any(|a| {
            a.filename
                .as_deref()
                .unwrap_or("")
                .to_lowercase()
                .contains(&needle)
        }) {
            return false;
        }
    }
    if let Some(domain) = filters.sender_domain.as_deref().filter(|d| !d.is_empty()) {
        let domain = domain.to_lowercase();
        let from_domain =
            |entry: &EmailAddress| extract_domain(entry.address.as_deref().unwrap_or(""));
        if !email
            .from
            .iter()
            .any(|entry| from_domain(entry).as_deref() == Some(domain.as_str()))
        {
            return false;
        }
    }
    if let Some(role) = filters.mailbox_role.as_deref().filter(|r| !r.is_empty()) {
        let needle = role.to_lowercase();
        let roles: HashSet<String> = std::iter::once(&email.folder)
            .chain(email.labels.iter())
            .filter_map(|value| normalize_mailbox_label(Some(value)))
            .map(|value| value.to_lowercase())
            .collect();
        if !roles.contains(&needle) {
            return false;
        }
    }
    true
}

/// Proton Bridge shows a label only as a folder ("Labels/Newsletters"; custom folders under "Folders/"), so a label
/// name matches those paths too. Case-insensitive; the exact path still matches.
pub fn label_matches_folder(folder: &str, label: &str) -> bool {
    let needle = label.trim().to_lowercase();
    let path = folder.to_lowercase();
    path == needle || path == format!("labels/{needle}") || path == format!("folders/{needle}")
}

/// JSON with two-space indentation, as tools print it.
pub fn stringify_for_json<T: Serialize + ?Sized>(value: &T) -> String {
    serde_json::to_string_pretty(value).unwrap_or_default()
}

pub fn lower_case_address(value: Option<&str>) -> Option<String> {
    value.map(|v| v.trim().to_lowercase())
}

// Strips a "+tag" from the local part only, for self-detection. Not for general address equality: two different
// senders who both use +tags must stay apart.
fn strip_plus_tag(address: &str) -> String {
    let Some(at) = address.find('@') else {
        return address.to_owned();
    };
    match address[..at].find('+') {
        Some(plus) => format!("{}{}", &address[..plus], &address[at..]),
        None => address.to_owned(),
    }
}

/// Whether `candidate` is the owner's address, case-insensitive and ignoring a +tag.
pub fn is_self_address(candidate: Option<&str>, owner_email: Option<&str>) -> bool {
    match (
        lower_case_address(candidate),
        lower_case_address(owner_email),
    ) {
        (Some(a), Some(b)) if !a.is_empty() && !b.is_empty() => {
            strip_plus_tag(&a) == strip_plus_tag(&b)
        }
        _ => false,
    }
}

/// Whether a message was written by the mailbox owner: from the login address, or anything in Sent (a reply from an
/// alias is the owner's too).
pub fn is_outgoing_message(
    from: &[EmailAddress],
    folder: Option<&str>,
    owner_email: Option<&str>,
) -> bool {
    if normalize_mailbox_label(folder).as_deref() == Some("Sent") {
        return true;
    }
    owner_email.filter(|o| !o.is_empty()).is_some_and(|owner| {
        from.iter()
            .any(|entry| is_self_address(entry.address.as_deref(), Some(owner)))
    })
}

pub fn normalize_message_id(value: Option<&str>) -> Option<String> {
    let trimmed = value?.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(collapse_whitespace(trimmed).replace(' ', "").to_lowercase())
}

pub fn extract_domain(address: &str) -> Option<String> {
    let parts: Vec<&str> = address.split('@').collect();
    (parts.len() == 2).then(|| parts[1].to_lowercase())
}

pub fn normalize_subject_for_thread(subject: &str) -> String {
    let collapsed = collapse_whitespace(subject).trim().to_owned();
    if collapsed.is_empty() {
        return "(no subject)".into();
    }
    let stripped = regex!(r"(?i)^(?:(?:re|fw|fwd)\s*:\s*)+").replace(&collapsed, "");
    let stripped = stripped.trim();
    if stripped.is_empty() {
        "(no subject)".into()
    } else {
        stripped.to_owned()
    }
}

// Well under the 255-byte limit of common filesystems, leaving room for a " (n)" suffix.
const MAX_FILE_NAME_BYTES: usize = 200;

fn clean_file_name(value: &str) -> String {
    let normalized: String = value.nfc().collect();
    let without_control = regex!(r"[\x00-\x1f\x7f]").replace_all(&normalized, "");
    let replaced = regex!(r#"[\\/:*?"<>|]+"#).replace_all(&without_control, "_");
    let replaced = replaced.replace("..", "_");
    replaced.trim().trim_end_matches(['.', ' ']).to_owned()
}

/// A file name from untrusted mail made safe to create on any platform: no separators or control characters, no
/// trailing dots or spaces, no Windows device names, never "." or "..", at most 200 bytes. The reference's default
/// fallback is "attachment".
pub fn sanitize_file_name(filename: Option<&str>, fallback: &str) -> String {
    let raw = filename.unwrap_or("");
    let mut name = if regex!(r"^[\s.]*$").is_match(raw) {
        String::new()
    } else {
        clean_file_name(raw)
    };
    if name.is_empty() {
        name = clean_file_name(fallback);
        if name.is_empty() {
            name = "attachment".into();
        }
    }
    let stem = name.split('.').next().unwrap_or("");
    if regex!(r"(?i)^(con|prn|aux|nul|com[1-9]|lpt[1-9])$").is_match(stem) {
        name = format!("_{name}");
    }
    if name.len() > MAX_FILE_NAME_BYTES {
        let extension = match name.rfind('.') {
            Some(dot) if dot > 0 && name.len() - dot <= 16 => name[dot..].to_owned(),
            _ => String::new(),
        };
        let mut stem: Vec<char> = name[..name.len() - extension.len()].chars().collect();
        while stem.len() > 1
            && stem.iter().map(|c| c.len_utf8()).sum::<usize>() + extension.len()
                > MAX_FILE_NAME_BYTES
        {
            stem.pop();
        }
        name = format!("{}{extension}", stem.into_iter().collect::<String>());
    }
    name
}

/// Whether `child` is `parent` or lies below it (a parent that already ends in the separator, such as "/", is used
/// as is). The reference's default separator is the platform's (`std::path::MAIN_SEPARATOR`).
pub fn is_path_inside(parent: &str, child: &str, separator: char) -> bool {
    if child == parent {
        return true;
    }
    if parent.ends_with(separator) {
        child.starts_with(parent)
    } else {
        child.starts_with(&format!("{parent}{separator}"))
    }
}

/// Decodes the bytes of a text attachment: the declared charset is honoured, a byte order mark is read and removed,
/// and data that is really binary (NUL bytes, or more than 10% undecodable) is not returned as text.
pub fn decode_attachment_text(content: &[u8], declared_charset: Option<&str>) -> Option<String> {
    if content.is_empty() {
        return None;
    }
    let mut label = declared_charset.unwrap_or("").trim().to_lowercase();
    label = label.strip_prefix(['"', '\'']).unwrap_or(&label).to_owned();
    label = label.strip_suffix(['"', '\'']).unwrap_or(&label).to_owned();
    let mut bytes = content;
    if content.starts_with(&[0xef, 0xbb, 0xbf]) {
        label = "utf-8".into();
        bytes = &content[3..];
    } else if content.starts_with(&[0xff, 0xfe]) {
        label = "utf-16le".into();
        bytes = &content[2..];
    } else if content.starts_with(&[0xfe, 0xff]) {
        label = "utf-16be".into();
        bytes = &content[2..];
    } else if bytes[..bytes.len().min(8192)].contains(&0) {
        return None;
    }
    let encoding = encoding_rs::Encoding::for_label(label.as_bytes()).unwrap_or(encoding_rs::UTF_8);
    let (text, _) = encoding.decode_without_bom_handling(bytes);
    let length = utf16_len(&text);
    let replacements = text.chars().filter(|c| *c == '\u{FFFD}').count();
    if length > 0 && replacements as f64 / length as f64 > 0.1 {
        return None;
    }
    Some(text.into_owned())
}

pub fn is_text_like_mime_type(mime_type: Option<&str>) -> bool {
    let normalized = mime_type.unwrap_or("").to_lowercase();
    !normalized.is_empty()
        && (normalized.starts_with("text/")
            || normalized.contains("json")
            || normalized.contains("xml")
            || normalized.contains("javascript")
            || normalized.contains("csv"))
}

/// A MIME header value reduced to its string form: malformed legacy messages can carry an object with `value` or an
/// array instead of a string. "" when there is none.
pub fn mime_header_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .map(mime_header_string)
            .find(|text| !text.is_empty())
            .unwrap_or_default(),
        Value::Object(map) => map
            .get("value")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        _ => String::new(),
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct AttachmentClassInput<'a> {
    pub filename: Option<&'a str>,
    pub content_type: Option<&'a str>,
    pub disposition: Option<&'a str>,
    pub cid: Option<&'a str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttachmentClass {
    pub kind: AttachmentKind,
    pub is_calendar_invite: bool,
    pub is_signature: bool,
}

pub fn classify_attachment(input: &AttachmentClassInput<'_>) -> AttachmentClass {
    let lower = |value: Option<&str>| value.unwrap_or("").to_lowercase();
    let (filename, content_type) = (lower(input.filename), lower(input.content_type));
    let (disposition, cid) = (lower(input.disposition), lower(input.cid));
    let plain = |kind| AttachmentClass {
        kind,
        is_calendar_invite: false,
        is_signature: false,
    };

    if content_type == "text/calendar" || filename.ends_with(".ics") || filename.ends_with(".ifb") {
        return AttachmentClass {
            kind: AttachmentKind::Calendar,
            is_calendar_invite: true,
            is_signature: false,
        };
    }
    if filename == "smime.p7s"
        || filename == "signature.asc"
        || content_type.contains("pkcs7-signature")
        || content_type.contains("pgp-signature")
    {
        return AttachmentClass {
            kind: AttachmentKind::Signature,
            is_calendar_invite: false,
            is_signature: true,
        };
    }
    if content_type.starts_with("image/")
        || regex!(r"\.(png|jpe?g|gif|webp|svg)$").is_match(&filename)
        || !cid.is_empty()
    {
        return plain(AttachmentKind::Image);
    }
    if content_type == "message/rfc822" || filename.ends_with(".eml") || filename.ends_with(".msg")
    {
        return plain(AttachmentKind::Message);
    }
    if regex!(r"\.(zip|gz|tgz|bz2|rar|7z)$").is_match(&filename)
        || content_type.contains("zip")
        || content_type.contains("compressed")
        || content_type.contains("archive")
    {
        return plain(AttachmentKind::Archive);
    }
    if is_text_like_mime_type(Some(&content_type))
        || regex!(r"\.(txt|md|csv|json|xml|html?)$").is_match(&filename)
    {
        return plain(AttachmentKind::Text);
    }
    if regex!(r"\.(pdf|docx?|xlsx?|pptx?)$").is_match(&filename)
        || [
            "pdf",
            "officedocument",
            "msword",
            "spreadsheet",
            "presentation",
        ]
        .iter()
        .any(|part| content_type.contains(part))
    {
        return plain(AttachmentKind::Document);
    }
    if disposition == "inline" && filename.is_empty() {
        return plain(AttachmentKind::Image);
    }
    plain(AttachmentKind::Other)
}

struct IcsProperty {
    name: String,
    value: String,
    tzid: Option<String>,
}

// Splits "NAME;PARAM=x:value" at the first colon outside a quoted parameter value.
fn split_ics_property(line: &str) -> Option<IcsProperty> {
    let mut quoted = false;
    for (index, ch) in line.char_indices() {
        if ch == '"' {
            quoted = !quoted;
        } else if ch == ':' && !quoted {
            if index == 0 {
                return None;
            }
            let head = &line[..index];
            let tzid = regex!(r#"(?i);TZID=(?:"([^"]*)"|([^;"]*))"#)
                .captures(head)
                .and_then(|caps| caps.get(1).or_else(|| caps.get(2)))
                .map(|zone| zone.as_str().trim().to_owned())
                .filter(|zone| !zone.is_empty());
            return Some(IcsProperty {
                name: head.split(';').next().unwrap_or("").trim().to_uppercase(),
                value: line[index + 1..].trim().to_owned(),
                tzid,
            });
        }
    }
    None
}

// RFC 5545 text escapes: \n is a line break (shown as a space), \, \; \\ are the literal character.
fn unescape_ics_text(value: &str) -> String {
    regex!(r"\\([nN,;\\])")
        .replace_all(value, |caps: &Captures| {
            if &caps[1] == "n" || &caps[1] == "N" {
                " ".to_owned()
            } else {
                caps[1].to_owned()
            }
        })
        .into_owned()
}

const ICS_NON_EVENT_COMPONENTS: [&str; 4] = ["VTIMEZONE", "DAYLIGHT", "STANDARD", "VALARM"];

/// One line about a calendar file: summary, organizer, start, end, location. Only the first VEVENT's own properties
/// are read (a VTIMEZONE carries its own DTSTART, a VALARM its own SUMMARY).
pub fn summarize_calendar_text(value: &str) -> Option<String> {
    let normalized = value.replace("\r\n", "\n").replace('\r', "\n");
    let unfolded = regex!(r"\n[ \t]").replace_all(&normalized, "");
    let lines: Vec<&str> = unfolded.split('\n').collect();
    let mut fields: BTreeMap<String, String> = BTreeMap::new();
    let mut zones: BTreeMap<String, String> = BTreeMap::new();
    let mut stack: Vec<String> = Vec::new();
    let mut non_event_open = 0usize;
    let mut method: Option<String> = None;
    let mut event_count = 0usize;
    let mut seen_event = false;
    let has_event = lines
        .iter()
        .any(|line| line.trim().eq_ignore_ascii_case("BEGIN:VEVENT"));

    for line in &lines {
        if let Some(marker) = regex!(r"(?i)^(BEGIN|END):(\S+)\s*$").captures(line.trim()) {
            let component = marker[2].to_uppercase();
            if marker[1].eq_ignore_ascii_case("BEGIN") {
                if component == "VEVENT" {
                    event_count += 1;
                }
                if ICS_NON_EVENT_COMPONENTS.contains(&component.as_str()) {
                    non_event_open += 1;
                }
                stack.push(component);
            } else {
                if component == "VEVENT" && stack.last().map(String::as_str) == Some("VEVENT") {
                    seen_event = true;
                }
                if let Some(closed) = stack.pop()
                    && ICS_NON_EVENT_COMPONENTS.contains(&closed.as_str())
                {
                    non_event_open = non_event_open.saturating_sub(1);
                }
            }
            continue;
        }
        let Some(property) = split_ics_property(line) else {
            continue;
        };
        let top = stack.last().map(String::as_str);
        if top == Some("VCALENDAR") && property.name == "METHOD" {
            method = Some(property.value.to_uppercase());
            continue;
        }
        if non_event_open > 0 || (has_event && (seen_event || top != Some("VEVENT"))) {
            continue;
        }
        if !property.value.is_empty() && !fields.contains_key(&property.name) {
            let text = if ["SUMMARY", "LOCATION", "DESCRIPTION"].contains(&property.name.as_str()) {
                unescape_ics_text(&property.value)
            } else {
                property.value.clone()
            };
            if let Some(zone) = property.tzid {
                zones.insert(property.name.clone(), zone);
            }
            fields.insert(property.name, text);
        }
    }

    let cancelled = method.as_deref() == Some("CANCEL")
        || fields
            .get("STATUS")
            .is_some_and(|status| status.to_uppercase() == "CANCELLED");
    // The DTEND of an all-day event is the day after its last day.
    if let (Some(starts), Some(ends)) = (fields.get("DTSTART"), fields.get("DTEND")) {
        let day = regex!(r"^[0-9]{8}$");
        if day.is_match(starts) && day.is_match(ends) && ends > starts {
            let last = chrono::NaiveDate::parse_from_str(ends, "%Y%m%d")
                .ok()
                .and_then(|d| d.pred_opt());
            if let Some(last) = last {
                fields.insert("DTEND".into(), last.format("%Y%m%d").to_string());
            }
        }
    }
    let when = |name: &str| {
        let value = fields.get(name).cloned().unwrap_or_default();
        zones
            .get(name)
            .map_or(value.clone(), |zone| format!("{value} ({zone})"))
    };
    let prefix = if cancelled { "[Cancelled] " } else { "" };
    let parts = [
        match fields.get("SUMMARY") {
            Some(summary) => Some(format!("{prefix}{summary}")),
            None => cancelled.then(|| "[Cancelled]".to_owned()),
        },
        fields.get("ORGANIZER").cloned(),
        fields
            .get("DTSTART")
            .map(|_| format!("Starts {}", when("DTSTART"))),
        fields
            .get("DTEND")
            .map(|_| format!("Ends {}", when("DTEND"))),
        fields
            .get("LOCATION")
            .map(|location| format!("Location {location}")),
        (event_count > 1).then(|| {
            format!(
                "+{} more event{}",
                event_count - 1,
                if event_count == 2 { "" } else { "s" }
            )
        }),
    ];
    let summary = parts
        .into_iter()
        .flatten()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" | ");
    preview_text(
        Some(if summary.is_empty() {
            &normalized
        } else {
            &summary
        }),
        8_000,
    )
}

/// A view Bridge builds from messages that live in real folders: All Mail, Starred and the Labels/ folders.
pub fn is_virtual_mail_view(path: &str, special_use: Option<&str>) -> bool {
    path.starts_with("Labels/")
        || path == "All Mail"
        || special_use == Some("\\All")
        || path == "Starred"
        || special_use == Some("\\Flagged")
}

/// The display name of a folder or label path: the special folders by role ("Inbox", "Sent", ...), "Labels/x" as
/// "x". A name with a bare "%" ("50% off") is used as is.
pub fn normalize_mailbox_label(value: Option<&str>) -> Option<String> {
    let trimmed = value?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let decoded = decode_uri_component(trimmed).unwrap_or_else(|| trimmed.to_owned());
    let role = match decoded.to_lowercase().as_str() {
        "inbox" => Some("Inbox"),
        "archive" => Some("Archive"),
        "all mail" => Some("All Mail"),
        "sent" | "sent mail" => Some("Sent"),
        "drafts" => Some("Drafts"),
        "spam" | "junk" => Some("Spam"),
        "trash" | "deleted messages" => Some("Trash"),
        "starred" => Some("Starred"),
        _ => None,
    };
    if let Some(role) = role {
        return Some(role.to_owned());
    }
    if let Some(rest) = decoded.strip_prefix("Labels/") {
        return Some(if rest.is_empty() {
            "Labels".to_owned()
        } else {
            rest.to_owned()
        });
    }
    Some(decoded)
}

/// HTML rendered from Markdown, with the Markdown kept as the plain-text part.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedMarkdown {
    pub html: String,
    pub text: String,
}

// Quotes too: this escape is used for text that can end up inside an attribute (a link's href).
fn esc_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// Markdown to HTML for the patterns assistants write: headings, bold/italic, inline code, fenced code blocks,
/// links, lists, blockquotes and rules.
pub fn render_markdown(markdown: &str) -> RenderedMarkdown {
    let mut code_blocks: Vec<String> = Vec::new();
    let html = regex!(r"```\w*\n?((?s:.)*?)```").replace_all(markdown, |caps: &Captures| {
        code_blocks.push(format!(
            "<pre><code>{}</code></pre>",
            esc_html(caps[1].trim_end())
        ));
        format!("\x00CODE{}\x00", code_blocks.len() - 1)
    });
    let mut inline_codes: Vec<String> = Vec::new();
    let html = regex!(r"`([^`\n]+)`").replace_all(&html, |caps: &Captures| {
        inline_codes.push(format!("<code>{}</code>", esc_html(&caps[1])));
        format!("\x00IC{}\x00", inline_codes.len() - 1)
    });
    let html = esc_html(&html);

    // JS `.` stops at \r, \u2028 and \u2029 as well as \n, hence the explicit class below.
    let mut out: Vec<String> = Vec::new();
    let mut list: Option<&str> = None;
    let close_list = |out: &mut Vec<String>, list: &mut Option<&str>| {
        if let Some(kind) = list.take() {
            out.push(format!("</{kind}>"));
        }
    };
    let h3 = regex!(r"^### ([^\n\r\x{2028}\x{2029}]+)$");
    let h2 = regex!(r"^## ([^\n\r\x{2028}\x{2029}]+)$");
    let h1 = regex!(r"^# ([^\n\r\x{2028}\x{2029}]+)$");
    let quote = regex!(r"^&gt; ([^\n\r\x{2028}\x{2029}]+)$");
    let bullet = regex!(r"^[*-] ([^\n\r\x{2028}\x{2029}]+)$");
    let numbered = regex!(r"^[0-9]+\. ([^\n\r\x{2028}\x{2029}]+)$");
    for line in html.split('\n') {
        if let Some(m) = h3.captures(line) {
            close_list(&mut out, &mut list);
            out.push(format!("<h3>{}</h3>", &m[1]));
        } else if let Some(m) = h2.captures(line) {
            close_list(&mut out, &mut list);
            out.push(format!("<h2>{}</h2>", &m[1]));
        } else if let Some(m) = h1.captures(line) {
            close_list(&mut out, &mut list);
            out.push(format!("<h1>{}</h1>", &m[1]));
        } else if regex!(r"^-{3,}$").is_match(line.trim()) {
            close_list(&mut out, &mut list);
            out.push("<hr>".into());
        } else if let Some(m) = quote.captures(line) {
            close_list(&mut out, &mut list);
            out.push(format!("<blockquote>{}</blockquote>", &m[1]));
        } else if let Some(m) = bullet.captures(line) {
            if list != Some("ul") {
                close_list(&mut out, &mut list);
                out.push("<ul>".into());
                list = Some("ul");
            }
            out.push(format!("<li>{}</li>", &m[1]));
        } else if let Some(m) = numbered.captures(line) {
            if list != Some("ol") {
                close_list(&mut out, &mut list);
                out.push("<ol>".into());
                list = Some("ol");
            }
            out.push(format!("<li>{}</li>", &m[1]));
        } else {
            close_list(&mut out, &mut list);
            out.push(if line.trim().is_empty() {
                String::new()
            } else {
                format!("<p>{line}</p>")
            });
        }
    }
    close_list(&mut out, &mut list);
    let html = out.join("\n");

    let html = regex!(r"\*\*\*([^\n\r\x{2028}\x{2029}]+?)\*\*\*")
        .replace_all(&html, "<strong><em>$1</em></strong>");
    let html =
        regex!(r"\*\*([^\n\r\x{2028}\x{2029}]+?)\*\*").replace_all(&html, "<strong>$1</strong>");
    let html = regex!(r"\*([^\n\r\x{2028}\x{2029}]+?)\*").replace_all(&html, "<em>$1</em>");
    let html = regex!(r"~~([^\n\r\x{2028}\x{2029}]+?)~~").replace_all(&html, "<del>$1</del>");
    let mut html = regex!(r"\[([^\]]+)\]\(([^)]+)\)")
        .replace_all(&html, |caps: &Captures| {
            let url = caps[2].trim();
            let safe = if regex!(r"(?i)^(https?:|mailto:)").is_match(url) {
                url
            } else {
                "#"
            };
            // The URL lands in a double-quoted attribute: a quote in it must not close the attribute.
            format!(
                "<a href=\"{}\">{}</a>",
                safe.replace('"', "&quot;"),
                &caps[1]
            )
        })
        .into_owned();

    for (index, block) in code_blocks.iter().enumerate() {
        html = html.replacen(&format!("\x00CODE{index}\x00"), block, 1);
    }
    for (index, code) in inline_codes.iter().enumerate() {
        html = html.replacen(&format!("\x00IC{index}\x00"), code, 1);
    }
    RenderedMarkdown {
        html,
        text: markdown.to_owned(),
    }
}

/// A list or search result made light: heavy fields dropped and the rest compacted (see the two steps below).
pub fn trim_attachments_for_listing(item: Value) -> Value {
    compact_listing_fields(trim_attachments_and_heavy_fields(item))
}

/// Lossless compaction of a list/search result: no `seq`, no empty arrays, no `name: ""`, no replyTo equal to from,
/// no internalDate within a minute of date, and \Seen/\Flagged left out of flags (isRead and isStarred say them).
pub fn compact_listing_fields(item: Value) -> Value {
    let Value::Object(mut out) = item else {
        return item;
    };
    out.shift_remove("seq");
    for key in ["from", "to", "cc", "bcc", "replyTo"] {
        if let Some(Value::Array(entries)) = out.get_mut(key) {
            for entry in entries.iter_mut() {
                if let Value::Object(address) = entry
                    && address.get("name") == Some(&Value::String(String::new()))
                {
                    address.shift_remove("name");
                }
            }
        }
    }
    let address_set = |value: Option<&Value>| -> String {
        let Some(Value::Array(entries)) = value else {
            return String::new();
        };
        let mut addresses: Vec<String> = entries
            .iter()
            .map(|entry| match entry.get("address") {
                Some(Value::String(text)) => text.to_lowercase(),
                None | Some(Value::Null) => String::new(),
                Some(other) => other.to_string().to_lowercase(),
            })
            .collect();
        addresses.sort();
        addresses.join(",")
    };
    if matches!(out.get("replyTo"), Some(Value::Array(entries)) if !entries.is_empty())
        && address_set(out.get("replyTo")) == address_set(out.get("from"))
    {
        out.shift_remove("replyTo");
    }
    if let (Some(Value::String(internal)), Some(Value::String(date))) =
        (out.get("internalDate"), out.get("date"))
        && let (Some(a), Some(b)) = (parse_js_date(internal), parse_js_date(date))
        && (a - b).num_milliseconds().abs() < 60_000
    {
        out.shift_remove("internalDate");
    }
    if let Some(Value::Array(flags)) = out.get_mut("flags") {
        flags.retain(|flag| flag.as_str() != Some("\\Seen") && flag.as_str() != Some("\\Flagged"));
    }
    for key in [
        "to",
        "cc",
        "bcc",
        "replyTo",
        "labels",
        "attachments",
        "flags",
    ] {
        if matches!(out.get(key), Some(Value::Array(entries)) if entries.is_empty()) {
            out.shift_remove(key);
        }
    }
    Value::Object(out)
}

// Attachments keep only what browsing needs (id, filename, contentType, size, disposition); attachmentText and
// references are dropped. get_email_by_id still returns them in full.
fn trim_attachments_and_heavy_fields(item: Value) -> Value {
    let Value::Object(mut record) = item else {
        return item;
    };
    let has_attachments =
        matches!(record.get("attachments"), Some(Value::Array(a)) if !a.is_empty());
    if !has_attachments
        && !record.contains_key("attachmentText")
        && !record.contains_key("references")
    {
        return Value::Object(record);
    }
    record.shift_remove("attachmentText");
    record.shift_remove("references");
    if has_attachments && let Some(Value::Array(attachments)) = record.get_mut("attachments") {
        let before = attachments.len();
        attachments.retain(|attachment| !is_inline_part(attachment));
        let inline = before - attachments.len();
        for attachment in attachments.iter_mut() {
            let mut kept = Map::new();
            // Only a parsed id (it has a checksum) is one get_attachment_content resolves; a BODYSTRUCTURE part number
            // is not, and the filename works there too.
            let keys: &[&str] = if attachment.get("checksum").is_some() {
                &["id", "filename", "contentType", "size"]
            } else {
                &["filename", "contentType", "size"]
            };
            for key in keys {
                if let Some(value) = attachment.get(*key) {
                    kept.insert((*key).to_owned(), value.clone());
                }
            }
            *attachment = Value::Object(kept);
        }
        if inline > 0 {
            record.insert("inlineParts".into(), Value::from(inline));
        }
    }
    Value::Object(record)
}

/// A part the body shows rather than a file: an image (or a nameless part) shown inline or referenced by Content-ID.
/// A named document sent inline (Apple Mail sends PDFs that way) is still a file.
fn is_inline_part(attachment: &Value) -> bool {
    let text = |key: &str| attachment.get(key).and_then(Value::as_str).unwrap_or("");
    let disposition = text("disposition").to_lowercase();
    let shown = attachment.get("isInline") == Some(&Value::Bool(true))
        || disposition == "inline"
        || (!text("cid").is_empty() && disposition != "attachment");
    shown
        && (text("contentType").to_lowercase().starts_with("image/") || text("filename").is_empty())
}

/// Each item trimmed for listing and, when `fields` is non-empty, cut to those fields plus `id`.
pub fn project_fields(items: Vec<Value>, fields: Option<&[String]>) -> Vec<Value> {
    let trimmed = items.into_iter().map(trim_attachments_for_listing);
    match fields.filter(|f| !f.is_empty()) {
        None => trimmed.collect(),
        Some(fields) => trimmed
            .map(|item| match item {
                Value::Object(map) => Value::Object(
                    map.into_iter()
                        .filter(|(key, _)| key == "id" || fields.iter().any(|f| f == key))
                        .collect(),
                ),
                other => other,
            })
            .collect(),
    }
}
