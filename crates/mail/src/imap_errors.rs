//! How an IMAP or connection failure is recognised and put into words. Pure functions over the error, no connection
//! state. The reference sniffed the text of Node errors; the errors of this crate carry the same message, code and
//! server text (see `MailError`), so the same needles apply.

use crate::error::MailError;

/// Anything whose words can be classified: a `MailError`, or plain text (the reference accepted strings too).
pub trait ErrorText {
    fn error_text(&self) -> String;
    /// The `.message` of an Error, when this is one.
    fn error_message(&self) -> Option<&str> {
        None
    }
    fn error_response_text(&self) -> Option<&str> {
        None
    }
}

impl ErrorText for MailError {
    fn error_text(&self) -> String {
        let mut values = vec![self.message.as_str(), "Error"];
        values.extend(self.response_text.as_deref());
        values.extend(self.code.as_deref());
        values.join(" ").to_lowercase()
    }
    fn error_message(&self) -> Option<&str> {
        Some(&self.message)
    }
    fn error_response_text(&self) -> Option<&str> {
        self.response_text.as_deref()
    }
}

impl ErrorText for str {
    fn error_text(&self) -> String {
        self.to_lowercase()
    }
}

impl ErrorText for String {
    fn error_text(&self) -> String {
        self.to_lowercase()
    }
}

impl<T: ErrorText + ?Sized> ErrorText for &T {
    fn error_text(&self) -> String {
        (**self).error_text()
    }
    fn error_message(&self) -> Option<&str> {
        (**self).error_message()
    }
    fn error_response_text(&self) -> Option<&str> {
        (**self).error_response_text()
    }
}

fn matches_any(error: &(impl ErrorText + ?Sized), needles: &[&str]) -> bool {
    let haystack = error.error_text();
    !haystack.is_empty() && needles.iter().any(|needle| haystack.contains(needle))
}

/// A NO/BAD answer surfaced as the bare "Command failed"; the server's actual reason lives in the response text.
/// Both are given.
pub fn describe_imap_error(error: &(impl ErrorText + ?Sized)) -> Option<String> {
    let message = error.error_message().filter(|m| !m.is_empty())?;
    if let Some(text) = error.error_response_text().map(str::trim)
        && !text.is_empty()
        && !message.contains(text)
    {
        return Some(format!("{message}: {text}"));
    }
    Some(message.to_owned())
}

pub fn is_likely_authentication_error(error: &(impl ErrorText + ?Sized)) -> bool {
    matches_any(
        error,
        &[
            "auth",
            "login failed",
            "incorrect login credentials",
            "invalid credentials",
            "authentication failed",
            "no such user",
            "too many login attempts",
        ],
    )
}

/// A TLS handshake against a plaintext/STARTTLS-only port (a PROTONMAIL_*_SECURE/port mismatch: Bridge assigns
/// ports per install). Told apart so the caller can name the cause instead of a bare "connection failed".
pub fn is_likely_tls_mismatch_error(error: &(impl ErrorText + ?Sized)) -> bool {
    matches_any(
        error,
        &[
            "eproto",
            "wrong version number",
            "ssl routines",
            "wrong_version_number",
        ],
    )
}

/// A certificate that is not trusted: Bridge's own is self-signed, so a host reached by another name than localhost
/// fails this way until the certificate is pinned (PROTONMAIL_TLS_CA_FILE) or the host is listed.
pub fn is_likely_certificate_error(error: &(impl ErrorText + ?Sized)) -> bool {
    matches_any(
        error,
        &[
            "self-signed certificate",
            "self signed certificate",
            "depth_zero_self_signed_cert",
            "unable to verify the first certificate",
            "unable_to_verify_leaf_signature",
            "unable to get local issuer certificate",
            "certificate has expired",
            "err_tls_cert_altname_invalid",
            "does not match certificate",
        ],
    )
}

/// A command Bridge accepted and did not answer in time: the connection is up and Bridge is slow, which "could not
/// connect" would misreport (ADR-032).
pub fn is_likely_command_timeout(error: &(impl ErrorText + ?Sized)) -> bool {
    matches_any(error, &["socket timeout"])
}

/// "Bridge isn't running / wrong host-port", so the caller can point the user at Bridge.
pub fn is_likely_connection_error(error: &(impl ErrorText + ?Sized)) -> bool {
    matches_any(
        error,
        &[
            "econnrefused",
            "enotfound",
            "etimedout",
            "ehostunreach",
            "econnreset",
            "connect etimedout",
            "connection closed",
            "connection timed out",
            "timed out while connecting",
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorKind;

    #[test]
    fn authentication_and_connection_errors_are_classified() {
        let auth = MailError::imap("Authentication failed", None)
            .with_response_text(Some("Invalid credentials".into()));
        assert!(is_likely_authentication_error(&auth));
        assert!(!is_likely_connection_error(&auth));
        let refused = MailError::imap("connect ECONNREFUSED 127.0.0.1:1143", Some("ECONNREFUSED"));
        assert!(is_likely_connection_error(&refused));
        assert!(!is_likely_authentication_error(&refused));
        assert!(is_likely_authentication_error("LOGIN failed"));
        assert!(!is_likely_connection_error(""));
    }

    #[test]
    fn describe_imap_error_recovers_the_response_text() {
        let error = MailError::imap("Command failed", None)
            .with_response_text(Some("  a reserved name  ".into()));
        assert_eq!(
            describe_imap_error(&error).as_deref(),
            Some("Command failed: a reserved name")
        );
        let already =
            MailError::imap("Command failed: x", None).with_response_text(Some("x".into()));
        assert_eq!(
            describe_imap_error(&already).as_deref(),
            Some("Command failed: x")
        );
        let plain = MailError::new(ErrorKind::Failed, "boom");
        assert_eq!(describe_imap_error(&plain).as_deref(), Some("boom"));
        assert_eq!(describe_imap_error("text"), None);
        assert_eq!(describe_imap_error(&MailError::failed("")), None);
    }

    #[test]
    fn tls_and_certificate_errors_are_classified() {
        let mismatch = MailError::imap(
            "received corrupt message: wrong version number",
            Some("EPROTO"),
        );
        assert!(is_likely_tls_mismatch_error(&mismatch));
        assert!(is_likely_certificate_error(
            "self-signed certificate in chain"
        ));
        assert!(!is_likely_certificate_error(&mismatch));
    }
}
