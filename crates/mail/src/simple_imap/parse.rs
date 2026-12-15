//! A message source read the way the reference's mailparser `simpleParser` read it (research/mail-mime-smtp.md):
//! the sender's own text/plain, the HTML with `cid:` images inlined, Message-IDs with their brackets, addresses with
//! groups kept as one nameless-address entry, attachments with an MD5 checksum, and a lowercase header map.

use std::collections::HashMap;

use base64::Engine;
use chrono::{DateTime, Utc};
use mail_parser::{Address, HeaderValue, Message, MessageParser, MessagePart, PartKind};
use md5::{Digest, Md5};
use pmb_core::mail_print::{PrintAttachment, PrintMail};
use pmb_core::types::EmailAddress;
use serde_json::{Map, Value};

/// One attachment as mailparser described it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ParsedAttachment {
    pub filename: Option<String>,
    pub content_type: Option<String>,
    pub disposition: Option<String>,
    pub cid: Option<String>,
    pub content: Vec<u8>,
    pub size: u64,
    /// MD5 of the decoded content, lowercase hex: the persisted attachment id.
    pub checksum: String,
    /// The `charset` parameter of its Content-Type.
    pub charset: Option<String>,
}

/// An address header: its entries, and its display text (`"Name" <addr>, ...`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ParsedAddresses {
    pub value: Vec<EmailAddress>,
    pub text: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ParsedMail {
    pub subject: Option<String>,
    pub from: Option<ParsedAddresses>,
    pub to: Option<ParsedAddresses>,
    pub cc: Option<ParsedAddresses>,
    pub bcc: Option<ParsedAddresses>,
    pub reply_to: Option<ParsedAddresses>,
    pub text: Option<String>,
    pub html: Option<String>,
    /// With angle brackets.
    pub message_id: Option<String>,
    pub in_reply_to: Option<String>,
    pub date: Option<DateTime<Utc>>,
    /// Lowercase name → value, in message order (mailparser's `headers` after `mapHeaderValue`).
    pub headers: Map<String, Value>,
    pub attachments: Vec<ParsedAttachment>,
}

/// RFC 2047 encoded words decoded (libmime `decodeWords`).
pub fn decode_words(value: &str) -> String {
    if !value.contains("=?") {
        return value.to_owned();
    }
    let source = format!("Subject: {}\r\n\r\n", value.replace(['\r', '\n'], " "));
    MessageParser::new()
        .parse(source.as_bytes())
        .and_then(|message| message.subject().map(str::to_owned))
        .unwrap_or_else(|| value.to_owned())
}

fn percent_decode(value: &str) -> Vec<u8> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Some(byte) = std::str::from_utf8(&bytes[i + 1..i + 3])
                .ok()
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn decode_charset(bytes: &[u8], charset: &str) -> String {
    match encoding_label(charset) {
        Some(encoding) => encoding.decode(bytes).0.into_owned(),
        None => String::from_utf8_lossy(bytes).into_owned(),
    }
}

fn encoding_label(charset: &str) -> Option<&'static encoding_rs::Encoding> {
    encoding_rs::Encoding::for_label(charset.trim().as_bytes())
}

/// BODYSTRUCTURE parameters (imapflow `getStructuredParams`): lowercase names, RFC 2231 continuations and charsets
/// joined and decoded, encoded words decoded.
pub fn structured_params(pairs: Vec<(String, String)>) -> HashMap<String, String> {
    let mut params: HashMap<String, String> = HashMap::new();
    // name → (charset, [(index, value, encoded)])
    type Pieces = Vec<(usize, String, bool)>;
    let mut continued: Vec<(String, Option<String>, Pieces)> = Vec::new();
    for (key, value) in pairs {
        let key = key.to_lowercase();
        let Some(star) = key.find('*') else {
            params.insert(key, decode_words(&value));
            continue;
        };
        let name = key[..star].to_owned();
        let rest = &key[star + 1..];
        let encoded = key.ends_with('*');
        let index = rest.trim_end_matches('*').parse::<usize>().unwrap_or(0);
        let entry = match continued.iter().position(|(n, _, _)| *n == name) {
            Some(position) => &mut continued[position],
            None => {
                continued.push((name.clone(), None, Vec::new()));
                // INFALLIBLE: just pushed.
                continued.last_mut().expect("just pushed")
            }
        };
        let mut value = value;
        if encoded && index == 0 {
            let mut split = value.splitn(3, '\'');
            if let (Some(charset), Some(_language), Some(text)) =
                (split.next(), split.next(), split.next())
            {
                entry.1 = Some(charset.to_owned());
                value = text.to_owned();
            }
        }
        entry.2.push((index, value, encoded));
    }
    for (name, charset, mut parts) in continued {
        parts.sort_by_key(|(index, _, _)| *index);
        let mut bytes = Vec::new();
        for (_, value, encoded) in parts {
            if encoded {
                bytes.extend(percent_decode(&value));
            } else {
                bytes.extend(value.into_bytes());
            }
        }
        params.insert(
            name,
            decode_charset(&bytes, charset.as_deref().unwrap_or("utf-8")),
        );
    }
    params
}

fn address_entry(name: Option<&str>, address: Option<&str>) -> EmailAddress {
    EmailAddress {
        name: name.map(str::to_owned),
        address: address.map(str::to_owned),
    }
}

fn display(entry: &EmailAddress) -> String {
    match (
        entry.name.as_deref().filter(|n| !n.is_empty()),
        entry.address.as_deref(),
    ) {
        (Some(name), Some(address)) if !address.is_empty() => {
            format!("\"{}\" <{address}>", name.replace('"', "\\\""))
        }
        (Some(name), _) => format!("\"{}\"", name.replace('"', "\\\"")),
        (None, Some(address)) => address.to_owned(),
        (None, None) => String::new(),
    }
}

fn addresses(list: Option<mail_parser::AddressList<'_>>) -> Option<ParsedAddresses> {
    let list = list?;
    let value: Vec<EmailAddress> = list
        .iter()
        .map(|item| match item {
            Address::Mailbox(mailbox) => address_entry(mailbox.name(), mailbox.address()),
            // mailparser keeps a group as one entry without an address.
            Address::Group(group) => address_entry(group.name(), None),
        })
        .collect();
    let text = value
        .iter()
        .map(display)
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join(", ");
    Some(ParsedAddresses { value, text })
}

fn bracketed(id: &str) -> String {
    if id.starts_with('<') {
        id.to_owned()
    } else {
        format!("<{id}>")
    }
}

fn timestamp(value: &mail_parser::DateTime) -> Option<DateTime<Utc>> {
    DateTime::from_timestamp(value.to_timestamp(), 0)
}

fn part_text(part: &MessagePart<'_>) -> String {
    part.text()
        .map(|t| t.replace("\r\n", "\n"))
        .unwrap_or_default()
}

fn content_type_text(part: &MessagePart<'_>) -> Option<String> {
    part.content_type().map(|ct| match ct.subtype() {
        Some(sub) => format!("{}/{}", ct.ctype(), sub).to_lowercase(),
        None => ct.ctype().to_lowercase(),
    })
}

fn attachment(part: &MessagePart<'_>) -> ParsedAttachment {
    let content = part.decoded().into_owned();
    let checksum = hex::encode(Md5::digest(&content));
    ParsedAttachment {
        filename: part.attachment_name().map(str::to_owned),
        content_type: content_type_text(part).or_else(|| match part.kind() {
            PartKind::Message(_) => Some("message/rfc822".into()),
            _ => None,
        }),
        disposition: part
            .content_disposition()
            .map(|cd| cd.ctype().to_lowercase()),
        cid: part.content_id().map(|id| {
            id.trim()
                .trim_start_matches('<')
                .trim_end_matches('>')
                .to_owned()
        }),
        size: content.len() as u64,
        charset: part
            .content_type()
            .and_then(|ct| ct.attribute("charset").map(str::to_owned)),
        content,
        checksum,
    }
}

impl ParsedMail {
    /// `None` only when the bytes are no message at all (mail-parser's own refusal).
    pub fn parse(source: &[u8]) -> Option<ParsedMail> {
        let message = MessageParser::new().parse(source)?;
        Some(Self::from_message(&message))
    }

    fn from_message(message: &Message<'_>) -> ParsedMail {
        // mail-parser files inline images of a multipart/related body under the body; mailparser counted every
        // non-text part as an attachment.
        let mut parts: Vec<MessagePart<'_>> = message.attachments().collect();
        for part in message.text_body().chain(message.html_body()) {
            if !matches!(part.kind(), PartKind::Text | PartKind::Html)
                && !parts.iter().any(|known| known.id() == part.id())
            {
                parts.push(part);
            }
        }
        parts.sort_by_key(|part| part.id());
        let attachments: Vec<ParsedAttachment> = parts.iter().map(attachment).collect();

        let text_parts: Vec<String> = message
            .text_body()
            .filter(|part| matches!(part.kind(), PartKind::Text))
            .map(|part| part_text(&part))
            .collect();
        let html_parts: Vec<String> = message
            .html_body()
            .filter(|part| matches!(part.kind(), PartKind::Html))
            .map(|part| part_text(&part))
            .collect();
        let mut html = (!html_parts.is_empty()).then(|| html_parts.join("<br/>"));
        if let Some(body) = &mut html {
            for item in attachments.iter().filter(|a| a.cid.is_some()) {
                let cid = item.cid.as_deref().unwrap_or_default();
                let needle = format!("cid:{cid}");
                if body.contains(&needle) {
                    let data = format!(
                        "data:{};base64,{}",
                        item.content_type
                            .as_deref()
                            .unwrap_or("application/octet-stream"),
                        base64::engine::general_purpose::STANDARD.encode(&item.content)
                    );
                    *body = body.replace(&needle, &data);
                }
            }
        }
        let root_is_html = matches!(message.root_part().kind(), PartKind::Html);
        let text = if !text_parts.is_empty() {
            Some(text_parts.join("\n"))
        } else if root_is_html {
            // A message that is only HTML: mailparser fills text with html-to-text output.
            html.as_deref().map(html_to_text)
        } else {
            None
        };

        ParsedMail {
            subject: message.subject().map(str::to_owned),
            from: addresses(message.from()),
            to: addresses(message.to()),
            cc: addresses(message.cc()),
            bcc: addresses(message.bcc()),
            reply_to: addresses(message.reply_to()),
            text,
            html,
            message_id: message.message_id().map(bracketed),
            in_reply_to: message
                .in_reply_to()
                .and_then(|list| list.first().map(bracketed)),
            date: message.date().as_ref().and_then(timestamp),
            headers: header_map(message),
            attachments,
        }
    }

    /// The References header, several values joined with spaces (`readHeaderValue`).
    pub fn header_text(&self, name: &str) -> Option<String> {
        match self.headers.get(name)? {
            Value::Null => None,
            Value::String(text) => Some(text.clone()),
            Value::Array(items) => Some(
                items
                    .iter()
                    .map(|item| match item {
                        Value::String(text) => text.clone(),
                        other => other.to_string(),
                    })
                    .collect::<Vec<_>>()
                    .join(" "),
            ),
            other => Some(other.to_string()),
        }
    }

    /// What the printable page reads.
    pub fn to_print(&self) -> PrintMail {
        let text_of = |list: &Option<ParsedAddresses>| {
            list.as_ref()
                .map(|l| vec![l.text.clone()])
                .unwrap_or_default()
        };
        PrintMail {
            from: text_of(&self.from),
            to: text_of(&self.to),
            cc: text_of(&self.cc),
            date: self.date,
            subject: self.subject.clone(),
            html: self.html.clone(),
            text: self.text.clone(),
            attachments: self
                .attachments
                .iter()
                .map(|a| PrintAttachment {
                    filename: a.filename.clone(),
                    size: a.size,
                    checksum: Some(a.checksum.clone()),
                })
                .collect(),
            message_id: self.message_id.clone(),
            in_reply_to: self.in_reply_to.clone(),
            references: self.header_text("references"),
        }
    }
}

fn unfold(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    let mut out = String::with_capacity(text.len());
    let mut lines = text.split('\n');
    if let Some(first) = lines.next() {
        out.push_str(first.trim_end_matches('\r'));
    }
    for line in lines {
        let line = line.trim_end_matches('\r');
        if !line.is_empty() {
            out.push(' ');
            out.push_str(line.trim_start());
        }
    }
    out.trim().to_owned()
}

fn content_type_value(ct: &mail_parser::ContentType<'_>) -> String {
    let base = match ct.subtype() {
        Some(sub) => format!("{}/{}", ct.ctype(), sub),
        None => ct.ctype().to_owned(),
    };
    let params: Vec<String> = ct.attributes().map(|(k, v)| format!("{k}={v}")).collect();
    if params.is_empty() {
        base
    } else {
        format!("{base}; {}", params.join("; "))
    }
}

// List-Unsubscribe: <mailto:a@b>, <https://x> → {mail, url}; List-Id: Name <id> → {name, id}.
fn list_value(name: &str, raw: &str) -> Value {
    let mut object = Map::new();
    if name == "id" {
        let (label, id) = match (raw.find('<'), raw.rfind('>')) {
            (Some(start), Some(end)) if end > start => {
                (raw[..start].trim().trim_matches('"'), &raw[start + 1..end])
            }
            _ => ("", raw.trim()),
        };
        if !label.is_empty() {
            object.insert("name".into(), Value::String(decode_words(label)));
        }
        object.insert("id".into(), Value::String(id.to_owned()));
        return Value::Object(object);
    }
    let mut found = false;
    for piece in raw.split(',') {
        let piece = piece.trim();
        let inner = piece
            .strip_prefix('<')
            .and_then(|p| p.strip_suffix('>'))
            .unwrap_or(piece);
        if let Some(mail) = inner.strip_prefix("mailto:") {
            object.insert("mail".into(), Value::String(mail.to_owned()));
            found = true;
        } else if inner.starts_with("http://") || inner.starts_with("https://") {
            object.insert("url".into(), Value::String(inner.to_owned()));
            found = true;
        }
    }
    if !found {
        object.insert("name".into(), Value::String(raw.to_owned()));
    }
    Value::Object(object)
}

fn push_header(map: &mut Map<String, Value>, key: String, value: Value) {
    match map.get_mut(&key) {
        Some(Value::Array(items)) => items.push(value),
        Some(existing) => {
            let previous = std::mem::take(existing);
            *existing = Value::Array(vec![previous, value]);
        }
        None => {
            map.insert(key, value);
        }
    }
}

const ADDRESS_HEADERS: [&str; 9] = [
    "from",
    "to",
    "cc",
    "bcc",
    "sender",
    "reply-to",
    "delivered-to",
    "return-path",
    "disposition-notification-to",
];

/// mailparser's header map after `mapHeaderValue`: dates as ISO text, address headers as their display text,
/// Content-Type/Disposition and DKIM-Signature as `value; k=v`, List-* merged into one `list` object, a repeated
/// header as an array.
fn header_map(message: &Message<'_>) -> Map<String, Value> {
    let mut map = Map::new();
    let mut list = Map::new();
    for header in message.headers().iter() {
        let key = header.raw_name().to_ascii_lowercase();
        let raw = unfold(header.raw_value());
        if let Some(name) = key.strip_prefix("list-") {
            list.insert(name.to_owned(), list_value(name, &raw));
            continue;
        }
        let value = match (key.as_str(), header.value()) {
            (_, HeaderValue::DateTime(date)) => timestamp(&date)
                .map(|d| Value::String(pmb_core::js::iso_string(d)))
                .unwrap_or(Value::String(raw)),
            (name, HeaderValue::Address(addresses_list)) if ADDRESS_HEADERS.contains(&name) => {
                Value::String(
                    addresses(Some(addresses_list))
                        .map(|a| a.text)
                        .unwrap_or(raw),
                )
            }
            ("content-type" | "content-disposition", HeaderValue::ContentType(ct)) => {
                Value::String(content_type_value(&ct))
            }
            ("references", HeaderValue::TextList(ids)) => {
                let ids: Vec<Value> = ids.iter().map(|id| Value::String(bracketed(id))).collect();
                if ids.len() == 1 {
                    ids.into_iter().next().unwrap_or(Value::Null)
                } else {
                    Value::Array(ids)
                }
            }
            ("message-id" | "in-reply-to", HeaderValue::TextList(ids)) => ids
                .first()
                .map(|id| Value::String(bracketed(id)))
                .unwrap_or(Value::String(raw)),
            ("subject", HeaderValue::Text(text)) => Value::String(text.to_owned()),
            _ => Value::String(raw),
        };
        if key == "references"
            && let Value::Array(items) = &value
        {
            match map.get_mut("references") {
                Some(Value::Array(existing)) => existing.extend(items.iter().cloned()),
                Some(existing) => {
                    let previous = std::mem::take(existing);
                    let mut all = vec![previous];
                    all.extend(items.iter().cloned());
                    *existing = Value::Array(all);
                }
                None => {
                    map.insert(key, value);
                }
            }
            continue;
        }
        push_header(&mut map, key, value);
    }
    if !list.is_empty() {
        map.insert("list".into(), Value::Object(list));
    }
    map
}

#[derive(Clone, Default)]
struct HtmlToText {
    links: Vec<String>,
}

impl html2text::render::TextDecorator for HtmlToText {
    type Annotation = ();

    fn decorate_link_start(&mut self, url: &str) -> (String, Self::Annotation) {
        self.links.push(url.to_owned());
        (String::new(), ())
    }

    fn decorate_link_end(&mut self) -> String {
        match self.links.pop() {
            Some(url) if !url.is_empty() && !url.starts_with('#') => {
                let shown = url.strip_prefix("mailto:").unwrap_or(&url);
                format!(" [{shown}]")
            }
            _ => String::new(),
        }
    }

    fn decorate_em_start(&self) -> (String, Self::Annotation) {
        (String::new(), ())
    }
    fn decorate_em_end(&self) -> String {
        String::new()
    }
    fn decorate_strong_start(&self) -> (String, Self::Annotation) {
        (String::new(), ())
    }
    fn decorate_strong_end(&self) -> String {
        String::new()
    }
    fn decorate_strikeout_start(&self) -> (String, Self::Annotation) {
        (String::new(), ())
    }
    fn decorate_strikeout_end(&self) -> String {
        String::new()
    }
    fn decorate_code_start(&self) -> (String, Self::Annotation) {
        (String::new(), ())
    }
    fn decorate_code_end(&self) -> String {
        String::new()
    }
    fn decorate_preformat_first(&self) -> Self::Annotation {}
    fn decorate_preformat_cont(&self) -> Self::Annotation {}

    fn decorate_image(&mut self, src: &str, title: &str) -> (String, Self::Annotation) {
        let text = match (title.is_empty(), src.is_empty()) {
            (false, false) => format!("{title} [{src}]"),
            (false, true) => title.to_owned(),
            (true, false) => format!("[{src}]"),
            (true, true) => String::new(),
        };
        (text, ())
    }

    fn header_prefix(&self, _level: usize) -> String {
        String::new()
    }
    fn quote_prefix(&self) -> String {
        "> ".into()
    }
    fn unordered_item_prefix(&self) -> String {
        " * ".into()
    }
    fn ordered_item_prefix(&self, i: i64) -> String {
        format!(" {i}. ")
    }
    fn make_subblock_decorator(&self) -> Self {
        HtmlToText::default()
    }
}

/// mailparser's text of an HTML-only message (html-to-text: lines wrapped at 80 columns between words, a long word
/// such as a link never split, links as `text [url]`, images as `alt [src]`), emulated with html2text
/// (research/html.md).
pub fn html_to_text(html: &str) -> String {
    let rendered = html2text::config::with_decorator(HtmlToText::default())
        .link_footnotes(false)
        .raw_mode(true)
        .empty_img_mode(html2text::config::ImageRenderMode::ShowAlways)
        // Unwrapped here; wrapped below at word boundaries only, as html-to-text does.
        .string_from_read(html.as_bytes(), 10_000);
    match rendered {
        Ok(text) => text
            .trim_end_matches('\n')
            .split('\n')
            .map(wrap_words)
            .collect::<Vec<_>>()
            .join("\n"),
        Err(_) => pmb_core::helpers::strip_html_to_text(Some(html)).unwrap_or_default(),
    }
}

fn wrap_words(line: &str) -> String {
    const WIDTH: usize = 80;
    if line.chars().count() <= WIDTH {
        return line.trim_end().to_owned();
    }
    let mut out = String::new();
    let mut current = String::new();
    for word in line.split(' ').filter(|w| !w.is_empty()) {
        if !current.is_empty() && current.chars().count() + 1 + word.chars().count() > WIDTH {
            out.push_str(&current);
            out.push('\n');
            current.clear();
        }
        if !current.is_empty() {
            current.push(' ');
        }
        current.push_str(word);
    }
    out.push_str(&current);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_message_keeps_brackets_and_text() {
        let raw = b"From: \"Doe, John\" <j@d.com>\r\nTo: a@x.com, Team: b@x.com, c@x.com;\r\nSubject: =?utf-8?Q?caf=C3=A9?=\r\nMessage-ID: <abc@host>\r\nReferences: <r1@h>\r\n <r2@h>\r\nDate: Tue, 24 Mar 2026 10:00:00 +0000\r\nList-Unsubscribe: <mailto:u@l.example?subject=x>, <https://l.example/u>\r\nList-Id: News <news.l.example>\r\n\r\nHello\r\nthere\r\n";
        let parsed = ParsedMail::parse(raw).unwrap();
        assert_eq!(parsed.subject.as_deref(), Some("café"));
        assert_eq!(parsed.message_id.as_deref(), Some("<abc@host>"));
        assert_eq!(
            parsed.header_text("references").as_deref(),
            Some("<r1@h> <r2@h>")
        );
        assert_eq!(parsed.text.as_deref(), Some("Hello\nthere\n"));
        assert_eq!(parsed.html, None);
        let from = parsed.from.unwrap();
        assert_eq!(from.value[0].name.as_deref(), Some("Doe, John"));
        assert_eq!(from.text, "\"Doe, John\" <j@d.com>");
        let to = parsed.to.unwrap().value;
        assert_eq!(to.len(), 2);
        assert_eq!(
            to[1],
            EmailAddress {
                name: Some("Team".into()),
                address: None
            }
        );
        assert_eq!(
            parsed.headers["list"]["unsubscribe"]["url"],
            "https://l.example/u"
        );
        assert_eq!(parsed.headers["list"]["id"]["id"], "news.l.example");
        assert_eq!(parsed.headers["date"], "2026-03-24T10:00:00.000Z");
        assert_eq!(parsed.headers["from"], "\"Doe, John\" <j@d.com>");
    }

    #[test]
    fn html_only_root_gets_html_to_text_and_alternative_does_not() {
        let root = b"Content-Type: text/html; charset=utf-8\r\n\r\n<h1>Hi</h1><p>See <a href=\"https://x.example/y\">link</a></p>";
        let parsed = ParsedMail::parse(root).unwrap();
        assert!(parsed.text.unwrap().contains("link [https://x.example/y]"));
        // html-to-text never splits a long word: a long link stays whole.
        let long = format!("https://click.example.com/{}", "x".repeat(200));
        let html = format!("<p>Hello <a href=\"{long}\">Read more</a></p>");
        assert!(
            html_to_text(&html).contains(&long),
            "{}",
            html_to_text(&html)
        );
        let alternative = b"Content-Type: multipart/alternative; boundary=b\r\n\r\n--b\r\nContent-Type: text/html\r\n\r\n<p>x</p>\r\n--b--\r\n";
        let parsed = ParsedMail::parse(alternative).unwrap();
        assert_eq!(parsed.text, None);
        assert_eq!(parsed.html.as_deref(), Some("<p>x</p>"));
    }

    #[test]
    fn cid_images_become_data_urls_and_attachments_have_checksums() {
        let raw = b"Content-Type: multipart/related; boundary=b\r\n\r\n--b\r\nContent-Type: text/html\r\n\r\n<img src=\"cid:img1\">\r\n--b\r\nContent-Type: image/png; name*=UTF-8''r%C3%A9sum%C3%A9.png\r\nContent-ID: <img1>\r\nContent-Transfer-Encoding: base64\r\n\r\niVBORw0KGgo=\r\n--b--\r\n";
        let parsed = ParsedMail::parse(raw).unwrap();
        assert_eq!(
            parsed.html.as_deref(),
            Some("<img src=\"data:image/png;base64,iVBORw0KGgo=\">")
        );
        let a = &parsed.attachments[0];
        assert_eq!(a.filename.as_deref(), Some("résumé.png"));
        assert_eq!(a.cid.as_deref(), Some("img1"));
        assert_eq!(a.disposition, None);
        assert_eq!(a.checksum, hex::encode(Md5::digest(&a.content)));
    }

    #[test]
    fn structured_params_join_rfc2231_continuations() {
        let params = structured_params(vec![
            ("FILENAME*0*".into(), "utf-8''Jahresabschlu%C3%9F".into()),
            ("filename*1".into(), ".pdf".into()),
            ("NAME".into(), "=?utf-8?Q?caf=C3=A9?=".into()),
        ]);
        assert_eq!(params["filename"], "Jahresabschluß.pdf");
        assert_eq!(params["name"], "café");
    }
}
