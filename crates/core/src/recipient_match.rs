//! Matching of what a person typed ("Maćka", "mama", "jan.kowalski@exmaple.com") against names, aliases and
//! addresses. Deliberately conservative: it only ever ranks suggestions, nothing here chooses a recipient.
//! Lengths count characters of folded (decomposed, mark-free) text, which matches JS UTF-16 counts for these words.

use serde::{Deserialize, Serialize};

use crate::contact_text::fold_text;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NameMatchKind {
    Exact,
    Word,
    Inflection,
    Prefix,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenMatch {
    Equal,
    Inflection,
    Prefix,
}

fn len(value: &str) -> usize {
    crate::js::utf16_len(value)
}

fn inflected(query: &str, stem: &str) -> bool {
    len(stem) >= 3 && query.starts_with(stem) && len(query) - len(stem) <= 3
}

/// How one folded query word relates to one folded name word, or `None` when it does not.
pub fn token_match(query: &str, word: &str) -> Option<TokenMatch> {
    if query.is_empty() || word.is_empty() {
        return None;
    }
    if query == word {
        return Some(TokenMatch::Equal);
    }
    // A longer form of the name: "jana" for "jan", "piotrowi" for "piotr".
    if len(query) >= 4 && inflected(query, word) {
        return Some(TokenMatch::Inflection);
    }
    // A name that ends in a vowel loses it when inflected: "kasie" for "kasia", "mamy" for "mama".
    if len(word) >= 4 && word.ends_with(['a', 'e', 'i', 'o', 'u', 'y']) {
        let stem = &word[..word.len() - 1];
        if len(query) >= 4 && inflected(query, stem) {
            return Some(TokenMatch::Inflection);
        }
    }
    // Names in -ek / -iek lose the "e" (and the "i" before "k") when inflected: "Marek" - "Marka", "Maciek" - "Macka".
    if len(word) >= 5 && word.ends_with("ek") {
        let mut stems = vec![format!("{}k", &word[..word.len() - 2])];
        if let Some(stem) = word.strip_suffix("iek") {
            stems.push(format!("{stem}k"));
        }
        if stems.iter().any(|stem| inflected(query, stem)) {
            return Some(TokenMatch::Inflection);
        }
    }
    // The start of a name that is being typed: "mac" for "maciek". Fewer than three letters says nothing.
    (len(query) >= 3 && word.starts_with(query)).then_some(TokenMatch::Prefix)
}

fn words(text: &str) -> Vec<&str> {
    regex!(r"[\s.,;:_-]+")
        .split(text)
        .filter(|w| !w.is_empty())
        .collect()
}

/// How well `text` (a display name or an alias) answers `query`: the whole text ("exact"), every query word found as
/// a word of the text ("word"), some only in an inflected form ("inflection") or only as the start of a word
/// ("prefix"). Every query word has to match a different word of the text.
pub fn name_match(query: &str, text: &str) -> Option<NameMatchKind> {
    let (q, t) = (fold_text(query), fold_text(text));
    if q.is_empty() || t.is_empty() {
        return None;
    }
    if q == t {
        return Some(NameMatchKind::Exact);
    }
    let mut free = words(&t);
    let mut result = NameMatchKind::Word;
    for query_word in words(&q) {
        let mut found: Option<(usize, TokenMatch)> = None;
        for (index, word) in free.iter().enumerate() {
            let Some(matched) = token_match(query_word, word) else {
                continue;
            };
            let better = match found {
                None => true,
                Some((_, kind)) => {
                    matched == TokenMatch::Equal
                        || (matched == TokenMatch::Inflection && kind == TokenMatch::Prefix)
                }
            };
            if better {
                found = Some((index, matched));
            }
            if matched == TokenMatch::Equal {
                break;
            }
        }
        let (index, kind) = found?;
        free.remove(index);
        match kind {
            TokenMatch::Prefix => result = NameMatchKind::Prefix,
            TokenMatch::Inflection if result != NameMatchKind::Prefix => {
                result = NameMatchKind::Inflection
            }
            _ => {}
        }
    }
    Some(result)
}

/// Edit distance between two strings (UTF-16 units, as the reference), or `max + 1` as soon as it is certain to
/// exceed `max`.
pub fn edit_distance(a: &str, b: &str, max: usize) -> usize {
    let a: Vec<u16> = a.encode_utf16().collect();
    let b: Vec<u16> = b.encode_utf16().collect();
    if a.len().abs_diff(b.len()) > max {
        return max + 1;
    }
    let mut previous: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut current = vec![i];
        let mut row_min = i;
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let value = (previous[j] + 1)
                .min(current[j - 1] + 1)
                .min(previous[j - 1] + cost);
            current.push(value);
            row_min = row_min.min(value);
        }
        if row_min > max {
            return max + 1;
        }
        previous = current;
    }
    previous[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_match_states_what_it_accepts() {
        assert_eq!(
            name_match("Maćka", "Maciek"),
            Some(NameMatchKind::Inflection)
        );
        assert_eq!(
            name_match("Jana Kowalskiego", "Jan Kowalski"),
            Some(NameMatchKind::Inflection)
        );
        assert_eq!(
            name_match("Kasię", "Kasia"),
            Some(NameMatchKind::Inflection)
        );
        assert_eq!(
            name_match("Kowalski", "Jan Kowalski"),
            Some(NameMatchKind::Word)
        );
        assert_eq!(
            name_match("jan kow", "Jan Kowalski"),
            Some(NameMatchKind::Prefix)
        );
        assert_eq!(name_match("Tomek", "Maciek"), None);
        assert_eq!(name_match("Anna", "Hanna"), None);
        assert_eq!(name_match("Jan Jan", "Jan Kowalski"), None);
        assert_eq!(
            name_match("JAN KOWALSKI", "Jan Kowalski"),
            Some(NameMatchKind::Exact)
        );
        assert_eq!(edit_distance("kitten", "sitting", 2), 3);
        assert_eq!(edit_distance("abc", "abd", 2), 1);
        assert_eq!(edit_distance("abc", "abcdef", 2), 3);
    }
}
