//! Filesystem evidence for the `hapx metadata` dependency graph.
//!
//! This module is the only part of the graph that reads files. It implements
//! [`metadata::graph::Evidence`]: it scans `oh_modules` roots with the shared
//! ohpm package-layout rules, reads and parses the two supported lock documents
//! and projects `oh-package.json5` / `module.json5` through the same strict
//! manifest model the rest of `hapx metadata` uses. The graph rules themselves
//! live in [`crate::metadata::graph`] and stay pure.
//!
//! # Read discipline
//!
//! * Nothing is read unless a root reached it; an unselected, unreachable
//!   module contributes no package and no dependency scan.
//! * Manifest input is read through [`arkts_lsp::base_db::read_bytes_within_limit`],
//!   the repository's bounded read, and through
//!   [`hapx_project::paths`] for lexical confinement.
//! * Every installed entry and its manifest are canonicalized and must stay
//!   inside the canonical workspace root. An entry that escapes is reported,
//!   and a manifest symlink must resolve directly inside its package directory;
//!   neither is read.
//! * `--no-deps` never constructs this loader, so no lock or `oh_modules`
//!   path is opened (pinned by the read-count test in `project::metadata`).

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, anyhow};
use arkts_lsp::{base_db::read_bytes_within_limit, resolution::PackageIndex};
use hapx_project::{
    dependencies::module_dependencies,
    layout,
    manifest::{
        BuildProfile, ModuleDependencySpelling, ModuleManifest, ProjectLockEvidence,
        ScopeLockEvidence, parse_module_json5, parse_project_lock_json5, parse_scope_lock_json5,
    },
};

use crate::{
    metadata::graph::{Evidence, ModuleEdge, PackageEvidence, ScopeEvidence, ScopeLock},
    project::metadata::package_from_text,
};

/// The evidence loader for one metadata run.
pub(crate) struct GraphLoader<'a> {
    root: PathBuf,
    profile: &'a BuildProfile,
    modules: Vec<hapx_project::dependencies::ModuleDirectory>,
    module_names: Vec<String>,
    module_roots: BTreeMap<String, PathBuf>,
    root_package: Option<PackageEvidence>,
    local_packages: BTreeMap<String, Option<PackageEvidence>>,
    module_manifests: BTreeMap<String, Option<ModuleManifest>>,
    scopes: BTreeMap<PathBuf, ScopeEvidence>,
    installed: BTreeMap<PathBuf, Option<PackageEvidence>>,
    /// Paths this run read from the dependency inputs. `None` outside tests.
    reads: Option<&'a mut Vec<PathBuf>>,
}

impl<'a> GraphLoader<'a> {
    pub(crate) fn new(
        root: &Path,
        profile: &'a BuildProfile,
        modules: Vec<hapx_project::dependencies::ModuleDirectory>,
        selected_packages: BTreeMap<String, PackageEvidence>,
        root_package: Option<PackageEvidence>,
        reads: Option<&'a mut Vec<PathBuf>>,
    ) -> Self {
        let module_names = modules.iter().map(|module| module.name.clone()).collect();
        let module_roots = modules
            .iter()
            .map(|module| (module.name.clone(), module.root.clone()))
            .collect();
        Self {
            root: root.to_path_buf(),
            profile,
            modules,
            module_names,
            module_roots,
            root_package,
            local_packages: selected_packages
                .into_iter()
                .map(|(name, package)| (name, Some(package)))
                .collect(),
            module_manifests: BTreeMap::new(),
            scopes: BTreeMap::new(),
            installed: BTreeMap::new(),
            reads,
        }
    }

    fn record(&mut self, path: &Path) {
        if let Some(reads) = self.reads.as_deref_mut() {
            reads.push(path.to_path_buf());
        }
    }

    /// Read one text input with the repository's bounded read. An existing but
    /// unreadable or non-UTF-8 file is a project error, never a silent absence.
    fn read_text(&mut self, path: &Path) -> Result<Option<String>> {
        self.record(path);
        let bytes = match read_bytes_within_limit(path) {
            Ok(bytes) => bytes,
            Err(error) => {
                if !path.exists() {
                    return Ok(None);
                }
                return Err(anyhow!("failed to read {}: {error}", path.display()));
            }
        };
        String::from_utf8(bytes)
            .map(Some)
            .map_err(|_| anyhow!("{} is not valid UTF-8", path.display()))
    }

    /// Canonical directories of installed packages whose manifests this run
    /// proved. The document validator uses this set instead of assuming an
    /// installed canonical path still contains a lexical `oh_modules` segment.
    pub(crate) fn installed_package_roots(&self) -> BTreeSet<PathBuf> {
        self.installed.keys().cloned().collect()
    }

    /// Refuse a lock document that resolves outside the workspace before
    /// reading it: a symlinked lock is not evidence this project owns.
    fn confined_lock(&self, path: &Path) -> Option<ScopeLock> {
        match path.canonicalize() {
            Ok(canonical) if canonical.starts_with(&self.root) => None,
            Ok(canonical) => Some(ScopeLock::Unsupported {
                reason: format!(
                    "lock {} resolves outside the workspace to {}",
                    path.display(),
                    canonical.display()
                ),
            }),
            Err(_) => None,
        }
    }

    fn read_lock(&mut self, dir: &Path) -> Result<ScopeLock> {
        let project_lock = dir.join("oh-package-lock.json5");
        if project_lock.exists() {
            if let Some(unsupported) = self.confined_lock(&project_lock) {
                return Ok(unsupported);
            }
            let Some(text) = self.read_text(&project_lock)? else {
                return Ok(ScopeLock::Missing);
            };
            return match parse_project_lock_json5(&text, &project_lock) {
                Ok(ProjectLockEvidence::Supported(project)) => {
                    Ok(ScopeLock::Supported(project.installed_versions()))
                }
                Ok(ProjectLockEvidence::Unsupported { reason, .. }) => {
                    Ok(ScopeLock::Unsupported { reason })
                }
                Err(error) => Err(anyhow!("{error}")),
            };
        }
        let store_lock = dir.join("oh_modules/.ohpm/lock.json5");
        if store_lock.exists() {
            if let Some(unsupported) = self.confined_lock(&store_lock) {
                return Ok(unsupported);
            }
            let Some(text) = self.read_text(&store_lock)? else {
                return Ok(ScopeLock::Missing);
            };
            return match parse_scope_lock_json5(&text, &store_lock) {
                Ok(ScopeLockEvidence::Supported(packages)) => Ok(ScopeLock::Supported(packages)),
                Ok(ScopeLockEvidence::Unsupported { reason, .. }) => {
                    Ok(ScopeLock::Unsupported { reason })
                }
                Err(error) => Err(anyhow!("{error}")),
            };
        }
        Ok(ScopeLock::Missing)
    }

    fn scan_scope(&mut self, dir: &Path) -> Result<ScopeEvidence> {
        if let Some(scope) = self.scopes.get(dir) {
            return Ok(scope.clone());
        }
        let mut scope = ScopeEvidence {
            dir: dir.to_path_buf(),
            lock: ScopeLock::Missing,
            installed: BTreeMap::new(),
            escapes: Default::default(),
        };
        if dir.is_dir() {
            // One install root per scope, exactly the shared package-layout
            // rule: `<scope>/oh_modules`. `oh_modules/default` is a discovered
            // directory, not an install root (the DevEco 26.0.0.851 probes in
            // `dependency.rs` never resolved it), so it is not scanned here.
            let root = dir.join(hapx_project::package::OH_MODULES_DIR);
            if root.is_dir() {
                // A present-but-unreadable package root is an IO failure, not an
                // empty install: `PackageIndex` alone would hide it.
                fs::read_dir(&root)
                    .with_context(|| format!("failed to read {}", root.display()))?;
                self.record(&root);
                let index = PackageIndex::scan(std::slice::from_ref(&root));
                for name in index.names() {
                    let Some(candidate) = index.resolve(name).cloned() else {
                        continue;
                    };
                    let canonical = match candidate.canonicalize() {
                        Ok(canonical) => canonical,
                        Err(error) => {
                            return Err(anyhow!(
                                "failed to resolve installed package {}: {error}",
                                candidate.display()
                            ));
                        }
                    };
                    if !canonical.starts_with(&self.root) {
                        scope.escapes.insert(name.to_owned(), canonical);
                        continue;
                    }
                    scope.installed.insert(name.to_owned(), canonical);
                }
            }
            scope.lock = self.read_lock(dir)?;
        }
        self.scopes.insert(dir.to_path_buf(), scope.clone());
        Ok(scope)
    }
}

impl Evidence for GraphLoader<'_> {
    fn workspace_root(&self) -> &Path {
        &self.root
    }

    fn modules(&self) -> &[String] {
        &self.module_names
    }

    fn module_root(&self, name: &str) -> Option<PathBuf> {
        self.module_roots.get(name).cloned()
    }

    fn root_package(&self) -> Option<&PackageEvidence> {
        self.root_package.as_ref()
    }

    fn local_package(&mut self, module: &str) -> Result<Option<PackageEvidence>> {
        if let Some(package) = self.local_packages.get(module) {
            return Ok(package.clone());
        }
        let Some(root) = self.module_roots.get(module).cloned() else {
            return Ok(None);
        };
        let path = root.join("oh-package.json5");
        let package = match self.read_text(&path)? {
            Some(text) => Some(PackageEvidence::new(package_from_text(
                &text,
                &path,
                crate::metadata::PackageSource::Module,
            )?)),
            None => None,
        };
        self.local_packages
            .insert(module.to_owned(), package.clone());
        Ok(package)
    }

    fn module_edges(&mut self, module: &str) -> Result<Vec<ModuleEdge>> {
        let Some(owner_root) = self.module_roots.get(module).cloned() else {
            return Ok(Vec::new());
        };
        if !self.module_manifests.contains_key(module) {
            let path = layout::module_manifest_path(&owner_root);
            let manifest = match self.read_text(&path)? {
                Some(text) => {
                    Some(parse_module_json5(&text, &path).map_err(|error| anyhow!("{error}"))?)
                }
                None => None,
            };
            self.module_manifests.insert(module.to_owned(), manifest);
        }
        let manifest = self.module_manifests.get(module).cloned().flatten();
        let Some(owner) = self
            .modules
            .iter()
            .find(|candidate| candidate.name == module)
            .cloned()
        else {
            return Ok(Vec::new());
        };
        let profile_path = self.root.join("build-profile.json5");
        let dependencies = module_dependencies(
            &self.root,
            &self.modules,
            &owner,
            Some(self.profile),
            manifest.as_ref(),
        );
        Ok(dependencies
            .into_iter()
            .map(|dependency| ModuleEdge {
                name: dependency.name,
                req: Some(dependency.spelling_text),
                manifest_path: match dependency.spelling {
                    ModuleDependencySpelling::ProjectPath => profile_path.clone(),
                    ModuleDependencySpelling::ModuleName => {
                        layout::module_manifest_path(&owner_root)
                    }
                },
                field: "dependencies".to_owned(),
            })
            .collect())
    }

    fn scope(&mut self, dir: &Path) -> Result<ScopeEvidence> {
        self.scan_scope(dir)
    }

    fn installed_package(&mut self, dir: &Path) -> Result<Option<PackageEvidence>> {
        let canonical = dir
            .canonicalize()
            .with_context(|| format!("failed to resolve package directory {}", dir.display()))?;
        if !canonical.starts_with(&self.root) {
            return Err(anyhow!(
                "refusing to read installed package outside the workspace: {}",
                canonical.display()
            ));
        }
        if let Some(package) = self.installed.get(&canonical) {
            return Ok(package.clone());
        }
        let manifest = canonical.join("oh-package.json5");
        let manifest = match manifest.canonicalize() {
            Ok(confined) if !confined.starts_with(&self.root) => {
                return Err(anyhow!(
                    "refusing to read installed package manifest outside the workspace: {}",
                    confined.display()
                ));
            }
            Ok(confined) if confined.parent() != Some(canonical.as_path()) => {
                return Err(anyhow!(
                    "installed package manifest must resolve directly inside its package directory: {}",
                    confined.display()
                ));
            }
            Ok(confined) => confined,
            Err(_) if !manifest.exists() => manifest,
            Err(error) => {
                return Err(anyhow!(
                    "failed to resolve installed package manifest {}: {error}",
                    manifest.display()
                ));
            }
        };
        let package = match self.read_text(&manifest)? {
            Some(text) => Some(PackageEvidence::new(package_from_text(
                &text,
                &manifest,
                crate::metadata::PackageSource::Installed,
            )?)),
            None => None,
        };
        self.installed.insert(canonical, package.clone());
        Ok(package)
    }
}
