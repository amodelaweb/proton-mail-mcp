//! Local services over the data directory: JSON stores, the audit log, rules, approval prompts, and the background
//! workers over IMAP/SMTP and the index (background sync, the delivery queue, snoozes).
#![cfg_attr(test, allow(clippy::unwrap_used))]

pub mod error;
pub(crate) mod store;

pub mod analytics;
pub mod approval;
pub mod audit;
pub mod autoresponder;
pub mod background_sync;
pub mod brief;
pub mod category;
pub mod commitment;
pub mod contact;
pub mod contact_lists;
pub mod delivery_queue;
pub mod draft_store;
pub mod enrich;
pub mod event_log;
pub mod grant;
pub mod mail_watch;
pub mod reply_reminder;
pub mod rules;
pub mod sieve_export;
pub mod snooze;
pub mod sync_leader;
pub mod template;
pub mod triage_plan;
pub mod undo_journal;

pub use error::{Result, ServiceError};
