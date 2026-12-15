//! JavaScript semantics the reference relies on: UTF-16 lengths and slices, `Number()`, `encodeURIComponent`,
//! `decodeURIComponent` and `Date.prototype.toISOString`.

use chrono::{DateTime, SecondsFormat, TimeZone, Utc};

/// `string.length`: the number of UTF-16 code units.
pub fn utf16_len(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

/// Byte offset of the first character that starts at or after UTF-16 unit `units`. A surrogate pair cut in half is
/// left out whole: JS would keep a lone high surrogate, which every caller here strips anyway.
fn byte_at_utf16(text: &str, units: usize) -> usize {
    let mut count = 0;
    for (index, ch) in text.char_indices() {
        if count + ch.len_utf16() > units {
            return index;
        }
        count += ch.len_utf16();
    }
    text.len()
}

/// `text.slice(0, units)` without a cut-through surrogate pair.
pub fn utf16_prefix(text: &str, units: usize) -> &str {
    &text[..byte_at_utf16(text, units)]
}

/// `text.slice(start, end)` on UTF-16 units, rounded to whole characters.
pub fn utf16_slice(text: &str, start: usize, end: usize) -> &str {
    let from = byte_at_utf16(text, start);
    let to = byte_at_utf16(text, end).max(from);
    &text[from..to]
}

/// `Number(text)` for a string: trimmed, "" is 0, hex/octal/binary prefixes, `Infinity`, NaN otherwise.
pub fn js_number(text: &str) -> f64 {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return 0.0;
    }
    let radix = |prefix: &str, radix: u32| -> Option<f64> {
        let digits = trimmed
            .strip_prefix(prefix)
            .or_else(|| trimmed.strip_prefix(&prefix.to_uppercase()))?;
        Some(u128::from_str_radix(digits, radix).map_or(f64::NAN, |value| value as f64))
    };
    if let Some(value) = radix("0x", 16)
        .or_else(|| radix("0o", 8))
        .or_else(|| radix("0b", 2))
    {
        return value;
    }
    match trimmed {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    // Rust accepts "inf", "nan" and "1_0"-free forms that JS does not; only digits, sign, dot and exponent pass.
    if !trimmed
        .bytes()
        .all(|byte| byte.is_ascii_digit() || matches!(byte, b'+' | b'-' | b'.' | b'e' | b'E'))
    {
        return f64::NAN;
    }
    trimmed.parse::<f64>().unwrap_or(f64::NAN)
}

/// `Number.parseInt(text, 10)`: leading white space and sign, then as many digits as there are ("12abc" is 12);
/// `None` where JS gives NaN.
pub fn js_parse_int(text: &str) -> Option<i64> {
    let trimmed = text.trim_start();
    let (sign, rest) = match trimmed.strip_prefix('-') {
        Some(rest) => (-1, rest),
        None => (1, trimmed.strip_prefix('+').unwrap_or(trimmed)),
    };
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        return None;
    }
    // Beyond i64 JS loses precision anyway; saturate.
    Some(sign * digits.parse::<i64>().unwrap_or(i64::MAX))
}

const URI_UNRESERVED: &[u8] = b"-_.!~*'()";

/// `encodeURIComponent`.
pub fn encode_uri_component(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || URI_UNRESERVED.contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// `decodeURIComponent`: `None` where JS throws URIError (a "%" not followed by two hex digits, or bytes that are
/// not UTF-8).
pub fn decode_uri_component(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = bytes.get(index + 1..index + 3)?;
            let value = u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()?;
            out.push(value);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// `Date.prototype.toISOString`: `2026-03-05T12:00:00.000Z`.
pub fn iso_string(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// `new Date(ms).toISOString()`; `None` outside the range JS dates cover.
pub fn iso_from_millis(ms: i64) -> Option<String> {
    Utc.timestamp_millis_opt(ms).single().map(iso_string)
}

/// `new Date().toISOString()`.
pub fn now_iso() -> String {
    iso_string(Utc::now())
}

/// `Date.now()`.
pub fn now_millis() -> i64 {
    Utc::now().timestamp_millis()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_helpers_count_like_js() {
        assert_eq!(utf16_len("a😀é"), 4);
        assert_eq!(utf16_prefix("a😀é", 2), "a");
        assert_eq!(utf16_prefix("a😀é", 3), "a😀");
        assert_eq!(utf16_slice("ab😀cd", 1, 5), "b😀c");
    }

    #[test]
    fn number_matches_js() {
        assert_eq!(js_number(" 12 "), 12.0);
        assert_eq!(js_number(""), 0.0);
        assert_eq!(js_number("0x10"), 16.0);
        assert_eq!(js_number("1e3"), 1000.0);
        assert!(js_number("12abc").is_nan());
        assert!(js_number("inf").is_nan());
        assert_eq!(js_parse_int(" 12abc"), Some(12));
        assert_eq!(js_parse_int("-5"), Some(-5));
        assert_eq!(js_parse_int("abc"), None);
    }

    #[test]
    fn uri_component_round_trip() {
        assert_eq!(
            encode_uri_component("Folders/Ünï cödé:1"),
            "Folders%2F%C3%9Cn%C3%AF%20c%C3%B6d%C3%A9%3A1"
        );
        assert_eq!(
            decode_uri_component("Folders%2F%C3%9Cn").as_deref(),
            Some("Folders/Ün")
        );
        assert_eq!(decode_uri_component("50% off"), None);
        assert_eq!(decode_uri_component("%C3"), None);
    }
}
