//! Workspace and project discovery contract.
//!
//! A session is given a set of **workspace roots** — the client's
//! `workspaceFolders`, or the deprecated `rootUri`/`rootPath`, or the roots the
//! serving command line established when the client advertised none. This module
//! turns that set plus a [`DiscoveryConfig`] into the two things every consumer
//! needs:
//!
//! * a [`DiscoveryOutcome`] — the project roots found, how each was found, how
//!   *complete* the search was, and the candidate manifests the search could not
//!   use; and
//! * a [`ProjectScope`] — the one project a single-project session attaches, or
//!   an explicit statement that the session serves the workspace **detached**.
//!
//! # The contract, in one place
//!
//! The rules below are the product contract the issue fixes, not a detail of any
//! one entry point: which modes scan downward, what `--scan-depth` bounds, how
//! many projects the automatic search may load, what an explicit `--project-path`
//! is allowed to be, when a missing manifest is a *detached* session rather than
//! an error, and how a file locates its project. The `hapx` broker, the native
//! server and the editor integrations read this module's answer instead of
//! restating the rules.
//!
//! 1. A workspace root is a *search entry*, not a project: the project root is
//!    the directory whose manifest says it is one.
//! 2. A project root has a **project-level** `build-profile.json5`: parseable,
//!    and declaring a `modules` array. A module directory's own
//!    `build-profile.json5` has no `modules` array and is never a project root,
//!    so it neither consumes the project budget nor becomes a session's project.
//! 3. `hvigor/hvigor-config.json5`, `oh-package.json5` and `package.json` are
//!    not discovery gates. A project missing its optional descriptors is still a
//!    project.
//! 4. An **explicit** `--project-path` is an accurate project root: a missing
//!    directory, a module directory or an unusable manifest is an error naming
//!    the path, never a hint to search for a nearby project.
//! 5. Missing is not corrupt. A candidate without a manifest is "not a project";
//!    a manifest that exists and cannot be used is reported with its path and
//!    error. A corrupt manifest met while walking upward is reported rather than
//!    skipped in favour of a remote ancestor.
//! 6. Downward scanning is bounded by `--scan-depth` (hard cap
//!    [`MAX_SCAN_DEPTH`]), by `--max-projects`, and by [`MAX_SCAN_ENTRIES`].
//!    A search cut short says so ([`DiscoveryCoverage::Truncated`]); it never
//!    reads as "there is no project here".
//! 7. Directory symlinks are not followed, and roots are de-duplicated by
//!    canonical identity.
//! 8. File-driven resolution ([`resolve_file_project`]) walks up from a document
//!    to its nearest project root, bounded by the workspace/explicit scope that
//!    contains it, and is unaffected by the downward scan's depth or budget.
//!
//! # Consumption and limits
//!
//! [`discover_projects`] is the shared result the `hapx` broker loads into its
//! multi-project session and the native server reduces to one scope. The native
//! server still serves exactly one project; when a set resolves to several, the
//! first (deterministically ordered) is attached and the rest are reported as a
//! *partial* coverage ([`ScopeReport::coverage`]). Serving them all is the
//! workspace-host task; hosting the file-driven resolution is 's
//! file mode. This module owns the rules and the bounded IO for both.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};

use crate::config::{DiscoveryConfig, DiscoveryMode};

use super::discover::is_visitable_child;
use super::model::ProjectModel;

/// The project manifest whose presence makes a directory a project root.
const BUILD_PROFILE: &str = "build-profile.json5";

/// Directory levels the automatic downward scan descends at most, whatever
/// `--scan-depth` says.
///
/// A second cap on top of the configured one, for the same reason
/// [`super::discover::WalkBudget`] has fixed caps: the configured depth is an
/// operator's *search* preference, and this is the invariant that keeps one
/// scan from descending into a pathologically deep tree. A `--scan-depth` past
/// it is clamped rather than honoured, and the report says so:
/// `scan-depth=64(clamped-from=100)` names both the depth that ran and the
/// configured one it was cut from.
const MAX_SCAN_DEPTH: usize = 64;

/// Directories one automatic scan may visit, the roots included.
///
/// The scan runs on the state-owner thread during `initialize`, so what it can
/// cost must be finite. Reaching the cap truncates the search and says so, so a
/// truncated search never reads as "there is no project here".
pub const MAX_SCAN_ENTRIES: usize = 20_000;

/// Directory levels one upward walk may ascend.
///
/// A fixed invariant, like [`MAX_SCAN_DEPTH`]: a real workspace is never 64
/// levels inside a project. Reaching it without a manifest means "no enclosing
/// project", not "keep climbing".
pub const MAX_UPWARD_LEVELS: usize = 64;

/// Manifest bytes one discovery probe will read.
///
/// A project manifest is a few kilobytes. The bound keeps one pathological file
/// from turning a directory probe into an unbounded read; a manifest past it is
/// reported as unusable rather than silently treated as absent.
const MAX_PROFILE_BYTES: u64 = 4 * 1024 * 1024;

/// Directories the scan skips on top of
/// [`is_visitable_child`](super::discover::is_visitable_child)'s list.
///
/// `oh_modules` holds installed packages and `target` is a Rust build directory:
/// neither can contain a HarmonyOS project root, and descending into them is the
/// one way a scan of a normal workspace becomes expensive.
const EXTRA_SKIPPED_DIRECTORIES: &[&str] = &["oh_modules", "target"];

/// Where a session's workspace roots came from.
///
/// Only one of these is a fact the operator set directly; the others are the
/// client's own advertisement, in the precedence order LSP defines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceSource {
    /// `initialize.workspaceFolders`.
    WorkspaceFolders,
    /// `initialize.rootUri` (deprecated).
    RootUri,
    /// `initialize.rootPath` (deprecated).
    RootPath,
    /// No workspace was advertised: the roots the serving command line
    /// established (`--project-path`, or the process working directory).
    Configured,
}

impl WorkspaceSource {
    /// The source's stable name, as the discovery log prints it.
    pub const fn name(self) -> &'static str {
        match self {
            WorkspaceSource::WorkspaceFolders => "workspaceFolders",
            WorkspaceSource::RootUri => "rootUri",
            WorkspaceSource::RootPath => "rootPath",
            WorkspaceSource::Configured => "configured",
        }
    }
}

impl fmt::Display for WorkspaceSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.name())
    }
}

/// How a discovered project was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachmentSource {
    /// An explicit `--project-path`.
    Explicit,
    /// A workspace root that is itself a project.
    WorkspaceRoot,
    /// A project enclosing the search entry, found by walking up from it.
    Upward,
    /// The bounded automatic downward scan.
    Scanned,
}

impl AttachmentSource {
    /// The source's stable name, as the discovery log prints it.
    pub const fn name(self) -> &'static str {
        match self {
            AttachmentSource::Explicit => "explicit",
            AttachmentSource::WorkspaceRoot => "workspace-root",
            AttachmentSource::Upward => "upward",
            AttachmentSource::Scanned => "scanned",
        }
    }
}

impl fmt::Display for AttachmentSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.name())
    }
}

/// Why a session serves its workspace detached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetachedReason {
    /// `--discovery=explicit` with no `--project-path`: the caller asked for no
    /// automatic discovery and named no project.
    ExplicitWithoutProjects,
    /// The mode may discover, but no manifest was found within the bounds.
    NoProjectFound,
    /// The caller unloaded this project at runtime; the root is
    /// still known to discovery, but the session intentionally serves it as a
    /// detached file service until an explicit resume.
    ProjectUnloaded,
}

impl DetachedReason {
    /// The reason's stable name, as the discovery log prints it.
    pub const fn name(self) -> &'static str {
        match self {
            DetachedReason::ExplicitWithoutProjects => "explicit-without-projects",
            DetachedReason::NoProjectFound => "no-project-found",
            DetachedReason::ProjectUnloaded => "project-unloaded",
        }
    }
}

impl fmt::Display for DetachedReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.name())
    }
}

/// What a single-project session serves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectScope {
    /// A project with a usable project-level `build-profile.json5` at `root`.
    Attached {
        /// Project root, in the spelling discovery found it.
        root: PathBuf,
        /// How it was found.
        source: AttachmentSource,
    },
    /// No project: a bounded file service over `root`.
    Detached {
        /// Workspace root the file service is anchored at.
        root: PathBuf,
        /// Why no project is served.
        reason: DetachedReason,
    },
}

impl ProjectScope {
    /// The root this scope is anchored at, attached or not.
    pub fn root(&self) -> &Path {
        match self {
            ProjectScope::Attached { root, .. } | ProjectScope::Detached { root, .. } => root,
        }
    }

    /// Whether a project is served.
    pub fn is_attached(&self) -> bool {
        matches!(self, ProjectScope::Attached { .. })
    }
}

/// Why a scope or a discovery could not be resolved.
///
/// Every variant is a **startup-visible** condition: the caller learns which
/// path or budget is at fault, and the message names it, because approximating
/// any of them is the failure the issue forbids (never silently substitute one
/// project for another, and never turn a broken manifest into a detached
/// session).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeError {
    message: String,
}

impl ScopeError {
    fn new(message: String) -> ScopeError {
        ScopeError { message }
    }

    /// The message, for a caller that wants it without the wrapper.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for ScopeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ScopeError {}

/// How complete a discovery's answer is.
///
/// The three states are deliberately distinct facts:
///
/// * [`Complete`](Self::Complete) — the search ran to its configured depth,
///   read every candidate it met, and stayed inside the project budget;
/// * [`Partial`](Self::Partial) — the search found everything it *could* decide,
///   but at least one candidate manifest (or directory listing) could not be
///   read, so its answer is a lower bound in a way the depth did not cause;
/// * [`Truncated`](Self::Truncated) — the project budget or the scan-entry
///   ceiling cut the search short: the project list is a prefix of the search,
///   not the search.
///
/// Reaching the configured `--scan-depth` is **not** a truncation: the depth is
/// the boundary the operator chose, the search ran completely within it, and
/// treating every shallow scan as `Truncated` would make the state meaningless
/// and turn a working shallow session into a warning. `Truncated` is reserved
/// for budgets the search cannot satisfy on its own.
///
/// A consumer that answers workspace-wide questions must not describe any state
/// but `Complete` as a full enumeration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscoveryCoverage {
    /// Every candidate was read within the bounds.
    Complete,
    /// At least one candidate could not be read or decided.
    Partial,
    /// The project budget or the scan-entry ceiling cut the search short.
    ///
    /// A configured `--scan-depth` boundary does **not** set this state: the
    /// search completed within the depth the operator asked for.
    Truncated,
}

impl DiscoveryCoverage {
    /// The state's stable name, as the discovery log prints it.
    pub const fn name(self) -> &'static str {
        match self {
            DiscoveryCoverage::Complete => "complete",
            DiscoveryCoverage::Partial => "partial",
            DiscoveryCoverage::Truncated => "truncated",
        }
    }

    /// Whether this state may be described as a complete enumeration.
    pub const fn is_complete(self) -> bool {
        matches!(self, DiscoveryCoverage::Complete)
    }
}

impl fmt::Display for DiscoveryCoverage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.name())
    }
}

/// The bound that cut a [`DiscoveryCoverage::Truncated`] search short.
///
/// The two budgets are not interchangeable: `--max-projects` raises the
/// project count, while the entry ceiling is a fixed cost ceiling that no
/// discovery flag raises. A consumer that writes its own recovery text (the
/// broker) needs the actual bound, not a guess from the project count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TruncationCause {
    /// The automatic project budget for this search entry was exhausted.
    MaxProjects {
        /// The automatic project budget that applied.
        limit: usize,
    },
    /// The scan visited its fixed entry ceiling.
    ScanEntries {
        /// The fixed ceiling that applied.
        limit: usize,
    },
}

/// Why a candidate manifest could not be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManifestProblem {
    /// The file exists but could not be opened or read.
    Unreadable,
    /// The file was read but is not a usable project manifest.
    Malformed,
}

impl ManifestProblem {
    /// The problem's stable name, as the discovery log prints it.
    pub const fn name(self) -> &'static str {
        match self {
            ManifestProblem::Unreadable => "unreadable",
            ManifestProblem::Malformed => "malformed",
        }
    }
}

/// One candidate manifest (or listing) discovery could not decide.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryIssue {
    /// The file or directory at fault.
    pub path: PathBuf,
    /// Which kind of problem it was.
    pub problem: ManifestProblem,
    /// The underlying error, without the path the caller already has.
    pub message: String,
}

impl DiscoveryIssue {
    fn new(path: impl Into<PathBuf>, problem: ManifestProblem, message: impl Into<String>) -> Self {
        DiscoveryIssue {
            path: path.into(),
            problem,
            message: message.into(),
        }
    }

    /// The issue as one clause a diagnostic can embed.
    pub fn clause(&self) -> String {
        format!(
            "{} {}: {}",
            self.path.display(),
            self.problem.name(),
            self.message
        )
    }
}

/// One project discovered by a search.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredProject {
    /// The project root, in the spelling the search derived it from.
    pub root: PathBuf,
    /// How it was found.
    pub source: AttachmentSource,
}

/// The shared result of one discovery: every project root, how completely it
/// was enumerated, and the candidates that could not be decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryOutcome {
    /// Project roots, explicit roots first (in the order given), then automatic
    /// finds sorted by path. Each root appears once.
    pub projects: Vec<DiscoveredProject>,
    /// How complete the enumeration is.
    pub coverage: DiscoveryCoverage,
    /// The bound or undecidable candidate that made coverage what it is.
    pub coverage_reason: Option<String>,
    /// The search entry whose budget cut the enumeration short.
    ///
    /// Set together with [`DiscoveryCoverage::Truncated`] and the reason that
    /// names it. The structured copy exists so a consumer that presents its
    /// own recovery text (the broker) names the same root without parsing the
    /// sentence; the contract requires root, limit and recovery, and all three
    /// must describe the same budget.
    pub coverage_path: Option<PathBuf>,
    /// The actual bound that cut the search short.
    ///
    /// The project budget and the fixed entry ceiling are different bounds with
    /// different recoveries, so the reason alone is not enough for a consumer
    /// that must not recommend raising a flag it does not read.
    pub coverage_cause: Option<TruncationCause>,
    /// Candidate manifests and directory listings the search could not use.
    pub issues: Vec<DiscoveryIssue>,
}

impl DiscoveryOutcome {
    /// How many project roots were found.
    pub fn discovered(&self) -> usize {
        self.projects.len()
    }

    /// The roots alone, in discovery order.
    pub fn roots(&self) -> impl Iterator<Item = &Path> {
        self.projects.iter().map(|project| project.root.as_path())
    }

    /// The search entry whose budget cut the enumeration short, when one did.
    pub fn coverage_path(&self) -> Option<&Path> {
        self.coverage_path.as_deref()
    }

    /// The actual bound that cut the enumeration short, when one did.
    pub fn coverage_cause(&self) -> Option<TruncationCause> {
        self.coverage_cause
    }

    fn push(&mut self, root: PathBuf, source: AttachmentSource) {
        self.projects.push(DiscoveredProject { root, source });
    }

    /// The first issue as a clause, for a one-line reason.
    fn first_issue_clause(&self) -> Option<String> {
        self.issues.first().map(DiscoveryIssue::clause)
    }
}

/// What one filesystem probe of a candidate directory found.
enum RootInspection {
    /// No manifest at the candidate root.
    NotAProject,
    /// A parseable `build-profile.json5` without a `modules` array: a module
    /// directory, not a project root.
    ModuleLevel,
    /// A project-level manifest that parses.
    Project,
    /// A manifest that exists but cannot be used.
    Problem(DiscoveryIssue),
}

/// The pure classification of a `build-profile.json5`'s text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectProfileKind {
    /// Project-level and valid: `modules` is present and every entry parses.
    Project,
    /// Parseable but without a `modules` array: a module directory's own
    /// profile, never a project root.
    ModuleLevel,
    /// Unusable: invalid JSON5, or a project-level manifest that fails
    /// validation.
    Malformed(String),
}

/// Classify one `build-profile.json5` text, without any IO.
///
/// Project-level means what `docs/commands.md` defines: a `modules` array. A
/// module-level profile parsed from a module directory has none, and a document
/// without one is not a project root — the CLI's long-standing upward rule and
/// the language server's strict model agree on that discriminator.
///
/// Absence is the *only* module-level signal. A document that is not a JSON5
/// object, or that declares `modules` with another type, is a corrupt manifest
/// and is reported as such: treating it as module-level would silently skip it
/// and attach a remote ancestor, which is exactly the ambiguity the issue
/// forbids.
pub fn classify_project_profile(text: &str, path: &Path) -> ProjectProfileKind {
    let value: serde_json::Value = match json5::from_str(text) {
        Ok(value) => value,
        Err(error) => return ProjectProfileKind::Malformed(format!("invalid JSON5: {error}")),
    };
    if !value.is_object() {
        return ProjectProfileKind::Malformed(
            "the manifest is not a JSON5 object; a module-level profile is an object without a \
             `modules` array, not a scalar or array"
                .to_string(),
        );
    }
    match value.get("modules") {
        None => return ProjectProfileKind::ModuleLevel,
        Some(serde_json::Value::Array(_)) => {}
        Some(_) => {
            return ProjectProfileKind::Malformed(
                "`modules` must be an array; a non-array value is a corrupt project-level manifest, \
                 not a module-level profile"
                    .to_string(),
            );
        }
    }
    match hapx_project::manifest::parse_build_profile(text, path) {
        Ok(_) => ProjectProfileKind::Project,
        Err(error) => ProjectProfileKind::Malformed(format!("{error}")),
    }
}

/// Normalize a workspace root list: de-duplicated and stably ordered.
///
/// Each root keeps the spelling it arrived with, made absolute but **not**
/// canonicalized. That is deliberate rather than lazy: the session loads a
/// project through the same [`LoaderIo`](crate::base_db::LoaderIo) every other
/// read goes through, and a provider is keyed on the paths the session was
/// handed — rewriting `…/var/x` to the `…/private/var/x` its symlink points at
/// would ask that provider for a path it does not hold, and on a real
/// filesystem would read one directory under two names. Keeping the spelling is
/// what makes the workspace root and the loader agree.
///
/// Aliases still collapse in the two cases the boundary rules actually meet:
/// two roots that canonicalize to the same directory (a duplicate, or a symlink
/// to a root already named) keep only the first spelling given. The
/// de-duplication is therefore by *canonical identity* while the retained
/// spelling is the caller's, and the **sorted** result is what makes "the first
/// project the scan found" a property of the tree rather than of the order the
/// client happened to send.
pub fn normalize_roots(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut by_identity: BTreeMap<PathBuf, PathBuf> = BTreeMap::new();
    for root in roots {
        let absolute = absolute(root);
        let identity = canonical_identity(&absolute);
        by_identity.entry(identity).or_insert(absolute);
    }
    by_identity.into_values().collect()
}

/// Whether automatic discovery also walks up from a workspace root.
///
/// The two entry points have a documented difference, and this makes it an
/// explicit parameter instead of a hidden per-consumer special case:
///
/// * the native server's *initial* resolution starts at the workspace root and
///   only descends (`auto`) or not (`on-demand`); attaching a project above a
///   workspace root is the workspace-host task;
/// * the DevEco broker has always walked upward from a workspace root before
///   scanning, so its adapter opts in.
///
/// File-driven resolution ([`resolve_file_project`]) always walks upward; it is
/// a different search and does not consult this value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnclosingSearch {
    /// A workspace root is probed, and scanned downward in `auto`; it is never
    /// attached to a project above it.
    Disabled,
    /// A workspace root is probed, then the nearest enclosing project above it
    /// is used before falling back to a downward scan.
    Enabled,
}

/// Discover every project below the given workspace roots.
///
/// This is the shared result both backends consume; it owns the rules, while
/// the caller owns what it can serve. The explicit set is validated first and
/// is the *only* set in [`DiscoveryMode::Explicit`]; in `auto` and `on-demand`
/// it is searched first and the workspace roots may add to it (up to
/// `--max-projects`, which explicit roots do not count against).
///
/// In `auto` and `on-demand`, each workspace root is checked in this order:
///
/// 1. the root itself is a project (attached as-is, no scan);
/// 2. with [`EnclosingSearch::Enabled`], the nearest enclosing project above
///    it;
/// 3. otherwise, in `auto` only, the root is scanned downward to
///    `--scan-depth` levels.
///
/// Only `auto` descends: that is exactly what makes `on-demand` the recommended
/// mode for large trees. `--scan-depth` is an ordinary boundary of that scan,
/// not a budget: a scan that reaches it is `Complete` within its scope, and
/// only `--max-projects`/the entry ceiling produce `Truncated`.
pub fn discover_projects(
    workspace_roots: &[PathBuf],
    config: &DiscoveryConfig,
    enclosing: EnclosingSearch,
) -> Result<DiscoveryOutcome, ScopeError> {
    discover_projects_with_entry_ceiling(workspace_roots, config, enclosing, MAX_SCAN_ENTRIES)
}

/// [`discover_projects`] with the scan cost ceiling supplied by the caller.
///
/// The production ceiling is [`MAX_SCAN_ENTRIES`], a fixed invariant. Making it
/// a parameter here lets a test exercise the entry-ceiling truncation branch
/// (root, limit and recovery) without creating twenty thousand directories;
/// the public entry point keeps the one contract value.
fn discover_projects_with_entry_ceiling(
    workspace_roots: &[PathBuf],
    config: &DiscoveryConfig,
    enclosing: EnclosingSearch,
    entry_ceiling: usize,
) -> Result<DiscoveryOutcome, ScopeError> {
    discover_projects_for_host(workspace_roots, config, enclosing, entry_ceiling, false)
}

fn discover_projects_for_host(
    workspace_roots: &[PathBuf],
    config: &DiscoveryConfig,
    enclosing: EnclosingSearch,
    entry_ceiling: usize,
    tolerate_root_errors: bool,
) -> Result<DiscoveryOutcome, ScopeError> {
    let mut outcome = DiscoveryOutcome {
        projects: Vec::new(),
        coverage: DiscoveryCoverage::Complete,
        coverage_reason: None,
        coverage_path: None,
        coverage_cause: None,
        issues: Vec::new(),
    };
    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();

    for explicit in config.explicit_projects() {
        let root = inspect_explicit_project(explicit)?;
        let identity = canonical_identity(&root);
        if seen.insert(identity) {
            outcome.push(root, AttachmentSource::Explicit);
        }
    }

    if config.mode() == DiscoveryMode::Explicit {
        return Ok(outcome);
    }

    let budget = config.max_projects();
    let depth = config.scan_depth().min(MAX_SCAN_DEPTH);
    let mut auto: BTreeMap<PathBuf, AttachmentSource> = BTreeMap::new();
    let mut truncation: Option<String> = None;
    let mut truncation_path: Option<PathBuf> = None;
    let mut truncation_cause: Option<TruncationCause> = None;
    let mut issues: Vec<DiscoveryIssue> = Vec::new();
    let mut root_problem: Option<DiscoveryIssue> = None;

    'roots: for root in workspace_roots {
        let mut found_here: Option<PathBuf> = None;
        match inspect_root(root) {
            RootInspection::Project => found_here = Some(root.clone()),
            RootInspection::ModuleLevel | RootInspection::NotAProject => {}
            // The session was pointed straight at a broken manifest: report it,
            // do not look for a substitute.
            RootInspection::Problem(issue) => {
                if !tolerate_root_errors {
                    return Err(entry_problem_error(issue));
                }
                if root_problem.is_none() {
                    root_problem = Some(issue.clone());
                }
                issues.push(issue);
                continue;
            }
        }
        if found_here.is_none() && enclosing == EnclosingSearch::Enabled {
            found_here = find_enclosing_project(root)?;
        }
        if let Some(project) = found_here {
            let source = if same_path(&project, root) {
                AttachmentSource::WorkspaceRoot
            } else {
                AttachmentSource::Upward
            };
            let used = auto.len();
            match auto_add(&mut auto, &mut seen, project, source, budget, used) {
                AutoAdd::Added => {}
                AutoAdd::Duplicate => {}
                AutoAdd::OverBudget(reason) => {
                    // Name the search entry the budget was spent at: the
                    // contract requires root, limit and recovery, and the
                    // reason already carries the limit and the recovery.
                    truncation = Some(format!("at {}: {reason}", root.display()));
                    truncation_path = Some(root.clone());
                    truncation_cause = Some(TruncationCause::MaxProjects { limit: budget });
                    break 'roots;
                }
            }
            continue;
        }

        if config.mode().scans_downward() {
            let scan = scan_for_projects(
                root,
                depth,
                budget,
                budget.saturating_sub(auto.len()),
                &seen,
                entry_ceiling,
            );
            for issue in scan.issues {
                issues.push(issue);
            }
            for project in scan.projects {
                let used = auto.len();
                match auto_add(
                    &mut auto,
                    &mut seen,
                    project,
                    AttachmentSource::Scanned,
                    budget,
                    used,
                ) {
                    AutoAdd::Added => {}
                    AutoAdd::Duplicate => {}
                    AutoAdd::OverBudget(reason) => {
                        truncation = Some(format!("at {}: {reason}", root.display()));
                        truncation_path = Some(root.clone());
                        truncation_cause = Some(TruncationCause::MaxProjects { limit: budget });
                        break 'roots;
                    }
                }
            }
            if let Some(reason) = scan.truncation {
                truncation = Some(reason);
                truncation_path = Some(root.clone());
                truncation_cause = scan.truncation_cause;
                break 'roots;
            }
        }
    }

    for (root, source) in auto {
        outcome.push(root, source);
    }
    // A host tolerates one broken root so its healthy peers can serve. With no
    // project at all, the pointed-at manifest is still the startup error
    // defined rather than a silent detached session.
    if tolerate_root_errors
        && outcome.projects.is_empty()
        && let Some(issue) = root_problem
    {
        return Err(entry_problem_error(issue));
    }
    outcome.issues = issues;

    if let Some(reason) = truncation {
        outcome.coverage = DiscoveryCoverage::Truncated;
        outcome.coverage_reason = Some(reason);
        outcome.coverage_path = truncation_path;
        outcome.coverage_cause = truncation_cause;
    } else if let Some(clause) = outcome.first_issue_clause() {
        outcome.coverage = DiscoveryCoverage::Partial;
        outcome.coverage_reason = Some(if outcome.issues.len() == 1 {
            format!(
                "one candidate could not be read, so the project list is a lower bound: {clause}"
            )
        } else {
            format!(
                "{} candidates could not be read, so the project list is a lower bound: {clause}",
                outcome.issues.len()
            )
        });
    }

    Ok(outcome)
}

/// What adding one automatic find did.
enum AutoAdd {
    Added,
    Duplicate,
    OverBudget(String),
}

/// Add one automatic find, enforcing the project budget.
///
/// The budget counts automatic finds only: an explicit `--project-path` is the
/// caller's assertion and never displaces an automatic one.
fn auto_add(
    auto: &mut BTreeMap<PathBuf, AttachmentSource>,
    seen: &mut BTreeSet<PathBuf>,
    root: PathBuf,
    source: AttachmentSource,
    budget: usize,
    used: usize,
) -> AutoAdd {
    let identity = canonical_identity(&root);
    if !seen.insert(identity) {
        return AutoAdd::Duplicate;
    }
    if used >= budget {
        return AutoAdd::OverBudget(format!(
            "automatic discovery found more than --max-projects={budget} projects; pass \
             --project-path for the projects this session needs, or raise --max-projects"
        ));
    }
    auto.insert(root, source);
    AutoAdd::Added
}

/// Resolve the scope of a single-project session and the report describing it.
///
/// `roots` must be non-empty and already normalized ([`normalize_roots`]); the
/// caller owns the LSP-side precedence rules (`workspaceFolders` → `rootUri` →
/// `rootPath` → configured roots) because they are protocol facts, not discovery
/// policy.
///
/// The report's coverage is the *served* view: a session that discovered three
/// projects but can serve one has partial coverage even though the enumeration
/// itself was complete, because its workspace-wide answers cover less than the
/// workspace.
pub fn resolve_scope(
    roots: &[PathBuf],
    source: WorkspaceSource,
    discovery: &DiscoveryConfig,
) -> Result<(ProjectScope, ScopeReport), ScopeError> {
    resolve_scope_with_entry_ceiling(roots, source, discovery, MAX_SCAN_ENTRIES)
}

/// Resolve a workspace for a host that serves every discovered project.
/// Discovery coverage describes enumeration, independent of the number of
/// project contexts the connection owns.
pub fn resolve_workspace_scope(
    roots: &[PathBuf],
    source: WorkspaceSource,
    discovery: &DiscoveryConfig,
) -> Result<(ProjectScope, ScopeReport), ScopeError> {
    resolve_scope_for_host(roots, source, discovery, MAX_SCAN_ENTRIES, true)
}

/// [`resolve_scope`] with the scan cost ceiling supplied by the caller.
///
/// Production always passes [`MAX_SCAN_ENTRIES`]; the parameter exists so the
/// entry-ceiling branch can be tested through the same user-visible report
/// (`coverage_message` / `degrade_message`) without a 20,001-directory fixture.
fn resolve_scope_with_entry_ceiling(
    roots: &[PathBuf],
    source: WorkspaceSource,
    discovery: &DiscoveryConfig,
    entry_ceiling: usize,
) -> Result<(ProjectScope, ScopeReport), ScopeError> {
    resolve_scope_for_host(roots, source, discovery, entry_ceiling, false)
}

fn resolve_scope_for_host(
    roots: &[PathBuf],
    source: WorkspaceSource,
    discovery: &DiscoveryConfig,
    entry_ceiling: usize,
    multi_project: bool,
) -> Result<(ProjectScope, ScopeReport), ScopeError> {
    let outcome = discover_projects_for_host(
        roots,
        discovery,
        if multi_project {
            EnclosingSearch::Enabled
        } else {
            EnclosingSearch::Disabled
        },
        entry_ceiling,
        multi_project,
    )?;
    let primary = outcome
        .projects
        .first()
        .map(|project| project.root.clone())
        .unwrap_or_else(|| roots.first().cloned().unwrap_or_else(|| PathBuf::from(".")));

    let mut report = ScopeReport {
        mode: discovery.mode(),
        source,
        roots: roots.to_vec(),
        scan_depth: discovery.effective_scan_depth().map(clamped_scan_depth),
        configured_scan_depth: discovery.scan_depth(),
        max_projects: discovery.max_projects(),
        explicit_projects: discovery.explicit_projects().len(),
        projects: outcome.projects.clone(),
        coverage: outcome.coverage,
        coverage_reason: outcome.coverage_reason.clone(),
        coverage_path: outcome.coverage_path.clone(),
        issues: outcome.issues.clone(),
        scope: ProjectScope::Detached {
            root: primary,
            reason: DetachedReason::NoProjectFound,
        },
    };

    let Some(project) = outcome.projects.first() else {
        report.scope = ProjectScope::Detached {
            root: report.scope.root().to_path_buf(),
            reason: if discovery.mode() == DiscoveryMode::Explicit {
                DetachedReason::ExplicitWithoutProjects
            } else {
                DetachedReason::NoProjectFound
            },
        };
        return Ok((report.scope.clone(), report));
    };

    // The native server hosts one project in this batch ( owns several).
    // Serving one of several is a partial answer about the workspace, and the
    // report must say so instead of presenting the enumeration's completeness
    // as the session's.
    if !multi_project && outcome.projects.len() > 1 {
        let served = format!(
            "this session serves only {} of the {} discovered projects (multi-project hosting is \
             )",
            project.root.display(),
            outcome.projects.len()
        );
        match report.coverage {
            DiscoveryCoverage::Complete => {
                report.coverage = DiscoveryCoverage::Partial;
                report.coverage_reason = Some(served);
            }
            // Truncated is the stronger fact and keeps its own reason; the
            // partial enumeration's reason is extended, never replaced.
            DiscoveryCoverage::Partial | DiscoveryCoverage::Truncated => {
                let reason = report.coverage_reason.get_or_insert_with(String::new);
                if !reason.is_empty() {
                    reason.push(' ');
                }
                reason.push_str(&served);
            }
        }
    }

    let model = attach(&project.root)?;
    report.scope = ProjectScope::Attached {
        root: model.root,
        source: project.source,
    };
    Ok((report.scope.clone(), report))
}

/// Resolve the project a single file belongs to, for a host that serves files
/// on demand.
///
/// The walk starts at the file's directory and stops at the nearest project
/// root. It never leaves the scope that contains the file: the *deepest*
/// workspace root or explicit root that contains it is the boundary, and a file
/// outside every allowed scope is `OutsideAllowedScope` rather than attached to
/// a distant ancestor. The walk reads candidate manifests only; it never scans
/// downward, so `--scan-depth` and a truncated scan cannot hide a project from
/// it.
///
/// In [`DiscoveryMode::Explicit`], only the explicit roots are allowed: a file
/// under a workspace root that was not named is outside the scope. Only the
/// deepest containing explicit root is inspected; nested manifests do not
/// trigger discovery in this mode.
pub fn resolve_file_project(
    file: &Path,
    scopes: FileScopes<'_>,
    mode: DiscoveryMode,
) -> Result<FileProject, ScopeError> {
    let file = absolute(file);
    let mut allowed: Vec<&PathBuf> = Vec::new();
    if mode != DiscoveryMode::Explicit {
        allowed.extend(scopes.workspace_roots);
    }
    allowed.extend(scopes.explicit_projects);

    let file_identity = canonical_identity(&file);
    let boundary = allowed
        .into_iter()
        .filter_map(|root| {
            let root = absolute(root);
            let identity = canonical_identity(&root);
            file_identity
                .starts_with(&identity)
                .then_some((identity.components().count(), root))
        })
        .max_by_key(|(depth, _)| *depth);
    let Some((_, boundary)) = boundary else {
        return Ok(FileProject::Detached {
            reason: FileDetachedReason::OutsideAllowedScope,
        });
    };
    let boundary_identity = canonical_identity(&boundary);

    let mut cursor = if mode == DiscoveryMode::Explicit {
        boundary.clone()
    } else {
        file.parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| file.clone())
    };
    loop {
        match inspect_root(&cursor) {
            RootInspection::Project => {
                return Ok(FileProject::Project {
                    root: cursor,
                    source: AttachmentSource::Upward,
                });
            }
            RootInspection::ModuleLevel | RootInspection::NotAProject => {}
            RootInspection::Problem(issue) => return Err(problem_error(issue)),
        }
        let identity = canonical_identity(&cursor);
        if identity == boundary_identity {
            break;
        }
        if !identity.starts_with(&boundary_identity) || !cursor.pop() {
            break;
        }
    }
    Ok(FileProject::Detached {
        reason: FileDetachedReason::NoProjectFound,
    })
}

/// The allowed roots a file may resolve within.
#[derive(Debug, Clone, Copy)]
pub struct FileScopes<'a> {
    /// The session's workspace roots.
    pub workspace_roots: &'a [PathBuf],
    /// The explicit `--project-path` roots.
    pub explicit_projects: &'a [PathBuf],
}

/// What a file-driven resolution found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileProject {
    /// The nearest project root above the file.
    Project {
        /// Project root.
        root: PathBuf,
        /// How it was found (always [`AttachmentSource::Upward`] today).
        source: AttachmentSource,
    },
    /// No project for this file; the host should serve it detached.
    Detached {
        /// Why.
        reason: FileDetachedReason,
    },
}

/// Why a file has no project.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileDetachedReason {
    /// The file is outside every allowed workspace/explicit root.
    OutsideAllowedScope,
    /// The file is inside an allowed root, but no project manifest encloses it.
    NoProjectFound,
}

impl FileDetachedReason {
    /// The reason's stable name.
    pub const fn name(self) -> &'static str {
        match self {
            FileDetachedReason::OutsideAllowedScope => "outside-allowed-scope",
            FileDetachedReason::NoProjectFound => "no-project-found",
        }
    }
}

/// The one-line-per-fact report of how a scope was resolved.
///
/// It is what the `--verbose` stderr line is a projection of. Only
/// [`degrade_message`](Self::degrade_message) and
/// [`coverage_message`](Self::coverage_message) — the *user-facing* halves —
/// also reach the client, and only when the session's answer is bounded: a
/// healthy, complete session has nothing to warn about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeReport {
    /// The effective discovery mode.
    pub mode: DiscoveryMode,
    /// Where the workspace roots came from.
    pub source: WorkspaceSource,
    /// The normalized workspace roots, in the order they are searched.
    pub roots: Vec<PathBuf>,
    /// The scan depth that applied, or `None` when the mode does not scan.
    ///
    /// `None` is the honest answer for an on-demand or explicit session: its
    /// `--scan-depth` is inert, and reporting a number would describe a scan
    /// that never ran.
    ///
    /// A `Some` value is the depth that *ran*, which is
    /// [`configured_scan_depth`](Self::configured_scan_depth) clamped to
    /// [`MAX_SCAN_DEPTH`]; [`summary`](Self::summary) prints the clamp rather
    /// than silently echoing the smaller number.
    pub scan_depth: Option<usize>,
    /// The configured `--scan-depth`, whatever the mode did with it.
    pub configured_scan_depth: usize,
    /// The automatic-discovery budget this session ran under.
    pub max_projects: usize,
    /// How many explicit `--project-path` roots the caller named.
    pub explicit_projects: usize,
    /// Every project root the search found, explicit ones included.
    pub projects: Vec<DiscoveredProject>,
    /// How complete the *served* answer is.
    pub coverage: DiscoveryCoverage,
    /// The bound or undecidable candidate that made coverage what it is.
    pub coverage_reason: Option<String>,
    /// The search entry whose budget cut the enumeration short, when one did.
    ///
    /// The summary prints it next to the reason so a truncated session names
    /// the root, the limit and the recovery instead of only a count.
    pub coverage_path: Option<PathBuf>,
    /// Candidate manifests and listings the search could not use.
    pub issues: Vec<DiscoveryIssue>,
    /// What the session serves.
    pub scope: ProjectScope,
}

impl ScopeReport {
    /// How many project roots the search found (explicit ones included).
    pub fn discovered(&self) -> usize {
        self.projects.len()
    }

    /// Whether a budget cut the discovery short.
    pub fn truncated(&self) -> bool {
        self.coverage == DiscoveryCoverage::Truncated
    }

    /// The report as one `|`-separated `key=value` line, in a stable order.
    ///
    /// One line, like the startup summary: a user and a test can both search for
    /// one token at a time, and a log with one line per session is what makes a
    /// pasted excerpt enough to reconstruct the discovery decision.
    pub fn summary(&self) -> String {
        let (kind, root) = match &self.scope {
            ProjectScope::Attached { root, .. } => ("attached", root),
            ProjectScope::Detached { root, .. } => ("detached", root),
        };
        let scan = match self.scan_depth {
            // A clamped depth is not the configured one, and printing only the
            // effective number would hide that the operator asked for more (the
            // same honesty `inert(configured=…)` gives a mode that never scans).
            Some(depth) if depth < self.configured_scan_depth => {
                format!("{depth}(clamped-from={})", self.configured_scan_depth)
            }
            Some(depth) => depth.to_string(),
            None => format!("inert(configured={})", self.configured_scan_depth),
        };
        let roots = self
            .roots
            .iter()
            .map(|root| root.display().to_string())
            .collect::<Vec<_>>()
            .join(",");
        let explicit = self
            .projects
            .iter()
            .filter(|project| project.source == AttachmentSource::Explicit)
            .map(|project| project.root.display().to_string())
            .collect::<Vec<_>>()
            .join(",");
        let mut summary = format!(
            "hapx-lsp discovery | mode={} | workspace-source={} | workspace-roots={} | \
             search-boundary={} | scan-depth={} | max-projects={} | explicit-projects={} | \
             explicit-roots={} | discovered={} | coverage={} | issues={} | scope={} | \
             scope-root={} | scope-source={}",
            self.mode,
            self.source,
            if roots.is_empty() { "-" } else { &roots },
            self.roots
                .first()
                .map(|root| root.display().to_string())
                .unwrap_or_else(|| "-".to_string()),
            scan,
            self.max_projects,
            self.explicit_projects,
            if explicit.is_empty() { "-" } else { &explicit },
            self.discovered(),
            self.coverage,
            self.issues.len(),
            kind,
            root.display(),
            self.scan_source(),
        );
        if let Some(path) = &self.coverage_path {
            summary.push_str(" | coverage-root=");
            summary.push_str(&path.display().to_string());
        }
        if let Some(reason) = &self.coverage_reason {
            summary.push_str(" | coverage-reason=");
            summary.push_str(reason);
        }
        summary
    }

    fn scan_source(&self) -> &'static str {
        match &self.scope {
            ProjectScope::Attached { source, .. } => source.name(),
            ProjectScope::Detached { reason, .. } => reason.name(),
        }
    }

    /// The degrade statement a detached session shows its client, or `None`
    /// when a project is served.
    ///
    /// It is written to be actionable: it names what is missing, what the
    /// session does instead, and how to attach a project. When the search was
    /// merely *bounded* — truncated or partial — it says that too, so a
    /// truncated search is never presented as an empty workspace.
    pub fn degrade_message(&self) -> Option<String> {
        let root = self.scope.root().display().to_string();
        self.degrade_message_with_root(&root, false)
    }

    /// [`degrade_message`](Self::degrade_message) for the client trace.
    ///
    /// The root may come from the server's `--project-path` rather than from
    /// the client's `initialize`, so a trace must not echo its absolute path;
    /// the message keeps the actionable facts and names the root category.
    pub fn degrade_message_for_trace(&self) -> Option<String> {
        self.degrade_message_with_root(&self.root_for_trace(), true)
    }

    /// The root as the client trace may name it: the client's own advertised
    /// root is already held by the client; a root only the server configured is
    /// replaced by a category.
    fn root_for_trace(&self) -> String {
        if self.source == WorkspaceSource::Configured {
            "<session root (path omitted)>".to_string()
        } else {
            self.scope.root().display().to_string()
        }
    }

    /// The coverage bound as the client trace may state it.
    ///
    /// A configured session's `coverage_reason` can embed a root and a path
    /// below it (`at /configured/root/app: ...`). A string replace would have
    /// to know every spelling of every root and still leave the subpath, so the
    /// trace publishes only the coverage category; the full reason stays in the
    /// operator's stderr report.
    fn coverage_bound_for_trace(&self) -> String {
        if self.source != WorkspaceSource::Configured {
            return self
                .coverage_reason
                .clone()
                .unwrap_or_else(|| "the search was bounded".to_string());
        }
        match self.coverage {
            DiscoveryCoverage::Partial => {
                "candidate manifests or listings could not be read".to_string()
            }
            DiscoveryCoverage::Truncated => "the discovery budget cut the search short".to_string(),
            DiscoveryCoverage::Complete => "the search was bounded".to_string(),
        }
    }

    fn degrade_message_with_root(&self, root: &str, trace: bool) -> Option<String> {
        let ProjectScope::Detached { reason, .. } = &self.scope else {
            return None;
        };
        let cause = match reason {
            DetachedReason::ExplicitWithoutProjects => {
                "discovery is `explicit` and no --project-path was given".to_string()
            }
            DetachedReason::NoProjectFound => format!(
                "no readable {BUILD_PROFILE} was found in {root} (mode {}, scan depth {})",
                self.mode,
                match self.scan_depth {
                    Some(depth) => depth.to_string(),
                    None => "not scanned".to_string(),
                }
            ),
            DetachedReason::ProjectUnloaded => format!(
                "the project at {root} was explicitly unloaded in this session; \
                 `workspace/executeCommand` with `arkts.reloadProject` resumes it"
            ),
        };
        let mut message = format!(
            "serving {root} as a detached file service: {cause}. Syntax diagnostics, document \
             symbols, semantic tokens and in-file hover/definition/completion/rename are \
             available. The answers that describe a whole project — references, rename edits and \
             workspace diagnostics — are bounded to the documents this session holds rather than \
             to the project, so they cover what is open instead of being guessed. Pass \
             --project-path <project root> to attach a project."
        );
        if self.coverage_reason.is_some() {
            let bound = if trace {
                self.coverage_bound_for_trace()
            } else {
                self.coverage_reason.clone().unwrap_or_default()
            };
            message.push_str(&format!(
                " The search itself was {}: {bound}",
                self.coverage
            ));
        }
        Some(message)
    }

    /// The bounded-coverage statement an **attached** session shows its client,
    /// or `None` when its answer describes the whole workspace.
    ///
    /// A session that serves one of several discovered projects, or whose
    /// search was cut short, cannot answer `workspace/symbol`, workspace
    /// diagnostics and cross-project references for the rest of the workspace.
    /// Saying so once at `initialize` is the honesty the issue requires; a
    /// complete single-project session says nothing.
    pub fn coverage_message(&self) -> Option<String> {
        let root = self.scope.root().display().to_string();
        self.coverage_message_with_root(&root, false)
    }

    /// [`coverage_message`](Self::coverage_message) for the client trace.
    ///
    /// Like the detached notice, the attached root can be a server-configured
    /// path the client never sent; the trace names the root category instead of
    /// echoing that absolute path.
    pub fn coverage_message_for_trace(&self) -> Option<String> {
        self.coverage_message_with_root(&self.root_for_trace(), true)
    }

    fn coverage_message_with_root(&self, root: &str, trace: bool) -> Option<String> {
        if !self.scope.is_attached() || self.coverage.is_complete() {
            return None;
        }
        let bound = if trace {
            self.coverage_bound_for_trace()
        } else {
            self.coverage_reason
                .clone()
                .unwrap_or_else(|| "the search was bounded".to_string())
        };
        Some(format!(
            "discovery coverage is {}: {bound}. This session serves {root}; workspace-wide answers \
             (workspace/symbol, workspace diagnostics and references) cover the projects it knows \
             about, not the whole workspace.",
            self.coverage,
        ))
    }
}

/// Validate one explicit `--project-path` root and return it.
///
/// The path must name an accurate project root: a directory holding a usable
/// project-level `build-profile.json5`. A missing path, a directory without the
/// manifest (a module directory, or an ordinary folder) and an unusable
/// manifest are each reported separately, and none of them makes the resolver
/// look for a neighbouring project.
fn inspect_explicit_project(root: &Path) -> Result<PathBuf, ScopeError> {
    if !root.is_dir() {
        return Err(ScopeError::new(format!(
            "--project-path {} is not an existing directory; --project-path names an accurate \
             project root, not a directory to search",
            root.display()
        )));
    }
    let root = absolute(root);
    match inspect_root(&root) {
        RootInspection::Project => Ok(root),
        RootInspection::ModuleLevel => Err(ScopeError::new(format!(
            "--project-path {} is not a HarmonyOS project root: its {BUILD_PROFILE} declares no \
             modules array, so it is a module directory; --project-path names the project itself, \
             not a place to search from",
            root.display()
        ))),
        RootInspection::NotAProject => Err(ScopeError::new(format!(
            "--project-path {} is not a HarmonyOS project root: it has no {BUILD_PROFILE}. \
             --project-path names the project itself, so a module directory or an ordinary \
             folder is a mistake rather than a place to search from",
            root.display()
        ))),
        RootInspection::Problem(issue) => Err(ScopeError::new(format!(
            "the project manifest at {} could not be used ({}); --project-path names a project, \
             so a broken manifest is reported rather than searched around",
            issue.path.display(),
            issue.message
        ))),
    }
}

/// Load the project rooted at `root`, mapping a manifest problem to a
/// [`ScopeError`] that names the file.
fn attach(root: &Path) -> Result<ProjectModel, ScopeError> {
    ProjectModel::discover(root).map_err(|error| {
        ScopeError::new(format!(
            "the project manifest at {} could not be used ({error}); a project whose \
             {BUILD_PROFILE} exists but is broken is reported rather than served as a detached \
             file service",
            root.display()
        ))
    })
}

/// A manifest problem met at a search entry.
///
/// The entry is what the client named, so the diagnosis says the workspace is
/// not silently degraded rather than describing an upward walk.
fn entry_problem_error(issue: DiscoveryIssue) -> ScopeError {
    ScopeError::new(format!(
        "the project manifest at {} could not be used ({}); a project whose {BUILD_PROFILE} exists \
         but is broken is reported rather than served as a detached file service",
        issue.path.display(),
        issue.message
    ))
}

/// A manifest problem met on an upward walk or a file-driven resolution.
fn problem_error(issue: DiscoveryIssue) -> ScopeError {
    ScopeError::new(format!(
        "the project manifest at {} could not be used ({}); refusing to skip it and attach a \
         remote ancestor",
        issue.path.display(),
        issue.message
    ))
}

/// Probe one candidate directory for a project-level manifest.
fn inspect_root(directory: &Path) -> RootInspection {
    let path = directory.join(BUILD_PROFILE);
    let metadata = match std::fs::metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return RootInspection::NotAProject;
        }
        Err(error) => {
            return RootInspection::Problem(DiscoveryIssue::new(
                &path,
                ManifestProblem::Unreadable,
                format!("{error}"),
            ));
        }
    };
    if !metadata.is_file() {
        // The manifest path exists, so this is not "no project here": it is a
        // candidate that cannot be used. Reporting it as missing would let a
        // scan or an upward walk attach a different project in its place.
        return RootInspection::Problem(DiscoveryIssue::new(
            &path,
            ManifestProblem::Unreadable,
            "the manifest exists but is not a regular file",
        ));
    }
    if metadata.len() > MAX_PROFILE_BYTES {
        return RootInspection::Problem(DiscoveryIssue::new(
            &path,
            ManifestProblem::Malformed,
            format!(
                "the manifest is {} bytes, past the {MAX_PROFILE_BYTES}-byte discovery limit",
                metadata.len()
            ),
        ));
    }
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) => {
            return RootInspection::Problem(DiscoveryIssue::new(
                &path,
                ManifestProblem::Unreadable,
                format!("{error}"),
            ));
        }
    };
    let Ok(text) = String::from_utf8(bytes) else {
        return RootInspection::Problem(DiscoveryIssue::new(
            &path,
            ManifestProblem::Malformed,
            "the manifest is not valid UTF-8",
        ));
    };
    match classify_project_profile(&text, &path) {
        ProjectProfileKind::Project => RootInspection::Project,
        ProjectProfileKind::ModuleLevel => RootInspection::ModuleLevel,
        ProjectProfileKind::Malformed(message) => RootInspection::Problem(DiscoveryIssue::new(
            &path,
            ManifestProblem::Malformed,
            message,
        )),
    }
}

/// Walk up from the search entry to the nearest enclosing project root.
///
/// The entry itself is probed first, so a workspace root that *is* a project is
/// found without a scan. A candidate with a module-level manifest is skipped —
/// it is a module inside some project, and the walk continues to that project.
/// A corrupt manifest ends the walk with an error: silently skipping it would
/// attribute the entry to a remote ancestor, which the issue forbids.
fn find_enclosing_project(start: &Path) -> Result<Option<PathBuf>, ScopeError> {
    let mut cursor = absolute(start);
    for _ in 0..MAX_UPWARD_LEVELS {
        match inspect_root(&cursor) {
            RootInspection::Project => return Ok(Some(cursor)),
            RootInspection::ModuleLevel | RootInspection::NotAProject => {}
            RootInspection::Problem(issue) => return Err(problem_error(issue)),
        }
        if !cursor.pop() {
            break;
        }
    }
    Ok(None)
}

/// What one automatic downward scan found.
struct ScanOutcome {
    /// The project roots found, in visit order.
    projects: Vec<PathBuf>,
    /// Candidate manifests or listings the scan could not use.
    issues: Vec<DiscoveryIssue>,
    /// The bound that cut the scan short, when one did.
    truncation: Option<String>,
    /// Which bound that was, so a consumer does not have to parse the reason.
    truncation_cause: Option<TruncationCause>,
}

/// Scan below `root` for project roots, at most `depth` levels down and at most
/// `remaining` *new* projects.
///
/// Breadth-first from `root`'s children (level 1), the walk shares
/// [`is_visitable_child`](super::discover::is_visitable_child) with project
/// discovery and adds [`EXTRA_SKIPPED_DIRECTORIES`]. It never follows directory
/// symlinks (a symlinked directory's `metadata` follows the link, but the walk
/// only descends into entries whose `file_type` reports a directory from the
/// parent listing; see below).
///
/// Two budgets apply: the project count (`remaining`, already net of explicit
/// and previously found projects) and `entry_ceiling` (the cost ceiling, which
/// is [`MAX_SCAN_ENTRIES`] in production). `budget` is the configured
/// `--max-projects` total, used only for the diagnosis: a cut caused by a later
/// workspace root must name the limit the user can raise, not the slot count
/// that root happened to see.
///
/// A project whose canonical identity is already in `seen` (an explicit root, or
/// a find from an earlier root) is not a new automatic project: re-finding it
/// neither consumes the budget nor makes the scan look over budget. `depth` is
/// not a budget — reaching it ends this scan as complete within its configured
/// boundary and never sets a truncation reason. A directory the filesystem
/// refuses to list is recorded as an issue rather than treated as empty: the
/// scan cannot prove anything about it, and claiming a project root is absent
/// because a listing failed is exactly the "quietly degraded" answer this module
/// exists to avoid.
fn scan_for_projects(
    root: &Path,
    depth: usize,
    budget: usize,
    remaining: usize,
    seen: &BTreeSet<PathBuf>,
    entry_ceiling: usize,
) -> ScanOutcome {
    let mut outcome = ScanOutcome {
        projects: Vec::new(),
        issues: Vec::new(),
        truncation: None,
        truncation_cause: None,
    };
    if depth == 0 {
        return outcome;
    }
    let mut visited = 0usize;
    let mut known = seen.clone();
    let mut queue: VecDeque<(PathBuf, usize)> = VecDeque::new();
    queue.push_back((root.to_path_buf(), 0usize));
    while let Some((directory, level)) = queue.pop_front() {
        if visited >= entry_ceiling {
            // Raising `--max-projects` cannot lift this ceiling, so the
            // recovery is the explicit set or a narrower workspace root. The
            // reason must carry a recovery: the coverage/degrade messages
            // embed it verbatim.
            outcome.truncation = Some(format!(
                "the automatic scan of {} reached its {entry_ceiling}-entry ceiling; the project \
                 list is a prefix of the workspace; pass --project-path for the projects this \
                 session needs, or narrow the workspace root",
                root.display()
            ));
            outcome.truncation_cause = Some(TruncationCause::ScanEntries {
                limit: entry_ceiling,
            });
            return outcome;
        }
        visited += 1;
        if level >= depth {
            continue;
        }
        let entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) => {
                outcome.issues.push(DiscoveryIssue::new(
                    &directory,
                    ManifestProblem::Unreadable,
                    format!("the directory could not be listed ({error})"),
                ));
                continue;
            }
        };
        let mut children: Vec<PathBuf> = Vec::new();
        for entry in entries.filter_map(Result::ok) {
            children.push(entry.path());
        }
        children.sort();
        for child in children {
            if !is_scan_directory(&child) {
                continue;
            }
            match inspect_root(&child) {
                RootInspection::Project => {
                    if known.insert(canonical_identity(&child)) {
                        if outcome.projects.len() >= remaining {
                            outcome.truncation = Some(format!(
                                "the automatic scan of {} reached the --max-projects={budget} \
                                 automatic-project budget; pass --project-path for the projects \
                                 this session needs, or raise --max-projects",
                                root.display()
                            ));
                            outcome.truncation_cause =
                                Some(TruncationCause::MaxProjects { limit: budget });
                            return outcome;
                        }
                        outcome.projects.push(child.clone());
                    }
                }
                RootInspection::ModuleLevel | RootInspection::NotAProject => {}
                RootInspection::Problem(issue) => outcome.issues.push(issue),
            }
            queue.push_back((child, level + 1));
        }
    }
    outcome
}

/// Whether the scan may inspect and descend into `path`.
///
/// `symlink_metadata` is deliberate: `is_dir()` follows a directory symlink,
/// and descending into one both re-reads a tree under a second spelling and can
/// loop forever. A symlinked directory is not followed. The skip list is
/// [`is_visitable_child`](super::discover::is_visitable_child)'s (which keeps
/// ordinary files named like skipped directories) plus
/// [`EXTRA_SKIPPED_DIRECTORIES`].
fn is_scan_directory(path: &Path) -> bool {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if !metadata.file_type().is_dir() {
        return false;
    }
    if !is_visitable_child(path) {
        return false;
    }
    !path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| EXTRA_SKIPPED_DIRECTORIES.contains(&name))
}

/// The scan depth that actually runs: the configured value, clamped to
/// [`MAX_SCAN_DEPTH`].
fn clamped_scan_depth(configured: usize) -> usize {
    configured.min(MAX_SCAN_DEPTH)
}

/// `path` made absolute and lexically normalized, without resolving symlinks.
///
/// A `/a/../b` spelling must compare equal to `/b` for scope containment; the
/// canonical identity below resolves symlinks, but the boundary walk keeps the
/// caller's spelling so a project root and a provider key agree on the path.
fn absolute(path: &Path) -> PathBuf {
    use std::path::Component;

    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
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

/// The identity used for de-duplication and scope containment.
///
/// The canonical path when it can be resolved. A file that does not exist yet —
/// an unsaved document a host asks about before its first write — resolves
/// through its existing parent, so a new `.ets` file under a workspace is still
/// inside that workspace; the absolute spelling is the last fallback.
pub fn canonical_identity(path: &Path) -> PathBuf {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return canonical;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
        && let Ok(canonical) = std::fs::canonicalize(parent)
    {
        return canonical.join(name);
    }
    absolute(path)
}

/// Whether two paths name the same directory, by canonical identity.
fn same_path(left: &Path, right: &Path) -> bool {
    canonical_identity(left) == canonical_identity(right)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_project(root: &Path) {
        std::fs::create_dir_all(root).unwrap();
        std::fs::write(root.join(BUILD_PROFILE), "{ modules: [] }").unwrap();
    }

    fn write_module(root: &Path) {
        std::fs::create_dir_all(root).unwrap();
        std::fs::write(
            root.join(BUILD_PROFILE),
            "{ targets: [{ name: 'default' }], buildOption: {} }",
        )
        .unwrap();
    }

    fn primary(root: &Path) -> Vec<PathBuf> {
        normalize_roots(&[root.to_path_buf()])
    }

    fn discovery(mode: DiscoveryMode, depth: usize, max: usize) -> DiscoveryConfig {
        DiscoveryConfig::new(mode, depth, max, Vec::new()).unwrap()
    }

    /// Duplicates collapse by *canonical identity* while the retained root
    /// keeps the spelling it was given — see [`normalize_roots`] for why the
    /// spelling must survive.
    #[test]
    fn duplicate_roots_collapse_to_one() {
        let directory = tempfile::tempdir().unwrap();
        let real = directory.path().join("real");
        std::fs::create_dir_all(&real).unwrap();

        assert_eq!(
            normalize_roots(&[real.clone(), real.clone()]),
            vec![real.clone()],
            "the same root named twice is one root, spelled as given"
        );
        assert_eq!(
            normalize_roots(&[real.clone(), real.join("..").join("real")]),
            vec![real.clone()],
            "a `..` alias adds no second root"
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_roots_collapse_to_one() {
        let directory = tempfile::tempdir().unwrap();
        let real = directory.path().join("real");
        std::fs::create_dir_all(&real).unwrap();
        let link = directory.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        assert_eq!(
            normalize_roots(&[real.clone(), link]),
            vec![real.clone()],
            "one directory, however many spellings — the first one is kept"
        );
    }

    #[test]
    fn an_empty_workspace_in_auto_mode_is_detached_and_complete() {
        let workspace = tempfile::tempdir().unwrap();
        let (scope, report) = resolve_scope(
            &primary(workspace.path()),
            WorkspaceSource::Configured,
            &DiscoveryConfig::default(),
        )
        .unwrap();

        assert_eq!(
            scope,
            ProjectScope::Detached {
                root: workspace.path().to_path_buf(),
                reason: DetachedReason::NoProjectFound,
            }
        );
        assert_eq!(report.discovered(), 0);
        assert!(report.coverage.is_complete());
        let summary = report.summary();
        assert!(summary.contains("scope=detached"), "{summary}");
        assert!(summary.contains("mode=auto"), "{summary}");
        assert!(summary.contains("coverage=complete"), "{summary}");
        assert!(report.degrade_message().is_some());
        assert!(report.coverage_message().is_none());
    }

    #[test]
    fn on_demand_never_scans_but_still_attaches_a_project_workspace_root() {
        let workspace = tempfile::tempdir().unwrap();
        write_project(&workspace.path().join("app"));
        let roots = primary(workspace.path());

        let on_demand = discovery(DiscoveryMode::OnDemand, 8, 16);
        let (scope, report) =
            resolve_scope(&roots, WorkspaceSource::Configured, &on_demand).unwrap();
        assert!(!scope.is_attached(), "on-demand does not scan downward");
        assert_eq!(
            report.scan_depth, None,
            "the depth is inert and reported so"
        );
        assert!(report.summary().contains("scan-depth=inert(configured=8)"));

        let auto = DiscoveryConfig::default();
        let (scope, report) = resolve_scope(&roots, WorkspaceSource::Configured, &auto).unwrap();
        assert_eq!(
            scope,
            ProjectScope::Attached {
                root: workspace.path().join("app"),
                source: AttachmentSource::Scanned,
            }
        );
        assert_eq!(report.discovered(), 1);
    }

    #[test]
    fn scan_depth_zero_inspects_only_the_workspace_root() {
        let workspace = tempfile::tempdir().unwrap();
        write_project(&workspace.path().join("app"));
        let (scope, _) = resolve_scope(
            &primary(workspace.path()),
            WorkspaceSource::Configured,
            &discovery(DiscoveryMode::Auto, 0, 16),
        )
        .unwrap();
        assert!(!scope.is_attached(), "depth 0 does not descend into `app`");
    }

    #[test]
    fn explicit_mode_without_projects_serves_the_workspace_detached() {
        let workspace = tempfile::tempdir().unwrap();
        write_project(&workspace.path().join("app"));
        let (scope, report) = resolve_scope(
            &primary(workspace.path()),
            WorkspaceSource::Configured,
            &discovery(DiscoveryMode::Explicit, 8, 16),
        )
        .unwrap();

        assert_eq!(
            scope,
            ProjectScope::Detached {
                root: workspace.path().to_path_buf(),
                reason: DetachedReason::ExplicitWithoutProjects,
            },
            "explicit mode does not discover, even when a project is right there"
        );
        assert!(report.summary().contains("coverage=complete"));
        assert!(
            report
                .summary()
                .contains("scope-source=explicit-without-projects")
        );
    }

    #[test]
    fn an_explicit_project_is_attached_and_an_invalid_one_is_an_error() {
        let workspace = tempfile::tempdir().unwrap();
        let project = workspace.path().join("app");
        write_project(&project);
        let module = project.join("entry");
        std::fs::create_dir_all(&module).unwrap();

        let config =
            DiscoveryConfig::new(DiscoveryMode::Explicit, 8, 16, vec![project.clone()]).unwrap();
        let (scope, report) = resolve_scope(
            &primary(workspace.path()),
            WorkspaceSource::Configured,
            &config,
        )
        .unwrap();
        assert_eq!(
            scope,
            ProjectScope::Attached {
                root: project.clone(),
                source: AttachmentSource::Explicit,
            }
        );
        assert_eq!(report.explicit_projects, 1);

        for (candidate, needle) in [
            (module.clone(), "is not a HarmonyOS project root"),
            (workspace.path().join("nope"), "not an existing directory"),
        ] {
            let config =
                DiscoveryConfig::new(DiscoveryMode::Explicit, 8, 16, vec![candidate.clone()])
                    .unwrap();
            let error = resolve_scope(
                &primary(workspace.path()),
                WorkspaceSource::Configured,
                &config,
            )
            .unwrap_err()
            .to_string();
            assert!(error.contains(needle), "{error}");
            assert!(error.contains(&candidate.display().to_string()), "{error}");
        }
    }

    /// A manifest that exists but cannot be parsed is reported, never served as
    /// a detached session (acceptance: missing and corrupt are separate).
    #[test]
    fn a_corrupt_manifest_is_reported_rather_than_detached() {
        let workspace = tempfile::tempdir().unwrap();
        std::fs::write(workspace.path().join(BUILD_PROFILE), "{ this is not json5").unwrap();

        let error = resolve_scope(
            &primary(workspace.path()),
            WorkspaceSource::Configured,
            &DiscoveryConfig::default(),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains(BUILD_PROFILE), "{error}");
        assert!(
            error.contains("broken") || error.contains("invalid JSON5"),
            "{error}"
        );
    }

    /// Only missing `oh-package.json5` keeps a project attached: it is an
    /// optional manifest, so the project serves in project mode.
    #[test]
    fn a_project_without_oh_package_is_still_a_project() {
        let workspace = tempfile::tempdir().unwrap();
        let project = workspace.path().join("app");
        write_project(&project);
        std::fs::create_dir_all(project.join("entry/src/main/ets")).unwrap();

        let (scope, _) = resolve_scope(
            &primary(&project),
            WorkspaceSource::Configured,
            &DiscoveryConfig::default(),
        )
        .unwrap();
        assert!(
            scope.is_attached(),
            "a missing oh-package is not a detached session"
        );
    }

    /// The project budget cuts the scan, says why, and marks the coverage
    /// truncated rather than silently narrowing the answer.
    #[test]
    fn the_project_budget_truncates_the_scan_with_a_reason() {
        let workspace = tempfile::tempdir().unwrap();
        write_project(&workspace.path().join("a"));
        write_project(&workspace.path().join("b"));

        let (scope, report) = resolve_scope(
            &primary(workspace.path()),
            WorkspaceSource::Configured,
            &discovery(DiscoveryMode::Auto, 8, 1),
        )
        .unwrap();
        assert!(scope.is_attached(), "the first project is served");
        assert!(report.truncated());
        assert_eq!(report.coverage, DiscoveryCoverage::Truncated);
        let reason = report.coverage_reason.clone().unwrap();
        assert!(
            reason.contains("--max-projects=1"),
            "the reason names the configured limit, not a slot count: {reason}"
        );
        // The contract requires the diagnosis to name the root and the limit,
        // not only a count: a user must know which entry was cut and what bound
        // it, then how to recover.
        assert!(
            reason.contains(&workspace.path().display().to_string()),
            "the truncation names the search entry: {reason}"
        );
        assert!(reason.contains("--project-path"), "recovery: {reason}");
        assert_eq!(
            report.coverage_path.as_deref(),
            Some(workspace.path()),
            "the structured root matches the reason"
        );
        let outcome = discover_projects(
            &primary(workspace.path()),
            &discovery(DiscoveryMode::Auto, 8, 1),
            EnclosingSearch::Disabled,
        )
        .unwrap();
        assert_eq!(
            outcome.coverage_cause(),
            Some(TruncationCause::MaxProjects { limit: 1 }),
            "the structured cause is the project budget, not the entry ceiling"
        );
        let summary = report.summary();
        assert!(
            summary.contains(&format!("coverage-root={}", workspace.path().display())),
            "{summary}"
        );
        assert!(summary.contains("coverage-reason="));
        let message = report
            .coverage_message()
            .expect("a bounded session says so");
        assert!(message.contains("truncated"), "{message}");
    }

    /// A project discovery already holds — an explicit root, or a find from an
    /// earlier workspace root — is not a new automatic project. Re-finding it
    /// must not consume the automatic budget or make the scan look over
    /// budget on a later root (: the budget counts automatic
    /// projects, and roots are de-duplicated by canonical identity).
    #[test]
    fn a_known_project_does_not_consume_the_automatic_budget() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let app = root.join("app");
        write_project(&app);
        let other = root.join("other");
        write_project(&other);

        let outcome = discover_projects(
            &primary(root),
            &DiscoveryConfig::new(DiscoveryMode::Auto, 8, 1, vec![app.clone()]).unwrap(),
            EnclosingSearch::Disabled,
        )
        .unwrap();

        assert_eq!(
            outcome.roots().map(Path::to_path_buf).collect::<Vec<_>>(),
            vec![app, other],
            "the explicit root is kept and the one automatic slot goes to the other project"
        );
        assert_eq!(
            outcome.coverage,
            DiscoveryCoverage::Complete,
            "re-finding the explicit root is not a budget cut: {:?}",
            outcome.coverage_reason
        );
    }

    /// A budget cut reached through a later workspace root names the
    /// configured `--max-projects` limit, not that root's remaining slot
    /// count: the diagnosis must name a bound the user can actually change
    #[test]
    fn a_budget_cut_in_a_later_root_names_the_configured_limit() {
        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join("first");
        write_project(&first);
        let second = directory.path().join("second");
        write_project(&second.join("app"));

        let outcome = discover_projects(
            &[first, second.clone()],
            &discovery(DiscoveryMode::Auto, 8, 1),
            EnclosingSearch::Disabled,
        )
        .unwrap();

        assert_eq!(outcome.coverage, DiscoveryCoverage::Truncated);
        assert_eq!(
            outcome.coverage_cause(),
            Some(TruncationCause::MaxProjects { limit: 1 }),
            "the cause is the configured budget, not the remaining slot count"
        );
        assert_eq!(outcome.coverage_path(), Some(second.as_path()));
        let reason = outcome.coverage_reason.clone().unwrap();
        assert!(
            reason.contains(&second.display().to_string()),
            "the diagnosis names the search entry: {reason}"
        );
        assert!(
            reason.contains("--max-projects=1"),
            "the diagnosis names the configured limit: {reason}"
        );
        assert!(
            !reason.contains("remaining automatic budget"),
            "a remaining slot count is not a bound the user can raise: {reason}"
        );
        assert!(reason.contains("--project-path"), "recovery: {reason}");
    }

    /// The fixed scan-entry ceiling is a different bound from the project
    /// budget: its truncation must still name the root, the ceiling and a
    /// recovery, and the recovery must be the explicit set or a narrower
    /// workspace root — raising `--max-projects` does not lift this ceiling.
    ///
    /// The production ceiling is 20,000 entries; the private entry point lets
    /// this test exercise the branch with a tiny fixture instead of creating
    /// twenty thousand directories.
    #[test]
    fn the_entry_ceiling_truncation_names_root_limit_and_recovery() {
        let workspace = tempfile::tempdir().unwrap();
        for index in 0..6 {
            std::fs::create_dir_all(workspace.path().join(format!("dir-{index}"))).unwrap();
        }
        let config = DiscoveryConfig::default();
        let ceiling = 2;

        let outcome = discover_projects_with_entry_ceiling(
            &primary(workspace.path()),
            &config,
            EnclosingSearch::Disabled,
            ceiling,
        )
        .unwrap();
        assert_eq!(outcome.coverage, DiscoveryCoverage::Truncated);
        assert_eq!(
            outcome.coverage_cause(),
            Some(TruncationCause::ScanEntries { limit: ceiling })
        );
        let reason = outcome.coverage_reason.clone().unwrap();
        assert!(
            reason.contains(&workspace.path().display().to_string()),
            "the truncation names the search entry: {reason}"
        );
        assert!(
            reason.contains(&format!("{ceiling}-entry ceiling")),
            "the truncation names the effective ceiling: {reason}"
        );
        assert!(
            reason.contains("--project-path"),
            "the truncation names a recovery: {reason}"
        );
        assert!(
            !reason.contains("--max-projects"),
            "raising the project budget cannot lift the entry ceiling: {reason}"
        );

        // The same fact through the user-visible report: the detached degrade
        // message embeds the reason verbatim.
        let (_, report) = resolve_scope_with_entry_ceiling(
            &primary(workspace.path()),
            WorkspaceSource::Configured,
            &config,
            ceiling,
        )
        .unwrap();
        assert_eq!(report.coverage, DiscoveryCoverage::Truncated);
        assert_eq!(
            report.coverage_path.as_deref(),
            Some(workspace.path()),
            "the report carries the search entry"
        );
        let message = report
            .degrade_message()
            .expect("a detached session says so");
        assert!(message.contains("truncated"), "{message}");
        assert!(
            message.contains(&format!("{ceiling}-entry ceiling")),
            "{message}"
        );
        assert!(message.contains("--project-path"), "{message}");
    }

    #[test]
    fn a_workspace_root_that_is_itself_a_project_needs_no_scan() {
        let project = tempfile::tempdir().unwrap();
        write_project(project.path());
        let (scope, report) = resolve_scope(
            &primary(project.path()),
            WorkspaceSource::Configured,
            &discovery(DiscoveryMode::Auto, 0, 16),
        )
        .unwrap();
        assert_eq!(
            scope,
            ProjectScope::Attached {
                root: project.path().to_path_buf(),
                source: AttachmentSource::WorkspaceRoot,
            }
        );
        assert_eq!(report.discovered(), 1, "the root itself is the one project");
        assert!(report.coverage.is_complete());
    }

    /// A path with spaces is an ordinary path: nothing here re-encodes it.
    #[test]
    fn a_workspace_root_with_spaces_resolves_unchanged() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path().join("my workspace");
        let project = workspace.join("my project");
        write_project(&project);

        let (scope, _) = resolve_scope(
            &primary(&workspace),
            WorkspaceSource::Configured,
            &DiscoveryConfig::default(),
        )
        .unwrap();
        assert_eq!(
            scope,
            ProjectScope::Attached {
                root: project.clone(),
                source: AttachmentSource::Scanned,
            }
        );
    }

    /// The degrade statement is the product copy a client shows, so it must
    /// name the file-local capabilities that *do* answer, say what is bounded,
    /// and say how to attach a project. Pinned here so the wording cannot drift
    /// away from the behaviour `tests/detached_workspace.rs` measures.
    #[test]
    fn the_degrade_statement_names_what_answers_and_how_to_attach() {
        let workspace = tempfile::tempdir().unwrap();
        let (_, report) = resolve_scope(
            &primary(workspace.path()),
            WorkspaceSource::Configured,
            &DiscoveryConfig::default(),
        )
        .unwrap();
        let message = report
            .degrade_message()
            .expect("a detached session explains itself");
        println!("DETACHED degrade statement: {message}");
        for claim in [
            "as a detached file service",
            "Syntax diagnostics",
            "document symbols",
            "semantic tokens",
            "in-file hover/definition/completion/rename",
            "bounded to the documents this session holds",
            "Pass --project-path <project root> to attach a project.",
        ] {
            assert!(message.contains(claim), "missing {claim:?}: {message}");
        }
    }

    /// Two projects with the same leaf name, side by side: both are found, and
    /// which one the session attaches to is a property of the sorted tree, not
    /// of the order the client named the roots.
    #[test]
    fn sibling_projects_with_the_same_name_are_distinct_roots() {
        let workspace = tempfile::tempdir().unwrap();
        write_project(&workspace.path().join("a/app"));
        write_project(&workspace.path().join("b/app"));

        let (scope, report) = resolve_scope(
            &primary(workspace.path()),
            WorkspaceSource::Configured,
            &DiscoveryConfig::default(),
        )
        .unwrap();
        assert_eq!(report.discovered(), 2, "both same-named projects are found");
        assert_eq!(
            scope,
            ProjectScope::Attached {
                root: workspace.path().join("a/app"),
                source: AttachmentSource::Scanned,
            },
            "the sorted-first root is served; the shared name does not collapse them"
        );
        assert_eq!(
            report.coverage,
            DiscoveryCoverage::Partial,
            "serving one of two discovered projects is a partial workspace answer"
        );
    }

    /// A module directory inside a project is not a project root: it has a
    /// `build-profile.json5`, but no `modules` array. It must not consume the
    /// project budget or become the session's project.
    #[test]
    fn a_module_directory_is_not_mistaken_for_a_project_root() {
        let workspace = tempfile::tempdir().unwrap();
        let project = workspace.path().join("app");
        write_project(&project);
        let module = project.join("entry");
        write_module(&module);
        std::fs::create_dir_all(module.join("src/main/ets")).unwrap();

        let (scope, report) = resolve_scope(
            &primary(workspace.path()),
            WorkspaceSource::Configured,
            &DiscoveryConfig::default(),
        )
        .unwrap();
        assert_eq!(
            scope,
            ProjectScope::Attached {
                root: project.clone(),
                source: AttachmentSource::Scanned,
            },
            "the module is inside the project, not a project of its own"
        );
        assert_eq!(report.discovered(), 1);
        assert!(report.issues.is_empty());
    }

    /// A workspace root that is a subdirectory of a project is **not** attached
    /// to it by the native server's initial resolution: that is the
    /// workspace-host task, and the file-driven resolver
    /// ([`resolve_file_project`]) is the entry point that does walk up.
    #[test]
    fn a_workspace_root_below_a_project_does_not_attach_upward() {
        let workspace = tempfile::tempdir().unwrap();
        let project = workspace.path().join("app");
        write_project(&project);
        let below = project.join("src/main/ets");
        std::fs::create_dir_all(&below).unwrap();

        let (scope, report) = resolve_scope(
            &primary(&below),
            WorkspaceSource::Configured,
            &DiscoveryConfig::default(),
        )
        .unwrap();
        assert_eq!(
            scope,
            ProjectScope::Detached {
                root: below,
                reason: DetachedReason::NoProjectFound,
            }
        );
        assert_eq!(report.discovered(), 0);

        // The broker keeps its long-standing upward search, as an explicit
        // policy choice rather than a second rule.
        let outcome = discover_projects(
            &primary(&project.join("src/main/ets")),
            &DiscoveryConfig::default(),
            EnclosingSearch::Enabled,
        )
        .unwrap();
        assert_eq!(outcome.projects.len(), 1);
        assert_eq!(outcome.projects[0].source, AttachmentSource::Upward);
        assert_eq!(outcome.projects[0].root, project);
    }

    /// A corrupt manifest met on the upward walk is reported; the walk never
    /// skips it in favour of a remote ancestor.
    #[test]
    fn a_corrupt_manifest_on_the_upward_path_is_reported() {
        let workspace = tempfile::tempdir().unwrap();
        let outer = workspace.path().join("outer");
        write_project(&outer);
        let inner = outer.join("inner");
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::write(inner.join(BUILD_PROFILE), "{ broken:").unwrap();

        let error = resolve_scope(
            &primary(&inner),
            WorkspaceSource::Configured,
            &DiscoveryConfig::default(),
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains(&inner.join(BUILD_PROFILE).display().to_string()),
            "{error}"
        );
        assert!(
            !error.contains(&outer.join(BUILD_PROFILE).display().to_string()),
            "{error}"
        );
    }

    /// `--scan-depth` bounds the downward search: a project below the root is
    /// found at a depth that reaches it and missed at one that does not.
    ///
    /// Reaching the depth is **not** a truncation: it
    /// is the operator's ordinary search boundary, so both outcomes are
    /// `complete` and neither claims a truncated search.
    #[test]
    fn the_scan_depth_bounds_how_far_the_search_descends_without_truncating() {
        let workspace = tempfile::tempdir().unwrap();
        let project = workspace.path().join("nested/app");
        write_project(&project);

        let (scope, shallow) = resolve_scope(
            &primary(workspace.path()),
            WorkspaceSource::Configured,
            &discovery(DiscoveryMode::Auto, 1, 16),
        )
        .unwrap();
        assert!(!scope.is_attached(), "depth 1 never reaches nested/app");
        assert!(shallow.coverage.is_complete(), "the depth is a boundary");
        assert!(!shallow.truncated());
        assert!(shallow.coverage_reason.is_none());

        let (scope, report) = resolve_scope(
            &primary(workspace.path()),
            WorkspaceSource::Configured,
            &discovery(DiscoveryMode::Auto, 2, 16),
        )
        .unwrap();
        assert_eq!(
            scope,
            ProjectScope::Attached {
                root: project.clone(),
                source: AttachmentSource::Scanned,
            }
        );
        assert_eq!(report.scan_depth, Some(2));
        assert!(report.coverage.is_complete());
    }

    /// A `--scan-depth` past [`MAX_SCAN_DEPTH`] is clamped, and the report names
    /// both numbers: the depth that ran and the configured one it was cut from.
    /// Printing only the effective number would hide that the operator asked for
    /// more, exactly what `inert(configured=…)` exists to prevent for a mode
    /// that never scans.
    #[test]
    fn a_scan_depth_past_the_hard_cap_is_reported_as_clamped() {
        let workspace = tempfile::tempdir().unwrap();
        let configured = MAX_SCAN_DEPTH + 36;
        let (scope, report) = resolve_scope(
            &primary(workspace.path()),
            WorkspaceSource::Configured,
            &discovery(DiscoveryMode::Auto, configured, 16),
        )
        .unwrap();

        assert!(!scope.is_attached(), "an empty workspace finds nothing");
        assert_eq!(report.scan_depth, Some(MAX_SCAN_DEPTH));
        assert_eq!(report.configured_scan_depth, configured);
        let summary = report.summary();
        let expected = format!("scan-depth={MAX_SCAN_DEPTH}(clamped-from={configured})");
        assert!(
            summary.contains(&expected),
            "the log names the clamp instead of hiding it: {summary}"
        );
    }

    /// Only a project-level `build-profile.json5` is required: a project with no
    /// hvigor directory and no `oh-package.json5` is still discovered.
    #[test]
    fn a_project_needs_no_hvigor_or_oh_package_marker() {
        let workspace = tempfile::tempdir().unwrap();
        let project = workspace.path().join("app");
        write_project(&project);
        assert!(!project.join("hvigor").exists());

        let (scope, _) = resolve_scope(
            &primary(workspace.path()),
            WorkspaceSource::Configured,
            &DiscoveryConfig::default(),
        )
        .unwrap();
        assert_eq!(
            scope,
            ProjectScope::Attached {
                root: project,
                source: AttachmentSource::Scanned,
            }
        );

        // The reverse: a hvigor marker alone is not a project.
        let marker_only = workspace.path().join("marker-only");
        std::fs::create_dir_all(marker_only.join("hvigor")).unwrap();
        std::fs::write(marker_only.join("hvigor/hvigor-config.json5"), "{}").unwrap();
        let (scope, report) = resolve_scope(
            &primary(workspace.path()),
            WorkspaceSource::Configured,
            &DiscoveryConfig::default(),
        )
        .unwrap();
        assert!(scope.is_attached());
        assert_eq!(report.discovered(), 1, "the marker alone is not a project");
    }

    /// A corrupt manifest in a scanned child is reported as an issue and makes
    /// the coverage partial, while the sibling project is still served.
    #[test]
    fn a_corrupt_sibling_manifest_is_reported_and_partial() {
        let workspace = tempfile::tempdir().unwrap();
        write_project(&workspace.path().join("good"));
        let broken = workspace.path().join("broken");
        std::fs::create_dir_all(&broken).unwrap();
        std::fs::write(broken.join(BUILD_PROFILE), "{ broken:").unwrap();

        let (scope, report) = resolve_scope(
            &primary(workspace.path()),
            WorkspaceSource::Configured,
            &DiscoveryConfig::default(),
        )
        .unwrap();
        assert_eq!(
            scope,
            ProjectScope::Attached {
                root: workspace.path().join("good"),
                source: AttachmentSource::Scanned,
            }
        );
        assert_eq!(report.coverage, DiscoveryCoverage::Partial);
        assert_eq!(report.issues.len(), 1);
        assert_eq!(report.issues[0].path, broken.join(BUILD_PROFILE));
        assert_eq!(report.issues[0].problem, ManifestProblem::Malformed);
        let message = report.coverage_message().expect("partial coverage says so");
        assert!(message.contains("partial"), "{message}");
    }

    #[cfg(unix)]
    #[test]
    fn a_directory_that_cannot_be_listed_makes_coverage_partial() {
        use std::os::unix::fs::PermissionsExt;

        let workspace = tempfile::tempdir().unwrap();
        write_project(&workspace.path().join("app"));
        let unreadable = workspace.path().join("secret");
        std::fs::create_dir_all(&unreadable).unwrap();
        let mut permissions = std::fs::metadata(&unreadable).unwrap().permissions();
        permissions.set_mode(0o000);
        std::fs::set_permissions(&unreadable, permissions).unwrap();

        let (_, report) = resolve_scope(
            &primary(workspace.path()),
            WorkspaceSource::Configured,
            &DiscoveryConfig::default(),
        )
        .unwrap();
        // Restore before the tempdir is removed so the guard can clean up.
        let mut permissions = std::fs::metadata(&unreadable).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&unreadable, permissions).unwrap();

        assert_eq!(report.discovered(), 1, "the readable project is found");
        assert_eq!(
            report.coverage,
            DiscoveryCoverage::Partial,
            "the listing failure is visible"
        );
        assert!(report.issues.iter().any(|issue| issue.path == unreadable));
    }

    #[cfg(unix)]
    #[test]
    fn directory_symlinks_are_not_followed_by_the_scan() {
        use std::os::unix::fs::symlink;

        let workspace = tempfile::tempdir().unwrap();
        let real = workspace.path().join("real");
        write_project(&real);
        symlink(&real, workspace.path().join("link")).unwrap();

        let (_, report) = resolve_scope(
            &primary(workspace.path()),
            WorkspaceSource::Configured,
            &DiscoveryConfig::default(),
        )
        .unwrap();
        assert_eq!(report.discovered(), 1, "the link is not a second project");
    }

    #[test]
    fn build_and_dependency_directories_are_not_traversed() {
        let workspace = tempfile::tempdir().unwrap();
        write_project(&workspace.path().join("node_modules/pkg"));
        write_project(&workspace.path().join("oh_modules/pkg"));
        write_project(&workspace.path().join("build/out"));
        write_project(&workspace.path().join("target/out"));
        write_project(&workspace.path().join(".git/out"));
        write_project(&workspace.path().join("src/app"));

        let (_, report) = resolve_scope(
            &primary(workspace.path()),
            WorkspaceSource::Configured,
            &DiscoveryConfig::default(),
        )
        .unwrap();
        let roots: Vec<&Path> = report
            .projects
            .iter()
            .map(|project| project.root.as_path())
            .collect();
        assert_eq!(roots, vec![workspace.path().join("src/app").as_path()]);
    }

    /// An explicit project outside every workspace root is included, and in
    /// `auto` the workspace may still add automatic finds (explicit roots do
    /// not count against the budget).
    #[test]
    fn explicit_projects_may_live_outside_the_workspace_and_auto_supplements() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path().join("ws");
        write_project(&workspace.join("scanned"));
        let external = directory.path().join("external");
        write_project(&external);

        let config =
            DiscoveryConfig::new(DiscoveryMode::Auto, 8, 16, vec![external.clone()]).unwrap();
        let outcome =
            discover_projects(&primary(&workspace), &config, EnclosingSearch::Disabled).unwrap();

        let roots: Vec<&Path> = outcome.roots().collect();
        assert_eq!(
            roots,
            vec![external.as_path(), workspace.join("scanned").as_path()],
            "explicit first, then the automatic find"
        );
        assert!(outcome.coverage.is_complete());
    }

    /// `explicit` mode uses only the explicit set: a project in the workspace is
    /// not discovered.
    #[test]
    fn explicit_mode_never_supplements_from_the_workspace() {
        let workspace = tempfile::tempdir().unwrap();
        write_project(&workspace.path().join("app"));
        let picked = workspace.path().join("picked");
        write_project(&picked);

        let config =
            DiscoveryConfig::new(DiscoveryMode::Explicit, 8, 16, vec![picked.clone()]).unwrap();
        let outcome = discover_projects(
            &primary(workspace.path()),
            &config,
            EnclosingSearch::Disabled,
        )
        .unwrap();
        assert_eq!(outcome.roots().collect::<Vec<_>>(), vec![picked.as_path()]);
        assert_eq!(outcome.projects[0].source, AttachmentSource::Explicit);
    }

    /// Nested projects resolve to the nearest enclosing root.
    #[test]
    fn nested_projects_resolve_to_the_nearest_root() {
        let workspace = tempfile::tempdir().unwrap();
        write_project(&workspace.path().join("outer"));
        let inner = workspace.path().join("outer/libs/inner");
        write_project(&inner);
        let file = inner.join("src/Index.ets");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "const value = 1;\n").unwrap();

        let scopes = FileScopes {
            workspace_roots: &primary(workspace.path()),
            explicit_projects: &[],
        };
        assert_eq!(
            resolve_file_project(&file, scopes, DiscoveryMode::Auto).unwrap(),
            FileProject::Project {
                root: inner,
                source: AttachmentSource::Upward,
            }
        );
    }

    // ------------------------------------------------------- file resolution

    /// A project `levels` directories below the workspace root: the file is far
    /// below the workspace and the workspace is far above the project, so the
    /// resolver must walk up through all of it without a downward scan.
    fn deep_project(workspace: &Path, levels: usize) -> (PathBuf, PathBuf) {
        let mut project = workspace.to_path_buf();
        for index in 0..levels {
            project.push(format!("level-{index}"));
        }
        write_project(&project);
        let file = project.join("entry/src/main/ets/Index.ets");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "const value = 1;\n").unwrap();
        (project, file)
    }

    #[test]
    fn a_file_resolves_its_project_at_two_five_ten_and_twenty_levels() {
        for levels in [2, 5, 10, 20] {
            let workspace = tempfile::tempdir().unwrap();
            let (project, file) = deep_project(workspace.path(), levels);
            let scopes = FileScopes {
                workspace_roots: &primary(workspace.path()),
                explicit_projects: &[],
            };
            assert_eq!(
                resolve_file_project(&file, scopes, DiscoveryMode::Auto).unwrap(),
                FileProject::Project {
                    root: project,
                    source: AttachmentSource::Upward,
                },
                "a file {levels} levels below the workspace still finds its project"
            );
        }
    }

    /// `--scan-depth=0` bounds only the *initial downward scan*; the file-driven
    /// walk is independent of it. The resolver does not even read the depth.
    #[test]
    fn file_resolution_is_unaffected_by_the_scan_depth() {
        let workspace = tempfile::tempdir().unwrap();
        let (project, file) = deep_project(workspace.path(), 20);
        let scopes = FileScopes {
            workspace_roots: &primary(workspace.path()),
            explicit_projects: &[],
        };
        // The shallow config discovers nothing...
        let (scope, report) = resolve_scope(
            &primary(workspace.path()),
            WorkspaceSource::Configured,
            &discovery(DiscoveryMode::Auto, 0, 16),
        )
        .unwrap();
        assert!(!scope.is_attached(), "{report:?}");
        // ...but the file still resolves the deep project.
        assert_eq!(
            resolve_file_project(&file, scopes, DiscoveryMode::Auto).unwrap(),
            FileProject::Project {
                root: project,
                source: AttachmentSource::Upward,
            }
        );
    }

    #[test]
    fn on_demand_still_resolves_a_file_driven_project() {
        let workspace = tempfile::tempdir().unwrap();
        let (project, file) = deep_project(workspace.path(), 20);
        let scopes = FileScopes {
            workspace_roots: &primary(workspace.path()),
            explicit_projects: &[],
        };
        assert_eq!(
            resolve_file_project(&file, scopes, DiscoveryMode::OnDemand).unwrap(),
            FileProject::Project {
                root: project,
                source: AttachmentSource::Upward,
            }
        );
    }

    /// In `explicit` mode the workspace is not an allowed scope: the same file
    /// does not trigger automatic exploration.
    #[test]
    fn explicit_mode_does_not_resolve_a_file_outside_the_explicit_set() {
        let workspace = tempfile::tempdir().unwrap();
        let (_, file) = deep_project(workspace.path(), 20);
        let explicit = workspace.path().join("explicit-project");
        write_project(&explicit);

        let scopes = FileScopes {
            workspace_roots: &primary(workspace.path()),
            explicit_projects: std::slice::from_ref(&explicit),
        };
        assert_eq!(
            resolve_file_project(&file, scopes, DiscoveryMode::Explicit).unwrap(),
            FileProject::Detached {
                reason: FileDetachedReason::OutsideAllowedScope,
            },
            "a file under the workspace but outside the explicit set is detached"
        );

        // A file inside the explicit project still resolves, even though the
        // project is inside the workspace.
        let inside = explicit.join("entry/src/Index.ets");
        std::fs::create_dir_all(inside.parent().unwrap()).unwrap();
        std::fs::write(&inside, "const value = 1;\n").unwrap();
        assert_eq!(
            resolve_file_project(&inside, scopes, DiscoveryMode::Explicit).unwrap(),
            FileProject::Project {
                root: explicit,
                source: AttachmentSource::Upward,
            }
        );
    }

    #[test]
    fn explicit_file_resolution_never_discovers_an_unlisted_nested_project() {
        let workspace = tempfile::tempdir().unwrap();
        let outer = workspace.path().join("outer");
        let nested = outer.join("nested");
        write_project(&outer);
        write_project(&nested);
        let file = nested.join("src/Index.ets");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "const value = 1;").unwrap();
        let roots = primary(workspace.path());
        let explicit = [outer.clone()];
        let scopes = FileScopes {
            workspace_roots: &roots,
            explicit_projects: &explicit,
        };
        for mode in [DiscoveryMode::Auto, DiscoveryMode::OnDemand] {
            assert_eq!(
                resolve_file_project(&file, scopes, mode).unwrap(),
                FileProject::Project {
                    root: nested.clone(),
                    source: AttachmentSource::Upward
                }
            );
        }
        assert_eq!(
            resolve_file_project(&file, scopes, DiscoveryMode::Explicit).unwrap(),
            FileProject::Project {
                root: outer.clone(),
                source: AttachmentSource::Upward
            }
        );
        std::fs::write(nested.join(BUILD_PROFILE), "{ broken:").unwrap();
        assert_eq!(
            resolve_file_project(&file, scopes, DiscoveryMode::Explicit).unwrap(),
            FileProject::Project {
                root: outer,
                source: AttachmentSource::Upward
            }
        );
        for mode in [DiscoveryMode::Auto, DiscoveryMode::OnDemand] {
            assert!(resolve_file_project(&file, scopes, mode).is_err());
        }
    }

    #[test]
    fn explicit_file_resolution_validates_the_deepest_named_root() {
        let directory = tempfile::tempdir().unwrap();
        let outer = directory.path().join("outer");
        let nested = outer.join("nested");
        write_project(&outer);
        write_project(&nested);
        let file = nested.join("Index.ets");
        std::fs::write(&file, "const value = 1;").unwrap();
        for explicit in [
            [outer.clone(), nested.clone()],
            [nested.clone(), outer.clone()],
        ] {
            let scopes = FileScopes {
                workspace_roots: &[],
                explicit_projects: &explicit,
            };
            assert_eq!(
                resolve_file_project(&file, scopes, DiscoveryMode::Explicit).unwrap(),
                FileProject::Project {
                    root: nested.clone(),
                    source: AttachmentSource::Upward
                }
            );
        }
        std::fs::write(nested.join(BUILD_PROFILE), "{ broken:").unwrap();
        let explicit = [outer, nested.clone()];
        let error = resolve_file_project(
            &file,
            FileScopes {
                workspace_roots: &[],
                explicit_projects: &explicit,
            },
            DiscoveryMode::Explicit,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains(&nested.join(BUILD_PROFILE).display().to_string()));
        std::fs::remove_file(nested.join(BUILD_PROFILE)).unwrap();
        let scopes = FileScopes {
            workspace_roots: &[],
            explicit_projects: &explicit,
        };
        assert_eq!(
            resolve_file_project(&file, scopes, DiscoveryMode::Explicit).unwrap(),
            FileProject::Detached {
                reason: FileDetachedReason::NoProjectFound,
            }
        );
        write_project(&nested);
        assert_eq!(
            resolve_file_project(&file, scopes, DiscoveryMode::Explicit).unwrap(),
            FileProject::Project {
                root: nested,
                source: AttachmentSource::Upward,
            }
        );
    }

    /// An explicit project outside the workspace is an allowed scope for that
    /// project's own files and nothing else.
    #[test]
    fn an_external_explicit_project_is_a_scope_for_its_own_files_only() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let external = directory.path().join("external");
        write_project(&external);
        let inside = external.join("src/Index.ets");
        std::fs::create_dir_all(inside.parent().unwrap()).unwrap();
        std::fs::write(&inside, "const value = 1;\n").unwrap();
        let outside = workspace.join("loose.ets");
        std::fs::write(&outside, "const value = 1;\n").unwrap();

        let roots = primary(&workspace);
        let explicit = [external.clone()];
        let scopes = FileScopes {
            workspace_roots: &roots,
            explicit_projects: &explicit,
        };
        assert_eq!(
            resolve_file_project(&inside, scopes, DiscoveryMode::Auto).unwrap(),
            FileProject::Project {
                root: external,
                source: AttachmentSource::Upward,
            }
        );
        assert_eq!(
            resolve_file_project(&outside, scopes, DiscoveryMode::Auto).unwrap(),
            FileProject::Detached {
                reason: FileDetachedReason::NoProjectFound,
            }
        );
    }

    #[test]
    fn a_file_outside_every_scope_is_detached() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let outside = directory.path().join("elsewhere.ets");
        std::fs::write(&outside, "const value = 1;\n").unwrap();

        let roots = primary(&workspace);
        let scopes = FileScopes {
            workspace_roots: &roots,
            explicit_projects: &[],
        };
        assert_eq!(
            resolve_file_project(&outside, scopes, DiscoveryMode::Auto).unwrap(),
            FileProject::Detached {
                reason: FileDetachedReason::OutsideAllowedScope,
            }
        );
    }

    /// The file resolver never climbs above the allowed scope, even when a
    /// project exists above it.
    #[test]
    fn file_resolution_does_not_cross_its_scope_boundary() {
        let directory = tempfile::tempdir().unwrap();
        let project = directory.path().join("project");
        write_project(&project);
        let workspace = project.join("workspace");
        let file = workspace.join("src/Index.ets");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "const value = 1;\n").unwrap();

        let roots = primary(&workspace);
        let scopes = FileScopes {
            workspace_roots: &roots,
            explicit_projects: &[],
        };
        assert_eq!(
            resolve_file_project(&file, scopes, DiscoveryMode::Auto).unwrap(),
            FileProject::Detached {
                reason: FileDetachedReason::NoProjectFound,
            },
            "the scope boundary is the workspace root, not the filesystem root"
        );
    }

    #[test]
    fn file_resolution_reports_a_corrupt_manifest_on_the_way_up() {
        let directory = tempfile::tempdir().unwrap();
        let project = directory.path().join("project");
        write_project(&project);
        let module = project.join("entry");
        std::fs::create_dir_all(module.join("src")).unwrap();
        std::fs::write(module.join(BUILD_PROFILE), "{ broken:").unwrap();
        let file = module.join("src/Index.ets");
        std::fs::write(&file, "const value = 1;\n").unwrap();

        let roots = primary(&project);
        let scopes = FileScopes {
            workspace_roots: &roots,
            explicit_projects: &[],
        };
        let error = resolve_file_project(&file, scopes, DiscoveryMode::Auto)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(&module.join(BUILD_PROFILE).display().to_string()),
            "{error}"
        );
    }

    /// A file inside a module resolves to the project, not to the module.
    #[test]
    fn file_resolution_walks_past_a_module_level_profile() {
        let workspace = tempfile::tempdir().unwrap();
        let project = workspace.path().join("app");
        write_project(&project);
        let module = project.join("entry");
        write_module(&module);
        let file = module.join("src/main/ets/Index.ets");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "const value = 1;\n").unwrap();

        let roots = primary(workspace.path());
        let scopes = FileScopes {
            workspace_roots: &roots,
            explicit_projects: &[],
        };
        assert_eq!(
            resolve_file_project(&file, scopes, DiscoveryMode::Auto).unwrap(),
            FileProject::Project {
                root: project,
                source: AttachmentSource::Upward,
            }
        );
    }

    #[test]
    fn the_classifier_distinguishes_project_module_and_corrupt_profiles() {
        let path = Path::new("/tmp/project/build-profile.json5");
        assert_eq!(
            classify_project_profile("{ modules: [{ name: 'entry', srcPath: './entry' }] }", path),
            ProjectProfileKind::Project
        );
        assert_eq!(
            classify_project_profile("{ targets: [] }", path),
            ProjectProfileKind::ModuleLevel
        );
        assert!(matches!(
            classify_project_profile("{ broken:", path),
            ProjectProfileKind::Malformed(_)
        ));
    }

    /// `modules` with a non-array value is a corrupt project-level manifest,
    /// not a module-level profile. Skipping it as module-level would let the
    /// upward walk attach a remote ancestor, which the issue forbids (issue
    /// corrupt/unreadable is not the same result as "no project").
    #[test]
    fn a_non_array_modules_field_is_corrupt_not_module_level() {
        let path = Path::new("/tmp/project/build-profile.json5");
        for text in [
            "{ modules: 'entry' }",
            "{ modules: { name: 'entry' } }",
            "{ modules: null }",
        ] {
            let kind = classify_project_profile(text, path);
            assert!(
                matches!(kind, ProjectProfileKind::Malformed(_)),
                "{text} must be corrupt, got {kind:?}"
            );
        }
        for text in ["[]", "\"project\"", "42"] {
            assert!(
                matches!(
                    classify_project_profile(text, path),
                    ProjectProfileKind::Malformed(_)
                ),
                "{text} is not a manifest object"
            );
        }
        assert_eq!(
            classify_project_profile("{ targets: [] }", path),
            ProjectProfileKind::ModuleLevel,
            "only an absent modules field is module-level"
        );

        // The behavioral half: a corrupt nested manifest is reported at its own
        // path instead of being skipped in favour of the outer project.
        let directory = tempfile::tempdir().unwrap();
        let outer = directory.path().join("outer");
        write_project(&outer);
        let inner = outer.join("inner");
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::write(inner.join(BUILD_PROFILE), "{ modules: 'oops' }").unwrap();

        let error = resolve_scope(
            &primary(&inner),
            WorkspaceSource::Configured,
            &DiscoveryConfig::default(),
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains(&inner.join(BUILD_PROFILE).display().to_string()),
            "{error}"
        );
        assert!(error.contains("modules"), "{error}");
        assert!(
            !error.contains(&outer.join(BUILD_PROFILE).display().to_string()),
            "the outer project must not be substituted: {error}"
        );
    }

    /// A `build-profile.json5` that exists but is not a regular file is an
    /// unusable manifest, not a missing one. Scanning a sibling project still
    /// serves it, and the unusable candidate makes the coverage partial rather
    /// than silently disappearing.
    #[test]
    fn a_non_regular_manifest_is_unreadable_not_missing() {
        let workspace = tempfile::tempdir().unwrap();
        write_project(&workspace.path().join("good"));
        let unusable = workspace.path().join("unusable");
        std::fs::create_dir_all(unusable.join(BUILD_PROFILE)).unwrap();

        let (_, report) = resolve_scope(
            &primary(workspace.path()),
            WorkspaceSource::Configured,
            &DiscoveryConfig::default(),
        )
        .unwrap();
        assert_eq!(report.discovered(), 1, "the readable sibling is served");
        assert_eq!(
            report.coverage,
            DiscoveryCoverage::Partial,
            "an unusable candidate is visible, not treated as absent"
        );
        let issue = report
            .issues
            .iter()
            .find(|issue| issue.path == unusable.join(BUILD_PROFILE))
            .expect("the non-regular manifest is reported");
        assert_eq!(issue.problem, ManifestProblem::Unreadable);
        assert!(issue.message.contains("regular file"), "{issue:?}");

        // Pointed straight at it, the session reports the manifest rather than
        // falling back to "no project found".
        let error = resolve_scope(
            &primary(&unusable),
            WorkspaceSource::Configured,
            &DiscoveryConfig::default(),
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains(&unusable.join(BUILD_PROFILE).display().to_string()),
            "{error}"
        );
        assert!(error.contains("regular file"), "{error}");
    }

    /// A configured root can appear with or without a trailing slash in the
    /// coverage reason, and a session can have more than one root. The client
    /// trace must omit every spelling.
    #[test]
    fn trace_coverage_omits_every_spelling_of_every_configured_root() {
        let first = PathBuf::from("/srv/one");
        let nested = PathBuf::from("/srv/one/nested");
        let windows = PathBuf::from(r"C:\srv\one\nested");
        let report = ScopeReport {
            mode: DiscoveryMode::Auto,
            source: WorkspaceSource::Configured,
            roots: vec![first.clone(), nested.clone(), windows.clone()],
            scan_depth: None,
            configured_scan_depth: 8,
            max_projects: 16,
            explicit_projects: 0,
            projects: Vec::new(),
            coverage: DiscoveryCoverage::Partial,
            coverage_reason: Some(format!(
                "at {}/app, {}/ and {}\\app: bounded",
                first.display(),
                nested.display(),
                windows.display()
            )),
            coverage_path: None,
            issues: Vec::new(),
            scope: ProjectScope::Attached {
                root: first.clone(),
                source: AttachmentSource::Explicit,
            },
        };
        let message = report
            .coverage_message_for_trace()
            .expect("a partial session says so");
        assert!(
            message.contains("<session root (path omitted)>"),
            "the trace names the root category: {message}"
        );
        for forbidden in [
            "/srv/", "\\srv\\", "/app", "\\app", "nested", "one/", "one\\",
        ] {
            assert!(
                !message.contains(forbidden),
                "configured root/subpath spelling {forbidden:?} survives: {message}"
            );
        }
        assert!(
            !message.contains("one") && !message.contains("two"),
            "no root segment survives: {message}"
        );
    }
    /// The detached degrade notice appends the same coverage reason; a
    /// configured session must not leak a path from it either.
    #[test]
    fn trace_degrade_omits_a_configured_coverage_reason_path() {
        let root = PathBuf::from("/srv/configured");
        let report = ScopeReport {
            mode: DiscoveryMode::Auto,
            source: WorkspaceSource::Configured,
            roots: vec![root.clone()],
            scan_depth: None,
            configured_scan_depth: 8,
            max_projects: 16,
            explicit_projects: 0,
            projects: Vec::new(),
            coverage: DiscoveryCoverage::Truncated,
            coverage_reason: Some(format!("at {}/app: budget exhausted", root.display())),
            coverage_path: Some(root.clone()),
            issues: Vec::new(),
            scope: ProjectScope::Detached {
                root: root.clone(),
                reason: DetachedReason::NoProjectFound,
            },
        };
        let message = report
            .degrade_message_for_trace()
            .expect("a detached session explains itself");
        assert!(
            message.contains("<session root (path omitted)>"),
            "the root is a category: {message}"
        );
        for forbidden in ["/srv/", "/app", "configured"] {
            assert!(
                !message.contains(forbidden),
                "forbidden path spelling {forbidden:?} survives: {message}"
            );
        }
    }
}
