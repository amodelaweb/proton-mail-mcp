//! Names, notes and addresses of contacts come from mail headers and vCard files: untrusted text. Cleaned before they
//! are stored or shown, so a name cannot hide text from the reader or pass for several lines of something else.

use regex::Regex;
use unicode_normalization::UnicodeNormalization;

use crate::js::utf16_prefix;

fn control() -> &'static Regex {
    regex!(r"[\x00-\x08\x0B-\x1F\x7F-\x{9F}]")
}

/// Zero-width, bidi, tag characters (U+E0000-E007F smuggle ASCII invisibly), variation selectors, soft hyphen and
/// the blank fillers.
pub fn invisible() -> &'static Regex {
    regex!(
        r"[\x{00AD}\x{061C}\x{115F}\x{180E}\x{200B}-\x{200F}\x{202A}-\x{202E}\x{2060}-\x{206F}\x{2800}\x{3164}\x{FEFF}\x{FFA0}\x{FFF9}-\x{FFFB}\x{E0000}-\x{E007F}\x{034F}\x{180B}-\x{180D}\x{180F}\x{FE00}-\x{FE0F}\x{E0100}-\x{E01EF}\x{17B4}\x{17B5}\x{1160}\p{Cf}]"
    )
}

fn whitespace() -> &'static Regex {
    regex!(r"\s+")
}

/// Rust strings are always well formed (no lone surrogates), so this is the identity; kept for callers ported from
/// the reference.
pub fn well_formed(value: &str) -> String {
    value.to_owned()
}

/// The first `max` UTF-16 units of `text` without a cut-through surrogate pair at the end.
pub fn cut_text(text: &str, max: usize) -> &str {
    utf16_prefix(text, max)
}

/// Without control, bidi and zero-width characters, whitespace collapsed (newlines kept only when asked), at most
/// `max` characters (UTF-16 units).
pub fn clean_contact_text(value: &str, max: usize, keep_newlines: bool) -> String {
    let text = value.replace("\r\n", "\n").replace('\r', "\n");
    let text = invisible().replace_all(&text, "");
    let clean_line = |line: &str| -> String {
        let line = control().replace_all(line, " ");
        whitespace().replace_all(&line, " ").trim().to_owned()
    };
    let cleaned = if keep_newlines {
        let joined = text
            .split('\n')
            .map(clean_line)
            .collect::<Vec<_>>()
            .join("\n");
        regex!(r"\n{3,}")
            .replace_all(&joined, "\n\n")
            .trim()
            .to_owned()
    } else {
        clean_line(&text)
    };
    cut_text(&cleaned, max).trim().to_owned()
}

/// Lowercases ASCII letters only: `to_lowercase` would turn the Kelvin sign (U+212A) into "k" and make two different
/// addresses one.
pub fn lower_ascii(value: &str) -> String {
    value.to_ascii_lowercase()
}

/// A lowercased (ASCII only) address, or `None` when the text is not one.
pub fn normalize_contact_address(value: &str) -> Option<String> {
    let text = regex!(r"(?i)^mailto:").replace(value.trim(), "");
    let text = regex!(r"^<|>$").replace_all(&text, "");
    let address = lower_ascii(text.trim());
    let pattern = regex!(r#"^[^\s@<>()",;:\\\[\]]+@[^\s@<>()",;:\\\[\]]+\.[^\s@<>()",;:\\\[\]]+$"#);
    (crate::js::utf16_len(&address) <= 254 && pattern.is_match(&address)).then_some(address)
}

/// Case and diacritic-insensitive form of a name, for matching: "Maćka" and "MACKA" are the same. NFKC first, so
/// full-width and other compatibility forms become the plain letters; look-alikes from another alphabet stay apart.
pub fn fold_text(value: &str) -> String {
    let decomposed: String = value.nfkc().collect::<String>().nfd().collect();
    let stripped = regex!(r"\p{M}").replace_all(&decomposed, "");
    let mapped: String = stripped
        .chars()
        .map(|ch| match ch {
            'ł' | 'Ł' => 'l',
            'đ' | 'Đ' => 'd',
            'ø' | 'Ø' => 'o',
            other => other,
        })
        .collect();
    whitespace()
        .replace_all(&mapped.to_lowercase(), " ")
        .trim()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_invisible_and_control_characters() {
        assert_eq!(
            clean_contact_text("Ali\u{200B}ce\u{202E} \u{0007}Smith\nNext", 100, false),
            "Alice Smith Next"
        );
        assert_eq!(
            clean_contact_text("a\r\n\r\n\r\n\r\nb  c", 100, true),
            "a\n\nb c"
        );
        assert_eq!(clean_contact_text("tag\u{E0041}ged", 100, false), "tagged");
        assert_eq!(clean_contact_text("😀😀😀", 3, false), "😀");
    }

    #[test]
    fn addresses_are_ascii_lowercased_and_checked() {
        assert_eq!(
            normalize_contact_address(" mailto:<Bob@Example.COM> ").as_deref(),
            Some("bob@example.com")
        );
        assert_eq!(
            normalize_contact_address("bob@\u{212A}.com").as_deref(),
            Some("bob@\u{212A}.com")
        );
        assert_eq!(normalize_contact_address("not an address"), None);
        assert_eq!(normalize_contact_address("a@b"), None);
    }

    #[test]
    fn folding_ignores_case_accents_and_width() {
        assert_eq!(fold_text("Maćka"), fold_text("MACKA"));
        assert_eq!(fold_text("ＭＡＣＩＥＫ  Łódź"), "maciek lodz");
        assert_ne!(fold_text("\u{0430}"), "a");
    }
}
