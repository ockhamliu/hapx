// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Discovery facts to an immutable [`QueryPlan`].
//!
//! The plan is pure: it owns the already-read text, the validated byte offset,
//! the resolved backend facts and the timeouts. Nothing here spawns a process,
//! reads a file or writes a stream. Both executors and the renderer consume the
//! same plan, so the position validated for one backend is the position the
//! other would use.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::Result;

use crate::output::UsageError;

use super::{
    coords::TextCoordinates,
    discover::{BackendDiscovery, Discovery},
    result::ContentSource,
    target::{QueryKind, QueryTarget, ScalarPosition},
};

/// One parsed invocation, before discovery.
#[derive(Clone, Debug)]
pub(crate) struct QueryRequest {
    pub kind: QueryKind,
    pub target: QueryTarget,
    pub project_path: Option<PathBuf>,
    pub experimental: bool,
    pub standalone: bool,
    pub content_stdin: bool,
    pub sdk_root: Option<PathBuf>,
    pub timeout: Duration,
    pub ready_timeout: Duration,
    pub initialize_timeout: Duration,
    pub include_declaration: bool,
    /// The rename target name; absent for every other query.
    pub new_name: Option<String>,
    /// Global `--lang`, the explicit `.ets` grammar for this query.
    pub language_mode: Option<arkts_lsp::syntax::LanguageMode>,
}

/// The text a query is answered against.
#[derive(Clone, Debug)]
pub(crate) struct Content {
    pub source: ContentSource,
    pub text: Arc<str>,
    pub sha256: String,
}

/// The backend a plan selected.
#[derive(Clone, Debug)]
pub(crate) enum BackendPlan {
    /// The in-process native analysis.
    Native {
        /// The SDK root to load; absent when no installation is available.
        sdk_root: Option<PathBuf>,
        /// The DevEco toolchain root the SDK belongs to, when one selected it.
        toolchain_root: Option<PathBuf>,
        /// The warning to publish when no SDK could be resolved.
        sdk_warning: Option<String>,
    },
    /// A temporary DevEco LSP session.
    Deveco {
        node: PathBuf,
        entry: PathBuf,
        sdk_root: PathBuf,
        toolchain_name: String,
        toolchain_sdk: String,
        project_modules: Vec<String>,
        bundle_name: Option<String>,
    },
}

/// The one immutable description every execution and rendering step reads.
#[derive(Clone, Debug)]
pub(crate) struct QueryPlan {
    pub kind: QueryKind,
    pub target: QueryTarget,
    pub project_root: PathBuf,
    pub file: PathBuf,
    pub uri: String,
    pub content: Content,
    pub coordinates: TextCoordinates,
    /// The UTF-8 byte offset of the validated CLI position.
    pub position: Option<usize>,
    pub backend: BackendPlan,
    pub timeout: Duration,
    pub ready_timeout: Duration,
    pub initialize_timeout: Duration,
    pub include_declaration: bool,
    pub new_name: Option<String>,
    /// Global `--lang`, the explicit `.ets` grammar for this query.
    pub language_mode: Option<arkts_lsp::syntax::LanguageMode>,
}

impl QueryPlan {
    /// Validate the position against the target text and freeze the plan.
    pub(crate) fn build(request: &QueryRequest, discovery: Discovery) -> Result<Self> {
        let coordinates = TextCoordinates::new(Arc::clone(&discovery.content.text));
        let position =
            match request.target.at() {
                Some(at) => Some(coordinates.byte_offset(at).map_err(|error| {
                    UsageError(format!("{}: {}", discovery.file.display(), error))
                })?),
                None => None,
            };
        if request.kind.needs_position() && position.is_none() {
            return Err(
                UsageError(format!("`hapx code {}` needs --at LINE:COL", request.kind)).into(),
            );
        }
        Ok(Self {
            kind: request.kind,
            target: request.target.clone(),
            project_root: discovery.project.root.clone(),
            file: discovery.file.clone(),
            uri: discovery.uri.clone(),
            content: discovery.content,
            coordinates,
            position,
            backend: match discovery.backend {
                BackendDiscovery::Native {
                    sdk_root,
                    toolchain_root,
                    sdk_warning,
                } => BackendPlan::Native {
                    sdk_root,
                    toolchain_root,
                    sdk_warning,
                },
                BackendDiscovery::Deveco {
                    node,
                    entry,
                    sdk_root,
                    toolchain_name,
                    toolchain_sdk,
                    project_modules,
                    bundle_name,
                } => BackendPlan::Deveco {
                    node,
                    entry,
                    sdk_root,
                    toolchain_name,
                    toolchain_sdk,
                    project_modules,
                    bundle_name,
                },
            },
            timeout: request.timeout,
            ready_timeout: request.ready_timeout,
            initialize_timeout: request.initialize_timeout,
            include_declaration: request.include_declaration,
            new_name: request.new_name.clone(),
            language_mode: request.language_mode,
        })
    }

    pub(crate) fn at(&self) -> Option<ScalarPosition> {
        self.target.at()
    }

    /// The SDK declaration root the selected backend reads, when one is known.
    pub(crate) fn sdk_root(&self) -> Option<&std::path::Path> {
        match &self.backend {
            BackendPlan::Native { sdk_root, .. } => sdk_root.as_deref(),
            BackendPlan::Deveco { sdk_root, .. } => Some(sdk_root.as_path()),
        }
    }

    /// The native analysis environment this plan selected: its SDK root and, when
    /// a toolchain selected that SDK, the DevEco root the toolchain belongs to.
    ///
    /// A shared host answers from its own scoped configuration, so reuse is only
    /// allowed when these are the host's as well.
    pub(crate) fn native_environment(&self) -> Option<(Option<&Path>, Option<&Path>)> {
        match &self.backend {
            BackendPlan::Native {
                sdk_root,
                toolchain_root,
                ..
            } => Some((sdk_root.as_deref(), toolchain_root.as_deref())),
            BackendPlan::Deveco { .. } => None,
        }
    }
}
