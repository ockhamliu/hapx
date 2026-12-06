// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! The broker's debug-build protocol trace.
//!
//! `hapx serve lsp` speaks LSP on one side and DevEco `ace-server` on the
//! other, so a protocol problem can be a client request, a broker routing
//! decision, or a backend answer. This module records each message **at the
//! boundary it crosses** — the client connection and every backend — into the
//! shared recorder [`arkts_lsp::trace`] provides, one directory per project
//! below `<hapx logs>/lsp-trace`, and it records the request-id rewriting the
//! broker performs so the two sides of a routed call can be joined back
//! together. Every directory of one recorder session receives the same file
//! name — the UTC session start minute plus one 128-bit identity — so a broker
//! session is one file per directory and all of them can be joined by name.
//!
//! Debug builds only: the whole module, the CLI options that configure it and
//! the call sites in [`super::server`] are compiled out of a release build.
//!
//! ## Which sink a message lands in
//!
//! * A client request or notification that the broker routes to exactly one
//!   project is recorded in that project's directory.
//! * A backend message is recorded in the directory of the project whose
//!   backend produced it.
//! * Everything that belongs to no single project — the `initialize`
//!   handshake, a broadcast fanned out to several projects, an aggregated
//!   answer, the broker's own protocol errors, the end of the client stream —
//!   is recorded in the session-common directory `_session-common`. A message
//!   is never attributed to a project it does not belong to; the fallback for
//!   "not exactly one" is common, not "pick one".

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use arkts_lsp::trace::{self, ProjectKey, Session, Tap, TapSpec};
use serde_json::json;

use crate::{commands::serve::LspArgs, paths::AppPaths};

use super::{ProjectId, ResolvedProject};

/// The trace root this invocation records into, or `None` when the trace is
/// switched off.
///
/// The default is `<hapx logs>/lsp-trace` — the existing hapx log directory,
/// never a cache or a project directory — and `--lsp-trace-dir` overrides it.
pub(crate) fn trace_root(paths: &AppPaths, args: &LspArgs) -> Option<PathBuf> {
    if args.no_lsp_trace {
        return None;
    }
    Some(
        args.lsp_trace_dir
            .clone()
            .unwrap_or_else(|| paths.lsp_trace()),
    )
}

/// The broker's recorder: one session, one sink per project, one common sink.
///
/// Shared with the event loop in an [`Arc`], because the projects it records
/// for are only known after `initialize` discovery has run.
pub struct BrokerTrace {
    session: Arc<Session>,
    common: Tap,
    projects: Mutex<HashMap<ProjectId, Tap>>,
}

impl BrokerTrace {
    /// Start a recorder for this broker session.
    ///
    /// Starting never fails: an unusable root disables the recorder with one
    /// stderr line and the broker keeps serving. Public like the module: a
    /// hermetic broker test starts one below a temporary directory.
    pub fn start(root: PathBuf) -> Arc<BrokerTrace> {
        let session = Arc::new(Session::start(trace::Options::new(root)));
        let common = session.tap(TapSpec::Common);
        Arc::new(BrokerTrace {
            session,
            common,
            projects: Mutex::new(HashMap::new()),
        })
    }

    /// Give every resolved project its own sink.
    ///
    /// The sink carries the backend identity (toolchain and server entry), so
    /// every line of a project's trace names the process that produced it
    /// without each call site having to repeat it.
    pub(crate) fn register(&self, resolved: &[ResolvedProject]) {
        let mut projects = self
            .projects
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for (index, project) in resolved.iter().enumerate() {
            let tap = self.session.tap(TapSpec::Project {
                key: ProjectKey::of(&project.root),
                backend: Some(json!({
                    "toolchain": project.toolchain.name,
                    "entry": project.server_entry.display().to_string(),
                })),
            });
            projects.insert(ProjectId(index), tap);
        }
    }

    /// The sink `project` records into, or the session-common sink when no
    /// single project owns the message.
    pub(crate) fn sink(&self, project: Option<ProjectId>) -> Tap {
        if let Some(project) = project {
            let projects = self
                .projects
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(tap) = projects.get(&project) {
                return tap.clone();
            }
        }
        self.common.clone()
    }

    /// The session-common sink, for the messages that arrive before any
    /// project exists (the `initialize` handshake).
    pub(crate) fn common(&self) -> &Tap {
        &self.common
    }

    /// Drain and close, bounded by the recorder's drain timeout.
    ///
    /// Idempotent, and also performed when the last [`Arc`] is dropped.
    pub fn shutdown(&self) {
        self.session.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    fn args(trace_dir: Option<&str>, disabled: bool) -> LspArgs {
        LspArgs {
            project_paths: Vec::new(),
            discovery: None,
            scan_depth: None,
            max_projects: None,
            experimental: false,
            shared: false,
            transport: None,
            endpoint: None,
            max_files: None,
            max_dirs: None,
            max_rounds: None,
            batch_files: None,
            build_steps: None,
            build_tick_ms: None,
            memory_stats: "off".to_owned(),
            memory_stats_interval: None,
            backing_policy: "owned".to_owned(),
            backing_roots: Vec::new(),
            backing_cache_bytes: 0,
            max_memory_bytes: None,
            analysis_cache_bytes: None,
            persistent_index: false,
            lsp_trace_dir: trace_dir.map(PathBuf::from),
            no_lsp_trace: disabled,
        }
    }

    fn paths() -> AppPaths {
        AppPaths {
            home: Some(PathBuf::from("/srv/hapx")),
            config: PathBuf::from("/srv/hapx/config"),
            data: PathBuf::from("/srv/hapx/data"),
            cache: PathBuf::from("/srv/hapx/cache"),
            state: PathBuf::from("/srv/hapx/state"),
            runtime: PathBuf::from("/srv/hapx/runtime"),
        }
    }

    #[test]
    fn the_default_root_is_the_hapx_log_directory() {
        assert_eq!(
            trace_root(&paths(), &args(None, false)),
            Some(PathBuf::from("/srv/hapx/state/logs/lsp-trace"))
        );
    }

    #[test]
    fn an_explicit_directory_wins_and_the_flag_disables_the_trace() {
        assert_eq!(
            trace_root(&paths(), &args(Some("/tmp/trace"), false)),
            Some(PathBuf::from("/tmp/trace"))
        );
        assert_eq!(trace_root(&paths(), &args(None, true)), None);
        assert_eq!(
            trace_root(&paths(), &args(Some("/tmp/trace"), true)),
            None,
            "the disable flag wins over a directory"
        );
    }

    /// A resolved project with a synthetic toolchain: enough for
    /// registration, which only reads the root, the toolchain name and the
    /// server entry.
    fn resolved(root: &Path) -> ResolvedProject {
        ResolvedProject {
            project: crate::project::Project {
                root: root.to_path_buf(),
                modules: Vec::new(),
                bundle_name: None,
            },
            root: root.to_path_buf(),
            toolchain: crate::toolchain::Toolchain {
                kind: "ide".to_owned(),
                main: "1.0".to_owned(),
                name: "api-6.0-ide-1.0".to_owned(),
                root: PathBuf::from("/toolchains/api-6.0-ide-1.0/ide"),
                sdk: "6.0".to_owned(),
                status: "ok".to_owned(),
            },
            server_entry: PathBuf::from("/toolchains/api-6.0-ide-1.0/ide/index.js"),
        }
    }

    #[test]
    fn registering_a_project_records_nothing_by_itself() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("lsp-trace");
        let trace = BrokerTrace::start(root.clone());
        trace.register(&[resolved(Path::new("/workspace/app-a"))]);
        trace.shutdown();

        assert!(
            !root.exists(),
            "a session with no messages creates no directory and no file"
        );
    }
}
