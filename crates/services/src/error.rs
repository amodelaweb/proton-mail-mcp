//! The error every service returns. Display text is the reference's message.

use pmb_core::account_identity::AccountIdentityError;
use pmb_core::corrupt_store::StoreLoadError;
use pmb_core::file_lock::FileLockError;
use pmb_core::helpers::InvalidArgumentError;
use pmb_core::regular_file::RegularFileError;
use pmb_core::runtime_policy::PolicyError;
use pmb_index::IndexError;
use pmb_mail::MailError;

#[derive(Debug, thiserror::Error)]
pub enum ServiceError {
    /// A bad tool argument; the server maps it to InvalidParams.
    #[error(transparent)]
    InvalidArgument(#[from] InvalidArgumentError),
    /// A plain `new Error(message)` in the reference.
    #[error("{0}")]
    Message(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Read(#[from] RegularFileError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Lock(#[from] FileLockError),
    #[error(transparent)]
    Identity(#[from] AccountIdentityError),
    #[error(transparent)]
    Store(#[from] StoreLoadError),
    /// Refused by the runtime policy (read-only, sending disabled...).
    #[error(transparent)]
    Policy(#[from] PolicyError),
    #[error(transparent)]
    Mail(#[from] MailError),
    #[error(transparent)]
    Index(#[from] IndexError),
}

impl ServiceError {
    pub fn message(text: impl Into<String>) -> Self {
        Self::Message(text.into())
    }

    pub fn invalid(text: impl Into<String>) -> Self {
        Self::InvalidArgument(InvalidArgumentError(text.into()))
    }
}

pub type Result<T, E = ServiceError> = std::result::Result<T, E>;
