//! Reads the people in a vCard file (2.1, 3.0, 4.0): name, e-mail addresses, organisation and note. Everything else
//! (photos, phones, CATEGORIES) is skipped; categories are not read as tags, so a file cannot mark anyone as a VIP.
//! Every step is bounded: the caller limits the file size, and here the number of cards, addresses and line length.

use serde::{Deserialize, Serialize};

use crate::contact_text::{clean_contact_text, normalize_contact_address};
use crate::js::utf16_len;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedVCard {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub emails: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VcfParseResult {
    pub cards: Vec<ParsedVCard>,
    /// Cards without a usable e-mail address.
    pub skipped: usize,
    /// More cards than `max_cards`: the rest were not read.
    pub truncated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VcfLimits {
    pub max_cards: usize,
    pub max_emails_per_card: usize,
    pub max_line_length: usize,
}

pub const VCF_LIMITS: VcfLimits = VcfLimits {
    max_cards: 5_000,
    max_emails_per_card: 20,
    max_line_length: 20_000,
};

pub const CONTACT_NAME_MAX: usize = 100;
pub const CONTACT_ORG_MAX: usize = 100;
pub const CONTACT_NOTES_MAX: usize = 2_000;

// Physical lines joined into logical ones: a line starting with a space or tab continues the previous one, and so
// does the line after a quoted-printable value that ends in "=". A logical line longer than the limit is dropped.
// Lengths are UTF-16 units, as in the reference.
fn logical_lines(text: &str, max_length: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut current: Option<String> = None;
    let mut current_len = 0;
    let mut oversized = false;
    let mut quoted = false;
    for raw in regex!(r"\r\n|\r|\n").split(text) {
        if let Some(line) = current.as_mut() {
            let soft_break = quoted && line.ends_with('=');
            if raw.starts_with(' ') || raw.starts_with('\t') || soft_break {
                if oversized {
                    continue;
                }
                let piece = if soft_break { raw } else { &raw[1..] };
                let piece_len = utf16_len(piece);
                if current_len + piece_len > max_length {
                    oversized = true;
                } else {
                    if soft_break {
                        line.pop();
                        current_len -= 1;
                    }
                    line.push_str(piece);
                    current_len += piece_len;
                }
                continue;
            }
        }
        if let Some(done) = current.take().filter(|_| !oversized) {
            out.push(done);
        }
        current_len = utf16_len(raw);
        oversized = current_len > max_length;
        // The parameters are on the first physical line, before the value.
        quoted = raw.find(':').is_some_and(|colon| {
            colon > 0 && {
                let head: String = raw[..colon].chars().take(500).collect();
                head.to_ascii_uppercase().contains("QUOTED-PRINTABLE")
            }
        });
        current = Some(raw.to_owned());
    }
    if let Some(done) = current.filter(|_| !oversized) {
        out.push(done);
    }
    out
}

struct Property<'a> {
    name: String,
    params: Vec<String>,
    value: &'a str,
}

// The property name with its parameters, and the value: split at the first ":" outside double quotes.
fn split_property(line: &str) -> Option<Property<'_>> {
    let mut quoted = false;
    for (index, ch) in line.char_indices() {
        if ch == '"' {
            quoted = !quoted;
        } else if ch == ':' && !quoted {
            let mut parts = line[..index].split(';');
            let raw_name = parts.next().unwrap_or("");
            let name = raw_name[raw_name.rfind('.').map_or(0, |dot| dot + 1)..]
                .trim()
                .to_uppercase();
            let params = parts.map(|param| param.trim().to_uppercase()).collect();
            return Some(Property {
                name,
                params,
                value: &line[index + 1..],
            });
        }
    }
    None
}

fn decode_quoted_printable(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let hex = bytes
            .get(index + 1..index + 3)
            .filter(|h| h.iter().all(u8::is_ascii_hexdigit));
        match (bytes[index], hex.and_then(|h| std::str::from_utf8(h).ok())) {
            (b'=', Some(hex)) => {
                out.push(u8::from_str_radix(hex, 16).unwrap_or(0));
                index += 3;
            }
            (byte, _) => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn unescape_value(value: &str) -> String {
    regex!(r"\\([nN,;\\])")
        .replace_all(value, |caps: &regex::Captures| match &caps[1] {
            "n" | "N" => "\n".to_owned(),
            other => other.to_owned(),
        })
        .into_owned()
}

// Splits at ";" not escaped with a backslash, then resolves the escapes of vCard 3.0/4.0.
fn components(value: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut start = 0;
    let bytes = value.as_bytes();
    for (index, byte) in bytes.iter().enumerate() {
        if *byte == b';' && (index == 0 || bytes[index - 1] != b'\\') {
            parts.push(unescape_value(&value[start..index]));
            start = index + 1;
        }
    }
    parts.push(unescape_value(&value[start..]));
    parts
}

#[derive(Default)]
struct Card {
    card: ParsedVCard,
    family_given: Option<String>,
}

pub fn parse_vcf(text: &str, limits: VcfLimits) -> VcfParseResult {
    let mut result = VcfParseResult::default();
    let mut card: Option<Card> = None;
    for line in logical_lines(
        text.strip_prefix('\u{FEFF}').unwrap_or(text),
        limits.max_line_length,
    ) {
        let Some(property) = split_property(&line) else {
            continue;
        };
        let name = property.name.as_str();
        let is_vcard = || property.value.trim().eq_ignore_ascii_case("VCARD");
        if name == "BEGIN" && is_vcard() {
            if result.cards.len() >= limits.max_cards {
                result.truncated = true;
                return result;
            }
            // A card that never ended is dropped with the next BEGIN.
            if card.is_some() {
                result.skipped += 1;
            }
            card = Some(Card::default());
            continue;
        }
        let Some(open) = card.as_mut() else { continue };
        if name == "END" && is_vcard() {
            if let Some(Card {
                mut card,
                family_given,
            }) = card.take()
            {
                if card.emails.is_empty() {
                    result.skipped += 1;
                } else {
                    card.name = card.name.or(family_given);
                    result.cards.push(card);
                }
            }
            continue;
        }
        let qp = property
            .params
            .iter()
            .any(|p| p == "QUOTED-PRINTABLE" || p == "ENCODING=QUOTED-PRINTABLE");
        let raw = if qp {
            decode_quoted_printable(property.value)
        } else {
            property.value.to_owned()
        };
        let some = |value: String| (!value.is_empty()).then_some(value);
        match name {
            "FN" => {
                if let Some(value) = some(clean_contact_text(
                    &unescape_value(&raw),
                    CONTACT_NAME_MAX,
                    false,
                )) {
                    open.card.name = Some(value);
                }
            }
            "N" => {
                let parts = components(&raw);
                let family = parts.first().map_or("", String::as_str);
                let given = parts.get(1).map_or("", String::as_str);
                if let Some(value) = some(clean_contact_text(
                    &format!("{given} {family}"),
                    CONTACT_NAME_MAX,
                    false,
                )) {
                    open.family_given = Some(value);
                }
            }
            "EMAIL" => {
                if let Some(address) = normalize_contact_address(&unescape_value(&raw)) {
                    let emails = &mut open.card.emails;
                    if !emails.contains(&address) && emails.len() < limits.max_emails_per_card {
                        emails.push(address);
                    }
                }
            }
            "ORG" => {
                let first = components(&raw).into_iter().next().unwrap_or_default();
                if let Some(value) = some(clean_contact_text(&first, CONTACT_ORG_MAX, false)) {
                    open.card.org = Some(value);
                }
            }
            "NOTE" => {
                if let Some(value) = some(clean_contact_text(
                    &unescape_value(&raw),
                    CONTACT_NOTES_MAX,
                    true,
                )) {
                    open.card.note = Some(value);
                }
            }
            _ => {}
        }
    }
    if card.is_some() {
        result.skipped += 1;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD_VCF: &[&str] = &[
        "BEGIN:VCARD",
        "VERSION:3.0",
        "FN:Zoë Nowak",
        "N:Nowak;Zoë;;;",
        "item1.EMAIL;TYPE=work:zoe@nowak.example",
        "EMAIL;TYPE=home:Zoe.Nowak@gmail.com",
        "ORG:Nowak\\, Sp. z o.o.;Sales",
        "NOTE:Prefers calls\\nafter 10",
        "CATEGORIES:vip,friends",
        "END:VCARD",
        "BEGIN:VCARD",
        "VERSION:2.1",
        "N:Lang;Max",
        "EMAIL;INTERNET:max@lang.example",
        "NOTE;ENCODING=QUOTED-PRINTABLE:Gr=C3=BC=C3=9Fe aus=",
        " M=C3=BCnchen",
        "END:VCARD",
        "BEGIN:VCARD",
        "VERSION:4.0",
        "FN:Folded",
        "  Name",
        "EMAIL:folded@example.com",
        "END:VCARD",
        "BEGIN:VCARD",
        "FN:No address",
        "END:VCARD",
        "BEGIN:VCARD",
        "FN:Me",
        "EMAIL:work@example.org",
        "END:VCARD",
    ];

    #[test]
    fn reads_names_addresses_org_and_note_across_versions() {
        let result = parse_vcf(&GOOD_VCF.join("\r\n"), VCF_LIMITS);
        assert_eq!(result.skipped, 1);
        assert_eq!(
            result.cards[0],
            ParsedVCard {
                name: Some("Zoë Nowak".into()),
                emails: vec!["zoe@nowak.example".into(), "zoe.nowak@gmail.com".into()],
                org: Some("Nowak, Sp. z o.o.".into()),
                note: Some("Prefers calls\nafter 10".into()),
            }
        );
        assert_eq!(
            result.cards[1],
            ParsedVCard {
                name: Some("Max Lang".into()),
                emails: vec!["max@lang.example".into()],
                org: None,
                note: Some("Grüße aus München".into()),
            }
        );
        assert_eq!(result.cards[2].name.as_deref(), Some("Folded Name"));
    }

    #[test]
    fn categories_never_become_anything() {
        let cards = parse_vcf(
            "BEGIN:VCARD\nFN:A\nCATEGORIES:vip\nX-TAGS:vip\nEMAIL:a@b.com\nEND:VCARD\n",
            VCF_LIMITS,
        )
        .cards;
        assert_eq!(
            cards,
            vec![ParsedVCard {
                name: Some("A".into()),
                emails: vec!["a@b.com".into()],
                ..Default::default()
            }]
        );
    }

    #[test]
    fn hostile_vcf_is_bounded() {
        let qp = parse_vcf(
            "BEGIN:VCARD\nNOTE;ENCODING=QUOTED-PRINTABLE:x=0D=0AEND:VCARD=0D=0ABEGIN:VCARD=0D=0AEMAIL:evil@x.com\nEMAIL:a@b.com\nEND:VCARD\n",
            VCF_LIMITS,
        );
        assert_eq!(qp.cards.len(), 1);
        assert_eq!(qp.cards[0].emails, ["a@b.com"]);
        assert_eq!(
            parse_vcf(
                "BEGIN:VCARD\nBEGIN:VCARD\nEMAIL:a@b.com\nEND:VCARD\nEND:VCARD\n",
                VCF_LIMITS
            )
            .cards
            .len(),
            1
        );
        assert_eq!(
            parse_vcf(
                "BEGIN:VCARD\r\nEMAIL:a@b.com\r\nNOTE:hi\r\n END:VCARD\r\nEND:VCARD\r\n",
                VCF_LIMITS
            )
            .cards
            .len(),
            1
        );
        let many = "BEGIN:VCARD\nEMAIL:a@b.com\nEND:VCARD\n".repeat(200_000);
        // This thread's CPU time: wall-clock time on a busy machine measures the load, not the parser.
        let started = cpu_time::ThreadTime::now();
        let result = parse_vcf(&many[..5 * 1024 * 1024], VCF_LIMITS);
        assert!(result.truncated && result.cards.len() == 5000 && started.elapsed().as_secs() < 3);
        let long = parse_vcf(
            &format!(
                "BEGIN:VCARD\nNOTE:{}\nEMAIL:a@b.com\nEND:VCARD\n",
                "a".repeat(5_000_000)
            ),
            VCF_LIMITS,
        );
        assert_eq!(long.cards.len(), 1);
        assert_eq!(long.cards[0].note, None);
    }
}
