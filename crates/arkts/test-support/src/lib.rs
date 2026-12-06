//! Shared harness for the `arkts-lsp` and `hapx` integration tests.
//!
//! # Why this is a library crate
//!
//! The obvious home for shared test helpers is `crates/arkts/lsp/tests/common/`
//! included with `mod common;`. That cannot work in this workspace, and the
//! reason is worth recording so nobody re-tries it:
//!
//! - An item in a *binary* crate that no code in that binary uses is
//!   `dead_code`. Every test binary declares its own `mod common;`, so a helper
//!   only some binaries call is unused in the rest and `-D warnings` fails.
//! - `#[allow(dead_code)]` is refused by the workspace lint
//!   (`clippy.allow_attributes = "deny"`).
//! - `#[expect(dead_code)]` is refused too: a binary that happens to use every
//!   helper leaves the expectation unfulfilled, which is `-D warnings` again.
//!
//! A library crate has no such problem — `pub` items are part of its public
//! API and are exempt from `dead_code` by construction. So the harness lives
//! here, is declared `publish = false` and is wired in as a `[dev-dependencies]`
//! entry of `arkts-lsp` and of `hapx`, which keeps it out of every production
//! build.
//!
//! # Contracts
//!
//! Each module owns one rule and documents it there; this is the map:
//!
//! * **fixtures and harness plumbing** — [`coords`] (the only byte ↔ UTF-16
//!   conversion, backed by the production `LineIndex`), [`protocol`] (in-memory
//!   `lsp_server` sessions), [`snapshot`] (projects, documents, snapshots,
//!   hosts), [`parsing`], [`paths`], [`answers`], [`cli`], [`fixtures`];
//! * **shared project/SDK trees** — [`sdk_fixture`] (a project + SDK table, in
//!   memory, on disk, or split so several projects observe one SDK),
//!   [`module_deps`] (multi-module/package dependency
//!   fixtures, ), [`hapx_session`] (the `hapx serve lsp
//!   --experimental` environment process tests drive), [`arkui`] (the canonical
//!   ArkUI page and its declaration tree), [`jar`] (the schema adapter's archive
//!   shape);
//! * **measurement** — [`replay`] (deterministic synthetic corpus),
//!   [`candidate_oracle`] (what an empty candidate list means),
//!   [`bench_contract`] (the benchmark's decisions as pure functions),
//!   [`completion_scale`] (the scale corpus, oracle and fixed report),
//!   [`metrics`] (heap/peak/RSS sampling), [`source_scan`] (source read as
//!   code), [`jump_bench`] (per-phase latency and memory attribution);
//! * **environment and contracts** — [`optin`] (skip/fail), [`deveco`]
//!   (`HAPX_DEVECO_ROOT`),
//!   [`reference_machine`] (the explicit reference-machine profile, its host
//!   check and the explicit record escape hatch).
//!
//! A helper belongs here when it is *about the language server*: its inputs
//! are source text, a project, a snapshot or an LSP message. A helper that
//! encodes one test file's fixture — its document, its module layout, its
//! expected reason string — stays local to that file.

pub mod answers;
pub mod arkui;
pub mod bench_contract;
pub mod candidate_oracle;
pub mod check_watch_corpus;
pub mod cli;
pub mod completion_scale;
pub mod coords;
pub mod deveco;
pub mod fixtures;
pub mod hapx_session;
pub mod interaction_slo;
pub mod jar;
pub mod jump_bench;
pub mod legacy_corpus;
pub mod metrics;
pub mod module_deps;
pub mod optin;
pub mod parsing;
pub mod paths;
pub mod performance;
pub mod protocol;
pub mod protocol_trace;
pub mod reference_machine;
pub mod replay;
pub mod scale_corpus;
pub mod sdk_fixture;
pub mod snapshot;
pub mod source_scan;
pub mod work_gate;
