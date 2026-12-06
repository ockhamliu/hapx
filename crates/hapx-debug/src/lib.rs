// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! `hapx-debug`: a black-box probe for a running hapx language server.
//!
//! The crate treats the measured server as a black box: it starts an
//! independent child process through the server's **public CLI**, speaks
//! standard LSP over its stdio pipes, and records exactly what came back on the
//! wire as versioned JSONL. It never links `hapx`, `arkts-lsp` or their
//! analysis internals, and it never calls an internal query in place of a
//! protocol answer.
//!
//! # Layers
//!
//! The crate is split along one direction: **discovery → plan → execution**.
//!
//! * discovery: [`identity`] hashes the binary under test, [`inventory`] freezes
//!   a project snapshot, and the caller resolves the optional official
//!   toolchain outside this crate;
//! * plan: [`methods`] declares adapters, [`plan`] turns the snapshot, the
//!   method set and an optional [`manifest`] coordinate file into deterministic
//!   cases with stable IDs, and [`coords`] performs the single
//!   scalar-to-protocol coordinate conversion;
//! * execution: [`driver`] owns the child process and the JSON-RPC stream,
//!   [`run`] sequences the plan, [`jsonl`] persists the records, and
//!   [`answers`], [`adjudicate`], [`diff`], [`performance`] and [`analysis`] turn
//!   answers into comparable values and verdicts, and [`machine`] binds a run to
//!   the reference machine declaration.
//!
//! Parsing, validation, normalization and statistics are pure functions; file
//! and process side effects live at the named boundaries.

pub mod adjudicate;
pub mod analysis;
pub mod answers;
pub mod case_audit;
pub mod coords;
pub mod diff;
pub mod driver;
pub mod identity;
pub mod inventory;
pub mod jsonl;
pub mod machine;
pub mod manifest;
pub mod methods;
pub mod performance;
pub mod plan;
pub mod run;

pub use run::{LegacyFlags, RunConfig, RunMode, RunOutcome, ToolchainLaunch, run};

/// A unique string present only in a binary that links this crate.
///
/// The release-exclusion check scans both binaries for it: a debug hapx must
/// contain it, a release hapx must not.
pub const BUILD_MARKER: &str = "HAPX-DEBUG-BLACKBOX-LSP-803";

/// An invocation error: bad flags, a bad position, a bad glob, or a file the
/// caller named that the frozen inventory does not contain.
///
/// `hapx debug` maps this to its usage exit code, so a user can tell a bad
/// invocation apart from a run whose server crashed. It is deliberately a
/// distinct type rather than a string prefix.
#[derive(Debug)]
pub struct UsageError(pub String);

impl std::fmt::Display for UsageError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for UsageError {}

/// Build an [`UsageError`] as an `anyhow::Error`.
pub fn usage_error(message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(UsageError(message.into()))
}
