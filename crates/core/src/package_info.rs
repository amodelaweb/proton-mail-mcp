//! The version this server reports (to MCP clients, in status and in reports).

/// The crate version, set by the workspace (the reference read its package.json).
pub const PACKAGE_VERSION: &str = env!("CARGO_PKG_VERSION");
