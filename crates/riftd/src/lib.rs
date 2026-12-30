//! riftd library: dev-mcp tool handlers + daemon/MCP servers.
//! The `riftd` binary is a thin wrapper (src/main.rs); the
//! `rift` CLI (crates/rift-cli) reuses both.

pub mod devmcp;
pub mod server;
