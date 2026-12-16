//! One-time codes in a verification or sign-in message: a short number ("482913", "482 913") or a letters-and-digits
//! token ("G-482913", "K7Q2XZ") close to words such as "verification code", "OTP", "your code is". Text without such
//! words yields nothing, so an ordinary message's numbers are never taken for a code.

/// How far after (and before, for "482913 is your code") the words a code may stand, in bytes.
const AFTER: usize = 60;
const BEFORE: usize = 40;
const MAX_CODES: usize = 3;

fn plausible(token: &str, before: &str, after: &str) -> bool {
    let core: String = token
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    let digits = core.chars().filter(char::is_ascii_digit).count();
    let sized = if digits == core.len() {
        (4..=8).contains(&core.len())
    } else {
        digits > 0 && (5..=10).contains(&core.len())
    };
    // A price, phone, URL part, address, time or decimal is not a code.
    let mut back = before.chars().rev();
    let (previous, earlier) = (back.next(), back.next());
    let mut ahead = after.chars();
    let (next, then) = (ahead.next(), ahead.next());
    let digit = |c: Option<char>| c.is_some_and(|c| c.is_ascii_digit());
    let any = |c: Option<char>, set: &str| c.is_some_and(|c| set.contains(c));
    sized
        && !any(previous, "$€£#+/=&?.:@_-")
        && !any(next, "/=&@_-")
        && !(any(next, ":., ") && digit(then))
        // Part of a longer number: "+1 555 123 4567".
        && !(previous == Some(' ') && digit(earlier))
}

/// The codes in `text` (the subject and the clean body), in order, at most three.
pub fn verification_codes(text: &str) -> Vec<String> {
    let keyword = regex!(
        r"(?i)\b(?:(?:verification|verify|confirmation|confirm|security|login|log[- ]in|sign[- ]?in|access|authentication|auth|one[- ]time|single[- ]use|2fa|mfa|two[- ]factor|temporary)\s+(?:code|pin|password|passcode)|verification|verify|otp|passcode|totp|your\s+(?:[\w-]+\s+){0,2}code|code\s+below|c[óo]digo|best[äa]tigungscode|verifizierungscode|sicherheitscode)\b|\bcode\s*(?:is\b|:)"
    );
    let candidate = regex!(r"\b(?:\d{3}[ -]\d{3}|[A-Z]{1,5}-\d{3,8}|[A-Z0-9]{4,10})\b");
    let near: Vec<(usize, usize)> = keyword
        .find_iter(text)
        .map(|m| (m.start(), m.end()))
        .collect();
    let mut codes: Vec<String> = Vec::new();
    if near.is_empty() {
        return codes;
    }
    for found in candidate.find_iter(text) {
        let (start, end) = (found.start(), found.end());
        let close = near.iter().any(|&(from, to)| {
            (to <= start && start - to <= AFTER) || (end <= from && from - end <= BEFORE)
        });
        if close
            && plausible(found.as_str(), &text[..start], &text[end..])
            && !codes.iter().any(|code| code == found.as_str())
        {
            codes.push(found.as_str().to_owned());
            if codes.len() == MAX_CODES {
                break;
            }
        }
    }
    codes
}

#[cfg(test)]
mod tests {
    use super::verification_codes;

    #[test]
    fn codes_of_realistic_verification_messages() {
        let cases = [
            (
                "Your verification code is 482913. It expires in 10 minutes.",
                vec!["482913"],
            ),
            (
                "482913 is your Instagram code. Don't share it.",
                vec!["482913"],
            ),
            (
                "G-482913 is your Google verification code.",
                vec!["G-482913"],
            ),
            ("Your one-time passcode: 482 913", vec!["482 913"]),
            (
                "Use code K7Q2XZ9 to sign in. Code: K7Q2XZ9",
                vec!["K7Q2XZ9"],
            ),
            ("Tu código de verificación es 7351", vec!["7351"]),
            (
                "Enter this OTP to log in\n\n 90210 \n\nIf this wasn't you, ignore it.",
                vec!["90210"],
            ),
        ];
        for (text, expected) in cases {
            assert_eq!(verification_codes(text), expected, "{text}");
        }
    }

    #[test]
    fn no_code_in_ordinary_mail_or_next_to_prices_times_and_links() {
        for text in [
            "Hi team, the code review moved to 2026-03-01 at 10:30 in room 4021. Call me at +1 555 123 4567.",
            "Invoice 2026-001: 1,234.50 EUR due in 30 days. Order #48291734.",
            "Thanks for your order! Your parcel 1Z999AA10123456784 ships tomorrow.",
            "Verify your email: https://example.com/verify?token=AB12CD34EF",
            "Your verification code costs $1234 and arrives at 10:30.",
        ] {
            assert!(
                verification_codes(text).is_empty(),
                "{text}: {:?}",
                verification_codes(text)
            );
        }
    }
}
