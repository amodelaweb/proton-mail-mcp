//! How you write, worked out from your own sent mail: language, how you open and close, how long and how formal.
//! Everything is counted on this machine; the profile keeps short normalised patterns ("Hi {name},"), never whole
//! sentences or names, so it can be shown to a model as a hint for drafting.

use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::js::iso_string;

// Constant patterns that need lookaround (fancy-regex); a match error (backtrack limit) counts as no match.
macro_rules! fancy {
    ($pattern:expr) => {{
        static RE: std::sync::LazyLock<fancy_regex::Regex> =
            // INFALLIBLE: constant pattern, covered by the tests below.
            std::sync::LazyLock::new(|| {
                fancy_regex::Regex::new($pattern).expect("valid constant regex")
            });
        &*RE
    }};
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SentSample {
    pub to: Vec<String>,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Counted {
    pub text: String,
    pub count: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Formality {
    Formal,
    Informal,
    Mixed,
    Unknown,
}

impl Formality {
    fn as_str(self) -> &'static str {
        match self {
            Self::Formal => "formal",
            Self::Informal => "informal",
            Self::Mixed => "mixed",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StyleSummary {
    pub messages: u64,
    #[serde(default)]
    pub languages: Vec<Counted>,
    #[serde(default)]
    pub greetings: Vec<Counted>,
    #[serde(default)]
    pub closings: Vec<Counted>,
    pub formality: Formality,
    pub median_words: u64,
    pub emoji_rate: f64,
    pub exclamation_rate: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StyleProfile {
    pub generated_at: String,
    pub overall: StyleSummary,
    #[serde(default)]
    pub by_recipient: BTreeMap<String, StyleSummary>,
    #[serde(default)]
    pub by_domain: BTreeMap<String, StyleSummary>,
}

const GREETING: &str = r"(?i)^(hi|hello|hey|dear|good (?:morning|afternoon|evening)|cześć|dzień dobry|dobry wieczór|witam|szanown\p{L}*|hallo|guten (?:tag|morgen)|sehr geehrte\p{L}*|liebe\p{L}*|moin)(?![\p{L}])[^\n]{0,40}$";
const FREEMAIL: [&str; 15] = [
    "gmail.com",
    "outlook.com",
    "hotmail.com",
    "yahoo.com",
    "icloud.com",
    "proton.me",
    "protonmail.com",
    "pm.me",
    "wp.pl",
    "o2.pl",
    "onet.pl",
    "interia.pl",
    "gmx.de",
    "web.de",
    "gmx.net",
];

const STOPWORDS: [(&str, &[&str]); 3] = [
    (
        "en",
        &[
            "the", "and", "is", "to", "of", "you", "for", "with", "that", "this", "have", "please",
        ],
    ),
    (
        "pl",
        &[
            "w",
            "nie",
            "się",
            "na",
            "że",
            "do",
            "jest",
            "dla",
            "proszę",
            "dziękuję",
            "jak",
            "ale",
            "też",
            "oraz",
            "który",
        ],
    ),
    (
        "de",
        &[
            "und", "der", "die", "das", "nicht", "ich", "ist", "mit", "bitte", "danke", "für",
            "wir",
        ],
    ),
];

/// The languages `detect_language` can tell apart.
pub const STYLE_LANGUAGES: [&str; 3] = ["en", "pl", "de"];

fn own_lines(text: &str) -> Vec<String> {
    let own = regex!(r"\n(?:>|On .+ wrote:|W dniu .+ napisał|Am .+ schrieb|-----Original)")
        .split(text)
        .next()
        .unwrap_or(text);
    regex!(r"\r?\n")
        .split(own)
        .map(|line| line.trim().to_owned())
        .collect()
}

fn letter_words(text: &str) -> impl Iterator<Item = &str> {
    regex!(r"\p{L}+").find_iter(text).map(|m| m.as_str())
}

/// en, pl or de by common words (at least three of them), or `None` when it cannot tell.
pub fn detect_language(text: &str) -> Option<&'static str> {
    let lower = text.to_lowercase();
    let words: Vec<&str> = letter_words(&lower).collect();
    let mut best = None;
    let mut best_score = 2;
    for (language, list) in STOPWORDS {
        let score = words.iter().filter(|word| list.contains(word)).count();
        if score > best_score {
            best = Some(language);
            best_score = score;
        }
    }
    best
}

const GREETING_HEAD: &str = r"(?i)^(dear|hi|hello|hey|cześć|hallo|moin|witam|liebe\p{L}*|szanown\p{L}*|sehr geehrte\p{L}*|dzień dobry|dobry wieczór|guten (?:tag|morgen|abend)|good (?:morning|afternoon|evening))(?![\p{L}])(\s+[\p{Lu}][\p{L}'’-]*(?:\s+[\p{Lu}][\p{L}'’-]*)*)?\s*([,!:]?)";

// "Hi Pat," -> "Hi {name},": the capitalised words after the greeting are a name, and a name is not kept.
fn normalise_greeting(line: &str) -> Option<String> {
    let found = fancy!(GREETING_HEAD).captures(line).ok().flatten()?;
    let word = found.get(1).map_or("", |m| m.as_str());
    let name = if found.get(2).is_some() {
        " {name}"
    } else {
        ""
    };
    Some(format!(
        "{word}{name}{}",
        found.get(3).map_or("", |m| m.as_str())
    ))
}

const CLOSING_WORDS: &str = r"(?i)^(best(?: regards| wishes)?|kind regards|warm regards|regards|thanks|thank you|cheers|sincerely|pozdrawiam|z poważaniem|serdecznie|pozdrowienia|dzięki|dziękuję|z pozdrowieniami|mit freundlichen grüßen|viele grüße|beste grüße|freundliche grüße|grüße|lg)(?![\p{L}])";

// The closing word(s) of a line like "Best regards," or "Cheers, Dawid": only the word is kept, and only when the line
// is nothing more than that (plus at most a name). "Thanks Pat for the update" is a sentence, not a closing.
fn closing_head(line: &str) -> Option<String> {
    let line = line.trim();
    let found = fancy!(CLOSING_WORDS).find(line).ok().flatten()?;
    let rest = &line[found.end()..];
    regex!(r"^[\s,.!]*(?:[\p{Lu}][\p{L}'’-]*)?[\s,.!]*$")
        .is_match(rest)
        .then(|| found.as_str().to_owned())
}

fn is(pattern: &fancy_regex::Regex, text: &str) -> bool {
    pattern.is_match(text).unwrap_or(false)
}

fn top(counter: HashMap<String, u64>, n: usize) -> Vec<Counted> {
    let mut entries: Vec<(String, u64)> = counter.into_iter().collect();
    entries.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    entries
        .into_iter()
        .take(n)
        .map(|(text, count)| Counted { text, count })
        .collect()
}

fn rate(count: u64, n: u64) -> f64 {
    (count as f64 / n as f64 * 100.0).round() / 100.0
}

pub fn summarise(samples: &[&SentSample]) -> StyleSummary {
    let mut languages = HashMap::new();
    let mut greetings = HashMap::new();
    let mut closings = HashMap::new();
    let mut lengths = Vec::new();
    let (mut formal, mut informal, mut emoji, mut exclamations) = (0_u64, 0_u64, 0_u64, 0_u64);
    for sample in samples {
        let lines = own_lines(&sample.text);
        let body = lines.join("\n");
        if let Some(language) = detect_language(&body) {
            *languages.entry(language.to_owned()).or_insert(0) += 1;
        }
        if let Some(first) = lines
            .iter()
            .find(|line| !line.is_empty())
            .filter(|first| is(fancy!(GREETING), first))
        {
            if let Some(greeting) = normalise_greeting(first) {
                *greetings.entry(greeting).or_insert(0) += 1;
            }
            if is(
                fancy!(
                    r"(?i)^(dear|szanown|sehr geehrte|dzień dobry|witam|guten tag|good (?:morning|afternoon|evening))"
                ),
                first,
            ) {
                formal += 1;
            } else if is(
                fancy!(r"(?i)^(hi|hey|hello|cześć|hallo|moin)(?![\p{L}])"),
                first,
            ) {
                informal += 1;
            }
        }
        let non_empty: Vec<&String> = lines.iter().filter(|line| !line.is_empty()).collect();
        let tail = &non_empty[non_empty.len().saturating_sub(8)..];
        if let Some(closing) = tail.iter().find_map(|line| closing_head(line)) {
            *closings.entry(closing).or_insert(0) += 1;
        }
        lengths.push(letter_words(&body).count() as u64);
        if regex!(r"\p{Extended_Pictographic}").is_match(&body) {
            emoji += 1;
        }
        if body.contains('!') {
            exclamations += 1;
        }
    }
    lengths.sort_unstable();
    let n = (samples.len() as u64).max(1);
    let formality = if formal == 0 && informal == 0 {
        Formality::Unknown
    } else if formal > informal * 2 {
        Formality::Formal
    } else if informal > formal * 2 {
        Formality::Informal
    } else {
        Formality::Mixed
    };
    StyleSummary {
        messages: samples.len() as u64,
        languages: top(languages, 3),
        greetings: top(greetings, 3),
        closings: top(closings, 3),
        formality,
        median_words: lengths.get(lengths.len() / 2).copied().unwrap_or(0),
        emoji_rate: rate(emoji, n),
        exclamation_rate: rate(exclamations, n),
    }
}

/// Recipients are kept under a short hash, not their address: the profile does not list whom you write to.
pub fn recipient_key(address: &str) -> String {
    hex::encode(Sha256::digest(address.trim().to_lowercase().as_bytes()))[..16].to_owned()
}

fn domain_of(address: &str) -> String {
    address
        .split('@')
        .nth(1)
        .map(str::to_lowercase)
        .unwrap_or_default()
}

fn add_to<'a>(
    groups: &mut Vec<(String, Vec<&'a SentSample>)>,
    key: String,
    sample: &'a SentSample,
) {
    match groups.iter_mut().find(|(k, _)| *k == key) {
        Some((_, list)) => list.push(sample),
        None => groups.push((key, vec![sample])),
    }
}

pub fn build_profile(samples: &[SentSample], now: DateTime<Utc>) -> StyleProfile {
    // Insertion order is kept so ties break as in the reference (a stable sort over first appearance).
    let mut by_recipient: Vec<(String, Vec<&SentSample>)> = Vec::new();
    let mut by_domain: Vec<(String, Vec<&SentSample>)> = Vec::new();
    for sample in samples {
        for address in &sample.to {
            let lower = address.to_lowercase();
            add_to(&mut by_recipient, recipient_key(&lower), sample);
            let domain = domain_of(&lower);
            if !domain.is_empty() && !FREEMAIL.contains(&domain.as_str()) {
                add_to(&mut by_domain, domain, sample);
            }
        }
    }
    let pick = |mut groups: Vec<(String, Vec<&SentSample>)>, min: usize| {
        groups.retain(|(_, list)| list.len() >= min);
        groups.sort_by_key(|group| std::cmp::Reverse(group.1.len()));
        groups
            .into_iter()
            .take(25)
            .map(|(key, list)| (key, summarise(&list)))
            .collect()
    };
    StyleProfile {
        generated_at: iso_string(now),
        overall: summarise(&samples.iter().collect::<Vec<_>>()),
        by_recipient: pick(by_recipient, 2),
        by_domain: pick(by_domain, 3),
    }
}

fn language_name(code: &str) -> &str {
    match code {
        "en" => "English",
        "pl" => "Polish",
        "de" => "German",
        other => other,
    }
}

/// A few plain lines a model can follow when drafting for `recipient`.
pub fn style_hints(profile: &StyleProfile, recipient: Option<&str>) -> Vec<String> {
    let address = recipient.map(str::to_lowercase);
    let for_recipient = address
        .as_ref()
        .and_then(|a| profile.by_recipient.get(&recipient_key(a)));
    let for_domain = address
        .as_ref()
        .and_then(|a| profile.by_domain.get(&domain_of(a)));
    let (summary, scope) = match (for_recipient, for_domain) {
        (Some(summary), _) => (summary, format!("to {}", address.as_deref().unwrap_or(""))),
        (None, Some(summary)) => (
            summary,
            format!("to {}", domain_of(address.as_deref().unwrap_or(""))),
        ),
        _ => (&profile.overall, "in general".to_owned()),
    };
    let overall = std::ptr::eq(summary, &profile.overall);
    let mut lines = Vec::new();
    if let Some(language) = summary.languages.first() {
        let name = language_name(&language.text);
        lines.push(if overall {
            format!("You mostly write in {name}.")
        } else {
            format!("You write {scope} in {name}.")
        });
    }
    if let Some(greeting) = summary.greetings.first() {
        lines.push(format!("You open with \"{}\".", greeting.text));
    }
    if let Some(closing) = summary.closings.first() {
        lines.push(format!("You close with \"{}\".", closing.text));
    }
    if summary.formality != Formality::Unknown {
        lines.push(format!("Tone is {}.", summary.formality.as_str()));
    }
    if summary.median_words > 0 {
        let emoji = if summary.emoji_rate < 0.05 {
            ", without emoji"
        } else {
            ""
        };
        lines.push(format!(
            "A typical mail is about {} words{emoji}.",
            summary.median_words
        ));
    }
    lines
}

// Which language a greeting or closing word is in, so a Polish "Cześć {name}," never opens an English text.
fn phrase_language(language: &str) -> Option<&'static fancy_regex::Regex> {
    match language {
        "en" => Some(fancy!(
            r"(?i)^(hi|hello|hey|dear|good (?:morning|afternoon|evening)|best(?: regards| wishes)?|kind regards|warm regards|regards|thanks|thank you|cheers|sincerely)(?![\p{L}])"
        )),
        "pl" => Some(fancy!(
            r"(?i)^(cześć|dzień dobry|dobry wieczór|witam|szanown\p{L}*|pozdrawiam|z poważaniem|serdecznie|pozdrowienia|dzięki|dziękuję|z pozdrowieniami)(?![\p{L}])"
        )),
        "de" => Some(fancy!(
            r"(?i)^(hallo|guten (?:tag|morgen|abend)|sehr geehrte\p{L}*|liebe\p{L}*|moin|mit freundlichen grüßen|viele grüße|beste grüße|freundliche grüße|grüße|lg)(?![\p{L}])"
        )),
        _ => None,
    }
}

/// The greeting ("Hi {name},") and closing ("Best regards") you use with `recipient` in `language`: from what you
/// write to them, else to their domain, else in general. Only short patterns of the expected shape are taken, as the
/// file could have been edited by hand.
pub fn greeting_and_closing(
    profile: &StyleProfile,
    recipient: &str,
    language: &str,
) -> (Option<String>, Option<String>) {
    let address = recipient.to_lowercase();
    let summaries = [
        profile.by_recipient.get(&recipient_key(&address)),
        profile.by_domain.get(&domain_of(&address)),
        Some(&profile.overall),
    ];
    let Some(phrase) = phrase_language(language) else {
        return (None, None);
    };
    let pick = |list: fn(&StyleSummary) -> &Vec<Counted>, shape: &regex::Regex| {
        summaries.iter().flatten().find_map(|summary| {
            list(summary)
                .iter()
                .find(|entry| {
                    crate::js::utf16_len(&entry.text) <= 60
                        && shape.is_match(&entry.text)
                        && is(phrase, &entry.text)
                })
                .map(|entry| entry.text.clone())
        })
    };
    (
        pick(|s| &s.greetings, regex!(r"^[\p{L} ]+(?: \{name\})?[,!:]?$")),
        pick(|s| &s.closings, regex!(r"^[\p{L} ]+$")),
    )
}

/// Whether a text already opens with a greeting (its first line).
pub fn has_greeting(text: &str) -> bool {
    regex!(r"\r?\n")
        .split(text)
        .find(|line| !line.trim().is_empty())
        .is_some_and(|first| is(fancy!(GREETING_HEAD), first.trim()))
}

/// Whether a text ends with a closing (one of its last three lines).
pub fn has_closing(text: &str) -> bool {
    let lines: Vec<&str> = regex!(r"\r?\n")
        .split(text)
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    lines[lines.len().saturating_sub(3)..]
        .iter()
        .any(|line| closing_head(line).is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn polish(name: &str) -> SentSample {
        SentSample {
            to: vec!["pat@client.example".into()],
            text: format!(
                "Dzień dobry {name},\n\nDziękuję za wiadomość. Proszę o przesłanie umowy, to jest dla nas ważne i nie chcemy tego opóźniać.\n\nPozdrawiam\nDawid\n"
            ),
        }
    }

    fn english(name: &str) -> SentSample {
        SentSample {
            to: vec!["friend@gmail.com".into()],
            text: format!(
                "Hi {name},\n\nThanks for the note, I will send the file and you can check it with the team for sure!\n\nCheers\nDawid\n"
            ),
        }
    }

    fn sample(text: &str) -> SentSample {
        SentSample {
            to: vec!["a@x.example".into()],
            text: text.into(),
        }
    }

    fn texts(list: &[Counted]) -> Vec<String> {
        let mut out: Vec<String> = list.iter().map(|c| c.text.clone()).collect();
        out.sort();
        out
    }

    fn mixed() -> Vec<SentSample> {
        vec![
            polish("Pat"),
            polish("Anna"),
            polish("Marek"),
            english("Sam"),
            english("Lee"),
        ]
    }

    #[test]
    fn greeting_closing_language_and_tone_without_names() {
        let samples = mixed();
        let summary = summarise(&samples.iter().collect::<Vec<_>>());
        assert_eq!(summary.messages, 5);
        assert_eq!(summary.languages[0].text, "pl");
        assert_eq!(
            summary.greetings[0],
            Counted {
                text: "Dzień dobry {name},".into(),
                count: 3
            }
        );
        assert_eq!(texts(&summary.closings), ["Cheers", "Pozdrawiam"]);
        assert_eq!(summary.formality, Formality::Mixed);
        assert_eq!(summary.exclamation_rate, 0.4);
        let json = serde_json::to_string(&summary).unwrap();
        assert!(
            !regex::Regex::new("Pat|Anna|Marek|Sam|Lee")
                .unwrap()
                .is_match(&json)
        );
    }

    #[test]
    fn only_opening_and_closing_words_are_kept() {
        let samples = [
            sample("Dobry wieczór Pani Kowalska,\n\nTekst.\n\nPozdrawiam\nDawid\n"),
            sample("Hi Pat,\n\nThanks Pat for the update on the contract.\n"),
            sample("Hi Pat,\n\nOk.\n\nCheers, Dawid\n"),
        ];
        let summary = summarise(&samples.iter().collect::<Vec<_>>());
        assert_eq!(
            texts(&summary.greetings),
            ["Dobry wieczór {name},", "Hi {name},"]
        );
        assert_eq!(texts(&summary.closings), ["Cheers", "Pozdrawiam"]);
        let json = serde_json::to_string(&summary).unwrap();
        assert!(
            !regex::Regex::new(r"Kowalska|Pat\b|Dawid")
                .unwrap()
                .is_match(&json)
        );
    }

    #[test]
    fn hints_follow_the_recipient() {
        let profile = build_profile(&mixed(), "2026-10-22T10:00:00Z".parse().unwrap());
        assert!(
            profile
                .by_recipient
                .contains_key(&recipient_key("pat@client.example"))
        );
        assert!(
            !serde_json::to_string(&profile)
                .unwrap()
                .contains("pat@client.example")
        );
        assert!(profile.by_domain.contains_key("client.example"));
        assert!(!profile.by_domain.contains_key("gmail.com"));
        let for_pat = style_hints(&profile, Some("pat@client.example")).join(" ");
        assert!(
            for_pat.contains("in Polish")
                && for_pat.contains("Dzień dobry {name},")
                && for_pat.contains("Tone is formal"),
            "{for_pat}"
        );
        assert!(
            style_hints(&profile, Some("new@elsewhere.example"))[0]
                .contains("You mostly write in Polish")
        );
        assert!(style_hints(&build_profile(&[], Utc::now()), None).is_empty());
    }

    #[test]
    fn greeting_and_closing_follow_the_language() {
        let profile = build_profile(&mixed(), Utc::now());
        assert_eq!(
            greeting_and_closing(&profile, "pat@client.example", "pl"),
            (
                Some("Dzień dobry {name},".into()),
                Some("Pozdrawiam".into())
            )
        );
        assert_eq!(
            greeting_and_closing(&profile, "friend@gmail.com", "en"),
            (Some("Hi {name},".into()), Some("Cheers".into()))
        );
        assert!(has_greeting("\nHi Pat,\nText") && !has_greeting("Text"));
        assert!(
            has_closing("Text\n\nBest regards,\nDawid\n")
                && !has_closing("Thanks Pat for the update")
        );
    }
}
