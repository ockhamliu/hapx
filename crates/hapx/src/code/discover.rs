// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Filesystem and toolchain discovery for `hapx code`.
//!
//! Discovery is the only step that reads user state: the target file (or the
//! one-shot stdin overlay), the HarmonyOS project, and the selected toolchain.
//! It returns plain facts; [`super::plan::QueryPlan::build`] validates them and
//! no later step reads anything again. A discovery failure is a usage error
//! (exit `2`), never a fabricated query result.

use std::{
    io::Read as _,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context as _, Result};
use sha2::{Digest as _, Sha256};

use arkts_lsp::{base_db::MAX_INPUT_FILE_BYTES, text::path_to_uri};

use crate::{output::UsageError, project::Project, toolchain::ToolchainStore};

use super::{
    plan::{Content, QueryRequest},
    result::ContentSource,
};

/// The backend facts discovery resolved.
#[derive(Clone, Debug)]
pub(crate) enum BackendDiscovery {
    Native {
        sdk_root: Option<PathBuf>,
        /// The DevEco toolchain root that supplied `sdk_root`, when one did.
        toolchain_root: Option<PathBuf>,
        sdk_warning: Option<String>,
    },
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

/// Everything the plan needs from the outside world.
#[derive(Clone, Debug)]
pub(crate) struct Discovery {
    pub project: Project,
    pub file: PathBuf,
    pub uri: String,
    pub content: Content,
    pub backend: BackendDiscovery,
}

/// Resolve the target, its project and the selected backend.
pub(crate) fn discover(
    request: &QueryRequest,
    cwd: &Path,
    requested_toolchain: Option<&str>,
) -> Result<Discovery> {
    let Some(target_file) = request.target.file() else {
        return Err(UsageError(
            "a declaration name search has no target file; use the in-process index".to_owned(),
        )
        .into());
    };
    let file = resolve_file(target_file, cwd);
    let project = discover_project(request.project_path.as_deref(), &file, cwd)?;
    if !file.starts_with(&project.root) {
        return Err(UsageError(format!(
            "target file {} is outside the selected project {}",
            file.display(),
            project.root.display()
        ))
        .into());
    }
    if request.language_mode.is_some() && !request.experimental {
        return Err(UsageError(
            "--lang selects the native ArkTS grammar, but this query would run against the \
             DevEco language server, which cannot apply it; pass --experimental to use the \
             native backend"
                .to_owned(),
        )
        .into());
    }
    let text = read_target_text(&file, request.content_stdin)?;
    let content = Content {
        source: if request.content_stdin {
            ContentSource::Stdin
        } else {
            ContentSource::Disk
        },
        sha256: digest(&text),
        text: Arc::from(text),
    };
    let uri = path_to_uri(&file);
    let backend = if request.experimental {
        discover_native(request, requested_toolchain, &project)?
    } else {
        discover_deveco(requested_toolchain, &project)?
    };
    Ok(Discovery {
        project,
        file,
        uri,
        content,
        backend,
    })
}

/// Absolute, canonical target path. A stdin overlay may name a file that does
/// not exist yet, so canonicalization falls back to the lexical absolute path.
fn resolve_file(file: &Path, cwd: &Path) -> PathBuf {
    let absolute = if file.is_absolute() {
        file.to_path_buf()
    } else {
        cwd.join(file)
    };
    absolute.canonicalize().unwrap_or(absolute)
}

fn discover_project(explicit: Option<&Path>, file: &Path, cwd: &Path) -> Result<Project> {
    match explicit {
        Some(root) => {
            if !root.is_dir() {
                return Err(UsageError(format!(
                    "--project-path {} is not an existing directory",
                    root.display()
                ))
                .into());
            }
            Project::discover(root).map_err(|error| UsageError(format!("{error:#}")).into())
        }
        None => {
            let from = file
                .parent()
                .filter(|parent| parent.is_dir())
                .unwrap_or(cwd);
            Project::discover(from).map_err(|error| UsageError(format!("{error:#}")).into())
        }
    }
}

fn read_target_text(file: &Path, content_stdin: bool) -> Result<String> {
    if content_stdin {
        return read_stdin();
    }
    std::fs::read_to_string(file)
        .with_context(|| format!("failed to read target file {}", file.display()))
        .map_err(|error| UsageError(format!("{error:#}")).into())
}

fn read_stdin() -> Result<String> {
    let mut bytes = Vec::new();
    std::io::stdin()
        .take(MAX_INPUT_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .context("failed to read --content-stdin")?;
    if bytes.len() as u64 > MAX_INPUT_FILE_BYTES {
        return Err(UsageError(format!(
            "--content-stdin input exceeds the {MAX_INPUT_FILE_BYTES}-byte file limit"
        ))
        .into());
    }
    String::from_utf8(bytes)
        .map_err(|_| UsageError("--content-stdin is not valid UTF-8".to_owned()).into())
}

fn digest(text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    format!("{:x}", hasher.finalize())
}

pub(super) fn discover_native(
    request: &QueryRequest,
    requested_toolchain: Option<&str>,
    project: &Project,
) -> Result<BackendDiscovery> {
    if let Some(root) = &request.sdk_root {
        if !root.is_dir() {
            return Err(UsageError(format!(
                "--sdk-root {} is not an existing directory",
                root.display()
            ))
            .into());
        }
        return Ok(BackendDiscovery::Native {
            sdk_root: Some(root.clone()),
            toolchain_root: None,
            sdk_warning: None,
        });
    }
    let store = ToolchainStore::open()?;
    let Some(toolchain) = store.resolve_available(requested_toolchain, &project.root)? else {
        return Ok(BackendDiscovery::Native {
            sdk_root: None,
            toolchain_root: None,
            sdk_warning: Some(
                "no DevEco Studio or Command Line Tools SDK was found; pass --sdk-root to \
                 resolve SDK declarations"
                    .to_owned(),
            ),
        });
    };
    match toolchain.sdk_root() {
        Ok(root) => Ok(BackendDiscovery::Native {
            sdk_root: Some(root),
            toolchain_root: Some(toolchain.root.clone()),
            sdk_warning: None,
        }),
        Err(error) => Ok(BackendDiscovery::Native {
            sdk_root: None,
            toolchain_root: None,
            sdk_warning: Some(format!("{error:#}")),
        }),
    }
}

fn discover_deveco(
    requested_toolchain: Option<&str>,
    project: &Project,
) -> Result<BackendDiscovery> {
    let store = ToolchainStore::open()?;
    let toolchain = store.resolve(requested_toolchain, &project.root)?;
    let entry = crate::lsp::backend::ace_server_entry(&toolchain.root)
        .map_err(|error| UsageError(format!("{error:#}")))?;
    let sdk_root = toolchain
        .sdk_root()
        .map_err(|error| UsageError(format!("{error:#}")))?;
    Ok(BackendDiscovery::Deveco {
        node: toolchain.node(),
        entry,
        sdk_root,
        toolchain_name: toolchain.name.clone(),
        toolchain_sdk: toolchain.sdk.clone(),
        project_modules: project
            .modules
            .iter()
            .map(|module| module.name.clone())
            .collect(),
        bundle_name: project.bundle_name.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digest_is_stable_and_content_sensitive() {
        assert_eq!(digest("abc"), digest("abc"));
        assert_ne!(digest("abc"), digest("abd"));
        assert_eq!(digest("abc").len(), 64);
    }

    #[test]
    fn a_relative_file_resolves_against_the_working_directory() {
        let root = std::env::temp_dir();
        let resolved = resolve_file(Path::new("missing.ets"), &root);
        assert!(resolved.is_absolute());
        assert!(resolved.ends_with("missing.ets"));
    }
}
