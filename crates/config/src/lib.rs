//! The shared HarmonyOS configuration language and its formatter backend.
//!
//! This crate owns the JSON/JSON5/JSONC language boundary. It is
//! a leaf consumers depend on, never the other way around:
//!
//! ```text
//! hapx (CLI, ) -> hapx-config -> hapx-format
//! arkts-lsp         -> hapx-config
//! ```
//!
//! * [`syntax`] is the lossless, fault-tolerant lexer/parser and the
//!   [`ConfigDocument`](syntax::ConfigDocument) it produces. The language server
//!   re-exports it instead of keeping its own copy, and [`model`] carries the
//!   protocol-free vocabulary both consumers share.
//! * [`format`] is the formatter backend. It walks the shared CST, builds the
//!   shared [`hapx_format::Doc`], re-parses the candidate and compares a
//!   significant-token fingerprint before returning text. It never
//!   round-trips through [`serde_json::Value`] and never reads a style file.
//!
//! # Two parsers, two jobs
//!
//! The tolerant CST keeps every byte, recovers from half-written input and
//! never claims a document is valid. The `json5` crate (and, for strict JSON,
//! `serde_json`) is the authoritative semantic parse. Formatting requires both:
//! the CST supplies the spelling to preserve, the semantic parse decides
//! whether a candidate may be written at all.
//!
//! # IO-free
//!
//! Neither module reads the filesystem, the environment, the clock or the
//! network. Text goes in, text or a structured error comes out. Locating a file,
//! deciding its dialect and writing the result belong to the CLI/LSP caller.

pub mod format;
pub mod model;
pub mod syntax;

pub use format::{
    ConfigFormatBudget, ConfigFormatError, ConfigFormatOptions, ConfigFormatOutput, FormatDialect,
    format_config,
};
pub use model::{
    ConfigDiagnostic, ConfigDialect, ConfigLimits, ConfigRole, Degraded, DiagnosticSeverity,
};
pub use syntax::{ConfigDocument, Cst, CstLimits, DecodedString};
