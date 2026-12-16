//! Per-message content metadata (ADR-011, ADR-012): the cleaned body, its links with their roles, entities found
//! in the cleaned text, and the normalized header list with derived fields. Pure functions; nothing is fetched.

mod clean;
mod codes;
mod entities;
mod headers;
mod html;
mod links;
pub mod types;

use chrono::{DateTime, Utc};

pub use clean::clean_text_body;
pub use codes::verification_codes;
pub use entities::{EntityContext, extract_entities};
pub use headers::{normalize_headers, summarize_headers};
pub use html::{HtmlContent, html_content};
pub use links::{classify_link, text_links, unwrap_redirect};
pub use types::*;

/// HTML bodies are cut to this many bytes before parsing.
pub const HTML_INPUT_LIMIT: usize = 1_000_000;
/// Plain-text bodies are cut to this many bytes.
pub const TEXT_INPUT_LIMIT: usize = 300_000;
/// HTML nested deeper than this is not parsed (html5ever's tree builder is super-linear on deep nesting); the text
/// part is used instead, else the tag-stripped HTML.
pub const HTML_DEPTH_LIMIT: usize = 400;

/// One parsed message: its body parts, raw header block, and date (relative dates are read against it).
#[derive(Debug, Clone, Copy, Default)]
pub struct ContentInput<'a> {
    pub text: Option<&'a str>,
    pub html: Option<&'a str>,
    /// The header block as received, up to (or including) the blank line.
    pub raw_headers: Option<&'a str>,
    pub date: Option<DateTime<Utc>>,
}

/// Everything ADR-011/012 extract from one message.
pub fn analyze(input: &ContentInput<'_>) -> MessageContent {
    let (clean_body, links) = body_and_links(input.text, input.html);
    let headers = input.raw_headers.map(normalize_headers).unwrap_or_default();
    let header = |name: &str| {
        headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case(name))
            .map(|h| h.value.as_str())
    };
    let sender_domain = header("From")
        .and_then(|from| regex!(r"@([A-Za-z0-9.-]+)>?\s*$").captures(from))
        .and_then(|c| c.get(1))
        .map(|m| m.as_str());
    let entities = extract_entities(
        &clean_body.text,
        &EntityContext {
            date: input.date,
            content_language: header("Content-Language"),
            sender_domain,
        },
    );
    let header_summary = summarize_headers(&headers);
    MessageContent {
        clean_body,
        links,
        entities,
        headers,
        header_summary,
    }
}

/// The cleaned body and its links. HTML wins when present and parseable; else the text part.
pub fn body_and_links(text: Option<&str>, html: Option<&str>) -> (CleanBody, Vec<Link>) {
    let html = html.filter(|h| !h.trim().is_empty());
    let text = text.filter(|t| !t.trim().is_empty());
    if let Some(html) = html {
        let (html, cut) = cap(html, HTML_INPUT_LIMIT);
        if !crate::helpers::exceeds_html_depth(html, HTML_DEPTH_LIMIT) {
            let parsed = html_content(html);
            return (
                CleanBody {
                    text: parsed.text,
                    source: BodySource::Html,
                    truncated: cut,
                },
                parsed.links,
            );
        }
        if text.is_none() {
            let stripped = crate::helpers::strip_html_to_text(Some(html)).unwrap_or_default();
            let (body, links) = text_body(&stripped, false);
            return (
                CleanBody {
                    text: body,
                    source: BodySource::Html,
                    truncated: true,
                },
                links,
            );
        }
    }
    match text {
        Some(text) => {
            let (text, cut) = cap(text, TEXT_INPUT_LIMIT);
            let (body, links) = text_body(text, true);
            (
                CleanBody {
                    text: body,
                    source: BodySource::Text,
                    truncated: cut || html.is_some(),
                },
                links,
            )
        }
        None => (CleanBody::default(), Vec::new()),
    }
}

fn text_body(text: &str, plain: bool) -> (String, Vec<Link>) {
    let main = clean::strip_history(text, plain);
    let links = text_links(&main);
    (clean::finish(&main), links)
}

/// `value` cut to at most `limit` bytes on a char boundary, and whether it was cut.
fn cap(value: &str, limit: usize) -> (&str, bool) {
    if value.len() <= limit {
        return (value, false);
    }
    let mut end = limit;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    (&value[..end], true)
}
