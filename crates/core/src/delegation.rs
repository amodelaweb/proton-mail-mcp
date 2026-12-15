//! Scoped delegation: the rules that decide whether a grant covers a call. A grant is a narrow, expiring permission the
//! person creates with the CLI at a terminal; no MCP tool can create or widen one. That holds against a model that has
//! only MCP tools, not against one that can also write files or run a shell (it can write grants.json itself): the
//! store is not signed. Everything here is pure, so the same rules serve the gate, the claim, the store and the CLI.

use crate::types::DelegationMode;

/// The only tools a grant can cover: the ones that send mail to a recipient the person can name in advance.
pub const GRANTABLE_TOOLS: [&str; 6] = [
    "send_email",
    "reply_to_email",
    "reply_all_email",
    "forward_email",
    "send_draft",
    "schedule_draft",
];

pub fn is_grantable_tool(name: &str) -> bool {
    GRANTABLE_TOOLS.contains(&name)
}

pub const MAX_GRANT_USES: u32 = 50;
pub const MAX_GRANT_DAYS: u32 = 30;
pub const MAX_GRANT_RECIPIENTS: usize = 50;
pub const MAX_GRANT_NOTE_CHARS: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{name} must be one of: off, on (got \"{raw}\").")]
pub struct DelegationEnvError {
    pub name: String,
    pub raw: String,
}

/// The delegation mode from the value of environment variable `name`.
pub fn parse_delegation_env(
    name: &str,
    value: Option<&str>,
) -> Result<DelegationMode, DelegationEnvError> {
    let raw = value.unwrap_or("").trim().to_lowercase();
    // An unfilled "${user_config.delegation}" from a host that did not substitute it is "not set", not a typo.
    match raw.as_str() {
        "" | "off" => Ok(DelegationMode::Off),
        _ if raw.starts_with("${") => Ok(DelegationMode::Off),
        "on" => Ok(DelegationMode::On),
        _ => Err(DelegationEnvError {
            name: name.to_owned(),
            raw,
        }),
    }
}

const LABEL: &str = "[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?";

fn is_printable_ascii(value: &str) -> bool {
    value.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

// Only A-Z are folded: `to_lowercase` would turn the Kelvin sign (U+212A) into "k", the look-alike trick the exact
// comparison below must not fall for (non-ASCII is refused before this anyway).
fn ascii_address(value: &str) -> Option<String> {
    if !is_printable_ascii(value) {
        return None;
    }
    let text = value.to_ascii_lowercase();
    let address = regex!(&format!(
        r"^[a-z0-9.!#$%&'*+/=?^_`{{|}}~-]+@({LABEL}(?:\.{LABEL})+)$"
    ));
    (text.len() <= 254 && address.is_match(&text)).then_some(text)
}

/// The bare, ASCII-lowercased address of one recipient ("Name <a@b.example>" or "a@b.example"); `None` when it cannot
/// be read exactly. The display name is ignored; what counts is the one address between the angle brackets.
pub fn normalize_recipient(value: &str) -> Option<String> {
    let text = value.trim();
    let named = regex!(r"^[^<>]*<([^<>]+)>$").captures(text);
    let inner = named
        .as_ref()
        .and_then(|c| c.get(1))
        .map_or(text, |m| m.as_str());
    ascii_address(inner.trim())
}

/// A pattern a grant may hold: an exact address, or "@domain" for every address at exactly that domain.
pub fn normalize_recipient_pattern(value: &str) -> Option<String> {
    let text = value.trim();
    if let Some(domain) = text.strip_prefix('@') {
        if !is_printable_ascii(text) {
            return None;
        }
        let domain = domain.to_ascii_lowercase();
        let pattern = regex!(&format!(r"^{LABEL}(?:\.{LABEL})+$"));
        return (domain.len() <= 253 && pattern.is_match(&domain)).then(|| format!("@{domain}"));
    }
    // "*" is legal in an address, but in a pattern it only ever means someone hoped for a wildcard: there are none.
    if text.contains('*') {
        None
    } else {
        ascii_address(text)
    }
}

/// Whether every recipient of a call is an exact match of a pattern. No recipient, or one that cannot be read, is
/// never covered.
pub fn recipients_covered<S: AsRef<str>>(patterns: &[String], recipients: &[S]) -> bool {
    if recipients.is_empty() {
        return false;
    }
    recipients.iter().all(|recipient| {
        normalize_recipient(recipient.as_ref()).is_some_and(|address| {
            let domain = &address[address.rfind('@').unwrap_or(0)..];
            patterns.iter().any(|p| *p == address || p == domain)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recipients_are_exact_ascii_lowercased_addresses() {
        assert_eq!(
            normalize_recipient("Bob@Example.COM").as_deref(),
            Some("bob@example.com")
        );
        assert_eq!(
            normalize_recipient("Bob Smith <Bob@Example.com>").as_deref(),
            Some("bob@example.com")
        );
        assert_eq!(
            normalize_recipient("\"evil@attacker.example\" <bob@example.com>").as_deref(),
            Some("bob@example.com")
        );
        assert_eq!(
            normalize_recipient("bob+tag@example.com").as_deref(),
            Some("bob+tag@example.com")
        );
        assert_eq!(
            normalize_recipient("  bob@example.com\n").as_deref(),
            Some("bob@example.com")
        );
        for bad in [
            "",
            "bob",
            "bob@",
            "@example.com",
            "bob@example",
            "bob @example.com",
            "bob@example.com\u{0}",
            "bob@exa\u{200b}mple.com",
            "bob@exam\nple.com",
            "bob@example.com\n.evil",
            "<>",
            "<a@b.co><c@d.co>",
        ] {
            assert_eq!(normalize_recipient(bad), None, "{bad:?}");
        }
        for lookalike in [
            "bоb@example.com",
            "ｂob@example.com",
            "bob@exаmple.com",
            "bob@bücher.example",
            "bob@exampl\u{212a}.com",
            "bo\u{212a}@example.com",
        ] {
            assert_eq!(normalize_recipient(lookalike), None, "{lookalike}");
        }
        assert_eq!(
            normalize_recipient_pattern("@Example.COM").as_deref(),
            Some("@example.com")
        );
        assert_eq!(normalize_recipient_pattern("@example.com\u{212a}"), None);
        assert_eq!(normalize_recipient_pattern("*@example.com"), None);
        for bad in [
            "@com",
            "@",
            "@*.example.com",
            "Bob <bob@example.com>",
            "bob",
            "@exa mple.com",
            "",
        ] {
            assert_eq!(normalize_recipient_pattern(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_call_is_covered_only_when_every_recipient_matches() {
        let patterns = vec!["bob@example.com".to_owned(), "@acme.org".to_owned()];
        assert!(recipients_covered(&patterns, &["Bob@Example.com"]));
        assert!(recipients_covered(
            &patterns,
            &["bob@example.com", "anyone@acme.org"]
        ));
        assert!(!recipients_covered(
            &patterns,
            &["bob@example.com", "eve@example.com"]
        ));
        assert!(!recipients_covered(&patterns, &["anyone@sub.acme.org"]));
        assert!(!recipients_covered(&patterns, &["anyone@notacme.org"]));
        assert!(!recipients_covered(&patterns, &["bob+tag@example.com"]));
        assert!(!recipients_covered::<&str>(&patterns, &[]));
        assert!(!recipients_covered(
            &patterns,
            &["bob@example.com", "not an address"]
        ));
        assert!(!recipients_covered(
            &patterns,
            &["bob@example.com", "bo\u{212a}@example.com"]
        ));
    }

    #[test]
    fn grantable_tools_and_env() {
        assert_eq!(
            GRANTABLE_TOOLS,
            [
                "send_email",
                "reply_to_email",
                "reply_all_email",
                "forward_email",
                "send_draft",
                "schedule_draft"
            ]
        );
        assert!(is_grantable_tool("send_draft") && !is_grantable_tool("move_email"));
        assert_eq!(parse_delegation_env("X", None), Ok(DelegationMode::Off));
        assert_eq!(
            parse_delegation_env("X", Some("${user_config.delegation}")),
            Ok(DelegationMode::Off)
        );
        assert_eq!(
            parse_delegation_env("X", Some(" ON ")),
            Ok(DelegationMode::On)
        );
        assert_eq!(
            parse_delegation_env("PROTONMAIL_DELEGATION", Some("Yes"))
                .unwrap_err()
                .to_string(),
            "PROTONMAIL_DELEGATION must be one of: off, on (got \"yes\")."
        );
    }
}
