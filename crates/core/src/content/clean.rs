//! Text-level cleaning shared by HTML and plain-text bodies: quoted reply history, signatures, footers and
//! leading "view in browser" lines.

/// The meaningful text of a plain-text body.
pub fn clean_text_body(text: &str) -> String {
    finish(&strip_history(text, true))
}

fn reply_header() -> &'static regex::Regex {
    // "On Tue, 3 Dec 2026, Ana <a@x> wrote:" and its common translations.
    regex!(
        r"(?i)^\s*(?:on|le|am|el|il|op|em)\s.{4,300}?(?:wrote|a écrit|escribió|ha scritto|escreveu|(?:schrieb|schreef)[^\n]{0,160}?)\s*:\s*$"
    )
}

fn reply_header_start() -> &'static regex::Regex {
    regex!(r"(?i)^\s*(?:on|le|am|el|il|op|em)\s.{4,200}$")
}

fn reply_header_end() -> &'static regex::Regex {
    regex!(
        r"(?i)(?:wrote|a écrit|escribió|ha scritto|escreveu|(?:schrieb|schreef)[^\n]{0,160}?)\s*:\s*$"
    )
}

fn original_message() -> &'static regex::Regex {
    regex!(
        r"(?i)^\s*-{2,}\s*(?:original message|mensaje original|message d'origine|ursprüngliche nachricht|messaggio originale|oorspronkelijk bericht)\s*-{2,}\s*$"
    )
}

fn forwarded_marker() -> &'static regex::Regex {
    regex!(
        r"(?i)^\s*-{2,}\s*(?:forwarded message|begin forwarded message|mensaje reenviado|message transféré|weitergeleitete nachricht)|^\s*begin forwarded message:"
    )
}

fn from_line() -> &'static regex::Regex {
    regex!(r"(?i)^\s*\*?(?:from|de|von|van|da)\s*:\*?\s+\S")
}

fn sent_line() -> &'static regex::Regex {
    regex!(r"(?i)^\s*\*?(?:sent|date|enviado|envoyé|gesendet|datum|fecha|inviato)\s*:\*?\s+\S")
}

fn mobile_signature() -> &'static regex::Regex {
    regex!(
        r"(?i)^\s*(?:sent from my (?:iphone|ipad|android|mobile|phone|samsung|galaxy)|get outlook for (?:ios|android)|sent from (?:mail|outlook) for)\b.*$"
    )
}

/// Text with quoted history cut and the signature removed. `plain`: also drop `>`-quoted lines (HTML bodies keep
/// a literal `>` at line start, it is not a quote marker there).
pub(crate) fn strip_history(text: &str, plain: bool) -> String {
    let text = text.replace("\r\n", "\n");
    let lines: Vec<&str> = text.split('\n').collect();
    let mut kept: Vec<&str> = Vec::with_capacity(lines.len());
    for (i, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if original_message().is_match(line) || reply_header().is_match(line) {
            break;
        }
        if reply_header_start().is_match(line)
            && !reply_header_end().is_match(line)
            && lines
                .get(i + 1)
                .is_some_and(|next| next.len() < 200 && reply_header_end().is_match(next))
        {
            break;
        }
        if from_line().is_match(line)
            && lines[i + 1..]
                .iter()
                .take(4)
                .any(|l| sent_line().is_match(l))
            && !lines[i.saturating_sub(3)..i]
                .iter()
                .any(|l| forwarded_marker().is_match(l))
        {
            // Outlook's "____" rule above the header goes with it.
            while kept.last().is_some_and(|l| {
                let t = l.trim();
                t.is_empty() || (t.len() >= 8 && t.chars().all(|c| c == '_' || c == '-'))
            }) {
                kept.pop();
            }
            break;
        }
        if trimmed == "--" || *line == "-- " {
            break;
        }
        if plain && trimmed.starts_with('>') {
            continue;
        }
        if mobile_signature().is_match(line) {
            continue;
        }
        kept.push(line);
    }
    kept.join("\n")
}

fn footer_marker() -> &'static regex::Regex {
    regex!(
        r"(?i)unsubscribe|opt[ -]out|manage (?:your )?(?:email |subscription |notification )?(?:preferences|settings|subscriptions)|update your (?:email )?preferences|email preferences|you (?:are )?receiv(?:ed|ing) this (?:e-?mail|message|newsletter)|this (?:e-?mail|message) was sent (?:to|by)|was sent to \S+@|all rights reserved|©|\(c\) (?:19|20)\d\d|privacy policy|terms of (?:service|use)|no longer wish to receive|\bde baja\b|cancelar (?:la )?suscripción|se désabonner|désinscri|abmelden|abbestellen"
    )
}

fn social_line() -> &'static regex::Regex {
    regex!(
        r"(?i)^(?:(?:facebook|twitter|x|instagram|linkedin|youtube|tiktok|pinterest|follow us)\b[\s|·•,/]*)+$"
    )
}

fn address_line() -> &'static regex::Regex {
    regex!(r"\b\d{1,6}\s+\S.*,\s*[A-Z]{2}\s+\d{5}(?:-\d{4})?\b|\bP\.?O\.? Box \d+")
}

fn view_in_browser() -> &'static regex::Regex {
    regex!(
        r"(?i)^(?:having trouble viewing|can'?t see (?:this|the images)|is this email not displaying|view (?:this )?(?:e-?mail |it |message )?(?:in|on|as a) (?:your )?(?:web ?)?(?:browser|online|web ?page)|view (?:it )?online|view (?:the )?web version|ver en (?:el )?navegador|voir (?:la )?version en ligne|im browser (?:ansehen|anzeigen))"
    )
}

fn footer_like(paragraph: &str) -> bool {
    let words = paragraph.split_whitespace().count();
    footer_marker().is_match(paragraph)
        || (words <= 12 && social_line().is_match(paragraph.trim()))
        || (words <= 25 && address_line().is_match(paragraph))
}

/// Zero-width and invisible filler (preheader padding), white space normalized, paragraphs separated by one blank
/// line, trailing footer paragraphs and leading "view in browser" paragraphs removed.
pub(crate) fn finish(text: &str) -> String {
    let text: String = text
        .chars()
        .filter(|c| {
            !matches!(
                c,
                '\u{200B}'
                    ..='\u{200D}' | '\u{2060}' | '\u{FEFF}' | '\u{034F}' | '\u{00AD}' | '\u{180E}'
            )
        })
        .map(|c| if c == '\u{A0}' { ' ' } else { c })
        .collect();
    let mut paragraphs: Vec<String> = Vec::new();
    let mut current: Vec<String> = Vec::new();
    for line in text.split('\n') {
        let line = regex!(r"[ \t\x0B\x0C\r]+").replace_all(line.trim(), " ");
        if line.is_empty() {
            if !current.is_empty() {
                paragraphs.push(current.join("\n"));
                current.clear();
            }
        } else {
            current.push(line.into_owned());
        }
    }
    if !current.is_empty() {
        paragraphs.push(current.join("\n"));
    }
    while paragraphs
        .first()
        .is_some_and(|p| view_in_browser().is_match(p))
    {
        paragraphs.remove(0);
    }
    // Trailing run of footer-like paragraphs, with at least one real footer marker in it, and never the first
    // paragraph (a one-paragraph notice about unsubscribing is the content).
    let mut cut = paragraphs.len();
    while cut > 1 && footer_like(&paragraphs[cut - 1]) {
        cut -= 1;
    }
    if paragraphs[cut..]
        .iter()
        .any(|p| footer_marker().is_match(p))
    {
        paragraphs.truncate(cut);
    }
    paragraphs.join("\n\n")
}
