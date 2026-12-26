// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! The bounded, ignore-aware directory walk behind [`super::FormatPlan`].
//!
//! This is the only place that reads directory entries. It has no write path:
//! the injected filesystem cannot write, and every entry is classified, checked
//! against the inherited ignore matchers and then recorded in a sorted map.
//! Nothing here parses a document or reads its contents.

use std::{
    collections::BTreeMap,
    io,
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use ignore::{
    Match,
    gitignore::{Gitignore, GitignoreBuilder},
};

use super::{
    documents::DocumentKind,
    filesystem::{PlanDirEntry, PlanFileSystem, PlanFileType, ReadError},
    plan::{FormatDocument, FormatPlan, PlanLimits},
};
use crate::project::Module;

/// Directories that are never traversed, whatever `.gitignore` says.
///
/// These are the repository/IDE/dependency/build directories from the issue
/// contract. `build` and `target` also contain hvigor's generated outputs, so
/// excluding them covers generated artifacts without a second, guessed list.
const HARD_EXCLUDED_DIRECTORIES: &[&str] = &[
    ".git",
    ".idea",
    ".hvigor",
    "node_modules",
    "oh_modules",
    "build",
    "target",
];

/// Root configuration files included by the no-selection project-root range.
const ROOT_CONFIGURATION_FILES: &[&str] = &[
    "build-profile.json5",
    "oh-package.json5",
    "code-linter.json5",
    "hvigorfile.ts",
];

/// Root configuration directories included by the no-selection project-root
/// range. Their contents are traversed with the normal ignore and hard-exclude
/// rules.
const ROOT_CONFIGURATION_DIRECTORIES: &[&str] = &["AppScope", "hvigor"];

type IgnoreStack = Vec<Gitignore>;

pub(super) struct Planner<'a> {
    root: PathBuf,
    filesystem: &'a dyn PlanFileSystem,
    limits: PlanLimits,
    cancelled: &'a dyn Fn() -> bool,
    entries_read: usize,
    bytes_read: u64,
    ignore_cache: BTreeMap<PathBuf, Option<Gitignore>>,
    documents: BTreeMap<PathBuf, FormatDocument>,
    /// The explicit `.ets` grammar from `hapx --lang`, when one was named.
    language_mode: Option<arkts_lsp::syntax::LanguageMode>,
    /// Module directories whose `build-profile.json5` opts into static ETS.
    /// The explicit `language_mode` above overrides them when it is set.
    static_ets_directories: Vec<PathBuf>,
}

impl<'a> Planner<'a> {
    pub(super) fn new(
        root: PathBuf,
        filesystem: &'a dyn PlanFileSystem,
        limits: PlanLimits,
        cancelled: &'a dyn Fn() -> bool,
        language_mode: Option<arkts_lsp::syntax::LanguageMode>,
        static_ets_directories: Vec<PathBuf>,
    ) -> Self {
        Self {
            root,
            filesystem,
            limits,
            cancelled,
            entries_read: 0,
            bytes_read: 0,
            ignore_cache: BTreeMap::new(),
            documents: BTreeMap::new(),
            language_mode,
            static_ets_directories,
        }
    }

    /// Classify a path with the explicit `.ets` grammar applied.
    ///
    /// `hapx --lang` wins when it names a mode. Without it, a path inside a
    /// module the build profile opts into static ETS gets the static grammar;
    /// everything else keeps its extension-derived document kind.
    fn classify(&self, path: &Path) -> Option<DocumentKind> {
        let kind = DocumentKind::from_file_name(path.file_name()?)?;
        let mode = match self.language_mode {
            Some(mode) => Some(mode),
            None if self
                .static_ets_directories
                .iter()
                .any(|directory| path.starts_with(directory)) =>
            {
                Some(arkts_lsp::syntax::LanguageMode::EtsStatic)
            }
            None => None,
        };
        Some(kind.in_language_mode(mode))
    }

    pub(super) fn finish(self) -> FormatPlan {
        FormatPlan::new(self.root, self.documents.into_values().collect())
    }

    /// Add a module's whole directory, including every source set under it.
    ///
    /// `required` distinguishes an explicitly selected module (an ignored
    /// module is an error, because the user named it) from the implicit
    /// all-modules root range (an ignored module is skipped like any other
    /// ignored path).
    pub(super) fn add_module(&mut self, module: &Module, required: bool) -> Result<()> {
        let source = &module.source_dir;
        let metadata = self.filesystem.metadata(source).with_context(|| {
            format!(
                "module '{}' source directory is missing: {}",
                module.name,
                source.display()
            )
        })?;
        if metadata.file_type == PlanFileType::Symlink {
            bail!(
                "module '{}' source directory is a symbolic link and is not followed: {}",
                module.name,
                source.display()
            );
        }
        if metadata.file_type != PlanFileType::Directory {
            bail!(
                "module '{}' source path is not a directory: {}",
                module.name,
                source.display()
            );
        }
        let directory = self.filesystem.canonicalize(source).with_context(|| {
            format!(
                "failed to canonicalize module '{}' source directory {}",
                module.name,
                source.display()
            )
        })?;
        if !directory.starts_with(&self.root) {
            bail!(
                "module '{}' source directory is outside the project: {}",
                module.name,
                source.display()
            );
        }
        let relative = directory.strip_prefix(&self.root).unwrap_or(Path::new(""));
        if has_excluded_component(relative) {
            bail!(
                "module '{}' source directory is inside an excluded directory: {}",
                module.name,
                source.display()
            );
        }
        let parent = directory
            .parent()
            .map_or_else(|| self.root.clone(), Path::to_path_buf);
        let mut stack = if directory == self.root {
            Vec::new()
        } else {
            self.ignore_chain(&parent)?
        };
        if self.is_ignored(&directory, true, &stack) {
            if required {
                bail!(
                    "module '{}' source directory is ignored: {}",
                    module.name,
                    source.display()
                );
            }
            return Ok(());
        }
        self.walk(&directory, 0, &mut stack)
    }

    /// Add every document in the project.
    pub(super) fn add_whole_project(&mut self) -> Result<()> {
        let root = self.root.clone();
        let mut stack = IgnoreStack::new();
        self.walk(&root, 0, &mut stack)
    }

    /// Add the root configuration files and directories for the default
    /// project-root selection. Missing entries are optional; unreadable ones
    /// are not silently ignored.
    pub(super) fn add_root_configuration(&mut self) -> Result<()> {
        let root = self.root.clone();
        let stack = self.ignore_chain(&root)?;
        for name in ROOT_CONFIGURATION_FILES {
            let path = root.join(name);
            let metadata = match self.filesystem.metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("failed to inspect {}", path.display()));
                }
            };
            if metadata.file_type != PlanFileType::File {
                continue;
            }
            let Some(kind) = self.classify(&path) else {
                continue;
            };
            if self.is_ignored(&path, false, &stack) {
                continue;
            }
            self.add_document(&path, kind)?;
        }
        for name in ROOT_CONFIGURATION_DIRECTORIES {
            let path = root.join(name);
            let metadata = match self.filesystem.metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("failed to inspect {}", path.display()));
                }
            };
            if metadata.file_type != PlanFileType::Directory {
                continue;
            }
            if self.is_ignored(&path, true, &stack) {
                continue;
            }
            let mut child_stack = stack.clone();
            self.walk(&path, 0, &mut child_stack)?;
        }
        Ok(())
    }

    /// Add one explicit positional path.
    ///
    /// Explicit paths never bypass the ignore, hard-exclude, symlink or
    /// confinement rules; they only choose where the traversal starts.
    pub(super) fn add_selected_path(&mut self, requested: &Path, cwd: &Path) -> Result<()> {
        self.check_cancelled()?;
        let path = if requested.is_absolute() {
            requested.to_path_buf()
        } else {
            cwd.join(requested)
        };
        let metadata = match self.filesystem.metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                bail!("selected path does not exist: {}", requested.display());
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("failed to inspect {}", requested.display()));
            }
        };
        if metadata.file_type == PlanFileType::Symlink {
            bail!(
                "refusing to follow symbolic link selected as PATH: {}",
                requested.display()
            );
        }
        let canonical = self.filesystem.canonicalize(&path).with_context(|| {
            format!(
                "failed to canonicalize selected path {}",
                requested.display()
            )
        })?;
        if !canonical.starts_with(&self.root) {
            bail!(
                "selected path is outside the project: {}",
                requested.display()
            );
        }
        if canonical.to_str().is_none() {
            bail!("selected path is not valid UTF-8: {}", requested.display());
        }
        let relative = canonical.strip_prefix(&self.root).unwrap_or(Path::new(""));
        if !relative.as_os_str().is_empty() && has_excluded_component(relative) {
            bail!(
                "selected path is inside an excluded directory: {}",
                requested.display()
            );
        }
        let parent = canonical
            .parent()
            .map_or_else(|| self.root.clone(), Path::to_path_buf);
        let mut stack = if canonical == self.root {
            IgnoreStack::new()
        } else {
            self.ignore_chain(&parent)?
        };
        if !relative.as_os_str().is_empty()
            && self.is_ignored(
                &canonical,
                metadata.file_type == PlanFileType::Directory,
                &stack,
            )
        {
            bail!("selected path is ignored: {}", requested.display());
        }
        match metadata.file_type {
            PlanFileType::File => {
                let kind = self.classify(&canonical).with_context(|| {
                    format!(
                        "unsupported file type selected as PATH: {}",
                        requested.display()
                    )
                })?;
                self.add_document(&canonical, kind)
            }
            PlanFileType::Directory => self.walk(&canonical, 0, &mut stack),
            PlanFileType::Symlink | PlanFileType::Other => {
                bail!(
                    "selected path is not a file or directory: {}",
                    requested.display()
                );
            }
        }
    }

    fn walk(&mut self, directory: &Path, depth: usize, stack: &mut IgnoreStack) -> Result<()> {
        self.check_cancelled()?;
        let pushed = match self.load_gitignore(directory)? {
            Some(matcher) => {
                stack.push(matcher);
                true
            }
            None => false,
        };
        let result = self.walk_entries(directory, depth, stack);
        if pushed {
            stack.pop();
        }
        result
    }

    fn walk_entries(
        &mut self,
        directory: &Path,
        depth: usize,
        stack: &mut IgnoreStack,
    ) -> Result<()> {
        let mut entries = self.read_directory(directory)?;
        entries.sort_by(|left, right| left.name.cmp(&right.name));
        for entry in entries {
            self.check_cancelled()?;
            let Some(name) = entry.name.to_str() else {
                // A non-UTF-8 name cannot be classified by extension and cannot
                // be reported as a normalized project-relative path. Skip it
                // deterministically instead of lossy-converting it.
                continue;
            };
            let path = directory.join(&entry.name);
            match entry.file_type {
                PlanFileType::Directory => {
                    if is_hard_excluded(name) || self.is_ignored(&path, true, stack) {
                        continue;
                    }
                    if depth >= self.limits.max_depth {
                        bail!(
                            "format plan depth budget exceeded at {} (limit {})",
                            path.display(),
                            self.limits.max_depth
                        );
                    }
                    self.walk(&path, depth + 1, stack)?;
                }
                PlanFileType::File => {
                    let Some(kind) = self.classify(&path) else {
                        continue;
                    };
                    if self.is_ignored(&path, false, stack) {
                        continue;
                    }
                    self.add_document(&path, kind)?;
                }
                PlanFileType::Symlink | PlanFileType::Other => {}
            }
        }
        Ok(())
    }

    fn read_directory(&mut self, directory: &Path) -> Result<Vec<PlanDirEntry>> {
        let entries = self
            .filesystem
            .read_dir(directory)
            .with_context(|| format!("failed to read directory {}", directory.display()))?;
        self.entries_read = self.entries_read.saturating_add(entries.len());
        if self.entries_read > self.limits.max_entries {
            bail!(
                "format plan entry budget exceeded after {} entries (limit {})",
                self.entries_read,
                self.limits.max_entries
            );
        }
        Ok(entries)
    }

    /// Load the `.gitignore` in `directory`, once per plan run.
    fn load_gitignore(&mut self, directory: &Path) -> Result<Option<Gitignore>> {
        if let Some(cached) = self.ignore_cache.get(directory) {
            return Ok(cached.clone());
        }
        let path = directory.join(".gitignore");
        let remaining = self.limits.max_read_bytes.saturating_sub(self.bytes_read);
        let text = match self.filesystem.read_to_string(&path, remaining) {
            Ok(text) => text,
            Err(ReadError::TooLarge) => {
                bail!(
                    "format plan read budget exceeded while reading {} (limit {} bytes)",
                    path.display(),
                    self.limits.max_read_bytes
                );
            }
            Err(ReadError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                self.ignore_cache.insert(directory.to_path_buf(), None);
                return Ok(None);
            }
            Err(ReadError::Io(error)) => {
                return Err(error).with_context(|| format!("failed to read {}", path.display()));
            }
        };
        self.bytes_read = self.bytes_read.saturating_add(text.len() as u64);
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
        let mut builder = GitignoreBuilder::new(directory);
        for line in text.lines() {
            builder
                .add_line(Some(path.clone()), line)
                .with_context(|| format!("invalid ignore pattern in {}", path.display()))?;
        }
        let matcher = builder
            .build()
            .with_context(|| format!("invalid ignore patterns in {}", path.display()))?;
        self.ignore_cache
            .insert(directory.to_path_buf(), Some(matcher.clone()));
        Ok(Some(matcher))
    }

    /// Build the inherited matcher stack from the project root through
    /// `directory`, inclusive.
    fn ignore_chain(&mut self, directory: &Path) -> Result<IgnoreStack> {
        if !directory.starts_with(&self.root) {
            bail!(
                "cannot load ignore rules outside the project: {}",
                directory.display()
            );
        }
        let mut chain_dirs = Vec::new();
        let mut cursor = directory;
        loop {
            chain_dirs.push(cursor.to_path_buf());
            if cursor == self.root {
                break;
            }
            let Some(parent) = cursor.parent() else {
                bail!(
                    "cannot load ignore rules outside the project: {}",
                    directory.display()
                );
            };
            cursor = parent;
        }
        chain_dirs.reverse();
        let mut stack = IgnoreStack::new();
        for directory in chain_dirs {
            if let Some(matcher) = self.load_gitignore(&directory)? {
                stack.push(matcher);
            }
        }
        Ok(stack)
    }

    /// Deepest matcher wins; a whitelist in a nested `.gitignore` restores a
    /// path that an outer matcher ignored, exactly as git does inside the
    /// traversed (non-ignored) hierarchy.
    fn is_ignored(&self, path: &Path, is_dir: bool, stack: &[Gitignore]) -> bool {
        for matcher in stack.iter().rev() {
            match matcher.matched_path_or_any_parents(path, is_dir) {
                Match::Ignore(_) => return true,
                Match::Whitelist(_) => return false,
                Match::None => {}
            }
        }
        false
    }

    fn add_document(&mut self, path: &Path, kind: DocumentKind) -> Result<()> {
        let relative = path.strip_prefix(&self.root).with_context(|| {
            format!(
                "discovered document is outside the project: {}",
                path.display()
            )
        })?;
        if relative.as_os_str().is_empty() {
            bail!("cannot plan the project root as a document");
        }
        self.documents
            .entry(relative.to_path_buf())
            .or_insert_with(|| {
                FormatDocument::new(path.to_path_buf(), relative.to_path_buf(), kind)
            });
        Ok(())
    }

    fn check_cancelled(&self) -> Result<()> {
        if (self.cancelled)() {
            bail!("format plan cancelled");
        }
        Ok(())
    }
}

fn is_hard_excluded(name: &str) -> bool {
    HARD_EXCLUDED_DIRECTORIES
        .iter()
        .any(|excluded| name.eq_ignore_ascii_case(excluded))
}

fn has_excluded_component(path: &Path) -> bool {
    path.components().any(|component| match component {
        Component::Normal(name) => name.to_str().is_some_and(is_hard_excluded),
        _ => false,
    })
}
