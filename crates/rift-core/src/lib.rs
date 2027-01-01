//! rift-core: the RIFT hot path in Rust (docs/rust-port.md M0–M2).
//!
//! Modules mirror the Python packages one-to-one: `span`/`lexer`
//! (§3.1), `ast` + `projection` (§3.2), `parser` (§3.3), `fmt` (§3.4),
//! `diag` (§3.5), `store` (§3.6), `types` + `derive` (§3.7), `hash`
//! (§3.8). Zero external dependencies: `hash` (BLAKE2b-128) and `json`
//! are implemented in-tree so everything builds offline with std only.

pub mod ast;
pub mod derive;
pub mod diag;
pub mod dialect;
pub mod fmt;
pub mod hash;
pub mod json;
pub mod lexer;
pub mod loader;
pub mod parser;
pub mod projection;
pub mod refactor;
pub mod span;
pub mod store;
pub mod types;

pub use diag::Diagnostic;
pub use lexer::TokKind;
pub use span::Span;
