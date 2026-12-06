// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! A frozen snapshot of the project and the request-target selection.
//!
//! # What is frozen
//!
//! Before the session starts, every regular file below the project root is
//! walked once, hashed and sorted. The resulting snapshot names each file by
//! its **root-relative** path and its content SHA-256, and the sorted table is
//! hashed again into a project fingerprint. Plans are built against that table,
//! and a file whose bytes no longer match its recorded hash is refused rather
//! than measured under a version the plan did not name.
//!
//! # What is deliberately not walked
//!
//! VCS metadata (`.git`), build output (`build`, `.hvigor`), editor metadata
//! (`.idea`, `.vscode`) and installed dependencies (`node_modules`,
//! `oh_modules`) are not request targets: hashing them would dominate a run and
//! no case is ever sent to them. Each skipped directory is recorded in
//! [`Exclusion::reason`] with a sample path, so the snapshot never claims to
//! have covered files it did not visit. The server still reads those trees; the
//! snapshot only freezes the files the tool itself will open.
//!
//! # Symlinks
//!
//! File symlinks are followed, hashed and de-duplicated by canonical target: a
//! file reachable twice is recorded once, and the alias is reported as
//! `duplicate-symlink`. Directory symlinks are followed only while their
//! canonical target is inside the project root and has not been visited, so a
//! link cycle cannot recurse and a link to an unrelated installation cannot
//! pull the machine into the snapshot. A symlink that escapes the root is
//! recorded as `symlink-outside-root`.
//!
//! # Selection
//!
//! The snapshot is not the selection. `--include`, `--exclude`, `--file` and
//! `--budget-files` decide which frozen files become request targets, and every
//! exclusion they cause is recorded with its reason. The server's own analysis
//! is never restricted by this choice.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs,
    path::{Component, Path, PathBuf},
};

use anyhow::{Context as _, Result, bail};
use globset::{Glob, GlobSet, GlobSetBuilder};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::identity::sha256_bytes;

/// Extensions selected when `--include` is absent.
const DEFAULT_SOURCE_EXTENSIONS: [&str; 3] = ["ets", "ts", "tsx"];

/// One frozen file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    /// Root-relative path with `/` separators.
    pub relative: String,
    /// Canonical absolute path.
    pub absolute: PathBuf,
    pub sha256: String,
    pub size_bytes: u64,
    pub utf8: bool,
}

/// Why a file or directory is outside the frozen snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExclusionReason {
    VcsMetadata,
    BuildOutput,
    IdeMetadata,
    VendorDependencies,
    SymlinkOutsideRoot,
    DuplicateSymlink,
    Unreadable,
    /// A selected file whose bytes are not valid UTF-8 cannot carry positions.
    NotUtf8,
    /// Removed by an `--exclude` glob.
    ExcludedGlob,
    /// Not matched by the supplied `--include` globs.
    NotIncluded,
    /// Not a source extension and no `--include` selected it.
    NotSource,
    /// The `--budget-files` ceiling stopped the selection here.
    FileBudget,
    /// The tool's own report or measured spool; never a request target.
    ToolOutput,
}

impl ExclusionReason {
    pub fn as_str(self) -> &'static str {
        match self {
            ExclusionReason::VcsMetadata => "vcs-metadata",
            ExclusionReason::BuildOutput => "build-output",
            ExclusionReason::IdeMetadata => "ide-metadata",
            ExclusionReason::VendorDependencies => "vendor-dependencies",
            ExclusionReason::SymlinkOutsideRoot => "symlink-outside-root",
            ExclusionReason::DuplicateSymlink => "duplicate-symlink",
            ExclusionReason::Unreadable => "unreadable",
            ExclusionReason::NotUtf8 => "not-utf8",
            ExclusionReason::ExcludedGlob => "excluded-glob",
            ExclusionReason::NotIncluded => "not-included",
            ExclusionReason::NotSource => "not-source",
            ExclusionReason::FileBudget => "file-budget",
            ExclusionReason::ToolOutput => "tool-output",
        }
    }
}

/// A count of exclusions with a bounded sample of their paths.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Exclusion {
    pub reason: String,
    pub count: u64,
    /// Up to [`EXCLUSION_SAMPLE_LIMIT`] root-relative paths.
    pub samples: Vec<String>,
}

/// How many example paths one exclusion bucket keeps.
pub const EXCLUSION_SAMPLE_LIMIT: usize = 8;

/// The frozen project snapshot.
#[derive(Debug, Clone)]
pub struct Inventory {
    /// The root exactly as the caller named it.
    pub root: PathBuf,
    pub canonical_root: PathBuf,
    pub files: Vec<FileEntry>,
    /// SHA-256 over the sorted `relative\0sha256\n` table.
    pub fingerprint: String,
    pub excluded: Vec<Exclusion>,
    /// Root-relative tool output paths, excluded even if not yet created.
    pub tool_outputs: BTreeSet<String>,
}

impl Inventory {
    /// Walk `root` and freeze every request-candidate file.
    pub fn discover(root: &Path) -> Result<Inventory> {
        Self::discover_excluding(root, &[])
    }

    /// Walk `root`, excluding the tool's own output paths from the snapshot.
    ///
    /// A report and its measured spool are created inside the project in the
    /// common `--output report.jsonl` case. They must not change the project
    /// fingerprint, become request targets, or make the post-measured recheck
    /// report input drift. Paths are compared canonically relative to the
    /// canonical root; a not-yet-existing output is resolved through its
    /// canonical parent plus file name.
    pub fn discover_excluding(root: &Path, tool_outputs: &[PathBuf]) -> Result<Inventory> {
        let canonical_root = root
            .canonicalize()
            .with_context(|| format!("cannot canonicalize the project root {}", root.display()))?;
        if !canonical_root.is_dir() {
            bail!("the project root is not a directory: {}", root.display());
        }
        let mut excluded_outputs = HashSet::new();
        for path in tool_outputs {
            if let Some(relative) = tool_output_relative(&canonical_root, path) {
                excluded_outputs.insert(relative);
            }
        }
        let mut buckets: BTreeMap<ExclusionReason, (u64, Vec<String>)> = BTreeMap::new();
        let mut files = Vec::new();
        let mut visited_dirs = HashSet::new();
        let mut seen_files: HashMap<PathBuf, String> = HashMap::new();
        visited_dirs.insert(canonical_root.clone());

        walk_directory(
            &canonical_root,
            "",
            &WalkScope {
                canonical_root: &canonical_root,
                excluded_outputs: &excluded_outputs,
            },
            &mut visited_dirs,
            &mut seen_files,
            &mut files,
            &mut buckets,
        )?;
        files.sort_by(|left, right| left.relative.cmp(&right.relative));
        let fingerprint = file_table_fingerprint(&files);
        Ok(Inventory {
            root: root.to_path_buf(),
            canonical_root,
            files,
            fingerprint,
            excluded: buckets
                .into_iter()
                .map(|(reason, (count, samples))| Exclusion {
                    reason: reason.as_str().to_owned(),
                    count,
                    samples,
                })
                .collect(),
            tool_outputs: excluded_outputs.iter().cloned().collect(),
        })
    }

    /// Find one frozen file by its root-relative path.
    pub fn file(&self, relative: &str) -> Option<&FileEntry> {
        self.files
            .binary_search_by(|entry| entry.relative.as_str().cmp(relative))
            .ok()
            .map(|index| &self.files[index])
    }

    /// Re-read a frozen file and refuse if its bytes changed.
    ///
    /// Input drift is a refusal, not a warning: a case measured against bytes
    /// the plan did not name is not the case the plan describes.
    pub fn read_verified(&self, entry: &FileEntry) -> Result<String> {
        let bytes = fs::read(&entry.absolute)
            .with_context(|| format!("cannot re-read {}", entry.relative))?;
        let digest = sha256_bytes(&bytes);
        if digest != entry.sha256 {
            bail!(
                "input changed for {}: the plan froze sha256 {} but the file now hashes to {}",
                entry.relative,
                entry.sha256,
                digest
            );
        }
        String::from_utf8(bytes).with_context(|| {
            format!(
                "{} is not valid UTF-8, so it cannot carry source positions",
                entry.relative
            )
        })
    }
}

/// Resolve a configured output path to a canonical root-relative path.
///
/// The path may not exist yet; its canonical parent plus file name is used so
/// the initial snapshot and the post-measured recheck agree.
fn tool_output_relative(canonical_root: &Path, output: &Path) -> Option<String> {
    let absolute = if output.is_absolute() {
        output.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(output)
    };
    let normalized = if absolute.exists() {
        absolute.canonicalize().ok()?
    } else {
        let parent = absolute.parent()?.canonicalize().ok()?;
        parent.join(absolute.file_name()?)
    };
    if !normalized.starts_with(canonical_root) {
        return None;
    }
    let relative = normalized.strip_prefix(canonical_root).ok()?;
    if relative.as_os_str().is_empty() {
        return None;
    }
    Some(relative.to_string_lossy().replace('\\', "/"))
}

struct WalkScope<'a> {
    canonical_root: &'a Path,
    excluded_outputs: &'a HashSet<String>,
}

/// Depth-first walk that prefers physical entries over symlink aliases.
///
/// Sorting by `(is_symlink, name)` before recursing means a real directory is
/// visited before an alias to it, so a file reachable both ways is recorded
/// under its physical path. The visited sets make cycles and repeated targets
/// finite; every skip is recorded.
fn walk_directory(
    directory: &Path,
    relative_dir: &str,
    scope: &WalkScope<'_>,
    visited_dirs: &mut HashSet<PathBuf>,
    seen_files: &mut HashMap<PathBuf, String>,
    files: &mut Vec<FileEntry>,
    buckets: &mut BTreeMap<ExclusionReason, (u64, Vec<String>)>,
) -> Result<()> {
    let mut entries = match fs::read_dir(directory) {
        Ok(entries) => entries.collect::<std::io::Result<Vec<_>>>()?,
        Err(_) => {
            record(buckets, ExclusionReason::Unreadable, relative_dir);
            return Ok(());
        }
    };
    entries.sort_by_key(|entry| {
        let is_symlink = entry
            .path()
            .symlink_metadata()
            .map(|metadata| metadata.file_type().is_symlink())
            .unwrap_or(true);
        (is_symlink, entry.file_name())
    });
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        let relative = if relative_dir.is_empty() {
            name.clone()
        } else {
            format!("{relative_dir}/{name}")
        };
        if scope.excluded_outputs.contains(&relative) {
            record(buckets, ExclusionReason::ToolOutput, &relative);
            continue;
        }
        let path = entry.path();
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(_) => {
                record(buckets, ExclusionReason::Unreadable, &relative);
                continue;
            }
        };
        if metadata.file_type().is_symlink()
            && let Some(reason) = skipped_directory(&name)
        {
            record(buckets, reason, &relative);
            continue;
        }
        let target_metadata = match fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(_) => {
                record(buckets, ExclusionReason::Unreadable, &relative);
                continue;
            }
        };
        if target_metadata.is_dir() {
            if let Some(reason) = skipped_directory(&name) {
                record(buckets, reason, &relative);
                continue;
            }
            let canonical = match path.canonicalize() {
                Ok(canonical) => canonical,
                Err(_) => {
                    record(buckets, ExclusionReason::Unreadable, &relative);
                    continue;
                }
            };
            if !canonical.starts_with(scope.canonical_root) {
                record(buckets, ExclusionReason::SymlinkOutsideRoot, &relative);
                continue;
            }
            if !visited_dirs.insert(canonical.clone()) {
                record(buckets, ExclusionReason::DuplicateSymlink, &relative);
                continue;
            }
            walk_directory(
                &canonical,
                &relative,
                scope,
                visited_dirs,
                seen_files,
                files,
                buckets,
            )?;
        } else if target_metadata.is_file() {
            let canonical = match path.canonicalize() {
                Ok(canonical) => canonical,
                Err(_) => {
                    record(buckets, ExclusionReason::Unreadable, &relative);
                    continue;
                }
            };
            if !canonical.starts_with(scope.canonical_root) {
                record(buckets, ExclusionReason::SymlinkOutsideRoot, &relative);
                continue;
            }
            if seen_files.contains_key(&canonical) {
                record(buckets, ExclusionReason::DuplicateSymlink, &relative);
                continue;
            }
            let bytes = match fs::read(&canonical) {
                Ok(bytes) => bytes,
                Err(_) => {
                    record(buckets, ExclusionReason::Unreadable, &relative);
                    continue;
                }
            };
            let sha256 = sha256_bytes(&bytes);
            let utf8 = std::str::from_utf8(&bytes).is_ok();
            seen_files.insert(canonical.clone(), relative.clone());
            files.push(FileEntry {
                relative,
                absolute: canonical,
                sha256,
                size_bytes: bytes.len() as u64,
                utf8,
            });
        } else {
            record(buckets, ExclusionReason::Unreadable, &relative);
        }
    }
    Ok(())
}

/// The files selected for requests plus every reason a candidate was dropped.
#[derive(Debug, Clone)]
pub struct Selection {
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub explicit: Vec<String>,
    /// Selected root-relative paths, sorted.
    pub files: Vec<String>,
    pub excluded: Vec<Exclusion>,
    pub fingerprint: String,
}

impl Selection {
    /// Select exactly the explicitly named files, with no implicit fallback.
    ///
    /// The debug tool never turns "no target named" into "every source file":
    /// document methods must run only over files the caller named.
    pub fn explicit(
        inventory: &Inventory,
        explicit: &[PathBuf],
        file_budget: Option<u64>,
    ) -> Result<Selection> {
        let explicit = resolve_explicit(inventory, explicit)?;
        let mut buckets: BTreeMap<ExclusionReason, (u64, Vec<String>)> = BTreeMap::new();
        let mut selected = Vec::new();
        for relative in &explicit {
            match inventory.file(relative) {
                Some(entry) if entry.utf8 => selected.push(relative.clone()),
                Some(entry) => record(&mut buckets, ExclusionReason::NotUtf8, &entry.relative),
                None => {}
            }
        }
        selected.sort();
        selected.dedup();
        if let Some(budget) = file_budget {
            let budget = budget as usize;
            if selected.len() > budget {
                for relative in &selected[budget..] {
                    record(&mut buckets, ExclusionReason::FileBudget, relative);
                }
                selected.truncate(budget);
            }
        }
        let fingerprint = selected_fingerprint(inventory, &selected);
        Ok(Selection {
            include: Vec::new(),
            exclude: Vec::new(),
            explicit,
            files: selected,
            excluded: buckets
                .into_iter()
                .map(|(reason, (count, samples))| Exclusion {
                    reason: reason.as_str().to_owned(),
                    count,
                    samples,
                })
                .collect(),
            fingerprint,
        })
    }

    /// Apply the selection rules to `inventory`.
    pub fn build(
        inventory: &Inventory,
        include: &[String],
        exclude: &[String],
        explicit: &[PathBuf],
        file_budget: Option<u64>,
    ) -> Result<Selection> {
        let include_set = compile_globs(include, "--include")?;
        let exclude_set = compile_globs(exclude, "--exclude")?;
        let explicit = resolve_explicit(inventory, explicit)?;
        let explicit_set: HashSet<&str> = explicit.iter().map(String::as_str).collect();
        let mut buckets: BTreeMap<ExclusionReason, (u64, Vec<String>)> = BTreeMap::new();
        let mut selected = Vec::new();
        // An explicit `--file` is the precise target: the selection is exactly
        // those files, and include/exclude globs do not widen or narrow it.
        // They stay recorded so the run document shows what was asked for.
        if !explicit_set.is_empty() {
            for relative in &explicit {
                match inventory.file(relative) {
                    Some(entry) if entry.utf8 => selected.push(relative.clone()),
                    Some(entry) => record(&mut buckets, ExclusionReason::NotUtf8, &entry.relative),
                    None => {}
                }
            }
        }
        for entry in &inventory.files {
            if !explicit_set.is_empty() {
                break;
            }
            if let Some(set) = &exclude_set
                && set.is_match(&entry.relative)
            {
                record(&mut buckets, ExclusionReason::ExcludedGlob, &entry.relative);
                continue;
            }
            let included = match &include_set {
                Some(set) => set.is_match(&entry.relative),
                None => is_source(&entry.relative),
            };
            if !included {
                let reason = if include_set.is_some() {
                    ExclusionReason::NotIncluded
                } else {
                    ExclusionReason::NotSource
                };
                record(&mut buckets, reason, &entry.relative);
                continue;
            }
            if !entry.utf8 {
                record(&mut buckets, ExclusionReason::NotUtf8, &entry.relative);
                continue;
            }
            selected.push(entry.relative.clone());
        }
        selected.sort();
        selected.dedup();
        if let Some(budget) = file_budget {
            let budget = budget as usize;
            if selected.len() > budget {
                for relative in &selected[budget..] {
                    record(&mut buckets, ExclusionReason::FileBudget, relative);
                }
                selected.truncate(budget);
            }
        }
        let fingerprint = selected_fingerprint(inventory, &selected);
        Ok(Selection {
            include: include.to_vec(),
            exclude: exclude.to_vec(),
            explicit,
            fingerprint,
            files: selected,
            excluded: buckets
                .into_iter()
                .map(|(reason, (count, samples))| Exclusion {
                    reason: reason.as_str().to_owned(),
                    count,
                    samples,
                })
                .collect(),
        })
    }
}

/// SHA-256 over the selected files' relative paths and content hashes.
fn selected_fingerprint(inventory: &Inventory, selected: &[String]) -> String {
    let mut hasher = Sha256::new();
    for relative in selected {
        if let Some(entry) = inventory.file(relative) {
            hasher.update(relative.as_bytes());
            hasher.update([0]);
            hasher.update(entry.sha256.as_bytes());
            hasher.update(b"\n");
        }
    }
    format!("{:x}", hasher.finalize())
}

/// Resolve one caller-named path to a root-relative frozen file.
///
/// A relative path is resolved against the project root; an absolute one is
/// canonicalized and must stay inside it. Either way the file must be in the
/// frozen snapshot: a path the walk deliberately skipped (for example below
/// `node_modules`) is refused with that fact instead of being silently added.
pub fn resolve_relative(inventory: &Inventory, path: &Path) -> Result<String> {
    let candidate = if path.is_absolute() {
        path.to_path_buf()
    } else {
        inventory.root.join(path)
    };
    let canonical = candidate
        .canonicalize()
        .with_context(|| format!("{} does not exist", path.display()))?;
    if !canonical.starts_with(&inventory.canonical_root) {
        bail!(
            "{} is outside the project root {}",
            path.display(),
            inventory.root.display()
        );
    }
    let relative = canonical
        .strip_prefix(&inventory.canonical_root)
        .expect("checked above")
        .to_string_lossy()
        .replace('\\', "/");
    if inventory.tool_outputs.contains(&relative) {
        bail!(
            "{} is the tool's own output ({relative}) and is not a request target",
            path.display()
        );
    }
    if inventory.file(&relative).is_none() {
        bail!(
            "{} resolves to {relative}, which is not in the frozen inventory \
             (the walk skips VCS, build, editor and dependency directories; see the run record)",
            path.display()
        );
    }
    Ok(relative)
}

/// Resolve `--file` arguments to root-relative paths.
fn resolve_explicit(inventory: &Inventory, explicit: &[PathBuf]) -> Result<Vec<String>> {
    let mut resolved = Vec::new();
    for path in explicit {
        let relative = resolve_relative(inventory, path)
            .map_err(|error| anyhow::anyhow!("request target {}: {error:#}", path.display()))?;
        resolved.push(relative);
    }
    resolved.sort();
    resolved.dedup();
    Ok(resolved)
}

/// Whether the path has a default ArkTS/TypeScript source extension.
pub fn is_source(relative: &str) -> bool {
    Path::new(relative)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            DEFAULT_SOURCE_EXTENSIONS.contains(&extension.to_ascii_lowercase().as_str())
        })
}

/// Normalize a path lexically (`.` and `..`), without touching the filesystem.
pub fn normalize_lexically(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

fn skipped_directory(name: &str) -> Option<ExclusionReason> {
    match name {
        ".git" => Some(ExclusionReason::VcsMetadata),
        "build" | ".hvigor" => Some(ExclusionReason::BuildOutput),
        ".idea" | ".vscode" => Some(ExclusionReason::IdeMetadata),
        "node_modules" | "oh_modules" => Some(ExclusionReason::VendorDependencies),
        _ => None,
    }
}

fn compile_globs(patterns: &[String], flag: &str) -> Result<Option<GlobSet>> {
    if patterns.is_empty() {
        return Ok(None);
    }
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        let glob = Glob::new(pattern)
            .with_context(|| format!("{flag} value {pattern:?} is not a valid glob"))?;
        builder.add(glob);
    }
    Ok(Some(builder.build()?))
}

fn record(
    buckets: &mut BTreeMap<ExclusionReason, (u64, Vec<String>)>,
    reason: ExclusionReason,
    path: &str,
) {
    let (count, samples) = buckets.entry(reason).or_default();
    *count += 1;
    if samples.len() < EXCLUSION_SAMPLE_LIMIT {
        samples.push(path.to_owned());
    }
}

/// SHA-256 over a sorted file table, independent of the absolute root.
pub fn file_table_fingerprint(files: &[FileEntry]) -> String {
    let mut hasher = Sha256::new();
    for entry in files {
        hasher.update(entry.relative.as_bytes());
        hasher.update([0]);
        hasher.update(entry.sha256.as_bytes());
        hasher.update(b"\n");
    }
    format!("{:x}", hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(files: &[(&str, &str)]) -> tempfile::TempDir {
        let directory = tempfile::tempdir().unwrap();
        for (relative, contents) in files {
            let path = directory.path().join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, contents).unwrap();
        }
        directory
    }

    fn selected_names(selection: &Selection) -> Vec<&str> {
        selection.files.iter().map(String::as_str).collect()
    }

    fn reason_count(buckets: &[Exclusion], reason: ExclusionReason) -> u64 {
        buckets
            .iter()
            .find(|bucket| bucket.reason == reason.as_str())
            .map_or(0, |bucket| bucket.count)
    }

    #[test]
    fn default_selection_is_source_files_and_globs_narrow_or_widen_it() {
        let directory = fixture(&[
            ("entry/src/main/ets/pages/Index.ets", "let a = 1;\n"),
            ("entry/src/main/ets/model/Data.ts", "export const x = 1;\n"),
            ("AppScope/app.json5", "{}\n"),
            ("README.md", "# demo\n"),
        ]);
        let inventory = Inventory::discover(directory.path()).unwrap();
        let selection = Selection::build(&inventory, &[], &[], &[], None).unwrap();
        assert_eq!(
            selected_names(&selection),
            [
                "entry/src/main/ets/model/Data.ts",
                "entry/src/main/ets/pages/Index.ets"
            ]
        );
        // The JSON5 and Markdown files are recorded, not silently dropped.
        assert_eq!(
            reason_count(&selection.excluded, ExclusionReason::NotSource),
            2
        );

        let included =
            Selection::build(&inventory, &["**/*.json5".to_owned()], &[], &[], None).unwrap();
        assert_eq!(selected_names(&included), ["AppScope/app.json5"]);
        assert_eq!(
            reason_count(&included.excluded, ExclusionReason::NotIncluded),
            3
        );

        let excluded = Selection::build(
            &inventory,
            &[],
            &["entry/src/main/ets/model/**".to_owned()],
            &[],
            None,
        )
        .unwrap();
        assert_eq!(
            selected_names(&excluded),
            ["entry/src/main/ets/pages/Index.ets"]
        );
        assert_eq!(
            reason_count(&excluded.excluded, ExclusionReason::ExcludedGlob),
            1
        );
    }

    #[test]
    fn explicit_files_bypass_extension_and_include_and_must_be_frozen() {
        let directory = fixture(&[
            ("RouterConstants.ets", "export const x = 1;\n"),
            ("notes.json5", "{}\n"),
            ("node_modules/pkg/index.js", "x\n"),
        ]);
        let inventory = Inventory::discover(directory.path()).unwrap();
        let selection =
            Selection::build(&inventory, &[], &[], &[PathBuf::from("notes.json5")], None).unwrap();
        assert_eq!(selected_names(&selection), ["notes.json5"]);

        let error = Selection::build(
            &inventory,
            &[],
            &[],
            &[PathBuf::from("node_modules/pkg/index.js")],
            None,
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("not in the frozen inventory"));
        assert_eq!(
            reason_count(&inventory.excluded, ExclusionReason::VendorDependencies),
            1
        );
    }

    #[test]
    fn the_file_budget_drops_sorted_tail_with_a_reason() {
        let directory = fixture(&[("a.ets", "a\n"), ("b.ets", "b\n"), ("c.ets", "c\n")]);
        let inventory = Inventory::discover(directory.path()).unwrap();
        let selection = Selection::build(&inventory, &[], &[], &[], Some(2)).unwrap();
        assert_eq!(selected_names(&selection), ["a.ets", "b.ets"]);
        assert_eq!(
            reason_count(&selection.excluded, ExclusionReason::FileBudget),
            1
        );
    }

    #[test]
    fn the_fingerprint_is_stable_and_sensitive_to_content() {
        let directory = fixture(&[("a.ets", "one\n"), ("b.ets", "two\n")]);
        let inventory = Inventory::discover(directory.path()).unwrap();
        let again = Inventory::discover(directory.path()).unwrap();
        assert_eq!(inventory.fingerprint, again.fingerprint);
        let selection = Selection::build(&inventory, &[], &[], &[], None).unwrap();
        let again = Selection::build(&again, &[], &[], &[], None).unwrap();
        assert_eq!(selection.fingerprint, again.fingerprint);

        fs::write(directory.path().join("a.ets"), "three\n").unwrap();
        let changed = Inventory::discover(directory.path()).unwrap();
        assert_ne!(inventory.fingerprint, changed.fingerprint);
    }

    #[test]
    fn read_verified_refuses_input_drift() {
        let directory = fixture(&[("a.ets", "one\n")]);
        let inventory = Inventory::discover(directory.path()).unwrap();
        let entry = inventory.file("a.ets").unwrap();
        assert_eq!(inventory.read_verified(entry).unwrap(), "one\n");
        fs::write(directory.path().join("a.ets"), "two\n").unwrap();
        let error = inventory.read_verified(entry).unwrap_err();
        assert!(format!("{error:#}").contains("input changed"));
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_files_are_deduplicated_and_escaping_links_are_recorded() {
        use std::os::unix::fs::symlink;

        let directory = fixture(&[("real/a.ets", "a\n")]);
        symlink(
            directory.path().join("real/a.ets"),
            directory.path().join("alias.ets"),
        )
        .unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("outside.ets"), "outside\n").unwrap();
        symlink(
            outside.path().join("outside.ets"),
            directory.path().join("escape.ets"),
        )
        .unwrap();
        let inventory = Inventory::discover(directory.path()).unwrap();
        let names: Vec<&str> = inventory
            .files
            .iter()
            .map(|file| file.relative.as_str())
            .collect();
        assert_eq!(names, ["real/a.ets"]);
        assert_eq!(
            reason_count(&inventory.excluded, ExclusionReason::DuplicateSymlink),
            1
        );
        assert_eq!(
            reason_count(&inventory.excluded, ExclusionReason::SymlinkOutsideRoot),
            1
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_directory_cycle_is_visited_once() {
        use std::os::unix::fs::symlink;

        let directory = fixture(&[("src/a.ets", "a\n")]);
        symlink(
            directory.path().join("src"),
            directory.path().join("src/loop"),
        )
        .unwrap();
        let inventory = Inventory::discover(directory.path()).unwrap();
        let names: Vec<&str> = inventory
            .files
            .iter()
            .map(|file| file.relative.as_str())
            .collect();
        assert_eq!(names, ["src/a.ets"]);
        assert_eq!(
            reason_count(&inventory.excluded, ExclusionReason::DuplicateSymlink),
            1
        );
    }

    #[test]
    fn skipped_directories_are_reported_with_samples() {
        let directory = fixture(&[
            ("src/a.ets", "a\n"),
            ("build/out.ets", "out\n"),
            ("node_modules/x/y.ets", "y\n"),
            (".git/config", "[core]\n"),
        ]);
        let inventory = Inventory::discover(directory.path()).unwrap();
        assert_eq!(inventory.files.len(), 1);
        assert_eq!(
            reason_count(&inventory.excluded, ExclusionReason::BuildOutput),
            1
        );
        assert_eq!(
            reason_count(&inventory.excluded, ExclusionReason::VendorDependencies),
            1
        );
        assert_eq!(
            reason_count(&inventory.excluded, ExclusionReason::VcsMetadata),
            1
        );
        let build = inventory
            .excluded
            .iter()
            .find(|bucket| bucket.reason == "build-output")
            .unwrap();
        assert_eq!(build.samples, ["build"]);
    }

    #[test]
    fn non_utf8_candidates_are_excluded_with_a_reason() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join("binary.ets"), [0xff, 0xfe, 0x00]).unwrap();
        let inventory = Inventory::discover(directory.path()).unwrap();
        let selection = Selection::build(&inventory, &[], &[], &[], None).unwrap();
        assert!(selection.files.is_empty());
        assert_eq!(
            reason_count(&selection.excluded, ExclusionReason::NotUtf8),
            1
        );
    }

    #[test]
    fn a_bad_glob_is_a_usage_error() {
        let directory = fixture(&[("a.ets", "a\n")]);
        let inventory = Inventory::discover(directory.path()).unwrap();
        let error = Selection::build(&inventory, &["{".to_owned()], &[], &[], None).unwrap_err();
        assert!(format!("{error:#}").contains("--include"));
    }

    #[test]
    fn normalize_lexically_removes_dots_without_the_filesystem() {
        assert_eq!(
            normalize_lexically(Path::new("/a/./b/../c")),
            PathBuf::from("/a/c")
        );
    }
    #[test]
    fn tool_outputs_are_excluded_only_while_they_exist() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        fs::write(root.join("a.ets"), "let a = 1;\n").unwrap();
        let report = root.join("report.jsonl");
        let spool = root.join("report.jsonl.measured.jsonl");
        let before = Inventory::discover_excluding(root, &[report.clone(), spool.clone()]).unwrap();
        assert_eq!(before.files.len(), 1);
        assert_eq!(before.tool_outputs.len(), 2);
        assert!(
            before
                .excluded
                .iter()
                .all(|exclusion| exclusion.reason != "tool-output"),
            "absent outputs are not recorded as exclusions"
        );

        fs::write(&report, "{}").unwrap();
        fs::write(&spool, "{}").unwrap();
        let after = Inventory::discover_excluding(root, &[report, spool]).unwrap();
        assert_eq!(after.files.len(), 1);
        let tool_output = after
            .excluded
            .iter()
            .find(|exclusion| exclusion.reason == "tool-output")
            .expect("present outputs are recorded");
        assert_eq!(tool_output.count, 2);
        assert_eq!(before.fingerprint, after.fingerprint);
    }

    #[test]
    fn relative_tool_output_is_resolved_against_the_current_directory() {
        struct CwdGuard(PathBuf);
        impl Drop for CwdGuard {
            fn drop(&mut self) {
                let _ = std::env::set_current_dir(&self.0);
            }
        }
        let previous = std::env::current_dir().unwrap();
        let directory = tempfile::tempdir().unwrap();
        let project = directory.path().join("project");
        let sub = project.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(project.join("a.ets"), "let a = 1;\n").unwrap();

        std::env::set_current_dir(&sub).unwrap();
        let guard = CwdGuard(previous.clone());
        let relative = PathBuf::from("report.jsonl");
        let before =
            Inventory::discover_excluding(&project, std::slice::from_ref(&relative)).unwrap();
        assert!(
            before.tool_outputs.contains("sub/report.jsonl"),
            "relative output resolves through cwd, not the project root"
        );
        assert!(
            before
                .excluded
                .iter()
                .all(|exclusion| exclusion.reason != "tool-output")
        );
        fs::write(sub.join("report.jsonl"), "{}").unwrap();
        let after = Inventory::discover_excluding(&project, &[relative]).unwrap();
        let tool_output = after
            .excluded
            .iter()
            .find(|exclusion| exclusion.reason == "tool-output")
            .unwrap();
        assert_eq!(tool_output.samples, ["sub/report.jsonl"]);
        drop(guard);

        let outside = tempfile::tempdir().unwrap();
        std::env::set_current_dir(outside.path()).unwrap();
        let guard = CwdGuard(previous);
        let inventory =
            Inventory::discover_excluding(&project, &[PathBuf::from("report.jsonl")]).unwrap();
        assert!(inventory.tool_outputs.is_empty());
        assert!(
            inventory
                .excluded
                .iter()
                .all(|exclusion| exclusion.reason != "tool-output")
        );
        drop(guard);
    }
}
