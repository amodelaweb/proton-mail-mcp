//! `tools/compose.ts`: building and reading what goes into mail (recipients, quoted text, headers). Helpers only; the
//! module has no tool of its own.

use std::sync::LazyLock;

use pmb_core::helpers::{fold_quoted_history, is_self_address, is_valid_email, lower_case_address};
use pmb_core::js::{decode_uri_component, utf16_prefix};
use pmb_core::types::{DraftQuote, DraftRecord, EmailAddress, EmailDetail, HtmlBody};
use pmb_mail::smtp::plain_text_to_html;
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::context::ToolContext;
use crate::dispatch::Call;
use crate::error::ToolResult;

/// Addresses without duplicates (case-insensitive), trimmed, in order; empty ones dropped.
pub fn unique_addresses<S: AsRef<str>>(addresses: &[S]) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    let mut result = Vec::new();
    for address in addresses {
        let address = address.as_ref();
        let Some(normalized) = lower_case_address(Some(address)).filter(|value| !value.is_empty())
        else {
            continue;
        };
        if seen.contains(&normalized) {
            continue;
        }
        seen.push(normalized);
        result.push(address.trim().to_owned());
    }
    result
}

pub fn address_values(addresses: &[EmailAddress]) -> Vec<String> {
    let values: Vec<String> = addresses
        .iter()
        .filter_map(|value| {
            value
                .address
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
        })
        .collect();
    unique_addresses(&values)
}

/// "Name <address>, address, ..."
pub fn format_address_list(addresses: &[EmailAddress]) -> String {
    addresses
        .iter()
        .map(|value| {
            match (
                value.name.as_deref().filter(|n| !n.is_empty()),
                value.address.as_deref().filter(|a| !a.is_empty()),
            ) {
                (Some(name), Some(address)) => format!("{name} <{address}>"),
                (_, Some(address)) => address.to_owned(),
                (Some(name), None) => name.to_owned(),
                (None, None) => String::new(),
            }
        })
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Who a reply (or reply-all) goes to. "Self" is the owner (with +tag aliases) or any other configured account.
pub fn get_reply_recipients(
    detail: &EmailDetail,
    owner_email: &str,
    reply_all: bool,
    other_self_addresses: &[String],
) -> (Vec<String>, Vec<String>) {
    let mail = &detail.summary;
    let is_self = |address: &str| {
        is_self_address(Some(address), Some(owner_email))
            || other_self_addresses
                .iter()
                .any(|own| is_self_address(Some(address), Some(own)))
    };
    let not_self = |addresses: Vec<String>| {
        let kept: Vec<String> = addresses
            .into_iter()
            .filter(|address| !is_self(address))
            .collect();
        unique_addresses(&kept)
    };
    // On a message we sent ourselves, Reply-To is our own header, not where the recipients want answers.
    let from_addresses = address_values(&mail.from);
    let sent_by_self =
        !from_addresses.is_empty() && from_addresses.iter().all(|address| is_self(address));
    let primary = if !sent_by_self && !address_values(&mail.reply_to).is_empty() {
        &mail.reply_to
    } else {
        &mail.from
    };
    let primary_addresses = address_values(primary);
    let stripped_to = not_self(primary_addresses.clone());
    // A message the user sent is answered by writing to the people it went to; only a note to self goes back to self.
    let original_to = if stripped_to.is_empty() {
        not_self(address_values(&mail.to))
    } else {
        Vec::new()
    };
    let to = if !stripped_to.is_empty() {
        stripped_to
    } else if !original_to.is_empty() {
        original_to
    } else {
        unique_addresses(&primary_addresses)
    };
    if !reply_all {
        return (to, Vec::new());
    }
    // Reply-To redirected the primary recipient; reply-all must still reach the original sender.
    let mut pool = address_values(&mail.from);
    pool.extend(address_values(&mail.to));
    pool.extend(address_values(&mail.cc));
    let cc = not_self(pool)
        .into_iter()
        .filter(|address| {
            !to.iter().any(|recipient| {
                lower_case_address(Some(recipient)) == lower_case_address(Some(address))
            })
        })
        .collect();
    (to, cc)
}

/// Shared by get_email_by_id and get_emails_by_ids: the body as asked (HTML or text with the quoted history folded),
/// cut to `max_body_length` characters, security information, and no raw header map (re-added on request).
pub fn format_email_detail_output(
    detail: &EmailDetail,
    prefer_html: bool,
    max_body_length: Option<usize>,
) -> Map<String, Value> {
    let mut display_body = if prefer_html {
        match &detail.html {
            Some(HtmlBody::Html(html)) => html.clone(),
            _ => detail.text.clone().unwrap_or_default(),
        }
    } else {
        detail.text.clone().unwrap_or_default()
    };
    // Only the plain-text path: quote detection works on ">" lines and "wrote:" markers, not on HTML.
    if !prefer_html && !display_body.is_empty() {
        display_body = fold_quoted_history(&display_body);
    }
    if let Some(max) = max_body_length.filter(|max| *max > 0)
        && display_body.chars().count() > max
    {
        display_body = format!(
            "{}\n[truncated at {max} chars]",
            display_body.chars().take(max).collect::<String>()
        );
    }
    let mut output = match serde_json::to_value(detail) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    };
    output.insert("text".into(), json!(display_body));
    output.insert("security".into(), build_security_info(detail));
    // The sender asked for a read receipt; this server never sends one by itself.
    output.insert(
        "readReceiptRequested".into(),
        json!(
            header_string(&detail.headers, "disposition-notification-to")
                .is_some_and(|value| !value.is_empty())
        ),
    );
    if !prefer_html {
        output.remove("html");
    }
    output.remove("headers");
    output
}

/// A header as one string (the first of several).
pub fn header_string(headers: &Map<String, Value>, name: &str) -> Option<String> {
    match headers.get(name)? {
        Value::String(text) => Some(text.clone()),
        Value::Array(values) => values.first()?.as_str().map(str::to_owned),
        _ => None,
    }
}

/// The result word of dkim, spf and dmarc in an Authentication-Results header.
pub fn parse_authentication_results(
    value: Option<&str>,
) -> (Option<String>, Option<String>, Option<String>) {
    let Some(value) = value.filter(|value| !value.is_empty()) else {
        return (None, None, None);
    };
    let find = |mechanism: &str| {
        Regex::new(&format!(r"(?i-u)\b{mechanism}=(\w+)"))
            .ok()?
            .captures(value)
            .map(|captures| captures[1].to_lowercase())
    };
    (find("dkim"), find("spf"), find("dmarc"))
}

/// Proton's own security headers (origin, encryption, spam score) and the authentication results.
pub fn build_security_info(detail: &EmailDetail) -> Value {
    let headers = &detail.headers;
    let (dkim, spf, dmarc) =
        parse_authentication_results(header_string(headers, "authentication-results").as_deref());
    let mut info = Map::new();
    let mut put = |key: &str, value: Option<String>| {
        if let Some(value) = value {
            info.insert(key.into(), json!(value));
        }
    };
    put("origin", header_string(headers, "x-pm-origin"));
    put(
        "contentEncryption",
        header_string(headers, "x-pm-content-encryption"),
    );
    put(
        "transferEncryption",
        header_string(headers, "x-pm-transfer-encryption"),
    );
    put("spamScore", header_string(headers, "x-pm-spamscore"));
    put("spamAction", header_string(headers, "x-pm-spam-action"));
    put("dkim", dkim);
    put("spf", spf);
    put("dmarc", dmarc);
    Value::Object(info)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnsubscribeMailto {
    pub address: String,
    pub subject: Option<String>,
    pub body: Option<String>,
}

static CONTROL: LazyLock<Regex> = LazyLock::new(|| {
    // INFALLIBLE: a fixed pattern.
    #[allow(clippy::expect_used)]
    Regex::new(r"[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]").expect("valid pattern")
});

/// A List-Unsubscribe mailto: one address plus the subject and body asked for. More than one recipient, or an address
/// part that is no address, is refused; the text is cut and stripped of line breaks (it ends up in a header and body).
pub fn parse_unsubscribe_mailto(value: &str) -> Option<UnsubscribeMailto> {
    let trimmed = value.trim();
    let cleaned = if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("mailto:") {
        &trimmed[7..]
    } else {
        trimmed
    };
    let (address_part, query) = match cleaned.find('?') {
        Some(at) => (&cleaned[..at], &cleaned[at + 1..]),
        None => (cleaned, ""),
    };
    let address = decode_uri_component(address_part)?.trim().to_owned();
    if address.is_empty()
        || address
            .chars()
            .any(|c| c.is_whitespace() || ",;<>".contains(c))
        || !is_valid_email(&address)
    {
        return None;
    }
    let params: Vec<(String, String)> = url::form_urlencoded::parse(query.as_bytes())
        .into_owned()
        .collect();
    let text = |key: &str, max: usize, keep_newlines: bool| -> Option<String> {
        let raw = params
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())?;
        if raw.is_empty() {
            return None;
        }
        let lines = if keep_newlines {
            raw.replace('\r', "")
        } else {
            Regex::new(r"[\r\n]+")
                .map(|re| re.replace_all(raw, " ").into_owned())
                .unwrap_or_else(|_| raw.to_owned())
        };
        let clean = CONTROL.replace_all(&lines, "").trim().to_owned();
        (!clean.is_empty()).then(|| utf16_prefix(&clean, max).to_owned())
    };
    Some(UnsubscribeMailto {
        address,
        subject: text("subject", 200, false),
        body: text("body", 2000, true),
    })
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnsubscribeInfo {
    pub mailto: Option<String>,
    pub mailto_subject: Option<String>,
    pub mailto_body: Option<String>,
    pub url: Option<String>,
}

/// The List-Unsubscribe of a message (mailparser's `headers.list.unsubscribe = {mail, url}`).
pub fn extract_unsubscribe_info(detail: &EmailDetail) -> UnsubscribeInfo {
    let unsubscribe = detail
        .headers
        .get("list")
        .and_then(|list| list.get("unsubscribe"));
    let mail = unsubscribe
        .and_then(|u| u.get("mail"))
        .and_then(Value::as_str)
        .and_then(parse_unsubscribe_mailto);
    let url = unsubscribe
        .and_then(|u| u.get("url"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    match mail {
        Some(mail) => UnsubscribeInfo {
            mailto: Some(mail.address),
            mailto_subject: mail.subject,
            mailto_body: mail.body,
            url,
        },
        None => UnsubscribeInfo {
            url,
            ..UnsubscribeInfo::default()
        },
    }
}

/// "Re: x" / "Fwd: x": the prefix is added once (case-insensitive), the subject trimmed.
pub fn prefixed_subject(subject: &str, prefix: &str) -> String {
    let trimmed = subject.trim();
    if trimmed.to_lowercase().starts_with(&prefix.to_lowercase()) {
        return trimmed.to_owned();
    }
    format!("{prefix} {trimmed}")
}

/// Every line prefixed with "> ".
pub fn quote_plain_text(value: &str) -> String {
    pmb_core::regex!(r"\r?\n")
        .split(value)
        .map(|line| format!("> {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// "Wed 30 Sept 2026, 12:00" (en-GB, local time) for "On <date>, X wrote:"; anything that is not a date passes as is.
pub fn format_quote_date(value: &str) -> String {
    use chrono::{Datelike, Local, Timelike};
    let Some(time) = pmb_core::dates::parse_js_date(value) else {
        return value.to_owned();
    };
    let local = time.with_timezone(&Local);
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sept", "Oct", "Nov", "Dec",
    ];
    format!(
        "{} {} {} {}, {:02}:{:02}",
        local.format("%a"),
        local.day(),
        MONTHS[local.month0() as usize],
        local.year(),
        local.hour(),
        local.minute()
    )
}

/// The quoted original's data: and cid: images cannot travel with a reply (dropped by Gmail/Outlook, or pointing at a
/// part that is not attached): each becomes its alt text in brackets, or nothing.
pub fn strip_unshippable_images(html: &str) -> String {
    // A tag is a run of non-quote characters and quoted strings, so a ">" inside alt="a>b" does not end it and an
    // unclosed "<img" stops at the next "<".
    let tags = pmb_core::regex!(r#"(?i-u:<img\b)(?:[^<>"']|"[^"]*"|'[^']*')*>"#);
    let src = pmb_core::regex!(r#"(?i-u:\bsrc)\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+))"#);
    let alt = pmb_core::regex!(r#"(?i-u:\balt)\s*=\s*(?:"([^"]*)"|'([^']*)')"#);
    tags.replace_all(html, |caps: &regex::Captures<'_>| {
        let tag = &caps[0];
        let value = src
            .captures(tag)
            .and_then(|c| c.get(1).or(c.get(2)).or(c.get(3)))
            .map_or(String::new(), |m| m.as_str().trim().to_lowercase());
        if !value.starts_with("data:") && !value.starts_with("cid:") {
            return tag.to_owned();
        }
        let text = alt
            .captures(tag)
            .and_then(|c| c.get(1).or(c.get(2)))
            .map_or("", |m| m.as_str().trim());
        if text.is_empty() {
            String::new()
        } else {
            format!("[{text}]")
        }
    })
    .into_owned()
}

/// References for a reply: the original's own chain, then its Message-ID (RFC 5322), without duplicates.
pub fn reply_references(detail: &EmailDetail) -> Option<Vec<String>> {
    let mail = &detail.summary;
    let mut unique: Vec<String> = Vec::new();
    for id in mail
        .references
        .iter()
        .flatten()
        .chain(mail.message_id.iter())
    {
        if !id.is_empty() && !unique.contains(id) {
            unique.push(id.clone());
        }
    }
    (!unique.is_empty()).then_some(unique)
}

/// Drops blank lines before the body and whitespace after it, keeping the first line's indentation (code, lists).
pub fn trim_body_edges(body: &str) -> String {
    pmb_core::regex!(r"^(?:[ \t]*\r?\n)+")
        .replace(body, "")
        .trim_end()
        .to_owned()
}

fn original_text(detail: &EmailDetail) -> &str {
    detail
        .text
        .as_deref()
        .filter(|t| !t.is_empty())
        .or(detail.summary.preview.as_deref().filter(|t| !t.is_empty()))
        .unwrap_or("")
}

fn original_date<'a>(detail: &'a EmailDetail, fallback: &'a str) -> &'a str {
    let mail = &detail.summary;
    mail.date
        .as_deref()
        .filter(|d| !d.is_empty())
        .or(mail.internal_date.as_deref().filter(|d| !d.is_empty()))
        .unwrap_or(fallback)
}

fn original_html(detail: &EmailDetail) -> String {
    match &detail.html {
        Some(HtmlBody::Html(html)) if !html.is_empty() => strip_unshippable_images(html),
        _ => plain_text_to_html(original_text(detail)),
    }
}

/// The reply's own text, then "On <date>, <sender> wrote:" and the original quoted.
pub fn build_reply_text(detail: &EmailDetail, body: &str) -> String {
    let from_text = format_address_list(&detail.summary.from);
    let date_text = format_quote_date(original_date(detail, "an unknown date"));
    let from_text = if from_text.is_empty() {
        "the sender".to_owned()
    } else {
        from_text
    };
    [
        trim_body_edges(body),
        String::new(),
        format!("On {date_text}, {from_text} wrote:"),
        quote_plain_text(original_text(detail)),
    ]
    .join("\n")
}

/// The note, then the "Forwarded message" block with the original's headers and text; runs of blank lines collapsed.
pub fn build_forward_text(detail: &EmailDetail, body: Option<&str>) -> String {
    let mail = &detail.summary;
    let lines = [
        body.filter(|b| !b.trim().is_empty())
            .map(trim_body_edges)
            .unwrap_or_default(),
        String::new(),
        "---------- Forwarded message ---------".to_owned(),
        format!("From: {}", format_address_list(&mail.from)),
        format!("Date: {}", original_date(detail, "")),
        format!("Subject: {}", mail.subject),
        format!("To: {}", format_address_list(&mail.to)),
        if mail.cc.is_empty() {
            String::new()
        } else {
            format!("Cc: {}", format_address_list(&mail.cc))
        },
        String::new(),
        original_text(detail).to_owned(),
    ];
    lines
        .iter()
        .enumerate()
        .filter(|(index, line)| !line.is_empty() || (*index > 0 && !lines[index - 1].is_empty()))
        .map(|(_, line)| line.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The HTML alternative of a plain-text reply: its text as HTML, then the original quoted with its own HTML, as a mail
/// client does. The text part stays [`build_reply_text`].
pub fn build_plain_reply_html(detail: &EmailDetail, body: &str) -> String {
    build_reply_html(detail, &plain_text_to_html(&trim_body_edges(body)))
}

/// [`build_plain_reply_html`] for a forward.
pub fn build_plain_forward_html(detail: &EmailDetail, body: Option<&str>) -> String {
    let note = body.map(|b| plain_text_to_html(&trim_body_edges(b)));
    build_forward_html(detail, note.as_deref())
}

/// What a plain-text reply draft stores: the tail [`build_reply_text`] adds after the body, and its HTML.
pub fn reply_draft_quote(detail: &EmailDetail) -> DraftQuote {
    DraftQuote {
        text: build_reply_text(detail, ""),
        html: build_reply_html(detail, ""),
    }
}

/// [`reply_draft_quote`] for a forward.
pub fn forward_draft_quote(detail: &EmailDetail) -> DraftQuote {
    DraftQuote {
        text: build_forward_text(detail, None),
        html: build_forward_html(detail, None),
    }
}

/// The HTML alternative of a plain-text draft whose body still ends with its stored quote: the user's text as HTML,
/// then the quote's HTML. `None` (text derived from the body as before) for an HTML draft or a quote edited away.
pub fn draft_html_body(draft: &DraftRecord) -> Option<String> {
    let quote = draft.quote.as_ref().filter(|_| !draft.is_html)?;
    let own = draft.body.strip_suffix(&quote.text)?;
    Some(format!(
        "{}{}",
        plain_text_to_html(own.trim_end()),
        quote.html
    ))
}

/// HTML counterpart of [`build_reply_text`], for an HTML body (or the HTML part of a Markdown reply): the original's own
/// HTML when it has one (images that cannot travel stripped), else its text escaped.
pub fn build_reply_html(detail: &EmailDetail, html_body: &str) -> String {
    let from_text = format_address_list(&detail.summary.from);
    let date_text = format_quote_date(original_date(detail, "an unknown date"));
    let from_text = if from_text.is_empty() {
        "the sender".to_owned()
    } else {
        from_text
    };
    [
        html_body.to_owned(),
        format!(
            "<p>On {}, {} wrote:</p>",
            escape_html_for_quote(&date_text),
            escape_html_for_quote(&from_text)
        ),
        format!("<blockquote>{}</blockquote>", original_html(detail)),
    ]
    .join("\n")
}

/// HTML counterpart of [`build_forward_text`].
pub fn build_forward_html(detail: &EmailDetail, html_body: Option<&str>) -> String {
    let mail = &detail.summary;
    let cc = if mail.cc.is_empty() {
        String::new()
    } else {
        format!(
            "<br>Cc: {}",
            escape_html_for_quote(&format_address_list(&mail.cc))
        )
    };
    [
        html_body.map(str::trim).unwrap_or("").to_owned(),
        "<p>---------- Forwarded message ---------</p>".to_owned(),
        format!(
            "<p>From: {}<br>",
            escape_html_for_quote(&format_address_list(&mail.from))
        ),
        format!(
            "Date: {}<br>",
            escape_html_for_quote(original_date(detail, ""))
        ),
        format!("Subject: {}<br>", escape_html_for_quote(&mail.subject)),
        format!(
            "To: {}{cc}</p>",
            escape_html_for_quote(&format_address_list(&mail.to))
        ),
        original_html(detail),
    ]
    .into_iter()
    .filter(|part| !part.is_empty())
    .collect::<Vec<_>>()
    .join("\n")
}

pub fn escape_html_for_quote(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// compose.ts has no tool of its own.
pub async fn handle(_ctx: &ToolContext, _call: &Call) -> Option<ToolResult> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use pmb_core::types::EmailSummary;

    fn address(value: &str) -> EmailAddress {
        EmailAddress {
            name: None,
            address: Some(value.into()),
        }
    }

    fn detail(from: &str, to: &[&str], cc: &[&str], reply_to: &[&str]) -> EmailDetail {
        EmailDetail {
            summary: EmailSummary {
                from: vec![address(from)],
                to: to.iter().map(|a| address(a)).collect(),
                cc: cc.iter().map(|a| address(a)).collect(),
                reply_to: reply_to.iter().map(|a| address(a)).collect(),
                ..EmailSummary::default()
            },
            text: None,
            html: None,
            headers: serde_json::Map::new(),
            labels_complete: None,
        }
    }

    #[test]
    fn reply_goes_to_reply_to_and_reply_all_keeps_the_sender() {
        let mail = detail(
            "alice@x.com",
            &["me@x.com", "bob@x.com"],
            &["carol@x.com"],
            &["list@x.com"],
        );
        assert_eq!(
            get_reply_recipients(&mail, "me@x.com", false, &[]),
            (vec!["list@x.com".to_owned()], vec![])
        );
        let (to, cc) = get_reply_recipients(&mail, "me@x.com", true, &[]);
        assert_eq!(to, vec!["list@x.com"]);
        assert_eq!(cc, vec!["alice@x.com", "bob@x.com", "carol@x.com"]);
    }

    #[test]
    fn own_message_is_answered_to_its_recipients() {
        let mail = detail("me+tag@x.com", &["bob@x.com"], &[], &["me@x.com"]);
        assert_eq!(
            get_reply_recipients(&mail, "me@x.com", false, &[]).0,
            vec!["bob@x.com"]
        );
        let note = detail("me@x.com", &["me@x.com"], &[], &[]);
        assert_eq!(
            get_reply_recipients(&note, "me@x.com", false, &[]).0,
            vec!["me@x.com"]
        );
    }

    #[test]
    fn unsubscribe_mailto_is_one_clean_address() {
        let parsed = parse_unsubscribe_mailto(
            "mailto:unsub@list.example?subject=Remove%20me%0D%0Anow&body=Line%201%0D%0ALine%202",
        )
        .unwrap();
        assert_eq!(parsed.address, "unsub@list.example");
        assert_eq!(parsed.subject.as_deref(), Some("Remove me now"));
        assert_eq!(parsed.body.as_deref(), Some("Line 1\nLine 2"));
        assert!(parse_unsubscribe_mailto("a@x.com,b@x.com").is_none());
        assert!(parse_unsubscribe_mailto("not an address").is_none());
        assert!(parse_unsubscribe_mailto("%E0%A4%A").is_none());
    }

    #[test]
    fn authentication_results_and_body_cut() {
        let (dkim, spf, dmarc) =
            parse_authentication_results(Some("mx; dkim=PASS header.d=x; spf=fail; dmarc=none"));
        assert_eq!(
            (dkim.as_deref(), spf.as_deref(), dmarc.as_deref()),
            (Some("pass"), Some("fail"), Some("none"))
        );
        let mut mail = detail("a@x.com", &[], &[], &[]);
        mail.text = Some("héllo wörld".into());
        mail.headers
            .insert("disposition-notification-to".into(), json!("a@x.com"));
        let output = format_email_detail_output(&mail, false, Some(5));
        assert_eq!(output["text"], "héllo\n[truncated at 5 chars]");
        assert_eq!(output["readReceiptRequested"], true);
        assert!(!output.contains_key("headers"));
    }

    #[test]
    fn unique_and_formatted() {
        assert_eq!(
            unique_addresses(&[" A@x.com ", "a@X.com", "", "b@x.com"]),
            vec!["A@x.com", "b@x.com"]
        );
        let list = [
            EmailAddress {
                name: Some("Ann".into()),
                address: Some("a@x".into()),
            },
            address("b@x"),
        ];
        assert_eq!(format_address_list(&list), "Ann <a@x>, b@x");
    }
}
