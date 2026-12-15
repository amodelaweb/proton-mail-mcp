//! The raw header block as a list (unfolded, encoded words decoded, order kept) and the fields derived from it.

use base64::Engine;

use super::types::{AuthResults, HeaderField, HeaderSummary};

/// Header fields of a raw header block, stopping at the first empty line. Lines that are neither a field nor a
/// continuation (an mbox "From " line) are skipped.
pub fn normalize_headers(raw: &str) -> Vec<HeaderField> {
    let mut fields: Vec<(String, String)> = Vec::new();
    for line in raw.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.is_empty() {
            break;
        }
        if line.starts_with([' ', '\t']) {
            if let Some((_, value)) = fields.last_mut() {
                value.push(' ');
                value.push_str(line.trim_start_matches([' ', '\t']));
            }
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_graphic()) {
            continue;
        }
        fields.push((name.to_owned(), value.to_owned()));
    }
    fields
        .into_iter()
        .map(|(name, value)| HeaderField {
            name,
            value: decode_words(value.trim()),
        })
        .collect()
}

/// RFC 2047 encoded words (`=?charset?B|Q?text?=`); white space between two adjacent encoded words is dropped.
fn decode_words(value: &str) -> String {
    if !value.contains("=?") {
        return value.to_owned();
    }
    let re = regex!(r"=\?([^?\s]+)\?([bBqQ])\?([^?\s]*)\?=");
    let mut out = String::new();
    let mut last = 0;
    let mut previous_encoded = false;
    for caps in re.captures_iter(value) {
        let (Some(all), Some(charset), Some(encoding), Some(payload)) =
            (caps.get(0), caps.get(1), caps.get(2), caps.get(3))
        else {
            continue;
        };
        let between = &value[last..all.start()];
        if !(previous_encoded && between.trim().is_empty()) {
            out.push_str(between);
        }
        let bytes = if encoding.as_str().eq_ignore_ascii_case("b") {
            base64::engine::general_purpose::STANDARD
                .decode(payload.as_str())
                .or_else(|_| {
                    base64::engine::general_purpose::STANDARD_NO_PAD
                        .decode(payload.as_str().trim_end_matches('='))
                })
                .ok()
        } else {
            Some(decode_q(payload.as_str()))
        };
        // RFC 2231 language suffix: "utf-8*en".
        let label = charset.as_str().split('*').next().unwrap_or("");
        match (bytes, encoding_rs::Encoding::for_label(label.as_bytes())) {
            (Some(bytes), Some(encoding)) => out.push_str(&encoding.decode(&bytes).0),
            (Some(bytes), None) => out.push_str(&String::from_utf8_lossy(&bytes)),
            (None, _) => out.push_str(all.as_str()),
        }
        last = all.end();
        previous_encoded = true;
    }
    out.push_str(&value[last..]);
    out
}

fn decode_q(payload: &str) -> Vec<u8> {
    let bytes = payload.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'_' {
            out.push(b' ');
            i += 1;
            continue;
        }
        if bytes[i] == b'='
            && let Some(byte) = payload
                .get(i + 1..i + 3)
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

fn first<'a>(headers: &'a [HeaderField], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case(name))
        .map(|h| h.value.trim())
        .filter(|v| !v.is_empty())
}

/// `method=result` from an Authentication-Results value; for DKIM any pass wins (one passing signature is enough).
fn auth_result(value: &str, method: &str) -> Option<String> {
    let re = regex::Regex::new(&format!(r"(?i)(?:^|[\s;]){method}\s*=\s*([a-z]+)")).ok()?;
    let results: Vec<String> = re
        .captures_iter(value)
        .map(|c| c[1].to_ascii_lowercase())
        .collect();
    results
        .iter()
        .find(|r| *r == "pass")
        .or(results.first())
        .cloned()
}

pub fn summarize_headers(headers: &[HeaderField]) -> HeaderSummary {
    let auth = first(headers, "Authentication-Results");
    let mut authentication = AuthResults {
        spf: auth.and_then(|a| auth_result(a, "spf")),
        dkim: auth.and_then(|a| auth_result(a, "dkim")),
        dmarc: auth.and_then(|a| auth_result(a, "dmarc")),
    };
    if authentication.spf.is_none() {
        authentication.spf = first(headers, "Received-SPF")
            .and_then(|v| v.split_whitespace().next())
            .map(str::to_ascii_lowercase);
    }
    let list_id = first(headers, "List-Id").map(|v| match (v.rfind('<'), v.rfind('>')) {
        (Some(open), Some(close)) if open < close => v[open + 1..close].trim().to_owned(),
        _ => v.to_owned(),
    });
    let list_unsubscribe = first(headers, "List-Unsubscribe")
        .map(|v| {
            regex!(r"<([^<>]+)>")
                .captures_iter(v)
                .map(|c| c[1].split_whitespace().collect::<String>())
                .collect()
        })
        .unwrap_or_default();
    let one_click_unsubscribe = first(headers, "List-Unsubscribe-Post").is_some_and(|v| {
        v.replace(' ', "")
            .eq_ignore_ascii_case("List-Unsubscribe=One-Click")
    });
    let lower_token = |name: &str| {
        first(headers, name).map(|v| {
            v.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        })
    };
    HeaderSummary {
        authentication,
        list_id,
        list_unsubscribe,
        one_click_unsubscribe,
        mailer: first(headers, "X-Mailer")
            .or(first(headers, "User-Agent"))
            .map(str::to_owned),
        auto_submitted: lower_token("Auto-Submitted"),
        precedence: lower_token("Precedence"),
    }
}
