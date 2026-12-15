//! What a tool handler fails with. The reference threw `McpError`s (with a JSON-RPC code) and plain `Error`s; the
//! dispatcher turns either into the tool result (or protocol error) the reference sent.

use pmb_core::helpers::{InvalidArgumentError, InvalidEmailIdError, InvalidRecipientError};
use pmb_core::runtime_policy::PolicyError;
use pmb_index::IndexError;
use pmb_mail::MailError;
use pmb_mail::imap_errors::ErrorText;
use pmb_services::ServiceError;
use pmb_services::approval::{ApprovalError, ApprovalRefusal};

/// JSON-RPC error codes the reference used (`ErrorCode` of the MCP SDK).
pub mod code {
    pub const INVALID_REQUEST: i32 = -32600;
    pub const METHOD_NOT_FOUND: i32 = -32601;
    pub const INVALID_PARAMS: i32 = -32602;
    pub const INTERNAL_ERROR: i32 = -32603;
}

#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    /// `new McpError(code, message)`.
    #[error("{message}")]
    Mcp { code: i32, message: String },
    /// The reference's `InvalidArgumentError`: InvalidParams.
    #[error(transparent)]
    InvalidArgument(#[from] InvalidArgumentError),
    /// A recipient that is not an address; the dispatcher adds suggestions.
    #[error(transparent)]
    InvalidRecipient(#[from] InvalidRecipientError),
    #[error(transparent)]
    Mail(#[from] MailError),
    #[error(transparent)]
    Service(#[from] ServiceError),
    #[error(transparent)]
    Index(#[from] IndexError),
    #[error(transparent)]
    Policy(#[from] PolicyError),
    /// A plain `new Error(message)`.
    #[error("{0}")]
    Message(String),
}

pub type ToolResult<T = serde_json::Value> = Result<T, ToolError>;

impl ToolError {
    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::Mcp {
            code: code::INVALID_PARAMS,
            message: message.into(),
        }
    }

    pub fn invalid_request(message: impl Into<String>) -> Self {
        Self::Mcp {
            code: code::INVALID_REQUEST,
            message: message.into(),
        }
    }

    pub fn message(message: impl Into<String>) -> Self {
        Self::Message(message.into())
    }

    /// The error under a service error, so a Mail/InvalidArgument failure is classified as itself.
    fn flattened(&self) -> Flat<'_> {
        match self {
            Self::Mcp { code, message } => Flat::Mcp(*code, message),
            Self::InvalidArgument(error) => Flat::InvalidArgument(&error.0),
            Self::Mail(error) => mail_flat(error),
            Self::Service(ServiceError::InvalidArgument(error)) => Flat::InvalidArgument(&error.0),
            Self::Service(ServiceError::Mail(error)) => mail_flat(error),
            _ => Flat::Other,
        }
    }

    /// `fixableReason`: the message of an error that is the caller's to fix, or `None`.
    pub fn fixable_reason(&self) -> Option<String> {
        match self.flattened() {
            Flat::InvalidArgument(message) => Some(message.to_owned()),
            Flat::Mcp(code::INVALID_PARAMS, message) => Some(message.to_owned()),
            _ => None,
        }
    }

    /// The JSON-RPC code when this is an `McpError` (or an `InvalidArgumentError`, which the server maps to
    /// InvalidParams); `None` for a plain error.
    pub fn mcp_code(&self) -> Option<i32> {
        match self.flattened() {
            Flat::Mcp(code, _) => Some(code),
            Flat::InvalidArgument(_) => Some(code::INVALID_PARAMS),
            Flat::Other => None,
        }
    }

    pub fn as_mail(&self) -> Option<&MailError> {
        match self {
            Self::Mail(error) | Self::Service(ServiceError::Mail(error)) => Some(error),
            _ => None,
        }
    }
}

enum Flat<'a> {
    Mcp(i32, &'a str),
    InvalidArgument(&'a str),
    Other,
}

fn mail_flat(error: &MailError) -> Flat<'_> {
    if error.is_invalid_argument() {
        Flat::InvalidArgument(&error.message)
    } else {
        Flat::Other
    }
}

impl From<InvalidEmailIdError> for ToolError {
    fn from(error: InvalidEmailIdError) -> Self {
        Self::InvalidArgument(InvalidArgumentError(error.to_string()))
    }
}

impl From<ApprovalRefusal> for ToolError {
    fn from(error: ApprovalRefusal) -> Self {
        Self::invalid_request(error.to_string())
    }
}

impl From<ApprovalError> for ToolError {
    fn from(error: ApprovalError) -> Self {
        match error {
            ApprovalError::Refused(refusal) => refusal.into(),
            ApprovalError::InvalidArgument(error) => error.into(),
        }
    }
}

impl ErrorText for ToolError {
    fn error_text(&self) -> String {
        match self.as_mail() {
            Some(error) => error.error_text(),
            None => format!("{self} Error").to_lowercase(),
        }
    }
    fn error_message(&self) -> Option<&str> {
        match self.as_mail() {
            Some(error) => Some(&error.message),
            None => None,
        }
    }
    fn error_response_text(&self) -> Option<&str> {
        self.as_mail()
            .and_then(|error| error.response_text.as_deref())
    }
}

/// `describeAccountFailure`: why one account failed, in the server's words where it gave any.
pub fn describe_failure(error: &ToolError) -> String {
    match error.as_mail() {
        Some(mail) => {
            pmb_mail::imap_errors::describe_imap_error(mail).unwrap_or_else(|| mail.to_string())
        }
        None => error.to_string(),
    }
}
