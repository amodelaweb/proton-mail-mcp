//! The tool layer (reference `src/tools/*.ts`, `services/account-manager.ts`, `services/embedding-service.ts` and the
//! dispatch half of `index.ts`): one [`Dispatcher`] per server routes each MCP tool call through the reference's
//! wrapper chain to the module that owns the tool. crates/app implements its server traits for it.
//!
//! Each tool file of the reference is one module here exposing
//! `pub async fn handle(ctx: &ToolContext, call: &Call) -> Option<ToolResult>`: `None` when the tool is not its own.
#![cfg_attr(test, allow(clippy::unwrap_used))]

pub mod account_manager;
pub mod context;
pub mod definitions;
pub mod dispatch;
pub mod downloads;
pub mod embedding;
pub mod error;
pub mod memory_guard;
pub mod merge;
pub mod resources;
pub mod results;

// One module per reference tool file.
pub mod actions;
pub mod apps;
pub mod attachments;
pub mod audit;
pub mod brief;
pub mod bulk;
pub mod categories;
pub mod commitments;
pub mod compose;
pub mod contacts;
pub mod delegation;
pub mod diagnostics;
pub mod drafts;
pub mod drafts_support;
pub mod events;
pub mod folders;
pub mod index_refresh;
pub mod message_actions;
pub mod reading;
pub mod recipient_resolver;
pub mod rules;
pub mod rules_runner;
pub mod sending;
pub mod style;
pub mod templates_and_reminders;
pub mod triage;
pub mod undo;
// Added after parity (ADR-009 to ADR-014).
pub mod contact_lists;
pub mod filing;
pub mod graph;
pub mod mail_events;
pub mod search_v2;
pub mod watches;

pub use context::{Args, Bundle, ToolContext};
pub use dispatch::{Call, Dispatcher, NoClient, ProtocolError, ToolOutcome};
pub use error::{ToolError, ToolResult};
