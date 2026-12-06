//! Dev-only harness for the versioned DevEco factory-defaults corpus.
//!
//! The corpus lives under `crates/format/tests/fixtures/deveco/<ide-version>/`
//! and is owned by the format tests. This crate is the reusable seam the
//! language backends ( XML, JSON/JSON5, ArkTS/TS/JS) add as a
//! `[dev-dependencies]` entry:
//!
//! * [`Corpus`] loads and validates the committed manifest, goldens and
//!   provenance without DevEco, a network, or a formatter;
//! * [`Report`] compares a backend's candidate output against the committed
//!   `expected` bytes and prints exact/exception counts plus locatable case
//!   ids, so each backend gets the same contract;
//! * [`Oracle`] is the opt-in, explicitly addressed DevEco differ/updater. It
//!   never discovers an installation, only runs on temporary copies of the
//!   inputs, and refuses a build or `format.sh` hash that does not match the
//!   corpus provenance.
//!
//! The crate contains no formatting rules. It reads files and runs one
//! explicitly named executable; production code never depends on it.

#![deny(missing_docs)]

pub mod corpus;
pub mod oracle;
pub mod report;

pub use corpus::{
    Case, Category, Classification, Corpus, DEFAULT_VERSION, Language, LanguageSummary,
};
pub use oracle::{DriftKind, Oracle, OracleIdentity, SyncDrift, SyncMode, SyncReport};
pub use report::{Candidate, CaseOutcome, LanguageReport, OutcomeKind, Report};

/// The SHA-256 of `bytes`, lowercase hex.
///
/// The corpus manifest stores one digest per input, oracle and expected file so
/// a silently edited golden or an unrelated file is caught by the hermetic
/// test, not by trusting the directory listing.
pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut digest = Sha256::new();
    digest.update(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest.finalize() {
        use std::fmt::Write as _;
        // Writing to a String cannot fail.
        let _ = write!(out, "{byte:02x}");
    }
    out
}
