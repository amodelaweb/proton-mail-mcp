//! The `proton-mail-mcp` binary: the CLI (`cli.ts`), whose `mcp` command is the MCP stdio server (`index.ts`).
#![cfg_attr(test, allow(clippy::unwrap_used))]

pub mod claude_desktop;
pub mod cli;
pub mod commands;
pub mod http;
pub use pmb_tools::apps;
pub use pmb_tools::definitions;
pub mod mail_prompts;
pub mod oauth;
pub mod onboarding;
pub mod server;
pub mod setup;
pub mod tool_layer;

/// `proton-mail-mcp`.
pub fn cli_main() -> ! {
    pmb_extract::worker::run_worker_if_requested();
    cli::main()
}
