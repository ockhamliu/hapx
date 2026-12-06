// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! `hapx check --watch`: continuous native check rounds.
//!
//! Watching is an explicit mode ([`CheckArgs::watch`](super::CheckArgs)), not a
//! default. A watch round **is** one `hapx check` round, reusing the command's
//! discovery, shared selection, native plan, in-process `CheckSession` execution
//! and result model. There is no second success rule, no compile plan and no
//! external process in this path; the round's `hapx-check/3` result is the only
//! verdict.
//!
//! # Rounds bind to inputs
//!
//! Every round carries a monotonically increasing `generation` and starts only
//! after a change batch. A previous round's success is never reused as this
//! round's answer, and a round that fails, is cancelled, cannot start or is
//! incomplete is never `clean`.
//!
//! What a round does reuse is the analysis host and the validated plan: the
//! owning module classifies the batch (`arkts_lsp::check::Invalidation`) into
//! publish-and-report, re-enumerate, or rebuild-the-workspace. A plain source
//! edit therefore costs the batch's own reads plus one check of every target —
//! no second project discovery, no second SDK scan, no read of an unchanged
//! file — while a creation, deletion, manifest, dependency, overflow or
//! environment change takes the conservative path. That classification, the
//! per-round invariant and the equivalence with a fresh session are documented
//! in [commands.md](../../../../docs/commands.md#check-watch-incremental-rounds).
//! The loop itself only frames rounds: it never interprets a path.
//!
//! # Event watermark and stale reports
//!
//! A batch carries the highest watcher event sequence it absorbed, and the round
//! reports it as its `watermark`. After the round's analysis, the loop asks the
//! [`ChangeSource`] whether a newer relevant event is already enqueued: if it
//! is, the round's outcome is framed `stale`, because the report describes the
//! inputs up to its watermark and a follow-up round is already waiting. `stale`
//! changes no verdict — the round did check what it applied — and the waiting
//! event stays in the bounded queue for the next round. This is a queue
//! watermark at the emit boundary, not filesystem snapshot isolation.
//!
//! # Output framing
//!
//! `--watch --json` emits one versioned event per line (`hapx-check-watch/2`):
//! `watch-start`, `round-start`, `round-complete`, `round-failed`,
//! `round-incomplete`, `round-cancelled`, `round-error`, `watch-cancelled`,
//! `watch-fatal`. The one-shot `hapx-check/3` document is embedded under `result`
//! and not redefined here. `--jq` filters each event and cannot change the
//! process status; text mode prints the same framing. SARIF is a complete
//! document and is refused with `--watch` before any round starts.
//!
//! # Change detection
//!
//! Production uses `notify` over the project and every registered analysis
//! input root. The loader consumes installed packages, their declaration
//! surfaces, resources and `.ohpm/lock.json5`; a change below an `oh_modules`
//! root is therefore an input change and must start the next round. Only
//! explicitly registered build outputs, VCS/IDE caches and editor temporary
//! files are filtered, so a dependency declaration or an atomic package
//! replacement wakes the watch without turning an installer's output into a
//! storm. Events are coalesced over a short debounce into a bounded path batch
//! (path, created/changed/deleted kind, target certainty and a rescan flag); a
//! cap or channel overflow is reported on the round event and recovered by the
//! next round's full rescan. The watcher is a seam ([`ChangeSource`]), so tests
//! drive scripted batches, failures and cancellation.
//!
//! The selected analysis environment is watched too, but bounded: the SDK's
//! declaration roots, the schema adapter's files and the toolchain-selection
//! documents. An event there is an environment change; a registration failure
//! degrades the round (incomplete) instead of silently trusting stale environment
//! facts, while a project-input failure stays fatal.
//!
//! # Exit contract
//!
//! A failed round keeps the watch running. Only cancellation and a fatal
//! infrastructure failure stop it, and both exit non-zero (`3`); a watch
//! process never turns a failed round into success.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs,
    io::Write,
    path::{Component, Path, PathBuf},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel},
    },
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result};
use arkts_lsp::analysis::host::WatchedChangeKind;
use arkts_lsp::check::CheckObserver;
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use serde::Serialize;

use crate::{context::Context, interrupt, output};

use super::{
    CheckPlan, CheckRequest,
    report::{CheckResult, Diagnostic, EffectiveContext, Outcome},
    stream::{DiagnosticSink, DiagnosticStream, StreamingObserver},
};

/// The schema identifier every watch event line carries.
pub(crate) const WATCH_SCHEMA: &str = "hapx-check-watch/2";

/// How long a burst of file events is coalesced before one round starts.
const WATCH_DEBOUNCE: Duration = Duration::from_millis(120);

/// How often a blocked watcher re-checks the process's interrupt flag.
const CANCEL_POLL: Duration = Duration::from_millis(100);

/// The most events one round may absorb; the rest are counted as overflow and
/// recovered by the round's own rescan.
const MAX_EVENTS_PER_ROUND: usize = 4096;

/// The channel capacity; a flood drops into the overflow flag instead of
/// growing without bound.
const EVENT_CHANNEL_CAPACITY: usize = MAX_EVENTS_PER_ROUND;

/// Components no analysis input lives below, wherever they appear.
///
/// `build` is deliberately absent: only the explicit generated roots below are
/// ignored, because a declared module or local dependency may legitimately sit
/// under a directory spelled `build`.
const NOISE_COMPONENTS: &[&str] = &[".git", ".idea", ".hvigor", ".preview", ".cxx", ".cache"];

/// A watched path and what the event said about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WatchChange {
    /// Absolute path the watcher reported.
    pub path: PathBuf,
    /// Created, changed or deleted, in the analysis layer's vocabulary.
    pub kind: WatchedChangeKind,
    /// What the path is, as far as the event proves. A deletion cannot prove a
    /// file, so it stays [`WatchTarget::Unknown`] unless the spelling proves a
    /// file extension.
    pub target: WatchTarget,
}

/// What one event proves about the changed path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WatchTarget {
    File,
    Directory,
    Unknown,
}

impl WatchTarget {
    /// Whether the batch must ask for a full rescan to know what changed.
    fn is_uncertain(self) -> bool {
        self == WatchTarget::Unknown
    }
}

/// One coalesced change batch, as a round sees it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct WatchBatch {
    /// How many relevant events the batch absorbed.
    pub changed: usize,
    /// Distinct paths after last-event-wins coalescing, bounded by the cap.
    pub changes: Vec<WatchChange>,
    /// At least one event was dropped by the bounded channel or the path cap.
    pub overflowed: bool,
    /// A directory/unknown event, rename with insufficient information, a
    /// watcher rescan request or an overflow means only a full rescan can
    /// describe the state.
    pub rescan_required: bool,
    /// The highest watcher event sequence this batch accounted for; `0` when it
    /// absorbed none.
    ///
    /// The sequence is the watcher's own order of *relevant* events, not a
    /// filesystem time: it is what the next round reports as the watermark of
    /// the inputs it applied, and what the loop compares with
    /// [`ChangeSource::pending`] to tell a current report from a superseded
    /// one. An overflowed batch accounts through the whole enqueued range,
    /// including the events the bounded channel dropped, because its rescan
    /// covers them.
    pub watermark: u64,
}

/// The analysis input closure a watch subscribes to.
///
/// `input_roots` are the declared roots the loader may read; a path below any
/// of them is relevant even when the root does not exist yet (the recovery
/// parent is watched so its creation is observed). `ignored_roots` are explicit
/// generated trees, never name components: a declared input root under a
/// directory spelled `build` is not hidden by a blanket rule.
///
/// `environment_*` describe the analysis environment rather than project input:
/// the selected SDK declaration trees (recursive), the small directories that
/// hold the selected toolchain's schema/selection files (non-recursive), and
/// the exact selection/schema documents. They are watched separately from the
/// project roots because a failed registration there is a degraded environment,
/// not a fatal watch, and because an event below one is an environment change
/// (`rebuild-environment`) rather than a project one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct WatchPlan {
    /// The project root; always watched recursively.
    pub project_root: PathBuf,
    /// The project, selected module, `oh_modules`, and local `file:` roots.
    pub input_roots: Vec<PathBuf>,
    /// Nearest existing parents of input roots that do not exist yet.
    pub recovery_roots: Vec<PathBuf>,
    /// Explicit build output, package-manager cache and VCS/IDE roots.
    pub ignored_roots: Vec<PathBuf>,
    /// The environment content a watch subscribes: SDK declaration roots and
    /// any small recursive environment trees.
    pub environment_roots: Vec<PathBuf>,
    /// Non-recursive environment directories: every direct child is relevant
    /// (selection/schema directories, toolchain registration entries).
    pub environment_dirs: Vec<PathBuf>,
    /// Exact environment documents (selection files and schema files).
    pub environment_files: Vec<PathBuf>,
}

impl WatchPlan {
    /// Discover the input closure of the selected modules.
    ///
    /// The loader reads the selected modules, their `oh_modules` roots, the
    /// project `oh_modules` and local `file:` dependencies; the project root is
    /// always included because discovery itself reads its manifests. Package
    /// entries that are symlinks are registered by their canonical target,
    /// because a recursive watch of the lexical project does not guarantee
    /// events from the target tree.
    pub(crate) fn discover(project_root: &Path, modules: &[PathBuf]) -> Self {
        let project_root = canonical(project_root);
        let mut input_roots = vec![project_root.clone()];
        let mut recovery_roots = Vec::new();
        let mut ignored_roots = Vec::new();

        for noise in [
            "build",
            "node_modules",
            ".hvigor",
            ".preview",
            ".cxx",
            ".cache",
        ] {
            ignored_roots.push(project_root.join(noise));
        }
        for noise in [".git", ".idea"] {
            ignored_roots.push(project_root.join(noise));
        }

        let project_modules = project_root.join("oh_modules");
        push_root(&mut input_roots, &project_modules);
        if !project_modules.exists()
            && let Some(parent) = nearest_existing_parent(&project_modules)
        {
            push_root(&mut recovery_roots, &parent);
        }
        scan_symlink_targets(&project_modules, &mut input_roots);

        for module in modules {
            let module_root = canonical(module);
            push_root(&mut input_roots, &module_root);
            for noise in [
                "build",
                "node_modules",
                ".hvigor",
                ".preview",
                ".cxx",
                ".cache",
            ] {
                ignored_roots.push(module_root.join(noise));
            }
            let module_oh_modules = module_root.join("oh_modules");
            push_root(&mut input_roots, &module_oh_modules);
            if !module_oh_modules.exists()
                && let Some(parent) = nearest_existing_parent(&module_oh_modules)
            {
                push_root(&mut recovery_roots, &parent);
            }
            scan_symlink_targets(&module_oh_modules, &mut input_roots);
            for dependency in local_dependencies(&module_root) {
                if dependency.exists() {
                    push_root(&mut input_roots, &dependency);
                    scan_symlink_targets(&dependency, &mut input_roots);
                } else {
                    push_root(&mut input_roots, &dependency);
                    if let Some(parent) = nearest_existing_parent(&dependency) {
                        push_root(&mut recovery_roots, &parent);
                    }
                }
            }
        }

        // A declared input root must never be hidden by a broader generated
        // root: e.g. a module at `build/entry` keeps `build` as an input.
        ignored_roots.retain(|ignored| {
            !input_roots
                .iter()
                .any(|root| root != &project_root && root.starts_with(ignored))
        });
        input_roots.sort();
        input_roots.dedup();
        recovery_roots.sort();
        recovery_roots.dedup();
        ignored_roots.sort();
        ignored_roots.dedup();

        Self {
            project_root,
            input_roots,
            recovery_roots,
            ignored_roots,
            environment_roots: Vec::new(),
            environment_dirs: Vec::new(),
            environment_files: Vec::new(),
        }
    }

    /// The same plan with the selected environment inputs added.
    ///
    /// The plan builder computes the cheap half (toolchain-selection files and
    /// the SDK declaration trees the selected root would expose); a watch adds
    /// the actual declaration roots after its first round, when the SDK model
    /// exists. The roots are canonicalized and deduplicated so a round that
    /// re-derives them does not churn the subscription set.
    pub(crate) fn with_environment(mut self, environment: EnvironmentInputs) -> Self {
        for root in environment.roots {
            push_root(&mut self.environment_roots, &root);
        }
        for dir in environment.dirs {
            push_root(&mut self.environment_dirs, &dir);
        }
        for file in environment.files {
            push_root(&mut self.environment_files, &file);
        }
        self.environment_roots.sort();
        self.environment_roots.dedup();
        self.environment_dirs.sort();
        self.environment_dirs.dedup();
        self.environment_files.sort();
        self.environment_files.dedup();
        self
    }

    /// Whether a reported path is an analysis input rather than generated or
    /// editor noise.
    pub(crate) fn is_relevant(&self, path: &Path) -> bool {
        // The lexical path is authoritative for a symlink event: a package
        // link that now points at a new tree is still a change below the
        // project, even though its target is not registered yet. The resolved
        // path covers `/var` -> `/private/var` spelling and events delivered
        // through a watched external target.
        self.is_relevant_normalized(path) || {
            let normalized = normalize_reported(path);
            normalized != path && self.is_relevant_normalized(&normalized)
        }
    }

    fn is_relevant_normalized(&self, path: &Path) -> bool {
        if self.ignored_roots.iter().any(|root| path.starts_with(root)) {
            return false;
        }
        if self.is_environment_path(path) {
            return true;
        }
        let Some(root) = self
            .input_roots
            .iter()
            .filter(|root| path.starts_with(root))
            .max_by_key(|root| root.components().count())
        else {
            return false;
        };
        let inside_external = !root.starts_with(&self.project_root);
        let Ok(relative) = path.strip_prefix(root) else {
            return false;
        };
        // Only names below the containing input root are noise. An ancestor
        // named `.cache`, `.git` or `node_modules` is where the project happens
        // to live, not a generated component of the project.
        for component in relative.components() {
            if let Component::Normal(name) = component {
                let name = name.to_string_lossy();
                if !inside_external && NOISE_COMPONENTS.contains(&name.as_ref()) {
                    return false;
                }
                if name == "node_modules" && !inside_external {
                    return false;
                }
            }
        }
        let Some(name) = path.file_name().map(|name| name.to_string_lossy()) else {
            return false;
        };
        if name == ".DS_Store" || is_editor_noise(&name) {
            return false;
        }
        true
    }

    /// Whether `path` is analysis environment: below an SDK declaration root, a
    /// direct child of an environment directory, one of the exact environment
    /// documents, or an ancestor of any of those (the creation of a directory on
    /// the way to a missing input must wake the round).
    fn is_environment_path(&self, path: &Path) -> bool {
        if self
            .environment_roots
            .iter()
            .any(|root| path.starts_with(root))
        {
            return true;
        }
        if self
            .environment_dirs
            .iter()
            .any(|dir| path.parent() == Some(dir.as_path()) || path == dir)
        {
            return true;
        }
        self.environment_files
            .iter()
            .any(|file| path == file || path.starts_with(file) || file.starts_with(path))
            || self
                .environment_dirs
                .iter()
                .any(|dir| dir.starts_with(path))
            || self
                .environment_roots
                .iter()
                .any(|root| root.starts_with(path))
    }

    /// The minimal set of roots to subscribe to. The project root covers every
    /// in-project root; external roots and recovery parents are added only when
    /// no already-selected root contains them.
    ///
    /// Environment subscriptions carry [`WatchSubscriptionKind::Environment`] so
    /// a registration failure degrades the watch instead of killing it; a
    /// project root that already covers an environment path is still the
    /// project subscription, because its failure is fatal.
    pub(crate) fn subscriptions(&self) -> Vec<WatchSubscription> {
        let mut roots: Vec<WatchSubscription> = Vec::new();
        let add = |roots: &mut Vec<WatchSubscription>, sub: WatchSubscription| {
            if sub.path.parent().is_none() {
                return;
            }
            let covered = roots.iter().position(|selected| {
                selected.path == sub.path
                    || (selected.recursive && sub.path.starts_with(&selected.path))
            });
            if let Some(index) = covered {
                if roots[index].path == sub.path
                    && roots[index].kind == WatchSubscriptionKind::Environment
                    && sub.kind == WatchSubscriptionKind::Project
                {
                    roots[index] = sub;
                }
                return;
            }
            // A new recursive subscription supersedes non-recursive descendants
            // at the same or deeper paths; a non-recursive one covers only its
            // exact path.
            roots.retain(|selected| {
                selected.path != sub.path
                    && !(sub.recursive && selected.path.starts_with(&sub.path))
            });
            roots.push(sub);
        };
        for root in &self.input_roots {
            let path = if root.exists() {
                canonical(root)
            } else {
                match nearest_existing_parent(root) {
                    Some(parent) => parent,
                    None => continue,
                }
            };
            add(
                &mut roots,
                WatchSubscription {
                    path,
                    recursive: true,
                    kind: WatchSubscriptionKind::Project,
                },
            );
        }
        for root in &self.recovery_roots {
            add(
                &mut roots,
                WatchSubscription {
                    path: root.clone(),
                    recursive: true,
                    kind: WatchSubscriptionKind::Project,
                },
            );
        }
        for root in &self.environment_roots {
            let path = if root.exists() {
                canonical(root)
            } else {
                match nearest_existing_parent(root) {
                    Some(parent) => parent,
                    None => continue,
                }
            };
            add(
                &mut roots,
                WatchSubscription {
                    path,
                    recursive: true,
                    kind: WatchSubscriptionKind::Environment,
                },
            );
        }
        for dir in &self.environment_dirs {
            if dir.parent().is_none() {
                continue;
            }
            add(
                &mut roots,
                WatchSubscription {
                    path: if dir.exists() {
                        canonical(dir)
                    } else {
                        match nearest_existing_parent(dir) {
                            Some(parent) => parent,
                            None => continue,
                        }
                    },
                    recursive: false,
                    kind: WatchSubscriptionKind::Environment,
                },
            );
        }
        for file in &self.environment_files {
            let Some(parent) = file.parent() else {
                continue;
            };
            add(
                &mut roots,
                WatchSubscription {
                    path: if parent.exists() {
                        canonical(parent)
                    } else {
                        match nearest_existing_parent(parent) {
                            Some(grandparent) => grandparent,
                            None => continue,
                        }
                    },
                    recursive: false,
                    kind: WatchSubscriptionKind::Environment,
                },
            );
        }
        roots.sort();
        roots
    }
}

/// Why a subscription exists: project inputs fail the watch fatally, environment
/// inputs degrade the round.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum WatchSubscriptionKind {
    Environment,
    Project,
}

/// One watcher subscription: a path, its recursion, and what its failure means.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct WatchSubscription {
    pub path: PathBuf,
    pub recursive: bool,
    pub kind: WatchSubscriptionKind,
}

/// The cheap environment half a plan can compute before an SDK model exists,
/// plus the exact toolchain-selection documents whose content decides the
/// environment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct EnvironmentInputs {
    /// Recursive environment roots (SDK declaration trees, JAR directories).
    pub roots: Vec<PathBuf>,
    /// Non-recursive environment directories (schema and selection parents,
    /// toolchain registration entries).
    pub dirs: Vec<PathBuf>,
    /// Exact environment documents (selection configuration and schema files).
    pub files: Vec<PathBuf>,
    /// The subset of `files` that decides the selected toolchain: hashed into
    /// the workspace identity.
    pub selection_files: Vec<PathBuf>,
    /// Environment inputs that could not be resolved while planning.
    ///
    /// A degraded environment is still watchable (the resolvable half is
    /// subscribed), but the watch says what it could not observe instead of
    /// silently claiming full coverage.
    pub warnings: Vec<String>,
}

/// Canonical spelling when the path exists, or the canonical parent plus the
/// last component when it does not.
///
/// A deleted or not-yet-created path cannot be canonicalized; resolving its
/// parent keeps a macOS `/var` -> `/private/var` root comparable with the
/// watcher's event spelling without guessing the path's content.
fn canonical(path: &Path) -> PathBuf {
    let mut current = path.to_path_buf();
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(mut canonical) = fs::canonicalize(&current) {
            for part in missing.iter().rev() {
                canonical.push(part);
            }
            return canonical;
        }
        let Some(name) = current.file_name().map(std::ffi::OsStr::to_os_string) else {
            return path.to_path_buf();
        };
        missing.push(name);
        let Some(parent) = current.parent() else {
            return path.to_path_buf();
        };
        current = parent.to_path_buf();
    }
}

fn normalize_reported(path: &Path) -> PathBuf {
    canonical(path)
}

fn push_root(roots: &mut Vec<PathBuf>, root: &Path) {
    let root = canonical(root);
    if !roots.contains(&root) {
        roots.push(root);
    }
}

/// The nearest ancestor that exists, so a missing external root can still be
/// observed when it is created.
fn nearest_existing_parent(path: &Path) -> Option<PathBuf> {
    let mut current = path.parent();
    while let Some(parent) = current {
        if parent.is_dir() {
            let parent = canonical(parent);
            // Watching `/` (or a Windows volume root) would observe the whole
            // filesystem for one missing dependency. Refuse that trade-off;
            // the caller still records the declared input root.
            parent.parent()?;
            return Some(parent);
        }
        current = parent.parent();
    }
    None
}

/// Local `file:` dependencies of one module, canonicalized.
///
/// HarmonyOS spells a local package as `file:../lib` or `file:./har/lib.har`,
/// relative to the declaring module root. A missing target stays a declared
/// input root; its parent is registered as a recovery root by the caller.
fn local_dependencies(module_root: &Path) -> Vec<PathBuf> {
    let manifest = module_root.join("oh-package.json5");
    let Ok(text) = fs::read_to_string(&manifest) else {
        return Vec::new();
    };
    let Ok(package) = hapx_project::manifest::parse_oh_package(&text, &manifest) else {
        return Vec::new();
    };
    let mut roots = Vec::new();
    for constraint in package.dependencies.values() {
        let Some(relative) = constraint.strip_prefix("file:") else {
            continue;
        };
        let relative = relative.trim();
        if relative.is_empty() {
            continue;
        }
        let dependency = module_root.join(relative);
        if dependency.exists() {
            push_root(&mut roots, &dependency);
        } else {
            roots.push(dependency);
        }
    }
    roots
}

/// Register symlink targets below the `oh_modules` trees the loader reads.
///
/// A recursive watch of the lexical project may not follow an installed
/// package's symlink into another tree. Bound the walk because the number of
/// installed packages is not a project invariant.
fn scan_symlink_targets(root: &Path, input_roots: &mut Vec<PathBuf>) {
    if !root.is_dir() {
        return;
    }
    let mut budget = 512usize;
    scan_oh_modules(root, 0, &mut budget, input_roots);
}

fn scan_oh_modules(
    directory: &Path,
    depth: usize,
    budget: &mut usize,
    input_roots: &mut Vec<PathBuf>,
) {
    if depth > 6 || *budget == 0 {
        return;
    }
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    let mut entries: Vec<_> = entries.filter_map(std::result::Result::ok).collect();
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        if *budget == 0 {
            return;
        }
        *budget -= 1;
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            let Ok(target) = fs::canonicalize(&path) else {
                continue;
            };
            if target.is_dir() {
                push_root(input_roots, &target);
                scan_oh_modules(&target.join("oh_modules"), depth + 1, budget, input_roots);
            } else if target.is_file() {
                push_root(input_roots, &target);
            }
            continue;
        }
        if !file_type.is_dir() {
            continue;
        }
        if path.file_name().is_some_and(|name| name == "oh_modules")
            || path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with('@'))
        {
            scan_oh_modules(&path, depth + 1, budget, input_roots);
        } else {
            // A package directory (`pkg`, `pkg+1.0.0`, `@scope/pkg`): its own
            // nested installs are the next physical root.
            scan_oh_modules(&path.join("oh_modules"), depth + 1, budget, input_roots);
        }
    }
}

fn is_editor_noise(name: &str) -> bool {
    name.starts_with(".#")
        || (name.starts_with('#') && name.ends_with('#'))
        || name.ends_with('~')
        || name.ends_with(".swp")
        || name.ends_with(".swx")
        || name.ends_with(".tmp")
}

/// What the next batch look produced.
pub(crate) enum BatchOutcome {
    Ready(WatchBatch),
    Cancelled,
    Fatal(String),
}

/// The change-detection seam.
pub(crate) trait ChangeSource {
    /// Block until a relevant change batch exists, or the run is interrupted,
    /// or the watcher fails.
    fn next_batch(&mut self) -> BatchOutcome;

    /// Whether a relevant event is already enqueued that no returned batch has
    /// accounted for.
    ///
    /// Read **after** a round reports: a `true` answer means the report may
    /// already be superseded, so the round is framed `stale` rather than
    /// presented as the latest input. It is a best-effort mark, not filesystem
    /// snapshot isolation — the only state it observes is the watcher's own
    /// event queue.
    fn pending(&self) -> bool {
        false
    }

    /// Subscribe the plan's new roots before the round's baseline scan and
    /// release roots the plan no longer names.
    fn sync_roots(&mut self, _plan: &WatchPlan) -> Result<()> {
        Ok(())
    }

    /// Why the analysis environment is not fully observed, when it is not.
    ///
    /// A source that cannot subscribe an environment root reports it here rather
    /// than failing the watch: the loop turns the round incomplete and keeps
    /// watching, and the next `sync_roots` attempt is the recovery path.
    fn degraded(&self) -> Option<&str> {
        None
    }
}

/// Planner and executor of one watch round.
///
/// Production reuses [`super::build_plan`] and the long-lived
/// [`arkts_lsp::check::CheckWorkspace`]; tests script them, so the watch loop's
/// ordering, generations and withdrawals are assertable without a filesystem or
/// an SDK.
///
/// Both methods take the [`Trigger`] because a round's cost depends on what woke
/// it: a plan that only a plain source edit follows is reusable, while a
/// project-level batch must re-run discovery. The runner, not the loop, owns
/// that decision — the loop only frames the result.
pub(crate) trait RoundRunner {
    fn plan(&mut self, request: &CheckRequest, trigger: &Trigger) -> Result<CheckPlan>;
    /// Run one round. `observer` is the round's human diagnostic presenter,
    /// absent for the JSON event stream, `--short` and `--quiet`; the runner
    /// attaches it to the analysis it already owns and never interprets it.
    fn run_round(
        &mut self,
        plan: &CheckPlan,
        trigger: &Trigger,
        context: &Context,
        observer: Option<Arc<dyn CheckObserver>>,
    ) -> CheckResult;

    /// Tell the runner whether the environment watch is currently degraded.
    ///
    /// A degraded environment means the held host may have been built from facts
    /// nothing observes: the runner must re-plan and rebuild the workspace
    /// instead of publishing into it, and the loop marks the round incomplete.
    fn watch_health(&mut self, _degraded: Option<&str>) {}
}

/// Where a round came from, as the framing reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Trigger {
    Initial,
    Changes(WatchBatch),
}

impl Trigger {
    /// The change batch that woke this round, absent for the initial round.
    ///
    /// The round runner classifies it; the loop never interprets paths.
    pub(crate) fn batch(&self) -> Option<&WatchBatch> {
        match self {
            Self::Initial => None,
            Self::Changes(batch) => Some(batch),
        }
    }

    fn name(&self) -> &'static str {
        match self {
            Self::Initial => "initial",
            Self::Changes(_) => "changes",
        }
    }

    fn changed(&self) -> usize {
        match self {
            Self::Initial => 0,
            Self::Changes(batch) => batch.changed,
        }
    }

    /// The highest watcher sequence this round applied; `0` for the initial
    /// round, which applied no event.
    fn watermark(&self) -> u64 {
        match self {
            Self::Initial => 0,
            Self::Changes(batch) => batch.watermark,
        }
    }

    fn overflowed(&self) -> bool {
        match self {
            Self::Initial => false,
            Self::Changes(batch) => batch.overflowed,
        }
    }
}

/// The watch's one output sink.
///
/// A round streams a completed file's block while it runs, and the loop frames
/// the round before and after it. Both write the same stream, so it is shared:
/// whichever side holds the lock at a moment is the only writer, which keeps
/// the block and the round label in the order they happened. `run_watch` takes
/// it by value and the per-round presenter holds a clone; the sink is
/// `'static` because the checker's observer seam owns the presentation for the
/// duration of the round.
pub(crate) struct SharedWriter<W> {
    inner: Arc<Mutex<W>>,
}

impl<W> Clone for SharedWriter<W> {
    fn clone(&self) -> Self {
        SharedWriter {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<W> SharedWriter<W> {
    pub(crate) fn new(inner: W) -> SharedWriter<W> {
        SharedWriter {
            inner: Arc::new(Mutex::new(inner)),
        }
    }

    /// Run `operation` with the locked writer. A poisoned lock still exposes
    /// the writer: the failure that poisoned it belongs to the caller's
    /// presentation, not to the watch's verdict.
    pub(crate) fn with<T>(&self, operation: impl FnOnce(&mut W) -> T) -> T {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        operation(&mut guard)
    }
}

/// The projection-independent options of one watch.
pub(crate) struct WatchRender<'a> {
    /// `true` for the versioned JSON event stream, `false` for text framing.
    pub json: bool,
    /// The validated `--jq` filter; absent for the compact default stream.
    pub jq: Option<&'a output::JsonOutput>,
    /// `true` when the text framing renders `--short` diagnostic locations.
    pub short: bool,
    /// The colour decision resolved from the watch's stdout stream, passed to
    /// the shared diagnostic blocks as data.
    pub color: bool,
}

/// Run one watch until cancellation or a fatal infrastructure failure.
///
/// `initial_plan` is the validated first round; the caller builds it before
/// starting so invalid selection and usage errors stay usage errors instead of
/// becoming a watch that fails every round. Returns the process status: `3` for
/// cancellation and fatal failures, always, and never `0` for a watch that was
/// stopped (there is no success exit while watching).
pub(crate) fn run_watch<W: Write + Send + 'static>(
    request: &CheckRequest,
    initial_plan: CheckPlan,
    rounds: &mut dyn RoundRunner,
    source: &mut dyn ChangeSource,
    context: &Context,
    render: &WatchRender<'_>,
    out: SharedWriter<W>,
) -> i32 {
    let mut generation = 0u64;
    let mut round = 0u64;
    let mut previous: Option<Vec<Diagnostic>> = None;
    let mut pending_plan = Some(initial_plan);
    let mut trigger = Trigger::Initial;
    let mut last_degraded: Option<String> = None;
    let mut environment_warnings: BTreeSet<String> = BTreeSet::new();

    let initial_plan = pending_plan.as_ref().expect("the initial plan is present");
    let start_context = initial_plan.effective_context();
    if let Some(watch_plan) = initial_plan.watch.as_ref()
        && let Err(error) = source.sync_roots(watch_plan)
    {
        output::error(format_args!("cannot watch the analysis inputs: {error:#}"));
        return EXIT_WATCH_INTERNAL;
    }
    rounds.watch_health(source.degraded());
    if let Some(reason) = source.degraded() {
        output::warning(
            context,
            format_args!(
                "the analysis environment is not fully watched ({reason}); every round stays \
                 incomplete until the input can be subscribed"
            ),
        );
        last_degraded = Some(reason.to_owned());
    }
    if out
        .with(|writer| emit_start(&start_context, render, writer))
        .is_err()
    {
        return EXIT_WATCH_INTERNAL;
    }

    loop {
        if interrupt::token().is_cancelled() {
            return finish(
                &EventKind::WatchCancelled {
                    reason: "interrupted".to_owned(),
                },
                generation,
                round,
                render,
                &out,
                EXIT_WATCH_INTERNAL,
            );
        }
        round += 1;
        generation += 1;
        if out
            .with(|writer| emit_round_start(generation, round, &trigger, render, writer))
            .is_err()
        {
            return EXIT_WATCH_INTERNAL;
        }

        let plan = match pending_plan.take() {
            Some(plan) => plan,
            None => match rounds.plan(request, &trigger) {
                Ok(plan) => plan,
                Err(error) => {
                    if out
                        .with(|writer| {
                            emit_round_error(
                                generation,
                                round,
                                "plan",
                                &format!("{error:#}"),
                                render,
                                writer,
                            )
                        })
                        .is_err()
                    {
                        return EXIT_WATCH_INTERNAL;
                    }
                    output::error(format_args!("{error:#}"));
                    match wait_for_batch(source) {
                        Ok(batch) => {
                            trigger = Trigger::Changes(batch);
                            continue;
                        }
                        Err(exit) => {
                            return finish_watch_error(exit, generation, round, render, &out);
                        }
                    }
                }
            },
        };
        for warning in &plan.environment.warnings {
            if environment_warnings.insert(warning.clone()) {
                output::warning(context, format_args!("{warning}"));
            }
        }
        if let Some(watch_plan) = plan.watch.as_ref()
            && let Err(error) = source.sync_roots(watch_plan)
        {
            if out
                .with(|writer| {
                    emit_round_error(
                        generation,
                        round,
                        "watch",
                        &format!("{error:#}"),
                        render,
                        writer,
                    )
                })
                .is_err()
            {
                return EXIT_WATCH_INTERNAL;
            }
            output::error(format_args!("cannot watch the analysis inputs: {error:#}"));
            return finish(
                &EventKind::WatchFatal {
                    reason: format!("cannot watch the analysis inputs: {error:#}"),
                },
                generation,
                round,
                render,
                &out,
                EXIT_WATCH_INTERNAL,
            );
        }
        let degraded = source.degraded().map(str::to_owned);
        rounds.watch_health(degraded.as_deref());
        if degraded != last_degraded {
            match &degraded {
                Some(reason) => output::warning(
                    context,
                    format_args!(
                        "the analysis environment is not fully watched ({reason}); rounds stay \
                         incomplete until the input can be subscribed"
                    ),
                ),
                None => output::detail(
                    context,
                    "the analysis environment watch recovered".to_owned(),
                ),
            }
            last_degraded.clone_from(&degraded);
        }
        if context.verbose {
            for line in super::describe_plan(&plan) {
                output::detail(context, line);
            }
        }

        // Human text frames each round: a completed file's block is printed
        // while the round runs, and the round's closing label follows it. The
        // JSON event stream and `--short` carry no blocks and attach no
        // presenter.
        let round_stream = if !render.json && !render.short && !context.quiet {
            let sink: DiagnosticSink = {
                let writer = out.clone();
                Arc::new(move |text: &str| {
                    writer.with(|target| {
                        target.write_all(text.as_bytes())?;
                        target.flush()
                    })
                })
            };
            Some(DiagnosticStream::new(sink, render.color))
        } else {
            None
        };
        let observer = round_stream.as_ref().map(|stream| {
            Arc::new(StreamingObserver::new(stream.clone())) as Arc<dyn CheckObserver>
        });
        let mut result = rounds.run_round(&plan, &trigger, context, observer);
        if let Some(degradation) = &degraded {
            // A degraded environment is not a clean round: environment facts may
            // be unobserved, so a success must not present itself as complete. An
            // already-incomplete round keeps its own reason and gains this one. A
            // genuinely failed round keeps its `Failed` outcome, its
            // `round-failed` framing and its `--fail-on` gate.
            let note =
                format!("the analysis environment could not be fully watched: {degradation}");
            match &mut result.outcome {
                Outcome::Success => {
                    result.outcome = Outcome::Incomplete { reason: note };
                }
                Outcome::Incomplete { reason } => {
                    if !reason.contains(&note) {
                        reason.push_str("; ");
                        reason.push_str(&note);
                    }
                }
                Outcome::Failed { .. } => {}
            }
        }
        // The report is bound to the events this round applied. An event the
        // watcher already holds is *known newer input*: the round still reports
        // what it checked, but it must not be framed as the latest one.
        let stale = source.pending();
        let withdrawn = withdraw(&mut previous, &result);
        let kind = outcome_event(&result);
        let frame = OutcomeFrame {
            kind: &kind,
            result: &result,
            withdrawn: &withdrawn,
            stale,
        };
        if out
            .with(|writer| {
                emit_outcome(
                    generation,
                    round,
                    &frame,
                    render,
                    round_stream.as_deref(),
                    writer,
                )
            })
            .is_err()
        {
            return EXIT_WATCH_INTERNAL;
        }
        super::emit_notices(&result, context, !render.json && !render.short);
        if let Some(reason) = result.reason() {
            output::warning(context, format_args!("round {round} {reason}"));
        }

        if interrupt::token().is_cancelled() {
            return finish(
                &EventKind::WatchCancelled {
                    reason: "interrupted".to_owned(),
                },
                generation,
                round,
                render,
                &out,
                EXIT_WATCH_INTERNAL,
            );
        }
        match wait_for_batch(source) {
            Ok(batch) => trigger = Trigger::Changes(batch),
            Err(exit) => return finish_watch_error(exit, generation, round, render, &out),
        }
    }
}

/// The watch-internal exit code: `3` is the check's "did not complete" code and
/// is also what a stopped watch uses, because a watch never completed its
/// intended lifetime.
const EXIT_WATCH_INTERNAL: i32 = arkts_lsp::check::EXIT_INTERNAL;

fn wait_for_batch(source: &mut dyn ChangeSource) -> std::result::Result<WatchBatch, Stop> {
    match source.next_batch() {
        BatchOutcome::Ready(batch) => Ok(batch),
        BatchOutcome::Cancelled => Err(Stop::Cancelled),
        BatchOutcome::Fatal(reason) => Err(Stop::Fatal(reason)),
    }
}

enum Stop {
    Cancelled,
    Fatal(String),
}

fn finish_watch_error<W: Write>(
    stop: Stop,
    generation: u64,
    round: u64,
    render: &WatchRender<'_>,
    out: &SharedWriter<W>,
) -> i32 {
    match stop {
        Stop::Cancelled => finish(
            &EventKind::WatchCancelled {
                reason: "interrupted".to_owned(),
            },
            generation,
            round,
            render,
            out,
            EXIT_WATCH_INTERNAL,
        ),
        Stop::Fatal(reason) => {
            output::error(format_args!("watch stopped: {reason}"));
            finish(
                &EventKind::WatchFatal { reason },
                generation,
                round,
                render,
                out,
                EXIT_WATCH_INTERNAL,
            )
        }
    }
}

fn finish<W: Write>(
    kind: &EventKind,
    generation: u64,
    round: u64,
    render: &WatchRender<'_>,
    out: &SharedWriter<W>,
    code: i32,
) -> i32 {
    let _ = out.with(|writer| emit(generation, round, kind, render, writer));
    code
}

/// Drop the diagnostics the previous analysed round had and this one no longer
/// reports.
///
/// Withdrawal is only meaningful when the new round is complete; a cancelled or
/// otherwise incomplete round has not re-examined the old findings, so it
/// cannot say they are gone.
fn withdraw(previous: &mut Option<Vec<Diagnostic>>, result: &CheckResult) -> Vec<Diagnostic> {
    if !result.is_complete() {
        return Vec::new();
    }
    let current = result.diagnostics.clone();
    let withdrawn = previous
        .as_ref()
        .map(|old| {
            old.iter()
                .filter(|diagnostic| !current.contains(diagnostic))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    *previous = Some(current);
    withdrawn
}

/// The framing event a round earns.
#[derive(Debug, Clone, PartialEq, Eq)]
enum EventKind {
    RoundComplete,
    RoundFailed { reason: String },
    RoundIncomplete { reason: String },
    RoundCancelled { reason: String },
    WatchCancelled { reason: String },
    WatchFatal { reason: String },
}

impl EventKind {
    fn name(&self) -> &'static str {
        match self {
            Self::RoundComplete => "round-complete",
            Self::RoundFailed { .. } => "round-failed",
            Self::RoundIncomplete { .. } => "round-incomplete",
            Self::RoundCancelled { .. } => "round-cancelled",
            Self::WatchCancelled { .. } => "watch-cancelled",
            Self::WatchFatal { .. } => "watch-fatal",
        }
    }

    fn reason(&self) -> Option<&str> {
        match self {
            Self::RoundComplete => None,
            Self::RoundFailed { reason }
            | Self::RoundIncomplete { reason }
            | Self::RoundCancelled { reason }
            | Self::WatchCancelled { reason }
            | Self::WatchFatal { reason } => Some(reason),
        }
    }
}

fn outcome_event(result: &CheckResult) -> EventKind {
    match &result.outcome {
        Outcome::Success => EventKind::RoundComplete,
        Outcome::Failed { reason } => EventKind::RoundFailed {
            reason: reason.clone(),
        },
        Outcome::Incomplete { reason } => {
            if result.cancelled {
                EventKind::RoundCancelled {
                    reason: reason.clone(),
                }
            } else {
                EventKind::RoundIncomplete {
                    reason: reason.clone(),
                }
            }
        }
    }
}

#[derive(Serialize)]
struct JsonWatchStart<'a> {
    schema: &'static str,
    event: &'static str,
    context: &'a EffectiveContext,
    watch: JsonWatchConfig,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonWatchConfig {
    debounce_ms: u128,
    max_events_per_round: usize,
    ignore_generated: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonRoundStart {
    schema: &'static str,
    event: &'static str,
    generation: u64,
    round: u64,
    trigger: &'static str,
    changed: usize,
    overflowed: bool,
    /// The highest watcher sequence this round's batch accounted for.
    watermark: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonRoundError<'a> {
    schema: &'static str,
    event: &'static str,
    generation: u64,
    round: u64,
    phase: &'a str,
    reason: &'a str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonOutcome<'a> {
    schema: &'static str,
    event: &'static str,
    generation: u64,
    round: u64,
    result: serde_json::Value,
    withdrawn: Vec<&'a Diagnostic>,
    /// A newer relevant event was already enqueued when this round finished:
    /// the report describes the inputs up to the round's watermark, not the
    /// latest ones.
    stale: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonStop<'a> {
    schema: &'static str,
    event: &'static str,
    generation: u64,
    round: u64,
    reason: &'a str,
}

fn emit_start(
    context: &EffectiveContext,
    render: &WatchRender<'_>,
    out: &mut dyn Write,
) -> std::io::Result<()> {
    if render.json {
        emit_json_value(
            &JsonWatchStart {
                schema: WATCH_SCHEMA,
                event: "watch-start",
                context,
                watch: JsonWatchConfig {
                    debounce_ms: WATCH_DEBOUNCE.as_millis(),
                    max_events_per_round: MAX_EVENTS_PER_ROUND,
                    ignore_generated: true,
                },
            },
            render,
            out,
        )
    } else {
        let sdk = context.sdk.root.as_ref().map_or_else(
            || "(unresolved)".to_owned(),
            |root| root.display().to_string(),
        );
        write_line(
            out,
            &format!(
                "watch started: project {} product {} buildMode {} modules {} sdk {}",
                context.project.display(),
                context.product,
                context.build_mode,
                if context.modules.is_empty() {
                    "(none)".to_owned()
                } else {
                    context.modules.join(",")
                },
                sdk
            ),
        )
    }
}

fn emit_round_start(
    generation: u64,
    round: u64,
    trigger: &Trigger,
    render: &WatchRender<'_>,
    out: &mut dyn Write,
) -> std::io::Result<()> {
    if render.json {
        emit_json_value(
            &JsonRoundStart {
                schema: WATCH_SCHEMA,
                event: "round-start",
                generation,
                round,
                trigger: trigger.name(),
                changed: trigger.changed(),
                overflowed: trigger.overflowed(),
                watermark: trigger.watermark(),
            },
            render,
            out,
        )
    } else {
        write_line(
            out,
            &format!(
                "round {round} start (generation {generation}, trigger {}{})",
                trigger.name(),
                if trigger.overflowed() {
                    ", overflowed"
                } else {
                    ""
                }
            ),
        )
    }
}

fn emit_round_error(
    generation: u64,
    round: u64,
    phase: &str,
    reason: &str,
    render: &WatchRender<'_>,
    out: &mut dyn Write,
) -> std::io::Result<()> {
    if render.json {
        emit_json_value(
            &JsonRoundError {
                schema: WATCH_SCHEMA,
                event: "round-error",
                generation,
                round,
                phase,
                reason,
            },
            render,
            out,
        )
    } else {
        write_line(out, &format!("round {round} error ({phase}): {reason}"))
    }
}

/// One round's outcome, as the framing renders it.
struct OutcomeFrame<'a> {
    kind: &'a EventKind,
    result: &'a CheckResult,
    withdrawn: &'a [Diagnostic],
    /// A newer relevant event was already enqueued when the round finished.
    stale: bool,
}

fn emit_outcome(
    generation: u64,
    round: u64,
    frame: &OutcomeFrame<'_>,
    render: &WatchRender<'_>,
    stream: Option<&DiagnosticStream>,
    out: &mut dyn Write,
) -> std::io::Result<()> {
    let OutcomeFrame {
        kind,
        result,
        withdrawn,
        stale,
    } = frame;
    if render.json {
        emit_json_value(
            &JsonOutcome {
                schema: WATCH_SCHEMA,
                event: kind.name(),
                generation,
                round,
                result: result.to_json(),
                withdrawn: withdrawn.iter().collect(),
                stale: *stale,
            },
            render,
            out,
        )
    } else {
        let diagnostics = if render.short {
            result.render(arkts_lsp::check::Format::Short)
        } else {
            // The stream already wrote the per-target blocks; this rendering
            // owes only what it did not (late configuration diagnostics, a
            // batch whose write failed). Every round builds a new stream, so a
            // diagnostic that persists across rounds is printed again.
            let options = arkts_lsp::check::render::RenderOptions {
                color: render.color,
                ..arkts_lsp::check::render::RenderOptions::default()
            };
            match stream {
                Some(stream) => {
                    result.render_human_excluding(&options, |diagnostic| stream.printed(diagnostic))
                }
                None => result.render_with_options(arkts_lsp::check::Format::Human, &options),
            }
        };
        if !diagnostics.is_empty() {
            if stream.is_some_and(DiagnosticStream::printed_any) {
                out.write_all(b"\n")?;
            }
            out.write_all(diagnostics.as_bytes())?;
        }
        for diagnostic in *withdrawn {
            write_line(
                out,
                &format!(
                    "withdrawn: {}:{}:{}: {} [{}]",
                    diagnostic.path,
                    diagnostic.line,
                    diagnostic.column,
                    diagnostic.message,
                    diagnostic.rule
                ),
            )?;
        }
        let label = match kind {
            EventKind::RoundComplete => format!("round {round} complete: success"),
            EventKind::RoundFailed { reason } => format!("round {round} failed: {reason}"),
            EventKind::RoundIncomplete { reason } => format!("round {round} incomplete: {reason}"),
            EventKind::RoundCancelled { reason } => format!("round {round} cancelled: {reason}"),
            _ => format!("round {round} complete"),
        };
        let label = if *stale {
            // The round's own verdict is unchanged: it did check the inputs it
            // applied. What it cannot claim is that those were the latest.
            format!("{label} (stale: a newer change was already waiting)")
        } else {
            label
        };
        write_line(out, &label)
    }
}

fn emit(
    generation: u64,
    round: u64,
    kind: &EventKind,
    render: &WatchRender<'_>,
    out: &mut dyn Write,
) -> std::io::Result<()> {
    if render.json {
        emit_json_value(
            &JsonStop {
                schema: WATCH_SCHEMA,
                event: kind.name(),
                generation,
                round,
                reason: kind.reason().unwrap_or_default(),
            },
            render,
            out,
        )
    } else {
        let line = match kind {
            EventKind::WatchCancelled { .. } => "watch cancelled".to_owned(),
            EventKind::WatchFatal { reason } => format!("watch fatal: {reason}"),
            _ => format!("round {round} {}", kind.name()),
        };
        write_line(out, &line)
    }
}

fn emit_json_value<T: Serialize>(
    value: &T,
    render: &WatchRender<'_>,
    out: &mut dyn Write,
) -> std::io::Result<()> {
    let value = serde_json::to_value(value).expect("the watch event serializes");
    match render.jq {
        Some(filter) => {
            let text = filter
                .format(&value)
                .map_err(|error| std::io::Error::other(error.to_string()))?;
            out.write_all(text.as_bytes())?;
            if !text.ends_with('\n') {
                out.write_all(b"\n")?;
            }
        }
        None => {
            out.write_all(
                serde_json::to_string(&value)
                    .expect("the event serializes")
                    .as_bytes(),
            )?;
            out.write_all(b"\n")?;
        }
    }
    out.flush()
}

fn write_line(out: &mut dyn Write, line: &str) -> std::io::Result<()> {
    out.write_all(line.as_bytes())?;
    out.write_all(b"\n")?;
    out.flush()
}

enum RawEvent {
    Changes {
        changes: Vec<WatchChange>,
        rescan_required: bool,
        /// The watcher's sequence for this event, used as the batch watermark.
        sequence: u64,
    },
    Failure(String),
}

/// The production change source: `notify` events, filtered and coalesced.
pub(crate) struct NotifySource {
    watcher: RecommendedWatcher,
    receiver: Receiver<RawEvent>,
    overflowed: Arc<AtomicBool>,
    /// A watcher failure must survive a full event channel: the bounded queue
    /// only carries changes, and dropping the error would turn a dead watcher
    /// into an idle lookalike.
    failure: Arc<Mutex<Option<String>>>,
    plan: Arc<RwLock<WatchPlan>>,
    watched: BTreeMap<PathBuf, WatchSubscription>,
    /// Environment roots that could not be subscribed on the last sync.
    ///
    /// The watch keeps running: the loop marks each round incomplete with this
    /// reason, and the next `sync_roots` retries the registration. A project
    /// input failure is still fatal; only the environment degrades.
    degraded: Option<String>,
    /// The sequence assigned to the last relevant event the callback enqueued
    /// **or dropped** (a dropped event is knowledge too: it forces a rescan).
    enqueued: Arc<AtomicU64>,
    /// The highest sequence a returned batch has accounted for.
    delivered: Arc<AtomicU64>,
}

impl NotifySource {
    pub(crate) fn open(plan: WatchPlan) -> Result<Self> {
        let (sender, receiver): (SyncSender<RawEvent>, Receiver<RawEvent>) =
            sync_channel(EVENT_CHANNEL_CAPACITY);
        let overflowed = Arc::new(AtomicBool::new(false));
        let failure = Arc::new(Mutex::new(None));
        let enqueued = Arc::new(AtomicU64::new(0));
        let delivered = Arc::new(AtomicU64::new(0));
        let callback_plan = Arc::new(RwLock::new(plan.clone()));
        let watched_plan = Arc::clone(&callback_plan);
        let callback_overflow = Arc::clone(&overflowed);
        let callback_failure = Arc::clone(&failure);
        let callback_enqueued = Arc::clone(&enqueued);
        let watcher =
            notify::recommended_watcher(
                move |result: notify::Result<notify::Event>| match result {
                    Ok(event) => {
                        let Ok(plan) = callback_plan.read() else {
                            return;
                        };
                        let (changes, rescan_required) = classify_event(&event, &plan);
                        drop(plan);
                        if changes.is_empty() && !rescan_required {
                            return;
                        }
                        enqueue(
                            &sender,
                            &callback_overflow,
                            &callback_enqueued,
                            changes,
                            rescan_required,
                        );
                    }
                    Err(error) => {
                        let message = error.to_string();
                        if let Ok(mut slot) = callback_failure.lock() {
                            *slot = Some(message.clone());
                        }
                        let _ = sender.try_send(RawEvent::Failure(message));
                    }
                },
            )?;
        let mut source = Self {
            watcher,
            receiver,
            overflowed,
            failure,
            plan: watched_plan,
            watched: BTreeMap::new(),
            degraded: None,
            enqueued,
            delivered,
        };
        source.sync_roots(&plan)?;
        Ok(source)
    }
}

impl ChangeSource for NotifySource {
    fn sync_roots(&mut self, plan: &WatchPlan) -> Result<()> {
        let desired: BTreeMap<PathBuf, WatchSubscription> = plan
            .subscriptions()
            .into_iter()
            .map(|subscription| (subscription.path.clone(), subscription))
            .collect();
        // Subscribe new roots before the round's baseline scan. A project input
        // that cannot be subscribed is a fatal watch failure, not an idle watch;
        // an environment root that cannot be subscribed degrades the round and is
        // retried on the next sync instead of silently continuing on stale
        // environment facts.
        let mut degraded: Vec<String> = Vec::new();
        for (path, subscription) in &desired {
            if self.watched.get(path) == Some(subscription) {
                continue;
            }
            if let Some(previous) = self.watched.remove(path) {
                let _ = self.watcher.unwatch(&previous.path);
            }
            let mode = if subscription.recursive && path.is_dir() {
                RecursiveMode::Recursive
            } else {
                RecursiveMode::NonRecursive
            };
            match self.watcher.watch(path, mode) {
                Ok(()) => {
                    self.watched.insert(path.clone(), subscription.clone());
                }
                Err(error) if subscription.kind == WatchSubscriptionKind::Environment => {
                    degraded.push(format!("cannot watch {}: {error}", path.display()));
                }
                Err(error) => {
                    return Err(error).with_context(|| format!("cannot watch {}", path.display()));
                }
            }
        }
        for path in self
            .watched
            .keys()
            .filter(|path| !desired.contains_key(*path))
            .cloned()
            .collect::<Vec<_>>()
        {
            // A root may already be gone (the event that made it stale was
            // exactly its deletion), so releasing is best effort; the new plan
            // still filters its events if the platform keeps the subscription.
            if let Some(subscription) = self.watched.remove(&path) {
                let _ = self.watcher.unwatch(&subscription.path);
            }
        }
        self.degraded = if degraded.is_empty() {
            None
        } else {
            Some(degraded.join("; "))
        };
        if let Ok(mut current) = self.plan.write() {
            *current = plan.clone();
        }
        Ok(())
    }

    fn next_batch(&mut self) -> BatchOutcome {
        collect_batch(
            &self.receiver,
            &self.overflowed,
            &self.failure,
            &self.enqueued,
            &self.delivered,
        )
    }

    fn pending(&self) -> bool {
        self.enqueued.load(Ordering::SeqCst) > self.delivered.load(Ordering::SeqCst)
    }

    fn degraded(&self) -> Option<&str> {
        self.degraded.as_deref()
    }
}

/// Wait for the next coalesced batch. Kept free of the platform watcher so the
/// overflow, rescan and failure paths are testable through the same code the
/// production source runs.
///
/// `enqueued` and `delivered` are the watermark pair [`ChangeSource::pending`]
/// reads; a returned batch records the highest sequence it accounted for, and an
/// overflow records the whole enqueued range because the rescan it forces
/// accounts for every dropped event up to that point.
fn collect_batch(
    receiver: &Receiver<RawEvent>,
    overflowed: &AtomicBool,
    failure: &Mutex<Option<String>>,
    enqueued: &AtomicU64,
    delivered: &AtomicU64,
) -> BatchOutcome {
    let mut batch = BatchAccumulator::default();
    // An overflow that happened while the previous round was running must
    // wake the next round even if the queue was drained meanwhile.
    if overflowed.swap(false, Ordering::SeqCst) {
        batch.overflowed = true;
        batch.rescan_required = true;
        loop {
            match receiver.try_recv() {
                Ok(RawEvent::Changes {
                    changes,
                    rescan_required,
                    sequence,
                }) => batch.absorb(changes, rescan_required, sequence),
                Ok(RawEvent::Failure(reason)) => return BatchOutcome::Fatal(reason),
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    return BatchOutcome::Fatal("the file watcher stopped unexpectedly".to_owned());
                }
            }
        }
        let batch = account_batch(batch.finish(), enqueued, delivered);
        return BatchOutcome::Ready(batch);
    }
    loop {
        if interrupt::token().is_cancelled() {
            return BatchOutcome::Cancelled;
        }
        if let Ok(mut slot) = failure.lock()
            && let Some(reason) = slot.take()
        {
            return BatchOutcome::Fatal(reason);
        }
        match receiver.recv_timeout(CANCEL_POLL) {
            Ok(RawEvent::Changes {
                changes,
                rescan_required,
                sequence,
            }) => {
                batch.absorb(changes, rescan_required, sequence);
                break;
            }
            Ok(RawEvent::Failure(reason)) => return BatchOutcome::Fatal(reason),
            Err(RecvTimeoutError::Timeout) => {
                if overflowed.swap(false, Ordering::SeqCst) {
                    batch.overflowed = true;
                    batch.rescan_required = true;
                    break;
                }
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => {
                return BatchOutcome::Fatal("the file watcher stopped unexpectedly".to_owned());
            }
        }
    }
    let deadline = Instant::now() + WATCH_DEBOUNCE;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() || batch.events >= MAX_EVENTS_PER_ROUND {
            break;
        }
        match receiver.recv_timeout(remaining) {
            Ok(RawEvent::Changes {
                changes,
                rescan_required,
                sequence,
            }) => batch.absorb(changes, rescan_required, sequence),
            Ok(RawEvent::Failure(reason)) => return BatchOutcome::Fatal(reason),
            Err(RecvTimeoutError::Timeout) => break,
            Err(RecvTimeoutError::Disconnected) => {
                return BatchOutcome::Fatal("the file watcher stopped unexpectedly".to_owned());
            }
        }
    }
    if overflowed.swap(false, Ordering::SeqCst) {
        batch.overflowed = true;
        batch.rescan_required = true;
    }
    let batch = account_batch(batch.finish(), enqueued, delivered);
    BatchOutcome::Ready(batch)
}

/// Account the events a returned batch covers, and record them as delivered.
///
/// Normally that is the batch's own watermark. An overflowed batch also covers
/// the events the bounded channel dropped, so its watermark becomes the whole
/// enqueued range up to now: the rescan it forces is exactly what covers them,
/// and a dropped event must not look current. The recorded `delivered` value is
/// the same bound, so [`ChangeSource::pending`] cannot see an already-rescanned
/// event as newer input.
fn account_batch(mut batch: WatchBatch, enqueued: &AtomicU64, delivered: &AtomicU64) -> WatchBatch {
    if batch.overflowed {
        batch.watermark = enqueued.load(Ordering::SeqCst);
    }
    delivered.fetch_max(batch.watermark, Ordering::SeqCst);
    batch
}

/// Enqueue one classified event, turning a full channel into the overflow flag
/// that the next batch consumes. A no-path rescan is an event even though it
/// carries no changed path.
fn enqueue(
    sender: &SyncSender<RawEvent>,
    overflowed: &AtomicBool,
    enqueued: &AtomicU64,
    changes: Vec<WatchChange>,
    rescan_required: bool,
) {
    if changes.is_empty() && !rescan_required {
        return;
    }
    let sequence = enqueued.fetch_add(1, Ordering::SeqCst) + 1;
    if sender
        .try_send(RawEvent::Changes {
            changes,
            rescan_required,
            sequence,
        })
        .is_err()
    {
        // The dropped event still advanced `enqueued`: it is known input the
        // next batch must rescan, so `pending` reports it until that batch
        // returns and records the overflow.
        overflowed.store(true, Ordering::SeqCst);
    }
}

/// Last-event-wins coalescing with a hard path cap.
#[derive(Default)]
struct BatchAccumulator {
    events: usize,
    changes: Vec<WatchChange>,
    index: HashMap<PathBuf, usize>,
    overflowed: bool,
    rescan_required: bool,
    watermark: u64,
}

impl BatchAccumulator {
    fn absorb(&mut self, changes: Vec<WatchChange>, rescan_required: bool, sequence: u64) {
        // A platform rescan request carries no path; it wakes a round through
        // `rescan_required`, not by inventing a changed path.
        if !changes.is_empty() {
            self.events += 1;
        }
        self.rescan_required |= rescan_required;
        self.watermark = self.watermark.max(sequence);
        for change in changes {
            if let Some(index) = self.index.get(&change.path) {
                self.changes[*index] = change;
                continue;
            }
            if self.changes.len() >= MAX_EVENTS_PER_ROUND {
                self.overflowed = true;
                self.rescan_required = true;
                continue;
            }
            self.index.insert(change.path.clone(), self.changes.len());
            self.changes.push(change);
        }
    }

    fn finish(self) -> WatchBatch {
        WatchBatch {
            changed: self.events,
            changes: self.changes,
            overflowed: self.overflowed,
            rescan_required: self.rescan_required,
            watermark: self.watermark,
        }
    }
}

/// Map one platform event to the analysis layer's path vocabulary.
///
/// A rename keeps both the old and the new path. When the platform cannot say
/// which endpoint is which, the batch asks for a full rescan instead of
/// guessing a plain modification.
fn classify_event(event: &notify::Event, plan: &WatchPlan) -> (Vec<WatchChange>, bool) {
    use notify::EventKind;
    use notify::event::{ModifyKind, RenameMode};

    let mut changes = Vec::new();
    let mut rescan_required = event.need_rescan() && event.paths.is_empty();
    let mut push = |path: &Path, kind: WatchedChangeKind, rescan: &mut bool| {
        if !plan.is_relevant(path) {
            return;
        }
        let target = classify_target(path, kind);
        *rescan |= target.is_uncertain();
        changes.push(WatchChange {
            path: normalize_reported(path),
            kind,
            target,
        });
    };
    match &event.kind {
        EventKind::Access(_) => return (Vec::new(), event.need_rescan()),
        EventKind::Create(_) => {
            for path in &event.paths {
                push(path, WatchedChangeKind::Created, &mut rescan_required);
            }
        }
        EventKind::Remove(_) => {
            for path in &event.paths {
                push(path, WatchedChangeKind::Deleted, &mut rescan_required);
            }
        }
        EventKind::Modify(ModifyKind::Name(mode)) => match mode {
            RenameMode::Both => {
                if event.paths.len() == 2 {
                    push(
                        &event.paths[0],
                        WatchedChangeKind::Deleted,
                        &mut rescan_required,
                    );
                    push(
                        &event.paths[1],
                        WatchedChangeKind::Created,
                        &mut rescan_required,
                    );
                } else {
                    // With one or more than two endpoints there is no
                    // defensible old/new pairing: keep every path and ask for
                    // a full rescan instead of arbitrarily ordering them.
                    rescan_required = true;
                    for path in &event.paths {
                        push(path, WatchedChangeKind::Changed, &mut rescan_required);
                    }
                }
            }
            RenameMode::From => {
                for path in &event.paths {
                    push(path, WatchedChangeKind::Deleted, &mut rescan_required);
                }
            }
            RenameMode::To => {
                for path in &event.paths {
                    push(path, WatchedChangeKind::Created, &mut rescan_required);
                }
            }
            RenameMode::Any | RenameMode::Other => {
                rescan_required = true;
                for path in &event.paths {
                    push(path, WatchedChangeKind::Changed, &mut rescan_required);
                }
            }
        },
        EventKind::Modify(_) => {
            for path in &event.paths {
                push(path, WatchedChangeKind::Changed, &mut rescan_required);
            }
        }
        EventKind::Any | EventKind::Other => {
            rescan_required = true;
            for path in &event.paths {
                push(path, WatchedChangeKind::Changed, &mut rescan_required);
            }
        }
    }
    (changes, rescan_required || event.need_rescan())
}

fn classify_target(path: &Path, kind: WatchedChangeKind) -> WatchTarget {
    if path.is_dir() {
        return WatchTarget::Directory;
    }
    if path.is_file() {
        return WatchTarget::File;
    }
    if kind == WatchedChangeKind::Deleted && path.extension().is_some() {
        return WatchTarget::File;
    }
    WatchTarget::Unknown
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, text).unwrap();
    }

    fn a_change(path: &Path) -> WatchChange {
        WatchChange {
            path: path.to_path_buf(),
            kind: WatchedChangeKind::Changed,
            target: WatchTarget::File,
        }
    }

    #[test]
    fn a_rescan_event_without_paths_wakes_a_round_with_no_changed_paths() {
        let plan = WatchPlan::default();
        let event =
            notify::Event::new(notify::EventKind::Other).set_flag(notify::event::Flag::Rescan);
        let (changes, rescan_required) = classify_event(&event, &plan);
        assert!(changes.is_empty(), "{changes:?}");
        assert!(
            rescan_required,
            "a no-path rescan request survives classification"
        );

        let (sender, receiver) = sync_channel(1);
        let overflowed = AtomicBool::new(false);
        let enqueued = AtomicU64::new(0);
        let delivered = AtomicU64::new(0);
        enqueue(&sender, &overflowed, &enqueued, changes, rescan_required);
        let outcome = collect_batch(
            &receiver,
            &overflowed,
            &Mutex::new(None),
            &enqueued,
            &delivered,
        );
        match outcome {
            BatchOutcome::Ready(batch) => {
                assert_eq!(batch.changed, 0);
                assert!(batch.changes.is_empty());
                assert!(batch.rescan_required);
                assert!(!batch.overflowed);
                assert_eq!(batch.watermark, 1, "the rescan request has a sequence");
            }
            _ => panic!("the rescan request must produce a ready batch"),
        }
        assert_eq!(
            enqueued.load(Ordering::SeqCst),
            delivered.load(Ordering::SeqCst),
            "the returned batch accounts for the event it carried"
        );
    }

    #[test]
    fn a_full_event_channel_becomes_an_overflow_batch_that_wakes() {
        let (sender, receiver) = sync_channel(1);
        let overflowed = AtomicBool::new(false);
        let enqueued = AtomicU64::new(0);
        let delivered = AtomicU64::new(0);
        let first = Path::new("/project/oh_modules/first/index.d.ts");
        let second = Path::new("/project/oh_modules/second/index.d.ts");
        enqueue(
            &sender,
            &overflowed,
            &enqueued,
            vec![a_change(first)],
            false,
        );
        assert!(!overflowed.load(Ordering::SeqCst));
        enqueue(
            &sender,
            &overflowed,
            &enqueued,
            vec![a_change(second)],
            false,
        );
        assert!(
            overflowed.load(Ordering::SeqCst),
            "a full channel records the dropped event"
        );

        let outcome = collect_batch(
            &receiver,
            &overflowed,
            &Mutex::new(None),
            &enqueued,
            &delivered,
        );
        match outcome {
            BatchOutcome::Ready(batch) => {
                assert!(batch.overflowed);
                assert!(batch.rescan_required);
                assert_eq!(batch.changed, 1, "the queued event is still consumed");
                assert_eq!(
                    batch.watermark, 2,
                    "the watermark includes the dropped event: the rescan covers it"
                );
            }
            _ => panic!("the overflow must produce a ready batch"),
        }
        assert_eq!(
            enqueued.load(Ordering::SeqCst),
            delivered.load(Ordering::SeqCst),
            "an overflowed batch accounts for the events the channel dropped"
        );

        let (_sender, receiver) = sync_channel(1);
        let overflowed = AtomicBool::new(true);
        let enqueued = AtomicU64::new(0);
        let delivered = AtomicU64::new(0);
        let outcome = collect_batch(
            &receiver,
            &overflowed,
            &Mutex::new(None),
            &enqueued,
            &delivered,
        );
        match outcome {
            BatchOutcome::Ready(batch) => {
                assert_eq!(batch.changed, 0);
                assert!(batch.overflowed);
                assert!(batch.rescan_required);
                assert_eq!(batch.watermark, 0);
            }
            _ => panic!("the overflow must wake without a queued path"),
        }
    }

    #[test]
    fn an_enqueued_event_makes_the_next_round_report_stale() {
        let (sender, receiver) = sync_channel(4);
        let overflowed = AtomicBool::new(false);
        let enqueued = AtomicU64::new(0);
        let delivered = AtomicU64::new(0);
        enqueue(
            &sender,
            &overflowed,
            &enqueued,
            vec![a_change(Path::new("/project/a.ets"))],
            false,
        );
        assert_eq!(enqueued.load(Ordering::SeqCst), 1);
        assert!(
            enqueued.load(Ordering::SeqCst) > delivered.load(Ordering::SeqCst),
            "an event nobody applied yet is pending"
        );

        let outcome = collect_batch(
            &receiver,
            &overflowed,
            &Mutex::new(None),
            &enqueued,
            &delivered,
        );
        match outcome {
            BatchOutcome::Ready(batch) => assert_eq!(batch.watermark, 1),
            _ => panic!("the event must produce a ready batch"),
        }
        assert_eq!(
            enqueued.load(Ordering::SeqCst),
            delivered.load(Ordering::SeqCst),
            "the batch accounted for the only event"
        );

        // An event arriving after the batch was returned is the newer input the
        // report must not claim: the pair stays unequal until a round applies it.
        enqueue(
            &sender,
            &overflowed,
            &enqueued,
            vec![a_change(Path::new("/project/b.ets"))],
            false,
        );
        assert!(
            enqueued.load(Ordering::SeqCst) > delivered.load(Ordering::SeqCst),
            "the newer event is pending, so the last report is stale"
        );
    }

    #[test]
    fn the_watermark_is_monotonic_across_an_overflow_and_the_next_batch() {
        // First batch: sequence 1 is queued and sequence 2 is dropped, so an
        // overflowed batch must account through the dropped event.
        let (sender, receiver) = sync_channel(1);
        let overflowed = AtomicBool::new(false);
        let enqueued = AtomicU64::new(0);
        let delivered = AtomicU64::new(0);
        enqueue(
            &sender,
            &overflowed,
            &enqueued,
            vec![a_change(Path::new("/project/a.ets"))],
            false,
        );
        enqueue(
            &sender,
            &overflowed,
            &enqueued,
            vec![a_change(Path::new("/project/b.ets"))],
            false,
        );
        let first = match collect_batch(
            &receiver,
            &overflowed,
            &Mutex::new(None),
            &enqueued,
            &delivered,
        ) {
            BatchOutcome::Ready(batch) => batch,
            _ => panic!("the overflow must produce a ready batch"),
        };
        assert_eq!(first.watermark, 2, "the dropped event is accounted for");

        // The follow-up batch starts above the overflow: the rescan did not
        // reset the sequence, so a report can never move backwards in time.
        enqueue(
            &sender,
            &overflowed,
            &enqueued,
            vec![a_change(Path::new("/project/c.ets"))],
            false,
        );
        let second = match collect_batch(
            &receiver,
            &overflowed,
            &Mutex::new(None),
            &enqueued,
            &delivered,
        ) {
            BatchOutcome::Ready(batch) => batch,
            _ => panic!("the queued event must produce a ready batch"),
        };
        assert!(!second.overflowed);
        assert_eq!(second.watermark, 3);
        assert!(
            second.watermark > first.watermark,
            "watermarks never move backwards across recovery"
        );
        assert_eq!(
            enqueued.load(Ordering::SeqCst),
            delivered.load(Ordering::SeqCst)
        );
    }

    #[test]
    fn a_project_under_a_noise_named_ancestor_still_receives_events() {
        let temp = tempfile::tempdir().unwrap();
        for ancestor in [
            ".cache",
            ".git",
            ".idea",
            ".hvigor",
            ".preview",
            ".cxx",
            "node_modules",
        ] {
            let project = temp.path().join(ancestor).join("project");
            let module = project.join("entry");
            write(&module.join("src/main/ets/Index.ets"), "");
            let plan = WatchPlan::discover(&project, std::slice::from_ref(&module));
            assert!(
                plan.is_relevant(&module.join("src/main/ets/Index.ets")),
                "an ancestor named {ancestor} must not turn the whole project into noise"
            );
            assert!(
                plan.is_relevant(&project.join("build-profile.json5")),
                "the project's own files remain inputs under {ancestor}"
            );
            assert!(
                !plan.is_relevant(&module.join("build/out.js")),
                "noise below the project root is still filtered under {ancestor}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_missing_root_never_subscribes_the_filesystem_root() {
        assert_eq!(
            nearest_existing_parent(Path::new("/__hapx_965_missing_root__/child")),
            None,
            "watching / for one missing dependency is refused"
        );
    }

    #[test]
    fn dependency_inputs_wake_the_plan_while_generated_and_editor_noise_do_not() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        let module = project.join("entry");
        let external = temp.path().join("external/lib");
        write(&module.join("src/main/ets/Index.ets"), "");
        write(&module.join("oh_modules/pkg/index.d.ts"), "");
        write(
            &module.join("oh_modules/.ohpm/lock.json5"),
            "{ packages: {} }",
        );
        write(&project.join("oh_modules/hoisted/index.d.ts"), "");
        write(&project.join("oh-package-lock.json5"), "{ packages: {} }");
        write(&external.join("index.d.ts"), "");
        write(
            &module.join("oh-package.json5"),
            "{ name: 'entry', dependencies: { local: 'file:../../external/lib' } }",
        );
        write(&project.join("build/out.hap"), "");
        write(&module.join("build/entry/out.js"), "");
        write(&project.join(".git/index"), "");
        write(&project.join(".idea/workspace.xml"), "");
        write(&project.join("node_modules/left-pad/index.js"), "");
        write(&module.join("src/main/ets/Index.ets~"), "");

        #[cfg(unix)]
        std::os::unix::fs::symlink(&external, project.join("oh_modules/linked")).unwrap();

        let plan = WatchPlan::discover(&project, std::slice::from_ref(&module));
        for path in [
            module.join("src/main/ets/Index.ets"),
            module.join("oh_modules/pkg/index.d.ts"),
            module.join("oh_modules/.ohpm/lock.json5"),
            project.join("oh_modules/hoisted/index.d.ts"),
            project.join("oh-package-lock.json5"),
            external.join("index.d.ts"),
        ] {
            assert!(plan.is_relevant(&path), "{}", path.display());
        }
        #[cfg(unix)]
        assert!(
            plan.is_relevant(&external.join("index.d.ts")),
            "a symlinked package target is an input"
        );
        for path in [
            project.join("build/out.hap"),
            module.join("build/entry/out.js"),
            project.join(".git/index"),
            project.join(".idea/workspace.xml"),
            project.join("node_modules/left-pad/index.js"),
            module.join("src/main/ets/Index.ets~"),
            temp.path().join("unrelated/file.ets"),
        ] {
            assert!(!plan.is_relevant(&path), "{}", path.display());
        }
        assert!(
            plan.input_roots
                .iter()
                .any(|root| root.ends_with("external/lib")),
            "the external file dependency is an input root: {:?}",
            plan.input_roots
        );
    }

    #[test]
    fn a_declared_module_under_build_is_not_hidden_by_the_generated_root() {
        let temp = tempfile::tempdir().unwrap();
        let module = temp.path().join("project/build/entry");
        write(&module.join("src/main/ets/Index.ets"), "");
        let plan = WatchPlan::discover(&temp.path().join("project"), std::slice::from_ref(&module));
        assert!(
            plan.is_relevant(&module.join("src/main/ets/Index.ets")),
            "a declared input root must win over a broader `build` exclusion"
        );
    }

    #[test]
    fn a_missing_local_dependency_is_recovered_from_its_parent() {
        let temp = tempfile::tempdir().unwrap();
        let module = temp.path().join("project/entry");
        write(
            &module.join("oh-package.json5"),
            "{ name: 'entry', dependencies: { local: 'file:../../external/missing' } }",
        );
        let plan = WatchPlan::discover(&temp.path().join("project"), &[module]);
        assert!(
            plan.recovery_roots
                .iter()
                .any(|root| root == &canonical(temp.path())),
            "the nearest existing parent is watched: {:?}",
            plan.recovery_roots
        );
        assert!(
            plan.is_relevant(&temp.path().join("external/missing/index.d.ts")),
            "the declared (not yet existing) root stays an input"
        );
        assert!(
            plan.subscriptions()
                .iter()
                .any(|subscription| subscription.path == canonical(temp.path())),
            "the parent subscription observes the root's creation"
        );
    }

    #[test]
    fn deleting_an_external_root_switches_to_its_recovery_parent() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        let module = project.join("entry");
        let external = temp.path().join("external/lib");
        write(
            &module.join("oh-package.json5"),
            "{ name: 'entry', dependencies: { local: 'file:../../external/lib' } }",
        );
        write(&external.join("index.d.ts"), "");
        let plan = WatchPlan::discover(&project, std::slice::from_ref(&module));
        assert!(
            plan.subscriptions()
                .iter()
                .any(|subscription| subscription.path == canonical(&external)),
            "the existing external root is watched: {:?}",
            plan.subscriptions()
        );
        fs::remove_dir_all(&external).unwrap();
        let plan = WatchPlan::discover(&project, std::slice::from_ref(&module));
        assert!(
            !plan
                .subscriptions()
                .iter()
                .any(|subscription| subscription.path == canonical(&external)),
            "a deleted root is not subscribed as if it still existed: {:?}",
            plan.subscriptions()
        );
        assert!(
            plan.subscriptions()
                .iter()
                .any(|subscription| subscription.path == canonical(external.parent().unwrap())),
            "the nearest existing parent observes the root's recreation: {:?}",
            plan.subscriptions()
        );
        assert!(
            plan.is_relevant(&external.join("index.d.ts")),
            "the deleted root stays a declared input"
        );
    }

    #[test]
    fn environment_roots_and_selection_files_are_watched_and_relevant() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        let module = project.join("entry");
        write(&module.join("src/main/ets/Index.ets"), "");
        let sdk_root = temp.path().join("sdk/default/openharmony/ets");
        let declaration = sdk_root.join("api/@ohos.fixture.d.ts");
        write(&declaration, "export interface Fixture {}\n");
        let selection = temp.path().join("home/config.toml");
        write(&selection, "toolchain = 'fixture'\n");

        let plan = WatchPlan::discover(&project, std::slice::from_ref(&module)).with_environment(
            EnvironmentInputs {
                roots: vec![sdk_root.clone()],
                dirs: vec![selection.parent().unwrap().to_path_buf()],
                files: vec![selection.clone()],
                selection_files: vec![selection.clone()],
                warnings: Vec::new(),
            },
        );

        assert!(
            plan.is_relevant(&declaration),
            "a declaration below the selected SDK root is an environment input"
        );
        assert!(
            plan.is_relevant(&selection),
            "a selection document is an environment input"
        );
        assert!(
            !plan.is_relevant(&temp.path().join("unrelated/file.txt")),
            "a path outside every environment and project root is not relevant"
        );

        let subscriptions = plan.subscriptions();
        assert!(
            subscriptions.iter().any(|subscription| {
                subscription.path == canonical(&sdk_root) && subscription.recursive
            }),
            "the SDK declaration root is watched recursively: {subscriptions:?}"
        );
        assert!(
            subscriptions.iter().any(|subscription| {
                subscription.path == canonical(selection.parent().unwrap())
                    && !subscription.recursive
                    && subscription.kind == WatchSubscriptionKind::Environment
            }),
            "the selection directory is watched as a non-recursive environment input: {subscriptions:?}"
        );
    }

    #[test]
    fn a_missing_environment_root_is_observed_through_its_parent() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        write(&project.join("entry/src/main/ets/Index.ets"), "");
        let missing = temp.path().join("sdk/openharmony/ets");

        let plan = WatchPlan::discover(&project, &[]).with_environment(EnvironmentInputs {
            roots: vec![missing.clone()],
            ..EnvironmentInputs::default()
        });

        assert!(plan.is_relevant(&missing.join("api/@ohos.fixture.d.ts")));
        assert!(
            plan.subscriptions()
                .iter()
                .any(|subscription| subscription.path == canonical(temp.path())),
            "an absent environment root subscribes its nearest existing parent so creation wakes"
        );
    }

    #[test]
    fn rename_events_keep_both_paths_and_ambiguous_ones_request_a_rescan() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        let module = project.join("entry");
        write(&module.join("src/main/ets/Index.ets"), "");
        write(&module.join("src/main/ets/Old.ets"), "");
        write(&module.join("src/main/ets/New.ets"), "");
        let plan = WatchPlan::discover(&project, std::slice::from_ref(&module));
        let mut event = notify::Event::new(notify::EventKind::Modify(
            notify::event::ModifyKind::Name(notify::event::RenameMode::Both),
        ));
        event.paths.push(module.join("src/main/ets/Old.ets"));
        event.paths.push(module.join("src/main/ets/New.ets"));
        let (changes, rescan) = classify_event(&event, &plan);
        assert_eq!(changes.len(), 2, "{changes:?}");
        assert_eq!(changes[0].kind, WatchedChangeKind::Deleted);
        assert_eq!(changes[1].kind, WatchedChangeKind::Created);
        assert!(!rescan);

        let mut ambiguous = notify::Event::new(notify::EventKind::Modify(
            notify::event::ModifyKind::Name(notify::event::RenameMode::Any),
        ));
        ambiguous.paths.push(module.join("src/main/ets/Old.ets"));
        let (changes, rescan) = classify_event(&ambiguous, &plan);
        assert_eq!(changes.len(), 1);
        assert!(
            rescan,
            "an ambiguous rename asks for a full rescan instead of guessing"
        );

        write(&module.join("src/main/ets/Third.ets"), "");
        let mut too_many = notify::Event::new(notify::EventKind::Modify(
            notify::event::ModifyKind::Name(notify::event::RenameMode::Both),
        ));
        for name in ["Old.ets", "New.ets", "Third.ets"] {
            too_many.paths.push(module.join("src/main/ets").join(name));
        }
        let (changes, rescan) = classify_event(&too_many, &plan);
        assert_eq!(
            changes.len(),
            3,
            "every endpoint is kept when a rename has more than two paths"
        );
        assert!(rescan, "the pairing is unknown, so the batch rescans");
    }

    #[cfg(unix)]
    #[test]
    fn a_retargeted_package_symlink_is_still_an_input_event() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        let first = temp.path().join("external/first");
        let second = temp.path().join("external/second");
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&second).unwrap();
        fs::create_dir_all(project.join("oh_modules")).unwrap();
        let link = project.join("oh_modules/linked");
        std::os::unix::fs::symlink(&first, &link).unwrap();
        let plan = WatchPlan::discover(&project, &[]);
        let link = canonical(&project).join("oh_modules/linked");
        fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&second, &link).unwrap();
        assert!(
            plan.is_relevant(&link.join("index.d.ts")),
            "a relinked package must wake the watch before its new target is registered"
        );
    }

    #[test]
    fn a_package_directory_replacement_keeps_the_delete_and_create() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        let package = project.join("oh_modules/dep");
        write(&package.join("index.d.ts"), "");
        let plan = WatchPlan::discover(&project, &[]);
        fs::remove_dir_all(&package).unwrap();
        let mut removed =
            notify::Event::new(notify::EventKind::Remove(notify::event::RemoveKind::Any));
        removed.paths.push(package.clone());
        let (changes, rescan) = classify_event(&removed, &plan);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].kind, WatchedChangeKind::Deleted);
        assert_eq!(changes[0].target, WatchTarget::Unknown);
        assert!(rescan, "a directory deletion cannot describe its contents");

        fs::create_dir_all(&package).unwrap();
        let mut created =
            notify::Event::new(notify::EventKind::Create(notify::event::CreateKind::Any));
        created.paths.push(package.clone());
        let (changes, rescan) = classify_event(&created, &plan);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].kind, WatchedChangeKind::Created);
        assert_eq!(changes[0].target, WatchTarget::Directory);
        assert!(!rescan);

        let mut batch = BatchAccumulator::default();
        batch.absorb(
            vec![WatchChange {
                path: package.clone(),
                kind: WatchedChangeKind::Deleted,
                target: WatchTarget::Unknown,
            }],
            true,
            1,
        );
        batch.absorb(
            vec![WatchChange {
                path: package,
                kind: WatchedChangeKind::Created,
                target: WatchTarget::Directory,
            }],
            false,
            2,
        );
        let finished = batch.finish();
        assert_eq!(finished.changes.len(), 1);
        assert_eq!(finished.changes[0].kind, WatchedChangeKind::Created);
        assert!(finished.rescan_required);
    }

    #[test]
    fn batch_coalescing_is_last_event_wins_and_bounded() {
        let path = PathBuf::from("/project/oh_modules/pkg/index.d.ts");
        let mut batch = BatchAccumulator::default();
        batch.absorb(
            vec![WatchChange {
                path: path.clone(),
                kind: WatchedChangeKind::Changed,
                target: WatchTarget::File,
            }],
            false,
            1,
        );
        batch.absorb(
            vec![WatchChange {
                path: path.clone(),
                kind: WatchedChangeKind::Deleted,
                target: WatchTarget::File,
            }],
            false,
            2,
        );
        let finished = batch.finish();
        assert_eq!(finished.changed, 2);
        assert_eq!(finished.changes.len(), 1);
        assert_eq!(finished.changes[0].kind, WatchedChangeKind::Deleted);

        let mut batch = BatchAccumulator::default();
        let changes = (0..=MAX_EVENTS_PER_ROUND)
            .map(|index| WatchChange {
                path: PathBuf::from(format!("/project/src/{index}.ets")),
                kind: WatchedChangeKind::Changed,
                target: WatchTarget::File,
            })
            .collect::<Vec<_>>();
        batch.absorb(changes, false, 1);
        let finished = batch.finish();
        assert_eq!(finished.changes.len(), MAX_EVENTS_PER_ROUND);
        assert!(finished.overflowed);
        assert!(finished.rescan_required);
    }

    #[test]
    fn an_unknown_event_requests_a_rescan_and_access_events_are_ignored() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        let module = project.join("entry");
        write(&module.join("src/main/ets/Index.ets"), "");
        let plan = WatchPlan::discover(&project, std::slice::from_ref(&module));
        let mut unknown = notify::Event::new(notify::EventKind::Other);
        unknown.paths.push(module.join("src/main/ets/Index.ets"));
        let (changes, rescan) = classify_event(&unknown, &plan);
        assert_eq!(changes.len(), 1);
        assert!(rescan);
        let access = notify::Event::new(notify::EventKind::Access(notify::event::AccessKind::Read));
        let (changes, rescan) = classify_event(&access, &plan);
        assert!(changes.is_empty());
        assert!(!rescan);
    }

    #[test]
    fn withdrawal_requires_a_complete_analysed_round() {
        let make = |path: &str| Diagnostic {
            path: path.to_owned(),
            line: 1,
            column: 1,
            offset: 0,
            severity: "error",
            code: Some(1109),
            rule: "1109".to_owned(),
            message: "Expression expected.".to_owned(),
            source: "arkts",
            span: None,
            excerpt: None,
        };
        let mut previous = None;
        let mut result = super::tests_support::result_with_diagnostics(vec![make("a.ets")]);
        assert_eq!(
            withdraw(&mut previous, &result),
            Vec::<Diagnostic>::new(),
            "the first analysed round has nothing to withdraw"
        );
        result = super::tests_support::result_with_diagnostics(vec![make("b.ets")]);
        assert_eq!(
            withdraw(&mut previous, &result),
            vec![make("a.ets")],
            "a diagnostic the new round no longer reports is withdrawn"
        );
        result.outcome = Outcome::Incomplete {
            reason: "the round was cancelled".to_owned(),
        };
        result.cancelled = true;
        result.diagnostics = Vec::new();
        assert!(
            withdraw(&mut previous, &result).is_empty(),
            "an incomplete round cannot prove an old finding is gone"
        );
    }
}

/// Small constructors shared with the withdrawal test.
#[cfg(test)]
mod tests_support {
    use super::*;
    use crate::commands::check::report::{
        CheckResult, CoverageReport, EffectiveContext, SdkReport, SdkStatus, ToolchainRef,
    };
    use arkts_lsp::check::FailOn;
    use std::path::PathBuf;

    pub(super) fn result_with_diagnostics(diagnostics: Vec<Diagnostic>) -> CheckResult {
        CheckResult {
            context: EffectiveContext {
                project: PathBuf::from("/project"),
                product: "default".to_owned(),
                build_mode: "debug".to_owned(),
                modules: vec!["entry".to_owned()],
                sdk: SdkReport {
                    status: SdkStatus::Resolved,
                    root: Some(PathBuf::from("/toolchain/sdk/default")),
                    toolchain: Some(ToolchainRef {
                        name: "fixture".to_owned(),
                        root: PathBuf::from("/toolchain"),
                    }),
                    reason: None,
                },
            },
            coverage: CoverageReport {
                analysis_modules: vec!["entry".to_owned()],
                files: Vec::new(),
                generated_sources: Vec::new(),
                targets: 1,
                checked: 1,
                unreadable: Vec::new(),
                truncated: false,
                input_failures: 0,
                api_gate: "applied",
                stages: Vec::new(),
                config: crate::commands::check::report::ConfigCoverage {
                    files: 0,
                    schema: false,
                },
            },
            performance: crate::commands::check::report::PerformanceReport {
                elapsed_ms: 0,
                peak_rss_bytes: 0,
            },
            diagnostics,
            issues: Vec::new(),
            unsupported: Vec::new(),
            fail_on: FailOn::Error,
            outcome: Outcome::Success,
            cancelled: false,
            notices: Vec::new(),
        }
    }
}
