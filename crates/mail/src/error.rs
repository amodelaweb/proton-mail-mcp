//! The one error type of this crate. It carries what the reference's errors carried (imapflow's `responseText` and
//! `code`, nodemailer's `responseCode` and `command`), because callers classify failures by those fields.

use std::fmt;

use pmb_core::helpers::{EMAIL_ID_INVALID_MESSAGE, InvalidArgumentError, InvalidEmailIdError};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// A plain `new Error(message)` of the reference.
    Failed,
    /// The reference's `InvalidArgumentError`: the caller's input is wrong.
    InvalidArgument,
    /// An email id that does not parse (`EMAIL_ID_INVALID_MESSAGE`).
    InvalidEmailId,
    /// An IMAP server answer or connection failure.
    Imap,
    /// An SMTP server answer or connection failure.
    Smtp,
    /// A file could not be read or written.
    Io,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailError {
    pub kind: ErrorKind,
    pub message: String,
    /// The server's own words for a NO/BAD answer (imapflow's `responseText`).
    pub response_text: Option<String>,
    /// A Node-style code: `NoConnection`, `ECONNREFUSED`, `EPROTO`, `EAUTH`, `EENVELOPE`...
    pub code: Option<String>,
    /// The SMTP reply code of a rejection.
    pub response_code: Option<u16>,
    /// The SMTP command that failed (`DATA`, `RCPT TO`...).
    pub command: Option<String>,
}

pub type Result<T, E = MailError> = std::result::Result<T, E>;

impl MailError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            response_text: None,
            code: None,
            response_code: None,
            command: None,
        }
    }

    /// `new Error(message)`.
    pub fn failed(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Failed, message)
    }

    pub fn invalid_argument(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidArgument, message)
    }

    pub fn imap(message: impl Into<String>, code: Option<&str>) -> Self {
        Self {
            code: code.map(str::to_owned),
            ..Self::new(ErrorKind::Imap, message)
        }
    }

    pub fn with_response_text(mut self, text: Option<String>) -> Self {
        self.response_text = text;
        self
    }

    /// The connection is gone (imapflow's `NoConnection`).
    pub fn no_connection() -> Self {
        Self::imap("Connection not available", Some("NoConnection"))
    }

    pub fn is_no_connection(&self) -> bool {
        self.code.as_deref() == Some("NoConnection")
    }

    pub fn is_invalid_argument(&self) -> bool {
        self.kind == ErrorKind::InvalidArgument
    }
}

impl fmt::Display for MailError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for MailError {}

impl From<InvalidArgumentError> for MailError {
    fn from(error: InvalidArgumentError) -> Self {
        Self::invalid_argument(error.0)
    }
}

impl From<InvalidEmailIdError> for MailError {
    fn from(_: InvalidEmailIdError) -> Self {
        Self::new(ErrorKind::InvalidEmailId, EMAIL_ID_INVALID_MESSAGE)
    }
}

impl From<std::io::Error> for MailError {
    fn from(error: std::io::Error) -> Self {
        let code = io_code(&error);
        Self {
            code: code.map(str::to_owned),
            ..Self::new(ErrorKind::Io, error.to_string())
        }
    }
}

/// The Node error code an I/O failure would have had, so the classification reads the same.
pub(crate) fn io_code(error: &std::io::Error) -> Option<&'static str> {
    use std::io::ErrorKind as K;
    Some(match error.kind() {
        K::ConnectionRefused => "ECONNREFUSED",
        K::ConnectionReset | K::ConnectionAborted => "ECONNRESET",
        K::TimedOut => "ETIMEDOUT",
        K::HostUnreachable | K::NetworkUnreachable => "EHOSTUNREACH",
        K::BrokenPipe => "EPIPE",
        K::NotFound => "ENOENT",
        K::AlreadyExists => "EEXIST",
        K::PermissionDenied => "EACCES",
        K::UnexpectedEof => "ECONNRESET",
        _ => return None,
    })
}
