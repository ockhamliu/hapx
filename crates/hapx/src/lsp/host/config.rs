// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Per-connection [`ServerConfig`] resolution for the shared host.
//!
//! The host owns one process and many connections; the connection's
//! `initialize` names the workspace it serves. Which SDK, cache and DevEco
//! roots answer that workspace is a configuration decision, not a protocol
//! one, so it stays behind this seam:
//!
//! * [`LocalSessionConfig`] is the library/test default. It anchors at the
//!   connection's first workspace root and uses host-owned empty SDK/cache
//!   directories below the runtime directory. It never reads a user toolchain
//!   store, which keeps every hermetic test independent from the developer's
//!   home directory.
//! * [`FilesystemSessionConfig`] is the production adapter used by
//!   `hapx serve lsp-host`. It reuses the native server's existing discovery
//!   and toolchain projection ([`crate::lsp::native`]) per connection root, so
//!   `initializationOptions`, the user configuration and the selected toolchain
//!   keep exactly one owner.
//!
//! A factory is called once per successful `initialize`, not per request: the
//! resolved configuration is the session's configuration for its whole life.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use arkts_lsp::ServerConfig;

use crate::paths::AppPaths;

/// Resolve the [`ServerConfig`] one connection serves.
pub(crate) trait SessionConfigFactory: Send + Sync {
    /// The configuration for a connection whose workspace roots are `roots`.
    ///
    /// An empty list is a detached connection: the returned configuration's
    /// `project_root` is only an anchor, because the shared host's
    /// `set_workspace` is called with the same empty list and attaches no
    /// project.
    fn config_for(&self, roots: &[PathBuf]) -> Result<ServerConfig>;
}

/// The hermetic default: host-owned SDK/cache directories, no toolchain store.
pub(crate) struct LocalSessionConfig {
    anchor: PathBuf,
    cache: PathBuf,
    sdk: PathBuf,
}

impl LocalSessionConfig {
    pub(crate) fn new(anchor: PathBuf, runtime: &Path) -> Self {
        Self {
            anchor,
            cache: runtime.join("lsp-host-cache"),
            sdk: runtime.join("lsp-host-sdk-unavailable"),
        }
    }
}

impl SessionConfigFactory for LocalSessionConfig {
    fn config_for(&self, roots: &[PathBuf]) -> Result<ServerConfig> {
        let root = roots
            .first()
            .cloned()
            .unwrap_or_else(|| self.anchor.clone());
        Ok(ServerConfig::new(
            root,
            self.sdk.clone(),
            self.cache.clone(),
        ))
    }
}

/// Production configuration: the existing native discovery/toolchain path.
pub(crate) struct FilesystemSessionConfig {
    paths: AppPaths,
    requested_toolchain: Option<String>,
    verbose: bool,
    language_mode: Option<arkts_lsp::syntax::LanguageMode>,
}

impl FilesystemSessionConfig {
    pub(crate) fn new(
        paths: AppPaths,
        requested_toolchain: Option<String>,
        verbose: bool,
        language_mode: Option<arkts_lsp::syntax::LanguageMode>,
    ) -> Self {
        Self {
            paths,
            requested_toolchain,
            verbose,
            language_mode,
        }
    }
}

impl SessionConfigFactory for FilesystemSessionConfig {
    fn config_for(&self, roots: &[PathBuf]) -> Result<ServerConfig> {
        let root = roots
            .first()
            .cloned()
            .unwrap_or_else(|| self.paths.data.clone());
        crate::lsp::native::host_session_config(
            &root,
            self.paths.clone(),
            self.requested_toolchain.clone(),
            self.verbose,
            // The shared host owns memory in BaseStore and its overlay budget.
            // This per-connection config must not install another private cache set.
            None,
            self.language_mode,
        )
        .with_context(|| {
            format!(
                "cannot configure the lsp-host session for workspace {}",
                root.display()
            )
        })
    }
}
