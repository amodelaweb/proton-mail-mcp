//! IMAP and SMTP against Proton Bridge: `SimpleImapService` (reference `services/simple-imap-service.ts`),
//! `SmtpService` (`services/smtp-service.ts`) and the error classification of `services/imap-errors.ts`.
#![cfg_attr(test, allow(clippy::unwrap_used))]

pub mod error;
pub mod imap_errors;
pub mod simple_imap;
pub mod smtp;

#[cfg(feature = "testing")]
pub mod testing;

pub use error::{ErrorKind, MailError, Result};
pub use simple_imap::SimpleImapService;
pub use smtp::SmtpService;
