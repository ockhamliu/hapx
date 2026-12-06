//! Native ArkTS language server for HarmonyOS projects.
//!
//! Design: `docs/arkts-lsp-design.md` (T0–T3 milestones). This crate exposes
//! only standard LSP 3.17 behavior and keeps the language kernel testable
//! without stdio or an editor.
//!
//! Layering (bottom up):
//!
//! - [`text`] and [`syntax`] — internal coordinates plus the fault-tolerant CST/AST;
//! - [`base_db`], [`project`] and [`resolution`] — stable input identities, HarmonyOS
//!   manifests and module/SDK discovery;
//! - [`analysis`] and [`index`] — snapshots, queries, HIR, types and derived indexes;
//! - [`features`] and [`check`] — IDE projections and the protocol-independent batch checker;
//! - [`server`] — JSON-RPC/LSP capability negotiation and dispatch.
//!
//! Sibling modules in one layer may share lower-layer values; dependency direction is
//! enforced where practical by the structural guards in `tests/architecture/layer_guard.rs` and
//! `tests/architecture/analysis_guard.rs`.
//!
//! The public entry point is [`run_stdio`], driven by [`ServerConfig`].

pub mod analysis;
pub mod base_db;
pub mod cancel;
pub mod check;
pub mod config;
pub mod config_lang;
pub mod features;
pub mod index;
pub mod memory_budget;
/// The versioned runtime memory-metrics contract: the document
/// shape, the runtime level, the owning modules' readings, the OS/allocator
/// process reader and the bounded sampling worker.
pub mod metrics;
pub mod project;
pub mod resolution;
pub mod resources;
pub mod server;
/// The user-global native host's shared project base view and per-connection
/// document overlay.
///
/// Protocol-independent: it owns the base/session model and derives query
/// snapshots, while the `lsp-host` dispatch adapter that consumes it over the
/// wire is. Nothing here changes `run_stdio`'s single-connection
/// behavior.
pub mod shared_host;
pub mod syntax;
pub mod text;
/// The debug-build LSP protocol trace: recording, rotation and retention.
///
/// Compiled only with `debug_assertions`, so a release build carries neither
/// the recorder nor the options that enable it — and therefore no dependency
/// the feature introduced (see `docs/arkts-lsp.md` §"Protocol trace").
#[cfg(debug_assertions)]
pub mod trace;

pub use config::{
    DEFAULT_MAX_PROJECTS, DEFAULT_MEMORY_STATS_INTERVAL, DEFAULT_SCAN_DEPTH, DiscoveryConfig,
    DiscoveryConfigError, DiscoveryMode, DiscoveryPreferences, MemoryLog, MemoryStats,
    ServerConfig,
};
pub use memory_budget::{
    DEFAULT_LSP_MEMORY_BYTES, LspMemoryBudget, MIN_LSP_MEMORY_BYTES, PartitionViolation,
};
pub use metrics::Level;
pub use project::scope::{
    AttachmentSource, DiscoveryCoverage, DiscoveryIssue, DiscoveryOutcome, EnclosingSearch,
    FileDetachedReason, FileProject, FileScopes, MAX_SCAN_ENTRIES, ManifestProblem, ProjectScope,
    ScopeError, ScopeReport, TruncationCause, WorkspaceSource, discover_projects,
    resolve_file_project,
};
pub use server::run_stdio;

/// The build identity this crate was compiled with.
///
/// The value is resolved once by `build.rs` through a documented fallback
/// chain, so it distinguishes two builds of the same crate version without
/// requiring Git to be present:
///
/// 1. `HAPX_BUILD_ID`, when set at build time — explicit and reproducible;
/// 2. `git rev-parse --short HEAD`, plus `-dirty` when `git status --porcelain`
///    reported a modified or untracked file — the developer default;
/// 3. `CARGO_PKG_VERSION-PROFILE-TARGET` (for example
///    `0.0.1-release-aarch64-apple-darwin`) — the release-tarball path, which
///    needs no `.git` and no `git` executable.
///
/// The result is always a non-empty single token, and it is stable for the life
/// of the process. If the build script did not run at all, the identity
/// degrades to [`CARGO_PKG_VERSION`](https://doc.rust-lang.org/cargo/reference/environment-variables.html)
/// rather than leaving the crate uncompilable.
pub fn build_id() -> &'static str {
    option_env!("ARKTS_LSP_BUILD_ID").unwrap_or(env!("CARGO_PKG_VERSION"))
}

/// The string this server reports as `serverInfo.version`.
///
/// `<CARGO_PKG_VERSION>+<build id>` — a single deterministic token. The
/// startup summary that `hapx serve lsp --experimental` prints to stderr
/// carries exactly this value as `arkts-lsp-version`, so a user can match a Zed
/// server log against the `initialize` answer.
pub fn build_version() -> String {
    format!("{}+{}", env!("CARGO_PKG_VERSION"), build_id())
}
