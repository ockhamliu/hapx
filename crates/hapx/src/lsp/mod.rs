// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Multi-project LSP broker.
//!
//! `hapx serve lsp` derives workspace folders from the client `initialize`
//! request, discovers one or more HarmonyOS projects, runs one `ace-server`
//! backend per project, routes document requests to the owning project,
//! broadcasts and aggregates selected workspace requests, and keeps stdout clean
//! of anything except framed LSP messages.
//!
//! Module responsibilities (see `docs/arkts-lsp.md`):
//!
//! - [`server`]: client connection, initialize, and the main event loop.
//! - [`discovery`]: workspace folders to HarmonyOS projects.
//! - [`backend`]: one child process per project plus its I/O threads.
//! - [`router`]: method routing policy.
//! - [`ids`]: bidirectional request ID and token mapping.
//! - [`initialize`]: initialize rewriting and capability merging.
//! - [`aggregate`]: workspace result aggregation.
//! - [`uri`]: URI/path conversion and project ownership.
//! - [`host`]: the user-global `hapx serve lsp-host` endpoint, transport and
//!   per-connection standard LSP dispatch.

pub mod backend;
pub mod host;
pub mod server;

/// Bounded admission for the broker's ingress and per-backend write queues.
///
/// Public like [`backend::mock`]: a hermetic broker test shrinks the budgets
/// and reads the resulting counters, which is how the retention bound is
/// verified with deterministic numbers instead of wall-clock guesses.
pub mod admission;

// Re-exports for integration tests and embedders: the test crate builds
// `ResolvedProject` fixtures while the owning modules stay crate-private.
pub use crate::project::{Module, Project};
pub use crate::toolchain::Toolchain;

pub(crate) mod aggregate;
pub(crate) mod discovery;
pub(crate) mod ids;
pub(crate) mod initialize;
pub(crate) mod native;
/// The platform process reader the native session installs for the runtime
/// memory-metrics contract. The OS and allocator calls are a
/// process-boundary concern, so they live in the final binary rather than in
/// `arkts-lsp`, whose production sources carry no `unsafe`.
pub(crate) mod process_memory;
pub(crate) mod router;
/// The debug-build protocol trace of the broker (compiled out of a release
/// build, like the recorder it writes through).
///
/// Public like [`backend::mock`](super::backend::mock): a hermetic broker test
/// starts a recorder below a temporary directory and hands it to
/// [`server::LspServer::with_trace`], which is how the trace itself is tested
/// without a real project or a real log directory.
#[cfg(debug_assertions)]
pub mod trace;
pub(crate) mod uri;

use std::path::Path;

use anyhow::Result;
use serde_json::Value;

/// Which language-server backend `hapx serve lsp` runs.
///
/// The default is the stable DevEco `standardIndex.js` multi-project broker.
/// `--experimental` selects the in-process native Rust server, which is a
/// maturity switch rather than a permanent backend name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LspBackend {
    /// The DevEco broker that can serve several projects at once.
    Broker,
    /// The experimental native Rust server for at most one project (: a
    /// workspace with no project manifest is served detached instead).
    Native,
}

/// The dispatch decision for one `hapx serve lsp` invocation.
///
/// Kept as a pure function so the choice is testable without starting a
/// process, and so `commands/serve.rs` stays a thin clap adapter.
pub(crate) fn select_backend(experimental: bool) -> LspBackend {
    if experimental {
        LspBackend::Native
    } else {
        LspBackend::Broker
    }
}

/// Stable identity of one project/backend session inside the broker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ProjectId(pub usize);

/// A project together with the toolchain and server entry selected for it.
#[derive(Debug, Clone)]
pub struct ResolvedProject {
    pub project: Project,
    /// Canonical project root; equal to `project.root` after discovery.
    pub root: std::path::PathBuf,
    pub toolchain: Toolchain,
    /// Path to the ace-server entry script inside the toolchain.
    pub server_entry: std::path::PathBuf,
}

/// What one resolution found and how complete its enumeration is.
///
/// A bounded discovery still serves the projects it could read, so the broker
/// cannot fail the session. It must not let a client infer a whole-workspace
/// answer either: `coverage_notice` is the client-visible statement of that
/// bound, carried here because the discovery adapter would
/// otherwise consume the report before the broker sees it.
#[derive(Debug, Clone)]
pub struct ProjectResolution {
    pub projects: Vec<ResolvedProject>,
    /// The `window/logMessage` text for a partial enumeration, or `None` when
    /// every candidate was read.
    pub coverage_notice: Option<String>,
}

impl From<Vec<ResolvedProject>> for ProjectResolution {
    fn from(projects: Vec<ResolvedProject>) -> Self {
        ProjectResolution {
            projects,
            coverage_notice: None,
        }
    }
}

/// Turns raw client `initialize` parameters into resolved projects.
///
/// The production implementation performs filesystem discovery and per-project
/// toolchain resolution. Tests use hand-written recording implementations.
pub trait ProjectResolver: Send {
    fn resolve(&self, raw_initialize: &Value, cwd: &Path) -> Result<ProjectResolution>;
}

/// Starts one backend session for a project.
///
/// `broker_tx` is the session's bounded ingress mailbox: a backend reader
/// blocks when it is full (backpressure) instead of accumulating events.
pub trait BackendSpawner: Send {
    fn spawn(
        &self,
        plan: &backend::BackendPlan,
        broker_tx: crate::lsp::admission::MailboxSender<BrokerEvent>,
    ) -> Result<backend::BackendConnection>;
}

/// Everything crossing the broker event channel. Reader threads never own
/// routing state; the main event loop is the only mutator.
#[derive(Debug)]
pub enum BrokerEvent {
    /// A message read from the client.
    Client(lsp_server::Message),
    /// A message read from one backend for `project`.
    Backend {
        project: ProjectId,
        message: lsp_server::Message,
    },
    /// A backend's stdout reached EOF or contained an invalid LSP frame.
    ///
    /// Unlike `BackendExited`, this event is emitted by the stdout reader, so
    /// every valid message written before the close is guaranteed to have
    /// reached the broker first.
    BackendStreamClosed { project: ProjectId },
    /// A backend process exited with `code` (negative when signaled).
    BackendExited { project: ProjectId, code: i32 },
    /// The client closed its end of the transport (EOF).
    ClientClosed,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_backend_defaults_to_the_broker_and_opts_in_to_native() {
        assert_eq!(select_backend(false), LspBackend::Broker);
        assert_eq!(select_backend(true), LspBackend::Native);
    }
}
