//! Entities in the cleaned text. Precision over recall: every pattern needs either a distinctive shape or an
//! explicit cue word next to it, and dates must be valid calendar dates.

use chrono::{DateTime, Datelike, Duration, NaiveDate, Utc, Weekday};

use super::types::{Entity, EntityKind};

struct Found {
    entities: Vec<Entity>,
    /// URLs and e-mail addresses: digits inside them are never entities.
    blocked: Vec<(usize, usize)>,
}

impl Found {
    fn free(&self, start: usize, end: usize) -> bool {
        !self.entities.iter().any(|e| start < e.end && e.start < end)
            && !self.blocked.iter().any(|(s, e)| start < *e && *s < end)
    }

    fn add(
        &mut self,
        text: &str,
        kind: EntityKind,
        start: usize,
        end: usize,
        value: String,
    ) -> Option<&mut Entity> {
        if start >= end || !self.free(start, end) {
            return None;
        }
        self.entities.push(Entity {
            kind,
            value,
            text: text[start..end].to_owned(),
            start,
            end,
            currency: None,
            carrier: None,
            deadline: false,
        });
        self.entities.last_mut()
    }
}

fn char_before(text: &str, at: usize) -> Option<char> {
    text[..at].chars().next_back()
}

fn char_after(text: &str, at: usize) -> Option<char> {
    text[at..].chars().next()
}

/// Not glued to letters or digits on either side.
fn standalone(text: &str, start: usize, end: usize) -> bool {
    !char_before(text, start).is_some_and(char::is_alphanumeric)
        && !char_after(text, end).is_some_and(char::is_alphanumeric)
}

/// What the message says about itself besides its text; every field is optional.
#[derive(Debug, Clone, Copy, Default)]
pub struct EntityContext<'a> {
    /// Anchors relative and year-less dates; without it those are skipped.
    pub date: Option<DateTime<Utc>>,
    /// Content-Language header value.
    pub content_language: Option<&'a str>,
    /// Domain of the From address (a country domain names the local "$").
    pub sender_domain: Option<&'a str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DateOrder {
    DayFirst,
    MonthFirst,
    Unknown,
}

struct Context<'a> {
    anchor: Option<NaiveDate>,
    sender_domain: Option<&'a str>,
    order: DateOrder,
}

/// Spanish when its stopwords clearly outnumber English ones (cheap, enough to pick a date order).
fn looks_spanish(text: &str) -> bool {
    const ES: [&str; 24] = [
        "de", "la", "que", "el", "en", "los", "del", "las", "por", "con", "una", "para", "su",
        "al", "es", "lo", "como", "más", "pero", "sus", "tu", "usted", "gracias", "hola",
    ];
    const EN: [&str; 20] = [
        "the", "and", "to", "of", "in", "is", "you", "that", "for", "it", "on", "with", "your",
        "this", "are", "be", "have", "we", "our", "please",
    ];
    let (mut es, mut en) = (0usize, 0usize);
    for word in text
        .split(|c: char| !c.is_alphabetic())
        .filter(|w| !w.is_empty())
        .take(5_000)
    {
        let lower = word.to_lowercase();
        es += usize::from(ES.contains(&lower.as_str()));
        en += usize::from(EN.contains(&lower.as_str()));
    }
    es >= 5 && es > 2 * en
}

/// Day first for Spanish and most non-US mail; month first only when Content-Language says en-US.
fn date_order(
    text: &str,
    content_language: Option<&str>,
    sender_domain: Option<&str>,
) -> DateOrder {
    if let Some(language) = content_language.and_then(|l| l.split(',').next()) {
        let language = language.trim().to_ascii_lowercase();
        if language == "en-us" {
            return DateOrder::MonthFirst;
        }
        if language.starts_with("en-") || (!language.is_empty() && !language.starts_with("en")) {
            return DateOrder::DayFirst;
        }
    }
    let latin = sender_domain.is_some_and(|d| {
        regex!(r"(?i)\.(?:(?:com|gov|edu|org|net|mil)\.co|mx|cl|ar|uy|pe|ec|ve|bo|py|es)\.?$")
            .is_match(d)
    });
    if latin || looks_spanish(text) {
        DateOrder::DayFirst
    } else {
        DateOrder::Unknown
    }
}

/// Entities in `text`, ordered by position.
pub fn extract_entities(text: &str, context: &EntityContext<'_>) -> Vec<Entity> {
    let context = Context {
        anchor: context.date.map(|d| d.date_naive()),
        sender_domain: context.sender_domain,
        order: date_order(text, context.content_language, context.sender_domain),
    };
    let mut found = Found {
        entities: Vec::new(),
        blocked: regex!(r"(?i)\b(?:https?://|www\.|mailto:)\S+|\S+@\S+")
            .find_iter(text)
            .map(|m| (m.start(), m.end()))
            .collect(),
    };
    tracking_numbers(text, &mut found);
    reference_numbers(text, &mut found);
    amounts(text, &context, &mut found);
    dates(text, &context, &mut found);
    addresses(text, &mut found);
    phones(text, &mut found);
    found.entities.sort_by_key(|e| e.start);
    found.entities
}

fn carrier_named(text: &str) -> Option<&'static str> {
    let mut named: Vec<&'static str> = Vec::new();
    for m in regex!(r"(?i)\b(?:ups|fedex|usps|dhl)\b").find_iter(text) {
        let carrier = match m.as_str().to_ascii_lowercase().as_str() {
            "ups" => "ups",
            "fedex" => "fedex",
            "usps" => "usps",
            _ => "dhl",
        };
        if !named.contains(&carrier) {
            named.push(carrier);
        }
    }
    (named.len() == 1).then(|| named[0])
}

fn tracking_numbers(text: &str, found: &mut Found) {
    let shaped: [(&regex::Regex, &str); 4] = [
        (regex!(r"\b1Z[0-9A-Z]{16}\b"), "ups"),
        (
            regex!(r"\b9[2-5][0-9]{2}(?: ?[0-9]{4}){4} ?[0-9]{2}\b"),
            "usps",
        ),
        (regex!(r"\b[A-Z]{2}[0-9]{9}US\b"), "usps"),
        (regex!(r"\bJJD[0-9]{18}\b"), "dhl"),
    ];
    for (re, carrier) in shaped {
        for m in re.find_iter(text) {
            let value: String = m.as_str().chars().filter(|c| !c.is_whitespace()).collect();
            if let Some(e) = found.add(text, EntityKind::TrackingNumber, m.start(), m.end(), value)
            {
                e.carrier = Some(carrier.to_owned());
            }
        }
    }
    // Numbers that only a cue makes a tracking number: "Tracking number: 123456789012", "FedEx 123456789012".
    let cued = regex!(
        r"(?i)\b(?:tracking|track(?:ing)? (?:number|no\.?|#|id)|sendungsnummer|número de seguimiento|n[úu]mero de gu[íi]a|gu[íi]a|numéro de suivi|fedex|dhl)\b[^\n0-9]{0,25}?\b((?-i:[0-9A-Z]{8,30}))\b"
    );
    for caps in cued.captures_iter(text) {
        let (Some(all), Some(m)) = (caps.get(0), caps.get(1)) else {
            continue;
        };
        let value = m.as_str();
        if !value.chars().any(|c| c.is_ascii_digit())
            || value.chars().any(|c| c.is_ascii_lowercase())
        {
            continue;
        }
        let paragraph = paragraph_around(text, m.start());
        let digits = value.len();
        let all_digits = value.chars().all(|c| c.is_ascii_digit());
        let cue = all.as_str().to_ascii_lowercase();
        let carrier = if cue.starts_with("fedex") && all_digits && matches!(digits, 12 | 15 | 20) {
            Some("fedex")
        } else if cue.starts_with("dhl") && all_digits && digits == 10 {
            Some("dhl")
        } else if cue.starts_with("fedex") || cue.starts_with("dhl") {
            continue;
        } else {
            carrier_named(paragraph)
        };
        if let Some(e) = found.add(
            text,
            EntityKind::TrackingNumber,
            m.start(),
            m.end(),
            value.to_owned(),
        ) {
            e.carrier = carrier.map(str::to_owned);
        }
    }
}

fn paragraph_around(text: &str, at: usize) -> &str {
    let start = text[..at].rfind("\n\n").map_or(0, |i| i + 2);
    let end = text[at..].find("\n\n").map_or(text.len(), |i| at + i);
    &text[start..end]
}

fn reference_numbers(text: &str, found: &mut Found) {
    let re = regex!(
        r"(?i)\b(order|pedido|orden|commande|bestellung|invoice|receipt|factura|recibo|facture|rechnung|reference|referencia|ref|confirmation|confirmación|booking|reservation|reserva|ticket|case|radicado)\b\.?(?:\s+de\s+(?:pago|compra|pedido|reserva))?(\s*(?:number|num|no|nr|n[º°o]|id|code|número|numéro|nummer)\b\.?)?[ \t]*([:#])?[ \t]*#?[ \t]*((?-i:[A-Z0-9][A-Z0-9-]{2,30}[A-Z0-9]))\b"
    );
    for caps in re.captures_iter(text) {
        let (Some(key), Some(m)) = (caps.get(1), caps.get(4)) else {
            continue;
        };
        let value = m.as_str();
        let marked = caps.get(2).is_some()
            || caps.get(3).is_some()
            || text[key.end()..m.start()].contains('#');
        let digits = value.chars().filter(char::is_ascii_digit).count();
        if !marked || digits == 0 || digits * 2 < value.len() - value.matches('-').count() {
            continue;
        }
        let kind = match key.as_str().to_lowercase().as_str() {
            "order" | "pedido" | "orden" | "commande" | "bestellung" => EntityKind::OrderNumber,
            "invoice" | "receipt" | "factura" | "recibo" | "facture" | "rechnung" => {
                EntityKind::InvoiceNumber
            }
            _ => EntityKind::ReferenceNumber,
        };
        found.add(text, kind, m.start(), m.end(), value.to_owned());
    }
}

const NUMBER: &str =
    r"[0-9]{1,3}(?:[,.\x{A0}\x{202F} ][0-9]{3})+(?:[.,][0-9]{1,2})?|[0-9]+(?:[.,][0-9]{1,2})?";

fn currency_code(symbol: &str) -> Option<&'static str> {
    let upper = symbol.to_uppercase();
    Some(match upper.as_str() {
        "US$" | "USD$" | "USD" => "USD",
        "€" | "EUR" => "EUR",
        "£" | "GBP" => "GBP",
        "¥" | "JPY" => "JPY",
        "₹" | "INR" => "INR",
        "C$" | "CA$" | "CAD" => "CAD",
        "A$" | "AU$" | "AUD" => "AUD",
        "NZ$" | "NZD" => "NZD",
        "R$" | "BRL" => "BRL",
        "MX$" | "MXN$" | "MXN" => "MXN",
        "COL$" | "COP$" | "COP" => "COP",
        "CLP$" | "CLP" => "CLP",
        "AR$" | "ARS$" | "ARS" => "ARS",
        "UYU$" | "UYU" => "UYU",
        "CHF" => "CHF",
        "SEK" => "SEK",
        "NOK" => "NOK",
        "DKK" => "DKK",
        "PLN" | "ZŁ" => "PLN",
        "PESOS COLOMBIANOS" => "COP",
        "PESOS MEXICANOS" => "MXN",
        "PESOS CHILENOS" => "CLP",
        "PESOS ARGENTINOS" => "ARS",
        "PESOS URUGUAYOS" => "UYU",
        "DÓLARES ESTADOUNIDENSES" | "DÓLARES AMERICANOS" | "DOLARES AMERICANOS" | "US DOLLARS" => {
            "USD"
        }
        _ => return None,
    })
}

/// "1,234.5" / "1.234.567,89" / "1 234,50" → "1234.50". The last separator is the decimal one when 1–2 digits
/// follow it; a single separator followed by 3 digits groups thousands in every locale ("$ 120.000", "$1,500").
/// Mixed group separators, or a decimal separator equal to the group one ("1.234.56"), are not amounts.
fn normalize_amount(number: &str) -> Option<String> {
    let separators: Vec<(usize, char)> = number
        .char_indices()
        .filter(|(_, c)| !c.is_ascii_digit())
        .collect();
    let (groups, decimal) = match separators.split_last() {
        Some((&(at, c), rest)) if number.len() - at - c.len_utf8() <= 2 => (rest, Some((at, c))),
        _ => (separators.as_slice(), None),
    };
    if groups.windows(2).any(|w| w[0].1 != w[1].1)
        || decimal.is_some_and(|(_, d)| groups.first().is_some_and(|(_, g)| *g == d))
    {
        return None;
    }
    let (integer, decimals) = match decimal {
        Some((at, c)) => (&number[..at], Some(&number[at + c.len_utf8()..])),
        None => (number, None),
    };
    let integer: String = integer.chars().filter(char::is_ascii_digit).collect();
    let integer = integer.trim_start_matches('0');
    let integer = if integer.is_empty() { "0" } else { integer };
    Some(match decimals {
        Some(d) => format!("{integer}.{d:0<2}"),
        None => integer.to_owned(),
    })
}

fn marker_pattern() -> &'static str {
    r"(?i:pesos (?:colombianos|mexicanos|chilenos|argentinos|uruguayos)|d[óo]lares (?:estadounidenses|americanos)|us dollars)|\b(?:USD|COP|MXN|CLP|ARS|UYU|CAD|AUD|NZD)\b"
}

/// Which dollar a bare "$" means across the whole message: the one non-US dollar named by a code, a peso phrase
/// or the sender's country domain, when exactly one is. Never USD: a message that marks some prices "US$" and
/// others "$" means two currencies, and US mail without a marker stays unresolved too.
fn message_dollar(text: &str, sender_domain: Option<&str>) -> Option<&'static str> {
    static MARKER: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        // INFALLIBLE: constant pattern.
        regex::Regex::new(marker_pattern()).expect("valid constant regex")
    });
    let mut named: Vec<&'static str> = MARKER
        .find_iter(text)
        .filter_map(|m| currency_code(m.as_str()))
        .chain(
            regex!(r"(?i)\b(?:COL|COP|MXN?|CLP|ARS?|UYU|CA|NZ|AU|C|A)\$")
                .find_iter(text)
                .filter_map(|m| currency_code(m.as_str())),
        )
        .chain(sender_domain.and_then(domain_dollar))
        .filter(|code| *code != "USD")
        .collect();
    named.sort_unstable();
    named.dedup();
    (named.len() == 1).then(|| named[0])
}

fn domain_dollar(domain: &str) -> Option<&'static str> {
    let domain = domain.trim_end_matches('.').to_ascii_lowercase();
    // ".co" alone is a generic startup domain; only Colombia's second-level domains say Colombia.
    let colombia = [
        ".com.co", ".gov.co", ".edu.co", ".org.co", ".net.co", ".mil.co",
    ];
    if colombia.iter().any(|suffix| domain.ends_with(suffix)) {
        return Some("COP");
    }
    [
        (".mx", "MXN"),
        (".cl", "CLP"),
        (".ar", "ARS"),
        (".uy", "UYU"),
        (".ca", "CAD"),
        (".au", "AUD"),
        (".nz", "NZD"),
    ]
    .into_iter()
    .find(|(suffix, _)| domain.ends_with(suffix))
    .map(|(_, code)| code)
}

fn amounts(text: &str, context: &Context, found: &mut Found) {
    static PREFIX: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        // INFALLIBLE: constant pattern.
        regex::Regex::new(&format!(
            r"(US\$|USD\$|CA\$|AU\$|NZ\$|MXN?\$|COL\$|COP\$|CLP\$|ARS?\$|UYU\$|C\$|A\$|R\$|\$|€|£|¥|₹|\b(?:USD|EUR|GBP|CAD|AUD|NZD|BRL|MXN|COP|CLP|ARS|UYU|CHF|JPY|INR|SEK|NOK|DKK|PLN)\b)[ \x{{A0}}]?({NUMBER})"
        ))
        .expect("valid constant regex")
    });
    static SUFFIX: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        // INFALLIBLE: constant pattern.
        regex::Regex::new(&format!(
            r"({NUMBER})[ \x{{A0}}]?(€|£|zł|\b(?:USD|EUR|GBP|CAD|AUD|NZD|BRL|MXN|COP|CLP|ARS|UYU|CHF|JPY|INR|SEK|NOK|DKK|PLN)\b)"
        ))
        .expect("valid constant regex")
    });
    // A code or peso phrase right after a "$" amount ("$ 120.000 COP"), or a code right before ("COP $ 120.000").
    static AFTER: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        // INFALLIBLE: constant pattern.
        regex::Regex::new(&format!(r"^[ \x{{A0}}]?(?:{})", marker_pattern()))
            .expect("valid constant regex")
    });
    let message_dollar = message_dollar(text, context.sender_domain);
    for caps in PREFIX.captures_iter(text) {
        let (Some(all), Some(symbol), Some(number)) = (caps.get(0), caps.get(1), caps.get(2))
        else {
            continue;
        };
        if char_before(text, all.start()).is_some_and(char::is_alphanumeric)
            || char_after(text, all.end()).is_some_and(char::is_alphanumeric)
        {
            continue;
        }
        let Some(value) = normalize_amount(number.as_str()) else {
            continue;
        };
        let (mut start, mut end) = (all.start(), all.end());
        let code = if symbol.as_str() == "$" {
            let after = AFTER
                .find(&text[end..])
                .and_then(|m| currency_code(m.as_str().trim()).map(|c| (c, m.end())));
            let before = regex!(r"\b(USD|COP|MXN|CLP|ARS|UYU|CAD|AUD|NZD)[ \x{A0}]?$")
                .captures(&text[..start])
                .and_then(|c| c.get(1))
                .and_then(|m| currency_code(m.as_str()).map(|code| (code, m.start())));
            match (after, before) {
                (Some((code, len)), _) => {
                    end += len;
                    Some(code)
                }
                (None, Some((code, at))) => {
                    start = at;
                    Some(code)
                }
                (None, None) => message_dollar,
            }
        } else {
            currency_code(symbol.as_str())
        };
        if let Some(e) = found.add(text, EntityKind::Amount, start, end, value) {
            e.currency = code.map(str::to_owned);
        }
    }
    for caps in SUFFIX.captures_iter(text) {
        let (Some(all), Some(number), Some(symbol)) = (caps.get(0), caps.get(1), caps.get(2))
        else {
            continue;
        };
        if char_before(text, all.start())
            .is_some_and(|c| c.is_alphanumeric() || c == '.' || c == ',' || c == '$')
            || char_after(text, all.end()).is_some_and(char::is_alphanumeric)
        {
            continue;
        }
        let (Some(code), Some(value)) = (
            currency_code(symbol.as_str()),
            normalize_amount(number.as_str()),
        ) else {
            continue;
        };
        if let Some(e) = found.add(text, EntityKind::Amount, all.start(), all.end(), value) {
            e.currency = Some(code.to_owned());
        }
    }
}

fn month_number(name: &str) -> Option<u32> {
    let lower = name.trim_end_matches('.').to_lowercase();
    // Names that double as words ("may", "mar" = sea, "set"): only capitalized counts.
    const AMBIGUOUS: [&str; 25] = [
        "january",
        "jan",
        "february",
        "feb",
        "march",
        "mar",
        "april",
        "apr",
        "may",
        "june",
        "jun",
        "july",
        "jul",
        "august",
        "aug",
        "september",
        "sep",
        "sept",
        "october",
        "oct",
        "november",
        "nov",
        "december",
        "dec",
        "set",
    ];
    if AMBIGUOUS.contains(&lower.as_str()) && !name.starts_with(char::is_uppercase) {
        return None;
    }
    const MONTHS: [&[&str]; 12] = [
        &["january", "jan", "enero", "ene", "janvier", "januar", "jän"],
        &["february", "feb", "febrero", "février", "februar"],
        &["march", "mar", "marzo", "mars", "märz"],
        &["april", "apr", "abril", "abr", "avril"],
        &["may", "mayo", "mai"],
        &["june", "jun", "junio", "juin", "juni"],
        &["july", "jul", "julio", "juillet", "juli"],
        &["august", "aug", "agosto", "ago", "août"],
        &[
            "september",
            "sep",
            "sept",
            "septiembre",
            "setiembre",
            "set",
            "septembre",
        ],
        &["october", "oct", "octubre", "octobre", "oktober", "okt"],
        &["november", "nov", "noviembre", "novembre"],
        &[
            "december",
            "dec",
            "diciembre",
            "dic",
            "décembre",
            "dezember",
            "dez",
        ],
    ];
    MONTHS
        .iter()
        .position(|names| names.contains(&lower.as_str()))
        .and_then(|i| u32::try_from(i + 1).ok())
}

const MONTH_WORD: &str = r"[A-Za-zÀ-ÿ]{3,10}\.?";

/// Up to 40 bytes of the same line before `start`.
fn lead_in(text: &str, start: usize) -> &str {
    let line_start = text[..start].rfind('\n').map_or(0, |i| i + 1);
    let mut from = start.saturating_sub(40).max(line_start);
    while !text.is_char_boundary(from) {
        from += 1;
    }
    &text[from..start]
}

fn deadline_before(text: &str, start: usize) -> bool {
    regex!(
        r"(?i)(?:\b(?:due|by|before|until|till|no later than|deadline|expires?|expiring|expiry|ends?|valid (?:until|through|thru)|vence|vencimiento|fecha (?:límite|de vencimiento|de pago|de corte)|antes del?|hasta(?: el)?|a más tardar(?: el)?|plazo|avant le|jusqu'au|bis (?:zum )?|fällig)\b|\bdue date\b)[^\n.;!?]{0,14}$"
    )
    .is_match(lead_in(text, start))
}

/// The year making month/day closest to `anchor`.
fn nearest_year(month: u32, day: u32, anchor: NaiveDate) -> Option<NaiveDate> {
    [anchor.year() - 1, anchor.year(), anchor.year() + 1]
        .into_iter()
        .filter_map(|y| NaiveDate::from_ymd_opt(y, month, day))
        .min_by_key(|d| (*d - anchor).num_days().abs())
}

fn full_year(year: &str) -> Option<i32> {
    let y: i32 = year.parse().ok()?;
    Some(if year.len() == 2 { 2000 + y } else { y })
}

fn add_date(
    text: &str,
    found: &mut Found,
    start: usize,
    end: usize,
    date: Option<NaiveDate>,
    deadline: bool,
) {
    let Some(date) = date else { return };
    if !standalone(text, start, end) {
        return;
    }
    let deadline = deadline || deadline_before(text, start);
    if let Some(e) = found.add(
        text,
        EntityKind::Date,
        start,
        end,
        date.format("%Y-%m-%d").to_string(),
    ) {
        e.deadline = deadline;
    }
}

fn weekday_ahead(weekday: Weekday, anchor: NaiveDate, next: bool) -> NaiveDate {
    let ahead = (i64::from(weekday.num_days_from_monday())
        - i64::from(anchor.weekday().num_days_from_monday()))
    .rem_euclid(7);
    anchor + Duration::days(if ahead == 0 && next { 7 } else { ahead })
}

fn spanish_weekday(word: &str) -> Option<Weekday> {
    Some(match word.to_lowercase().as_str() {
        "lunes" => Weekday::Mon,
        "martes" => Weekday::Tue,
        "miércoles" | "miercoles" => Weekday::Wed,
        "jueves" => Weekday::Thu,
        "viernes" => Weekday::Fri,
        "sábado" | "sabado" => Weekday::Sat,
        "domingo" => Weekday::Sun,
        _ => return None,
    })
}

fn dates(text: &str, context: &Context, found: &mut Found) {
    let anchor = context.anchor;
    for caps in regex!(r"\b([0-9]{4})-([0-9]{2})-([0-9]{2})\b").captures_iter(text) {
        let (Some(all), Ok(y), Ok(m), Ok(d)) = (
            caps.get(0),
            caps[1].parse(),
            caps[2].parse(),
            caps[3].parse(),
        ) else {
            continue;
        };
        add_date(
            text,
            found,
            all.start(),
            all.end(),
            NaiveDate::from_ymd_opt(y, m, d),
            false,
        );
    }
    let resolve = |month: Option<u32>, day: &str, year: Option<&str>| -> Option<NaiveDate> {
        let month = month?;
        let day: u32 = day.parse().ok()?;
        match year {
            Some(y) => NaiveDate::from_ymd_opt(full_year(y)?, month, day),
            None => nearest_year(month, day, anchor?),
        }
    };
    // "December 20, 2026", "Dec 20", "Fri, Dec 20th".
    static MONTH_DAY: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        // INFALLIBLE: constant pattern.
        regex::Regex::new(&format!(
            r"\b({MONTH_WORD}) ([0-9]{{1,2}})(?:st|nd|rd|th)?\b(?:,? ([0-9]{{4}})\b)?"
        ))
        .expect("valid constant regex")
    });
    for caps in MONTH_DAY.captures_iter(text) {
        let Some(all) = caps.get(0) else { continue };
        let date = resolve(
            month_number(&caps[1]),
            &caps[2],
            caps.get(3).map(|m| m.as_str()),
        );
        add_date(text, found, all.start(), all.end(), date, false);
    }
    // "20 December 2026", "20 de diciembre de 2026", "20. Dezember 2026", "20 décembre".
    static DAY_MONTH: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        // INFALLIBLE: constant pattern.
        regex::Regex::new(&format!(
            r"\b([0-9]{{1,2}})(?:st|nd|rd|th|\.)? (?:de )?({MONTH_WORD})(?:,? (?:de |del )?([0-9]{{4}})\b)?"
        ))
        .expect("valid constant regex")
    });
    for caps in DAY_MONTH.captures_iter(text) {
        let Some(all) = caps.get(0) else { continue };
        let month_word = caps[2].trim_end_matches('.');
        let end = if caps.get(3).is_none() && caps[2].ends_with('.') {
            all.end() - 1
        } else {
            all.end()
        };
        let date = resolve(
            month_number(month_word),
            &caps[1],
            caps.get(3).map(|m| m.as_str()),
        );
        add_date(text, found, all.start(), end, date, false);
    }
    // "12/20", "20/12/2026", "05-01-2027": certain when one side is over 12; otherwise the message's locale
    // decides (day first for Spanish and most non-US mail, month first only for en-US), else skipped.
    for caps in regex!(r"\b([0-9]{1,2})([/-])([0-9]{1,2})(?:([/-])([0-9]{4}|[0-9]{2}))?\b")
        .captures_iter(text)
    {
        let Some(all) = caps.get(0) else { continue };
        let (Ok(a), Ok(b)) = (caps[1].parse::<u32>(), caps[3].parse::<u32>()) else {
            continue;
        };
        // "9-5" office hours and "3-4 days" are ranges; a dash date needs its year, written the same way.
        if &caps[2] == "-" && caps.get(4).is_none_or(|sep| sep.as_str() != "-") {
            continue;
        }
        if caps.get(4).is_some_and(|sep| sep.as_str() != &caps[2]) {
            continue;
        }
        let (month, day) = match (a > 12, b > 12, context.order) {
            (false, true, _) => (a, b),
            (true, false, _) => (b, a),
            (false, false, DateOrder::DayFirst) => (b, a),
            (false, false, DateOrder::MonthFirst) => (a, b),
            _ => continue,
        };
        // Without a year, "24/7" or "3/16 of an inch" are not dates: a cue must say so.
        if caps.get(5).is_none()
            && !deadline_before(text, all.start())
            && !regex!(
                r"(?i)\b(?:on|date|dated|delivery|arrives?|arriving|ships?|scheduled for|el|fecha|entrega|llega)\s*:?\s*$"
            )
            .is_match(lead_in(text, all.start()))
        {
            continue;
        }
        let date = resolve(
            Some(month),
            &day.to_string(),
            caps.get(5).map(|m| m.as_str()),
        );
        add_date(text, found, all.start(), all.end(), date, false);
    }
    // "20.12.2026" (day first, as written in German).
    for caps in regex!(r"\b([0-9]{1,2})\.([0-9]{1,2})\.([0-9]{4})\b").captures_iter(text) {
        let Some(all) = caps.get(0) else { continue };
        let date = resolve(caps[2].parse().ok(), &caps[1], Some(&caps[3]));
        add_date(text, found, all.start(), all.end(), date, false);
    }
    let Some(anchor) = anchor else { return };
    let relative = regex!(
        r"(?i)\b(by|due|before|until|till|on|this|next|expires|ends)\s+(?:(?:on|this|next)\s+)?(monday|tuesday|wednesday|thursday|friday|saturday|sunday|today|tomorrow|tonight)\b|\b(tomorrow)\b"
    );
    for caps in relative.captures_iter(text) {
        let Some(all) = caps.get(0) else { continue };
        let (cue, word) = match (caps.get(1), caps.get(2), caps.get(3)) {
            (Some(cue), Some(word), _) => (cue.as_str().to_lowercase(), word),
            (_, _, Some(word)) => (String::new(), word),
            _ => continue,
        };
        let next = all.as_str().to_lowercase().contains("next");
        let date = match word.as_str().to_lowercase().as_str() {
            "today" | "tonight" => Some(anchor),
            "tomorrow" => anchor.checked_add_signed(Duration::days(1)),
            day => day
                .parse::<Weekday>()
                .ok()
                .map(|weekday| weekday_ahead(weekday, anchor, next)),
        };
        let deadline = matches!(
            cue.as_str(),
            "by" | "due" | "before" | "until" | "till" | "expires" | "ends"
        );
        // The entity is the day word; "this"/"next" belong to it, other cues only qualify it.
        let start = if matches!(cue.as_str(), "this" | "next") {
            all.start()
        } else {
            word.start()
        };
        add_date(text, found, start, word.end(), date, deadline);
    }
    spanish_relative(text, anchor, found);
}

/// "el viernes", "antes del lunes", "el próximo martes", "hasta mañana", "vence hoy", "pasado mañana", "mañana".
fn spanish_relative(text: &str, anchor: NaiveDate, found: &mut Found) {
    let weekdays = regex!(
        r"(?i)\b(antes del|hasta el|vence el|a más tardar el|para el|el|este)\s+(próximo\s+)?(lunes|martes|miércoles|miercoles|jueves|viernes|sábado|sabado|domingo)\b"
    );
    for caps in weekdays.captures_iter(text) {
        let (Some(cue), Some(word)) = (caps.get(1), caps.get(3)) else {
            continue;
        };
        // "el lunes pasado" is last Monday.
        if regex!(r"(?i)^\s+pasado\b").is_match(&text[word.end()..]) {
            continue;
        }
        let Some(weekday) = spanish_weekday(word.as_str()) else {
            continue;
        };
        let next = caps.get(2).is_some();
        let cue = cue.as_str().to_lowercase();
        let deadline = matches!(
            cue.as_str(),
            "antes del" | "hasta el" | "vence el" | "a más tardar el"
        );
        let start = caps.get(2).map_or(word.start(), |m| m.start());
        add_date(
            text,
            found,
            start,
            word.end(),
            Some(weekday_ahead(weekday, anchor, next)),
            deadline,
        );
    }
    for caps in regex!(r"(?i)\b(?:(antes de|hasta|vence|para)\s+)?(pasado mañana|mañana|hoy)\b")
        .captures_iter(text)
    {
        let Some(word) = caps.get(2) else { continue };
        let lower = word.as_str().to_lowercase();
        let cue = caps.get(1).map(|c| c.as_str().to_lowercase());
        // "hoy" is everywhere ("hoy te contamos"): only with a cue. "mañana" is also "morning": "la/esta/cada mañana".
        if lower == "hoy" && cue.is_none() {
            continue;
        }
        if lower == "mañana"
            && cue.is_none()
            && regex!(r"(?i)\b(?:la|esta|cada|una|buena|toda|media|en|por|de)\s+$")
                .is_match(lead_in(text, word.start()))
        {
            continue;
        }
        let days = match lower.as_str() {
            "hoy" => 0,
            "mañana" => 1,
            _ => 2,
        };
        let deadline = matches!(cue.as_deref(), Some("antes de" | "hasta" | "vence"));
        add_date(
            text,
            found,
            word.start(),
            word.end(),
            Some(anchor + Duration::days(days)),
            deadline,
        );
    }
}

const US_STATES: [&str; 51] = [
    "AL", "AK", "AZ", "AR", "CA", "CO", "CT", "DE", "DC", "FL", "GA", "HI", "ID", "IL", "IN", "IA",
    "KS", "KY", "LA", "ME", "MD", "MA", "MI", "MN", "MS", "MO", "MT", "NE", "NV", "NH", "NJ", "NM",
    "NY", "NC", "ND", "OH", "OK", "OR", "PA", "RI", "SC", "SD", "TN", "TX", "UT", "VT", "VA", "WA",
    "WV", "WI", "WY",
];

/// US street addresses with city, state and ZIP; nothing else is shaped reliably enough.
fn addresses(text: &str, found: &mut Found) {
    let re = regex!(
        r"\b([0-9]{1,6} (?:[NSEW]\.? )?(?:[A-Z0-9][A-Za-z0-9'.-]* ){1,5}(?:Street|St|Avenue|Ave|Road|Rd|Boulevard|Blvd|Lane|Ln|Drive|Dr|Way|Court|Ct|Place|Pl|Parkway|Pkwy|Highway|Hwy|Terrace|Ter|Circle|Cir|Square|Sq)\.?(?:,? (?:Suite|Ste\.?|Apt\.?|Unit|#) ?[A-Za-z0-9-]+)?)[ \t]*(?:,[ \t]*|\n[ \t]*)([A-Z][A-Za-z.]+(?: [A-Z][A-Za-z.]+){0,3}),? ([A-Z]{2}) ([0-9]{5}(?:-[0-9]{4})?)\b"
    );
    for caps in re.captures_iter(text) {
        let Some(all) = caps.get(0) else { continue };
        if !US_STATES.contains(&&caps[3]) {
            continue;
        }
        let value = format!("{}, {}, {} {}", &caps[1], &caps[2], &caps[3], &caps[4]);
        found.add(text, EntityKind::Address, all.start(), all.end(), value);
    }
}

fn phones(text: &str, found: &mut Found) {
    let cue = regex!(
        r"(?i)(?:call|phone|tel|telephone|mobile|cell|fax|contact|text|sms|whatsapp|teléfono|téléfone|téléphone|telefon|llám|appel)[^\n]{0,20}$"
    );
    let candidates = regex!(
        r"\+[0-9]{1,3}(?:[ .-]?\(?[0-9]{1,4}\)?)(?:[ .-]?[0-9]{2,4}){1,4}|\([0-9]{3}\) ?[0-9]{3}[ .-][0-9]{4}|\b(?:1[ .-])?[0-9]{3}[ .-][0-9]{3}[ .-][0-9]{4}\b"
    );
    for m in candidates.find_iter(text) {
        let s = m.as_str();
        let digits: String = s.chars().filter(char::is_ascii_digit).collect();
        if !(8..=15).contains(&digits.len())
            || char_before(text, m.start())
                .is_some_and(|c| c.is_alphanumeric() || c == '+' || c == '/' || c == '.')
            || char_after(text, m.end()).is_some_and(|c| c.is_alphanumeric() || c == '/')
        {
            continue;
        }
        let distinct = s.starts_with('+') || s.starts_with('(');
        if !distinct && !cue.is_match(lead_in(text, m.start())) {
            continue;
        }
        let value = if s.starts_with('+') {
            format!("+{digits}")
        } else {
            digits
        };
        found.add(text, EntityKind::Phone, m.start(), m.end(), value);
    }
}
