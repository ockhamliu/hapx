// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! The format selection contract and the immutable [`FormatPlan`].
//!
//! Selection is resolved once, against the owning project model
//! ([`crate::project::Project`]). Nothing in this module re-discovers modules
//! or re-implements `module_at`; it only turns the requested range into the
//! directory roots the walker visits.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use hapx_format::FormatOptions;

use super::{
    documents::{DocumentKind, default_format_options},
    filesystem::{PlanFileSystem, SystemPlanFileSystem},
    walk::Planner,
};
use crate::project::Project;

/// The default maximum directory depth below a selected root.
///
/// The project root itself is depth `0`. A deeper directory fails the plan
/// instead of being silently skipped, so a truncated plan is never mistaken for
/// a complete one.
pub(crate) const DEFAULT_MAX_DEPTH: usize = 64;
/// The default maximum number of directory entries examined by one plan.
pub(crate) const DEFAULT_MAX_ENTRIES: usize = 1_000_000;
/// The default maximum number of `.gitignore` bytes read by one plan.
pub(crate) const DEFAULT_MAX_READ_BYTES: u64 = 16 * 1024 * 1024;

/// Bounds for one discovery run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlanLimits {
    /// Maximum directory depth below each selected root, inclusive.
    pub max_depth: usize,
    /// Maximum number of directory entries examined, inclusive.
    pub max_entries: usize,
    /// Maximum number of `.gitignore` bytes read, inclusive.
    ///
    /// Document contents are never read during planning, so this is the only
    /// file data a plan consumes.
    pub max_read_bytes: u64,
}

impl Default for PlanLimits {
    fn default() -> Self {
        Self {
            max_depth: DEFAULT_MAX_DEPTH,
            max_entries: DEFAULT_MAX_ENTRIES,
            max_read_bytes: DEFAULT_MAX_READ_BYTES,
        }
    }
}

/// The requested formatting range, before it is resolved against a project.
///
/// This mirrors the CLI contract without owning any CLI parsing:
/// `paths` are still unresolved and `modules` are still the raw comma-separated
/// or repeated values supplied by the caller.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FormatSelection {
    /// `--project-path DIR`, relative to the effective working directory.
    pub project_path: Option<PathBuf>,
    /// `--modules NAME[,NAME...]`, repeated values allowed.
    pub modules: Vec<String>,
    /// `--all`.
    pub all: bool,
    /// Positional `PATH` values, relative to the effective working directory.
    pub paths: Vec<PathBuf>,
    /// `hapx --lang`: the explicit `.ets` grammar for this run, when named.
    /// `None` keeps every extension-derived document kind unchanged.
    pub language_mode: Option<arkts_lsp::syntax::LanguageMode>,
}

impl FormatSelection {
    /// Reject illegal flag combinations before touching the filesystem.
    pub(crate) fn validate(&self) -> Result<()> {
        if self.all && !self.modules.is_empty() {
            bail!("--all cannot be combined with --modules");
        }
        if !self.paths.is_empty() {
            if !self.modules.is_empty() {
                bail!("PATH cannot be combined with --modules");
            }
            if self.all {
                bail!("PATH cannot be combined with --all");
            }
        }
        Ok(())
    }
}

/// One document the plan will format.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FormatDocument {
    /// Absolute, canonical path inside the project.
    path: PathBuf,
    /// Normalized path relative to the project root; the plan's sort key.
    relative_path: PathBuf,
    /// The backend-selecting document type.
    kind: DocumentKind,
    /// The fixed default options for this run.
    options: FormatOptions,
}

impl FormatDocument {
    pub(super) fn new(path: PathBuf, relative_path: PathBuf, kind: DocumentKind) -> Self {
        Self {
            path,
            relative_path,
            kind,
            options: default_format_options(kind),
        }
    }

    /// The absolute document path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The normalized project-relative path.
    pub fn relative_path(&self) -> &Path {
        &self.relative_path
    }

    /// The document type.
    pub fn kind(&self) -> DocumentKind {
        self.kind
    }

    /// The fixed default options attached to the document.
    pub fn options(&self) -> FormatOptions {
        self.options
    }
}

/// A normalized, deduplicated and sorted set of documents.
///
/// Construction is private: the only way to obtain a plan is discovery, so an
/// empty plan always means "the selection matched no supported document", not
/// "someone built an empty value".
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FormatPlan {
    project_root: PathBuf,
    documents: Vec<FormatDocument>,
}

impl FormatPlan {
    pub(super) fn new(project_root: PathBuf, documents: Vec<FormatDocument>) -> Self {
        Self {
            project_root,
            documents,
        }
    }

    /// The canonical project root every path is relative to.
    pub fn project_root(&self) -> &Path {
        &self.project_root
    }

    /// Documents sorted by project-relative path.
    pub fn documents(&self) -> &[FormatDocument] {
        &self.documents
    }

    /// Whether the selection matched no supported document.
    pub fn is_empty(&self) -> bool {
        self.documents.is_empty()
    }
}

/// Discover the project and build its formatting plan with production defaults.
pub fn discover(selection: &FormatSelection, cwd: &Path) -> Result<FormatPlan> {
    discover_with_limits(selection, cwd, PlanLimits::default(), &never_cancelled)
}

/// Discover the project with explicit traversal bounds and cancellation.
pub fn discover_with_limits(
    selection: &FormatSelection,
    cwd: &Path,
    limits: PlanLimits,
    cancelled: &dyn Fn() -> bool,
) -> Result<FormatPlan> {
    discover_with(selection, cwd, &SystemPlanFileSystem, limits, cancelled)
}

/// Discover the project and build its formatting plan with an injected
/// filesystem. Used by the crate's deterministic filesystem tests.
pub(crate) fn discover_with(
    selection: &FormatSelection,
    cwd: &Path,
    filesystem: &dyn PlanFileSystem,
    limits: PlanLimits,
    cancelled: &dyn Fn() -> bool,
) -> Result<FormatPlan> {
    selection.validate()?;
    if cancelled() {
        bail!("format plan cancelled");
    }
    let project = load_project(selection, cwd)?;
    plan_project(&project, selection, cwd, filesystem, limits, cancelled)
}

/// Build a plan for an already discovered project.
///
/// This is the pure boundary: project discovery stays with
/// [`Project::discover`]/[`Project::load_root`], while selection, ignore rules
/// and traversal use the injected filesystem.
pub(crate) fn plan_project(
    project: &Project,
    selection: &FormatSelection,
    cwd: &Path,
    filesystem: &dyn PlanFileSystem,
    limits: PlanLimits,
    cancelled: &dyn Fn() -> bool,
) -> Result<FormatPlan> {
    selection.validate()?;
    let root = filesystem
        .canonicalize(&project.root)
        .with_context(|| format!("failed to canonicalize {}", project.root.display()))?;
    let range = selection.range(project, cwd, filesystem, &root)?;
    let static_ets_modules = project.static_ets_modules();
    let static_ets_directories = project
        .modules
        .iter()
        .filter(|module| static_ets_modules.contains(&module.name))
        .map(|module| {
            let relative = module
                .source_dir
                .strip_prefix(&project.root)
                .unwrap_or(&module.source_dir);
            root.join(relative)
        })
        .collect();
    let mut planner = Planner::new(
        root,
        filesystem,
        limits,
        cancelled,
        selection.language_mode,
        static_ets_directories,
    );
    match range {
        Range::WholeProject => planner.add_whole_project()?,
        Range::Modules(names) => {
            for name in names {
                let module = project
                    .modules
                    .iter()
                    .find(|module| module.name == name)
                    .with_context(|| format!("module '{name}' was not found"))?;
                planner.add_module(module, true)?;
            }
        }
        Range::Default => {
            for module in &project.modules {
                planner.add_module(module, false)?;
            }
            planner.add_root_configuration()?;
        }
        Range::Paths(paths) => {
            for path in paths {
                planner.add_selected_path(&path, cwd)?;
            }
        }
    }
    Ok(planner.finish())
}

/// The project the selection is resolved against.
fn load_project(selection: &FormatSelection, cwd: &Path) -> Result<Project> {
    if let Some(requested) = &selection.project_path {
        let path = if requested.is_absolute() {
            requested.clone()
        } else {
            cwd.join(requested)
        };
        if !path.is_dir() {
            bail!(
                "--project-path must point to an existing directory: {}",
                requested.display()
            );
        }
        let root = path
            .canonicalize()
            .with_context(|| format!("failed to canonicalize {}", path.display()))?;
        return Project::load_root(root)
            .with_context(|| format!("invalid HarmonyOS project at {}", requested.display()));
    }
    Project::discover(cwd).with_context(|| {
        format!(
            "failed to discover a HarmonyOS project from {}",
            cwd.display()
        )
    })
}

/// The resolved range after flag validation and project discovery.
enum Range {
    WholeProject,
    Default,
    Modules(Vec<String>),
    Paths(Vec<PathBuf>),
}

impl FormatSelection {
    fn range(
        &self,
        project: &Project,
        cwd: &Path,
        filesystem: &dyn PlanFileSystem,
        root: &Path,
    ) -> Result<Range> {
        if self.all {
            return Ok(Range::WholeProject);
        }
        if !self.modules.is_empty() {
            return Ok(Range::Modules(project.module_names(&self.modules)?));
        }
        if !self.paths.is_empty() {
            return Ok(Range::Paths(self.paths.clone()));
        }
        if self.project_path.is_some() {
            return Ok(Range::WholeProject);
        }
        if canonical_or_self(filesystem, cwd) == root {
            return Ok(Range::Default);
        }
        if let Some(module) = project.module_at(cwd) {
            return Ok(Range::Modules(vec![module.name.clone()]));
        }
        bail!(
            "the current directory is neither the project root nor inside a module; select --all, --modules, or an explicit PATH"
        )
    }
}

fn canonical_or_self(filesystem: &dyn PlanFileSystem, path: &Path) -> PathBuf {
    filesystem
        .canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
}

fn never_cancelled() -> bool {
    false
}
