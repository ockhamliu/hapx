//! Project-wide declaration search: one index over the snapshot's declarations,
//! one exact/fuzzy name query and an explicit completeness account.
//!
//! # What this is
//!
//! [`SymbolIndex`] is the crate's **declaration** index for name search. It
//! walks the module scope the binder already produced ([`crate::analysis::scope`])
//! for every file of the frozen snapshot and keeps one entry per declaration:
//! its own name, its owner-qualified name (`User.name`, `N.C`, `f.local`), its
//! [`SymbolKind`], its file and ranges, the project module that owns the file,
//! the declaration scope (project source, dependency, SDK) and a content
//! version (the file text's sha256).
//!
//! Candidate files come from three explicit sources: the snapshot's project
//! file table, each installed dependency package's directory (a project load
//! publishes package entries, not their source files) and the SDK model's own
//! declaration surface. The scope set decides which of them are read.
//!
//! It is not an occurrence index and not a second semantic model: the names,
//! kinds, ranges and nesting all come from the same binder scope tree the
//! native language server's outline serves, and every file is parsed through
//! the snapshot's own parse entry. A re-export, an import alias or a name read
//! therefore contributes no entry of its own — only declarations are indexed,
//! so `User` always names the file that declares it, whatever barrel forwards
//! it.
//!
//! # Ownership and invalidation
//!
//! The index cell lives on [`AnalysisSnapshot`], beside the import-path and
//! member-candidate cells, so the standalone `hapx code symbol` build and any
//! existing service snapshot share **one** implementation and one generation
//! key. An unchanged key (revision, scope set and limits) returns the held
//! index. When the revision moves, the cell reuses every file's row group whose
//! identity is unchanged — path, per-file input/open revision, text digest
//! (`sha256` of the file text), parse configuration, scope/module
//! classification and declaration budget — and parses/binds only the files
//! that actually moved, so an edit invalidates at file granularity rather than
//! the whole table. A published or open file whose per-file revision did not
//! move is reused without reading or hashing its text; a dependency or SDK path
//! with no frozen input is still read and hashed. The finished generation
//! assembles a flat entry vector, so that copy remains O(current entries) even
//! when every file row is reused. This is deliberately the same boundary 's
//! persistent index uses (per-file/per-consumed-surface), but applied to
//! declarations because that shard does not record non-exported declarations or
//! full spans (see [`crate::analysis::symbol_catalog`]'s module docs). A deleted
//! file's group is dropped with the next generation, and a build stopped by
//! cancellation or its deadline is returned but never cached, so a later
//! complete ask cannot be answered by a truncated one.
//!
//! # Completeness (fail closed)
//!
//! An empty match list is only "the project has no such symbol" when the index
//! can prove it searched everything the caller asked for. [`SymbolIndex::gaps`]
//! names every reason it cannot: an incomplete project file table, a budget
//! truncation, unparseable files, a missing or partly unreadable SDK, and
//! dependency directories the snapshot's input view could not list or that were
//! truncated. A caller
//! maps a non-empty gap list to `complete: false`; it must never present it as
//! an empty complete answer.
//!
//! # Local declarations
//!
//! Function-body declarations are indexed too, with their owning function
//! (`outer.local`, `User.method.local`), and are marked
//! [`SymbolIndexEntry::local`]. [`SymbolQuery`] only returns them when the query
//! is qualified (`f.x`), names a file (`--file`), or explicitly asks for them:
//! a bare project-wide `x` never silently mixes a module-level `x` with every
//! function's `x`.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use crate::text::FileText;
use sha2::{Digest as _, Sha256};

use crate::{
    analysis::{
        scope::{Scope, ScopeKind},
        snapshot::AnalysisSnapshot,
        symbol::{Symbol, SymbolKind},
        symbol_catalog::{CatalogGroup, SymbolCatalog},
    },
    base_db::{DirAnswer, FileId, InputView, path_key},
    syntax::ParseConfig,
    text::{LanguageKind, LineIndex, TextRange},
};

/// The declaration scopes a search can include.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SymbolScope {
    /// A file below a project module's source root.
    Project,
    /// A file under an installed dependency package (`oh_modules`).
    Dependency,
    /// An SDK declaration file (`.d.ts`/`.d.ets` below a declaration root).
    Sdk,
}

impl SymbolScope {
    /// The stable name used by the CLI and the result document.
    pub fn as_str(self) -> &'static str {
        match self {
            SymbolScope::Project => "project",
            SymbolScope::Dependency => "dependency",
            SymbolScope::Sdk => "sdk",
        }
    }

    /// Parse [`as_str`](Self::as_str)'s spelling.
    pub fn from_name(name: &str) -> Option<SymbolScope> {
        Some(match name {
            "project" => SymbolScope::Project,
            "dependency" => SymbolScope::Dependency,
            "sdk" => SymbolScope::Sdk,
            _ => return None,
        })
    }

    fn rank(self) -> u8 {
        match self {
            SymbolScope::Project => 0,
            SymbolScope::Dependency => 1,
            SymbolScope::Sdk => 2,
        }
    }
}

/// The set of scopes one search includes.
///
/// The fields are public so the command layer and a service handler construct
/// exactly the set they ask for; [`Default`] is the project-source default the
/// CLI documents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SymbolScopeSet {
    pub project: bool,
    pub dependency: bool,
    pub sdk: bool,
}

impl Default for SymbolScopeSet {
    /// Project source only: the CLI's documented default scope.
    fn default() -> SymbolScopeSet {
        SymbolScopeSet {
            project: true,
            dependency: false,
            sdk: false,
        }
    }
}

impl SymbolScopeSet {
    /// Whether `scope` is in this set.
    pub fn contains(&self, scope: SymbolScope) -> bool {
        match scope {
            SymbolScope::Project => self.project,
            SymbolScope::Dependency => self.dependency,
            SymbolScope::Sdk => self.sdk,
        }
    }

    /// The set's scopes in declaration order.
    pub fn iter(&self) -> impl Iterator<Item = SymbolScope> + '_ {
        [
            (SymbolScope::Project, self.project),
            (SymbolScope::Dependency, self.dependency),
            (SymbolScope::Sdk, self.sdk),
        ]
        .into_iter()
        .filter_map(|(scope, enabled)| enabled.then_some(scope))
    }

    fn is_empty(&self) -> bool {
        !self.project && !self.dependency && !self.sdk
    }
}

/// The work bounds of one index build.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SymbolIndexLimits {
    /// Files one index build may parse.
    pub max_files: usize,
    /// Entries one index build may retain.
    pub max_symbols: usize,
}

impl SymbolIndexLimits {
    /// The documented default file bound, mirrored by the CLI's `--max-files`.
    pub const DEFAULT_MAX_FILES: usize = 8_192;
    /// The documented default declaration bound, mirrored by `--max-symbols`.
    pub const DEFAULT_MAX_SYMBOLS: usize = 262_144;
}

impl Default for SymbolIndexLimits {
    fn default() -> SymbolIndexLimits {
        SymbolIndexLimits {
            max_files: SymbolIndexLimits::DEFAULT_MAX_FILES,
            max_symbols: SymbolIndexLimits::DEFAULT_MAX_SYMBOLS,
        }
    }
}

/// How a requested name is matched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SymbolMatchMode {
    /// The declaration's own name, or its owner-qualified name when the query
    /// contains `.`.
    Exact,
    /// Case-insensitive substring over the owner-qualified name.
    Fuzzy,
}

/// Why an index build stopped before proposing an answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SymbolIndexStop {
    Cancelled,
    Timeout,
}

/// One 1-based, Unicode-scalar position in the CLI/JSON coordinate contract.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SymbolScalarPosition {
    pub line: u32,
    pub column: u32,
}

/// One 1-based, Unicode-scalar range in the CLI/JSON coordinate contract.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SymbolScalarRange {
    pub start: SymbolScalarPosition,
    pub end: SymbolScalarPosition,
}

/// One LSP range in UTF-16 coordinates, retained with the declaration row.
///
/// The protocol projects a `workspace/symbol` location from this range instead
/// of re-reading and re-parsing the declaring file, so a held catalog answers a
/// non-resolve client with no provider read even for a dependency or SDK file
/// whose text is not a frozen project input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SymbolUtf16Range {
    pub start_line: u32,
    pub start_character: u32,
    pub end_line: u32,
    pub end_character: u32,
}

/// One declaration the index retained.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SymbolIndexEntry {
    /// The declared name (`User`, `name`, `MAX_COUNT`).
    pub name: String,
    /// The owner-qualified name (`User.name`, `N.C`, `outer.local`); equal to
    /// `name` for a module-level declaration.
    pub qualified_name: String,
    pub kind: SymbolKind,
    /// The file that declares it. For a re-export this is still the declaring
    /// file, never the barrel.
    pub file: PathBuf,
    /// The snapshot's input identity, when the file is in its frozen table. An
    /// SDK declaration reached only through the SDK surface has none: it was
    /// parsed for this index, not published as a project input.
    pub file_id: Option<FileId>,
    /// The enclosing declaration's qualified name, when there is one.
    pub owner: Option<String>,
    /// Whether the declaration lives in a function body (a local, parameter,
    /// or a declaration nested in one) rather than at module/type level.
    pub local: bool,
    /// The project module owning the file; `None` for dependency and SDK files.
    pub module: Option<String>,
    pub scope: SymbolScope,
    /// The full declaration span, in UTF-8 bytes.
    pub declaration: TextRange,
    /// The declared name token's span, in UTF-8 bytes.
    pub selection: TextRange,
    pub range: SymbolScalarRange,
    pub selection_range: SymbolScalarRange,
    /// The declaration span in the protocol's UTF-16 coordinates, retained so
    /// the workspace-symbol projection never has to read the declaring file.
    pub declaration_utf16: SymbolUtf16Range,
    /// The name token's span in the protocol's UTF-16 coordinates.
    pub selection_utf16: SymbolUtf16Range,
    /// sha256 of the declaring file's text.
    pub content_version: String,
}

/// One file the index read, with the facts a consumer needs to explain it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SymbolIndexFile {
    pub path: PathBuf,
    pub module: Option<String>,
    pub scope: SymbolScope,
    pub content_version: String,
    pub bytes: usize,
    pub symbols: usize,
}

/// Why the index cannot promise it saw every declaration the request named.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SymbolIndexGap {
    pub code: String,
    pub message: String,
}

/// The project-input counts the build observed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SymbolIndexInputs {
    pub targets: usize,
    pub loaded: usize,
    pub truncated: bool,
    pub failures: usize,
    /// The snapshot's own whole-project claim (`InputCompleteness::is_complete`).
    pub complete: bool,
}

/// The built index: declarations, per-file facts and the completeness account.
#[derive(Clone, Debug)]
pub struct SymbolIndex {
    pub entries: Vec<SymbolIndexEntry>,
    pub files: Vec<SymbolIndexFile>,
    pub gaps: Vec<SymbolIndexGap>,
    pub scopes: SymbolScopeSet,
    pub limits: SymbolIndexLimits,
    pub inputs: SymbolIndexInputs,
    /// Whether a file/symbol budget cut the build.
    pub truncated: bool,
    /// Set only when cancellation or the deadline stopped the build.
    pub stop: Option<SymbolIndexStop>,
    /// sha256 over the indexed corpus: each file's path and content version.
    pub corpus_digest: String,
    /// Sum of the indexed files' text bytes.
    pub corpus_bytes: usize,
    /// Files whose retained rows were reused from the previous generation
    /// instead of being parsed and walked again. Measurement state.
    pub files_reused: usize,
    /// Files parsed and walked for this generation. Measurement state.
    pub files_built: usize,
    /// Paths whose file rows were rebuilt. The catalog uses this to reuse the
    /// unchanged files' projected rows; it never changes an answer.
    rebuilt_files: BTreeSet<PathBuf>,
}

impl SymbolIndex {
    /// The paths whose per-file rows this generation built rather than reused.
    pub(crate) fn rebuilt_files(&self) -> &BTreeSet<PathBuf> {
        &self.rebuilt_files
    }
}

/// One file's complete, independently built declaration rows.
///
/// This is the unit of file-level incremental invalidation: a row group is
/// reusable exactly while the same file, parse configuration, classification
/// and declaration budget produce it. The held generation keeps the groups in
/// a map keyed by path, so a revision move can reuse every unchanged group and
/// rebuild only the files whose identity actually moved — the same
/// per-file/shard boundary the persistent public-surface index uses, applied
/// to declarations instead of exported names. A published/open file reuses on
/// its per-file revision alone; a dependency/SDK path with no frozen input
/// still reads and hashes its text.
#[derive(Clone, Debug)]
struct FileSlice {
    path: PathBuf,
    digest: [u8; 32],
    module: Option<String>,
    scope: SymbolScope,
    content_version: String,
    /// The snapshot input revision the rows were built from, when the file is
    /// a published input. A matching revision proves the text is unchanged
    /// without re-reading or re-hashing it.
    input_revision: Option<u64>,
    /// The open-document revision the rows were built from, when the file is
    /// open. It moves on every open and edit of this document only.
    open_revision: Option<u64>,
    config: ParseConfig,
    bytes: usize,
    max_symbols: usize,
    /// Whether the file's own walk hit the declaration budget before the file
    /// ended. Kept because a group truncated inside its file must still report
    /// the budget gap even when the whole slice fits the remaining budget.
    limit_hit: bool,
    entries: Arc<[SymbolIndexEntry]>,
}

/// The held per-file row groups, keyed by declaring path.
type FileSlices = BTreeMap<PathBuf, FileSlice>;

impl FileSlice {
    /// Whether the row group still describes the same file under the same
    /// parser inputs and budget, ignoring the text itself.
    fn reusable_shape(
        &self,
        candidate: &Candidate,
        config: ParseConfig,
        max_symbols: usize,
    ) -> bool {
        self.path == candidate.path
            && self.module == candidate.module
            && self.scope == candidate.scope
            && self.config == config
            && self.max_symbols == max_symbols
    }

    fn reusable(
        &self,
        candidate: &Candidate,
        digest: [u8; 32],
        config: ParseConfig,
        max_symbols: usize,
    ) -> bool {
        self.reusable_shape(candidate, config, max_symbols) && self.digest == digest
    }

    /// Whether a published/open file's revision identities prove its text did
    /// not move. A file with neither identity (a dependency or SDK path with
    /// no frozen input) cannot be reused this way: it must be read and hashed.
    fn reusable_revision(
        &self,
        candidate: &Candidate,
        input_revision: Option<u64>,
        open_revision: Option<u64>,
        config: ParseConfig,
        max_symbols: usize,
    ) -> bool {
        (input_revision.is_some() || open_revision.is_some())
            && self.input_revision == input_revision
            && self.open_revision == open_revision
            && self.reusable_shape(candidate, config, max_symbols)
    }
}

impl SymbolIndex {
    /// Build one index over `snapshot` for `scopes`.
    ///
    /// `deadline` is checked before each candidate file, so a caller bounds the
    /// work without a watchdog thread; a stopped build reports
    /// [`SymbolIndexStop`] and its caller must not treat its matches as
    /// complete. This cold entry builds every file row; the per-snapshot cell
    /// uses [`build_incremental`](Self::build_incremental) so an unchanged file
    /// is not parsed again after a revision move.
    pub fn build(
        snapshot: &AnalysisSnapshot,
        scopes: SymbolScopeSet,
        limits: SymbolIndexLimits,
        deadline: Option<Instant>,
    ) -> SymbolIndex {
        Self::build_incremental(snapshot, scopes, limits, deadline, None).0
    }

    /// Build one index, reusing the per-file rows of `previous` whose file
    /// identity (path, text digest, parse configuration, scope/module
    /// classification and declaration budget) still matches.
    ///
    /// The returned row map is the generation the caller should hold for the
    /// next revision: it contains exactly the files this build indexed, so a
    /// deleted or truncated-away file stops being retained. A stopped build
    /// still returns its rows for measurement, but the cell must not install
    /// them (the caller checks [`stop`](Self::stop)).
    fn build_incremental(
        snapshot: &AnalysisSnapshot,
        scopes: SymbolScopeSet,
        limits: SymbolIndexLimits,
        deadline: Option<Instant>,
        previous: Option<&FileSlices>,
    ) -> (SymbolIndex, FileSlices) {
        let candidates = candidates(snapshot, scopes, limits, deadline);
        let completeness = snapshot.input_completeness();
        let mut builder = Builder {
            snapshot,
            entries: Vec::new(),
            files: Vec::new(),
            gaps: Vec::new(),
            truncated: false,
            stop: None,
            limits,
            deadline,
            corpus_bytes: 0,
            previous,
            next: BTreeMap::new(),
            files_reused: 0,
            files_built: 0,
            rebuilt_files: BTreeSet::new(),
        };

        if scopes.is_empty() {
            builder.gap(
                "scope-empty",
                "the request selected no declaration scope, so no file was searched",
            );
        }
        if (scopes.project || scopes.dependency) && !completeness.is_complete() {
            builder.gap(
                "project-inputs-incomplete",
                format!(
                    "the frozen project file table holds {} of {} target(s){}; a project-wide \
                     declaration search is not proven",
                    completeness.loaded,
                    completeness.targets,
                    if completeness.truncated {
                        " (load truncated)"
                    } else if completeness.failures > 0 {
                        " (input failures)"
                    } else {
                        ""
                    }
                ),
            );
        }
        for gap in candidates.gaps {
            builder.gaps.push(gap);
        }
        if candidates.truncated {
            builder.truncated = true;
        }
        if scopes.sdk {
            let (surface, directories) = snapshot.sdk.declaration_surface();
            if surface.is_empty() && directories.is_empty() {
                builder.gap(
                    "sdk-not-loaded",
                    "no SDK declaration surface was loaded; the sdk scope cannot claim it \
                     searched the SDK",
                );
            }
            let unreadable = snapshot.sdk.incomplete_roots();
            if !unreadable.is_empty() {
                builder.gap(
                    "sdk-roots-incomplete",
                    format!(
                        "{} SDK declaration root(s) could not be listed; SDK declarations may be \
                         missing",
                        unreadable.len()
                    ),
                );
            }
        }
        builder.stop = candidates.stop;
        if builder.stop.is_none() {
            builder.index(candidates.files);
        }
        builder.finish(scopes, completeness)
    }

    /// The declarations matching `query`, in the index's stable order.
    ///
    /// Order is `(scope, module, file, declaration start, declaration end,
    /// kind, qualified name)`, so equal content produces an equal answer.
    pub fn search(&self, query: &SymbolQuery) -> Vec<SymbolIndexEntry> {
        let wanted_qualified = query.requested.contains('.');
        let needle = query.requested.to_lowercase();
        self.entries
            .iter()
            .filter(|entry| query.scopes.contains(entry.scope))
            .filter(|entry| query.kinds.is_empty() || query.kinds.contains(&entry.kind))
            .filter(|entry| {
                query
                    .module
                    .as_ref()
                    .is_none_or(|module| entry.module.as_ref() == Some(module))
            })
            .filter(|entry| {
                query
                    .owner
                    .as_ref()
                    .is_none_or(|owner| entry.owner.as_ref() == Some(owner))
            })
            .filter(|entry| {
                query
                    .file
                    .as_ref()
                    .is_none_or(|file| path_key(file) == path_key(&entry.file))
            })
            .filter(|entry| {
                // A local declaration needs a qualifier: the query's own owner
                // qualifier, the requested file, or an explicit local ask.
                !entry.local || query.include_locals || wanted_qualified
            })
            .filter(|entry| match query.mode {
                SymbolMatchMode::Exact if wanted_qualified => {
                    entry.qualified_name == query.requested
                }
                SymbolMatchMode::Exact => entry.name == query.requested,
                SymbolMatchMode::Fuzzy => entry.qualified_name.to_lowercase().contains(&needle),
            })
            .cloned()
            .collect()
    }

    /// Whether the index proves it searched everything its scope set names.
    pub fn complete(&self) -> bool {
        self.gaps.is_empty() && self.stop.is_none()
    }
}

/// One declaration-name query.
#[derive(Clone, Debug)]
pub struct SymbolQuery {
    /// The requested spelling, possibly owner-qualified (`User.name`).
    pub requested: String,
    pub mode: SymbolMatchMode,
    pub kinds: Vec<SymbolKind>,
    /// Restrict to one file; also enables local declarations.
    pub file: Option<PathBuf>,
    /// Restrict to one project module.
    pub module: Option<String>,
    /// Restrict to declarations whose enclosing declaration has this exact
    /// owner-qualified name (`User`, `User.method`). `None` keeps every owner;
    /// a module-level declaration has no owner and never matches one.
    pub owner: Option<String>,
    pub scopes: SymbolScopeSet,
    /// Include function-body declarations for an unqualified query.
    pub include_locals: bool,
}

/// One name query resolved against the analysis-owned declaration index
///
/// This is the single resolution rule a name-targeted navigation query and a
/// future service handler share: the matches and the completeness account come
/// from [`SymbolIndex`], and [`revision`](Self::revision) names the snapshot
/// generation they describe. A consumer must answer from the same snapshot; if
/// its snapshot revision differs it re-resolves instead of using these entries.
#[derive(Clone, Debug)]
pub struct ResolvedSymbolTarget {
    /// The snapshot revision the index and the matches were read from.
    pub revision: u64,
    /// Every declaration the query matched, in the index's stable order.
    pub matches: Vec<SymbolIndexEntry>,
    /// The index the matches came from, with its gaps and stop reason.
    pub index: Arc<SymbolIndex>,
}

impl ResolvedSymbolTarget {
    /// Resolve `query` against `snapshot`'s declaration index.
    ///
    /// A build stopped by cancellation or its deadline is returned as the
    /// index's own [`stop`](SymbolIndex::stop) and never cached, so the caller
    /// can distinguish "no such declaration" from "the index did not finish".
    pub fn resolve(
        snapshot: &AnalysisSnapshot,
        query: &SymbolQuery,
        limits: SymbolIndexLimits,
        deadline: Option<Instant>,
    ) -> ResolvedSymbolTarget {
        let index = snapshot.symbol_index_with(query.scopes, limits, deadline);
        let matches = index.search(query);
        ResolvedSymbolTarget {
            revision: snapshot.revision,
            matches,
            index,
        }
    }

    /// The one declaration the target names, or `None` when the index is
    /// incomplete, matched nothing, or matched more than one declaration.
    ///
    /// A caller that gets `None` must report the candidates and the index's
    /// completeness account; it must never pick the first match.
    pub fn unique(&self) -> Option<&SymbolIndexEntry> {
        (self.index.complete() && self.matches.len() == 1).then(|| &self.matches[0])
    }
}

/// One completed preparation of the workspace-symbol catalog.
///
/// A background preparation reports the generation it built, the
/// retained row counts and its own wall time. Measurement state: no answer
/// reads it, and a trace or a benchmark prints it so a cold first request can
/// be attributed to a build instead of appearing as an unexplained stall.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CatalogBuildReport {
    /// The generation the rows were projected for.
    pub revision: u64,
    /// File rows the projection retained.
    pub files: usize,
    /// Declaration rows the projection retained.
    pub entries: usize,
    /// The build's own wall time.
    pub micros: u64,
    /// Whether a complete generation was installed for later callers. A build
    /// stopped by cancellation or its deadline is reported but never installed.
    pub installed: bool,
}

/// Deterministic counters for one session's workspace-symbol catalog cell.
///
/// Timing is reported separately. These fields make the mechanism visible
/// without depending on elapsed time, allocator state or process sampling.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CatalogCounters {
    /// Catalog projections performed, including stopped projections that were
    /// never installed.
    pub builds: usize,
    /// Requests answered by reusing an installed or concurrently built catalog.
    pub cache_hits: usize,
    /// Candidate files considered across catalog projections. A prepared hit
    /// adds zero.
    pub files_scanned: usize,
    /// Deterministic heap payload currently retained by the flat catalog and
    /// its reusable file groups. This is not process RSS.
    pub resident_bytes: usize,
}

/// How a prepared `workspace/symbol` request obtained its catalog.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CatalogSource {
    /// The background preparation had already installed this generation.
    Prewarmed,
    /// The request joined a build that was already in flight.
    Joined,
    /// No build was in flight and the generation moved: the request projected
    /// the delta from the previous generation's file rows itself.
    Incremental,
}

/// Why a prepared request could not serve this generation's catalog.
///
/// The request never runs a cold whole-project build on its own thread: an
/// unready generation is an explicit answer, never a partial or a stale one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CatalogUnready {
    /// No build was in flight and the cell held no generation to project a
    /// delta from, so only a cold whole-project walk could answer and that is
    /// the background preparation's job.
    NeverPrepared,
    /// A build was still in flight when the request's wait budget expired.
    StillBuilding,
    /// The request was cancelled while it waited.
    Cancelled,
}

/// The catalog a `workspace/symbol` request may answer from.
#[derive(Clone, Debug)]
pub enum CatalogAccess {
    /// A catalog for the request's own revision.
    Prepared {
        catalog: Arc<SymbolCatalog>,
        /// How long the request waited for a build in flight.
        waited: Duration,
        source: CatalogSource,
        /// The background preparation's report, when it produced this exact
        /// generation. `None` for a delta the request projected itself.
        preparation: Option<CatalogBuildReport>,
        counters: CatalogCounters,
    },
    /// No answer for this generation can be served without a build the request
    /// does not own.
    Unready {
        waited: Duration,
        reason: CatalogUnready,
    },
}

/// One request to prepare the current generation's catalog in the background.
///
/// Created on the session's state owner (which then queues it on the request
/// pool), so the state owner never reads the provider and a foreground request
/// arriving before the job runs *joins* the flight instead of racing it.
/// Dropping the ticket — after the build, but also on pool eviction or a panic
/// — always ends the flight and wakes every waiter, so a lost job can never
/// strand a request.
#[derive(Debug)]
pub struct CatalogPrewarmTicket {
    cell: Arc<SymbolIndexCell>,
    key: SymbolIndexKey,
    settled: Arc<AtomicU64>,
}

impl CatalogPrewarmTicket {
    /// Build the generation. Runs on a request-pool worker.
    pub fn build(self, snapshot: AnalysisSnapshot) -> CatalogBuildReport {
        let started = Instant::now();
        let (catalog, installed) = self.cell.project_generation(&snapshot, self.key, None);
        let report = CatalogBuildReport {
            revision: self.key.revision,
            files: catalog.files.len(),
            entries: catalog.entries.len(),
            micros: u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX),
            installed,
        };
        if let Ok(mut preparation) = self.cell.catalog_preparation.lock() {
            *preparation = Some(report);
        }
        report
    }
}

impl Drop for CatalogPrewarmTicket {
    fn drop(&mut self) {
        self.cell.finish_catalog_flight();
        self.settled.fetch_max(self.key.revision, Ordering::AcqRel);
    }
}

/// The per-snapshot index cell: one generation, keyed by the revision it was
/// built for and the request's scope/limit shape.
///
/// The cell also holds the per-file row groups each generation was assembled
/// from. A revision move reuses the groups whose file identity did not move, so
/// editing one file costs one file walk rather than a whole-project walk. The
/// held map is bounded by the files the generation indexed: a deleted or
/// truncated-away file's row is dropped with the next generation.
///
/// One catalog build runs at a time: the background preparation and any
/// foreground caller share a single flight, so a whole-project walk is never
/// duplicated and a caller that finds a build in flight joins it. The cell never
/// blocks the state owner: every wait here happens on a request-pool worker.
#[derive(Debug, Default)]
pub struct SymbolIndexCell {
    held: Mutex<Option<HeldIndex>>,
    builds: AtomicUsize,
    /// The compact workspace-symbol projection of the same index generation
    /// with the projected rows of each file. Reusing a group is
    /// only a projection skip: the identity, range and name come from the same
    /// index row the cold projection would read.
    catalog: Mutex<Option<HeldCatalog>>,
    catalog_builds: AtomicUsize,
    catalog_cache_hits: AtomicUsize,
    catalog_files_scanned: AtomicUsize,
    catalog_resident_bytes: AtomicUsize,
    /// The key of the one catalog build in flight, if any.
    catalog_flight: Mutex<Option<SymbolIndexKey>>,
    /// Signals every waiter when `catalog_flight` is cleared.
    catalog_settled: Condvar,
    /// The report of the last background preparation that finished.
    catalog_preparation: Mutex<Option<CatalogBuildReport>>,
}

#[derive(Debug, Clone)]
struct HeldIndex {
    key: SymbolIndexKey,
    index: Arc<SymbolIndex>,
    slices: Arc<FileSlices>,
}

#[derive(Debug, Clone)]
struct HeldCatalog {
    key: SymbolIndexKey,
    catalog: Arc<SymbolCatalog>,
    groups: Arc<BTreeMap<PathBuf, CatalogGroup>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SymbolIndexKey {
    revision: u64,
    scopes: SymbolScopeSet,
    limits: SymbolIndexLimits,
}

impl SymbolIndexCell {
    pub fn new() -> SymbolIndexCell {
        SymbolIndexCell::default()
    }

    /// The index for `snapshot`, reused while its key holds and updated from
    /// the previous generation's file rows when it moved.
    ///
    /// A build stopped by cancellation or its deadline is **not** installed:
    /// the cell keeps the previous complete generation (or stays empty), so a
    /// later ask cannot be answered from a partially walked corpus.
    pub fn get_or_build(
        &self,
        snapshot: &AnalysisSnapshot,
        scopes: SymbolScopeSet,
        limits: SymbolIndexLimits,
        deadline: Option<Instant>,
    ) -> Arc<SymbolIndex> {
        let key = SymbolIndexKey {
            revision: snapshot.revision,
            scopes,
            limits,
        };
        let previous = {
            let held = self.lock();
            match held.as_ref() {
                Some(held) if held.key == key => return held.index.clone(),
                Some(held) => held.slices.clone(),
                None => Arc::new(BTreeMap::new()),
            }
        };
        let (built, slices) = SymbolIndex::build_incremental(
            snapshot,
            scopes,
            limits,
            deadline,
            Some(previous.as_ref()),
        );
        let built = Arc::new(built);
        self.builds.fetch_add(1, Ordering::Relaxed);
        if built.stop.is_none() {
            let mut held = self.lock();
            // A newer build that finished while this one ran is the answer for
            // its own revision; do not replace it with an older generation.
            if held
                .as_ref()
                .is_none_or(|held| held.key.revision <= key.revision)
            {
                *held = Some(HeldIndex {
                    key,
                    index: built.clone(),
                    slices: Arc::new(slices),
                });
            }
        }
        built
    }

    /// The compact symbol catalog for the same generation, reused while its key
    /// holds and rebuilt (file row by file row) with the index when the
    /// snapshot revision moved.
    ///
    /// A stopped build is never installed, exactly like [`get_or_build`](Self::get_or_build):
    /// the catalog is projected from a complete walk, and a caller that receives
    /// a stopped one must refuse rather than answer partially.
    ///
    /// This is the unbounded entry: it joins a build already in flight and then
    /// projects the generation itself, so the CLI's symbol search keeps its
    /// historical "answer from whatever this process builds" contract. A
    /// protocol request uses [`catalog_access`](Self::catalog_access), which
    /// never starts a cold whole-project build on a request worker.
    pub fn catalog_or_build(
        &self,
        snapshot: &AnalysisSnapshot,
        scopes: SymbolScopeSet,
        limits: SymbolIndexLimits,
        deadline: Option<Instant>,
    ) -> Arc<SymbolCatalog> {
        let key = SymbolIndexKey {
            revision: snapshot.revision,
            scopes,
            limits,
        };
        loop {
            if let Some(held) = self.ready_catalog(key) {
                self.record_catalog_hit();
                return held;
            }
            if self.try_begin_catalog_flight(key) {
                let guard = CatalogFlightGuard { cell: self };
                let (catalog, _installed) = self.project_generation(snapshot, key, deadline);
                drop(guard);
                return catalog;
            }
            match self.wait_for_catalog(key, None, || false) {
                CatalogWait::Installed(catalog) => {
                    self.record_catalog_hit();
                    return catalog;
                }
                // The other build was stopped before installing: try to own the
                // generation ourselves (a stopped build is retryable).
                CatalogWait::Cleared => continue,
                // An unbounded waiter can neither time out nor be cancelled.
                CatalogWait::TimedOut | CatalogWait::Cancelled => continue,
            }
        }
    }

    /// The catalog a `workspace/symbol` request may answer from, waiting at most
    /// `wait` for a build already in flight.
    ///
    /// The request never starts a cold whole-project walk. Three cases are
    /// possible: the generation is already prepared (or a build installs it
    /// while the request waits), a previous generation exists and the request
    /// projects the moved generation's delta itself (bounded file-level
    /// invalidation plus one assembly copy), or nothing can answer without a
    /// cold walk — then the request is explicitly unready.
    pub fn catalog_access(
        &self,
        snapshot: &AnalysisSnapshot,
        scopes: SymbolScopeSet,
        limits: SymbolIndexLimits,
        wait: Duration,
    ) -> CatalogAccess {
        let key = SymbolIndexKey {
            revision: snapshot.revision,
            scopes,
            limits,
        };
        let started = Instant::now();
        let deadline = started + wait;
        loop {
            if let Some(catalog) = self.ready_catalog(key) {
                self.record_catalog_hit();
                return CatalogAccess::Prepared {
                    catalog,
                    waited: started.elapsed(),
                    source: CatalogSource::Prewarmed,
                    preparation: self.preparation_for(key.revision),
                    counters: self.catalog_counters(),
                };
            }
            if snapshot.cancelled() {
                return CatalogAccess::Unready {
                    waited: started.elapsed(),
                    reason: CatalogUnready::Cancelled,
                };
            }
            // No build in flight means this request must decide *now* whether it
            // may project the generation: only a moved generation with a
            // previous one to project from is a request's own work. A cold
            // whole-project walk is the background preparation's job, so an
            // unpreparable generation is refused even when the wait budget is
            // zero.
            if self.try_begin_catalog_flight(key) {
                let guard = CatalogFlightGuard { cell: self };
                if self.held_catalog().is_none() {
                    drop(guard);
                    return CatalogAccess::Unready {
                        waited: started.elapsed(),
                        reason: CatalogUnready::NeverPrepared,
                    };
                }
                let (catalog, _installed) = self.project_generation(snapshot, key, None);
                drop(guard);
                return CatalogAccess::Prepared {
                    catalog,
                    waited: started.elapsed(),
                    source: CatalogSource::Incremental,
                    preparation: self.preparation_for(key.revision),
                    counters: self.catalog_counters(),
                };
            }
            // A build is in flight: join it, but only inside the budget.
            if Instant::now() >= deadline {
                return CatalogAccess::Unready {
                    waited: started.elapsed(),
                    reason: CatalogUnready::StillBuilding,
                };
            }
            match self.wait_for_catalog(key, Some(deadline), || snapshot.cancelled()) {
                CatalogWait::Installed(catalog) => {
                    self.record_catalog_hit();
                    return CatalogAccess::Prepared {
                        catalog,
                        waited: started.elapsed(),
                        source: CatalogSource::Joined,
                        preparation: self.preparation_for(key.revision),
                        counters: self.catalog_counters(),
                    };
                }
                CatalogWait::Cleared => continue,
                CatalogWait::TimedOut => {
                    return CatalogAccess::Unready {
                        waited: started.elapsed(),
                        reason: CatalogUnready::StillBuilding,
                    };
                }
                CatalogWait::Cancelled => {
                    return CatalogAccess::Unready {
                        waited: started.elapsed(),
                        reason: CatalogUnready::Cancelled,
                    };
                }
            }
        }
    }

    /// Begin the background preparation of `snapshot`'s generation, or `None`
    /// when the generation is already prepared or a build is already in flight.
    ///
    /// The caller owns the returned ticket: it queues the build on a background
    /// worker and drops the ticket when the job ends (normally, on eviction or
    /// on a panic), which is what ends the flight every waiting request observes.
    pub fn begin_catalog_prewarm(
        self: &Arc<Self>,
        snapshot: &AnalysisSnapshot,
        scopes: SymbolScopeSet,
        limits: SymbolIndexLimits,
        settled: Arc<AtomicU64>,
    ) -> Option<CatalogPrewarmTicket> {
        let key = SymbolIndexKey {
            revision: snapshot.revision,
            scopes,
            limits,
        };
        if key.revision == 0 || self.ready_catalog(key).is_some() {
            return None;
        }
        if !self.try_begin_catalog_flight(key) {
            return None;
        }
        Some(CatalogPrewarmTicket {
            cell: Arc::clone(self),
            key,
            settled,
        })
    }

    /// The catalog for `(revision, scopes, limits)` when it is already installed.
    ///
    /// `None` means not prepared, never empty: no build runs here.
    pub(crate) fn catalog_if_ready(
        &self,
        revision: u64,
        scopes: SymbolScopeSet,
        limits: SymbolIndexLimits,
    ) -> Option<Arc<SymbolCatalog>> {
        self.ready_catalog(SymbolIndexKey {
            revision,
            scopes,
            limits,
        })
    }

    /// The report of the last background preparation, when it built `revision`.
    fn preparation_for(&self, revision: u64) -> Option<CatalogBuildReport> {
        self.catalog_preparation
            .lock()
            .ok()
            .and_then(|preparation| preparation.filter(|report| report.revision == revision))
    }

    /// The held catalog for exactly `key`, without building anything.
    fn ready_catalog(&self, key: SymbolIndexKey) -> Option<Arc<SymbolCatalog>> {
        self.lock_catalog()
            .as_ref()
            .filter(|held| held.key == key)
            .map(|held| held.catalog.clone())
    }

    /// The held catalog, whatever generation it belongs to.
    fn held_catalog(&self) -> Option<Arc<SymbolCatalog>> {
        self.lock_catalog()
            .as_ref()
            .map(|held| held.catalog.clone())
    }

    /// Take the one catalog flight for `key`, or `false` when one is in flight.
    fn try_begin_catalog_flight(&self, key: SymbolIndexKey) -> bool {
        let mut flight = self.lock_catalog_flight();
        if flight.is_some() {
            return false;
        }
        *flight = Some(key);
        true
    }

    /// End the catalog flight and wake every waiter.
    fn finish_catalog_flight(&self) {
        let mut flight = self.lock_catalog_flight();
        *flight = None;
        drop(flight);
        self.catalog_settled.notify_all();
    }

    /// Wait until `key`'s catalog is installed, the flight ends, the deadline
    /// expires or the caller is cancelled. Polls so cancellation is observed
    /// even when no build settles.
    fn wait_for_catalog(
        &self,
        key: SymbolIndexKey,
        deadline: Option<Instant>,
        cancelled: impl Fn() -> bool,
    ) -> CatalogWait {
        loop {
            if let Some(catalog) = self.ready_catalog(key) {
                return CatalogWait::Installed(catalog);
            }
            let flight = self.lock_catalog_flight();
            if flight.is_none() {
                return CatalogWait::Cleared;
            }
            if let Some(deadline) = deadline {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return CatalogWait::TimedOut;
                }
                drop(
                    self.catalog_settled
                        .wait_timeout(flight, remaining.min(WAIT_POLL))
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .0,
                );
            } else {
                drop(
                    self.catalog_settled
                        .wait_timeout(flight, WAIT_POLL)
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .0,
                );
            }
            if cancelled() {
                return CatalogWait::Cancelled;
            }
        }
    }

    /// Project `key`'s generation: reuse the previous generation's file rows and
    /// install the result when the walk completed. Returns the catalog and
    /// whether it was installed for later callers.
    ///
    /// The caller owns the catalog flight (see
    /// [`try_begin_catalog_flight`](Self::try_begin_catalog_flight)); this
    /// method touches neither the flight nor the condvar.
    fn project_generation(
        &self,
        snapshot: &AnalysisSnapshot,
        key: SymbolIndexKey,
        deadline: Option<Instant>,
    ) -> (Arc<SymbolCatalog>, bool) {
        let previous = {
            let held = self.lock_catalog();
            match held.as_ref() {
                Some(held) if held.key == key => return (held.catalog.clone(), true),
                Some(held) => held.groups.clone(),
                None => Arc::new(BTreeMap::new()),
            }
        };
        let index = self.get_or_build(snapshot, key.scopes, key.limits, deadline);
        self.catalog_files_scanned
            .fetch_add(index.files.len(), Ordering::Relaxed);
        // Another request may have projected this generation while the index
        // build above ran; reuse it instead of rebuilding.
        if let Some(held) = self.lock_catalog().as_ref()
            && held.key == key
        {
            return (held.catalog.clone(), true);
        }
        let (catalog, groups) =
            SymbolCatalog::from_index_incremental(snapshot.revision, &index, previous.as_ref());
        let catalog = Arc::new(catalog);
        self.catalog_builds.fetch_add(1, Ordering::Relaxed);
        let mut installed = false;
        if index.stop.is_none() {
            let resident_bytes = catalog.resident_bytes().saturating_add(
                crate::analysis::symbol_catalog::groups_resident_bytes(&groups),
            );
            let mut held = self.lock_catalog();
            // A newer build that finished while this one ran is the answer for
            // its own revision; do not replace it with an older generation.
            if held
                .as_ref()
                .is_none_or(|held| held.key.revision <= key.revision)
            {
                *held = Some(HeldCatalog {
                    key,
                    catalog: catalog.clone(),
                    groups: Arc::new(groups),
                });
                self.catalog_resident_bytes
                    .store(resident_bytes, Ordering::Relaxed);
                installed = true;
            }
        }
        (catalog, installed)
    }

    /// How many times this session built a symbol index: measurement state,
    /// never read by an answer.
    pub fn builds(&self) -> usize {
        self.builds.load(Ordering::Relaxed)
    }

    /// How many times this session projected a symbol catalog: measurement
    /// state, never read by an answer.
    pub fn catalog_builds(&self) -> usize {
        self.catalog_builds.load(Ordering::Relaxed)
    }

    /// The cell's deterministic catalog counters.
    pub fn catalog_counters(&self) -> CatalogCounters {
        CatalogCounters {
            builds: self.catalog_builds(),
            cache_hits: self.catalog_cache_hits.load(Ordering::Relaxed),
            files_scanned: self.catalog_files_scanned.load(Ordering::Relaxed),
            resident_bytes: self.catalog_resident_bytes.load(Ordering::Relaxed),
        }
    }

    fn record_catalog_hit(&self) {
        self.catalog_cache_hits.fetch_add(1, Ordering::Relaxed);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<HeldIndex>> {
        self.held
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lock_catalog(&self) -> std::sync::MutexGuard<'_, Option<HeldCatalog>> {
        self.catalog
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lock_catalog_flight(&self) -> std::sync::MutexGuard<'_, Option<SymbolIndexKey>> {
        self.catalog_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// The wait granularity while a request waits for a catalog build in flight.
///
/// Short enough that a cancellation or a deadline is observed promptly, long
/// enough that a waiting request does not spin on the condvar.
const WAIT_POLL: Duration = Duration::from_millis(20);

/// What one wait for a catalog build observed.
enum CatalogWait {
    /// The catalog for the asked key was installed.
    Installed(Arc<SymbolCatalog>),
    /// The flight ended without installing the asked generation.
    Cleared,
    /// The waiter's deadline expired first.
    TimedOut,
    /// The waiter was cancelled first.
    Cancelled,
}

/// Ends the catalog flight it was created for when dropped.
///
/// A guard rather than explicit calls so a panic while projecting a generation
/// cannot leave the flight set: the unwind drops the guard, waiters wake and a
/// later caller retries.
struct CatalogFlightGuard<'a> {
    cell: &'a SymbolIndexCell,
}

impl Drop for CatalogFlightGuard<'_> {
    fn drop(&mut self) {
        self.cell.finish_catalog_flight();
    }
}

/// One candidate file and the scope it is searched under.
struct Candidate {
    path: PathBuf,
    module: Option<String>,
    scope: SymbolScope,
}

/// The candidate files of one request, with the enumeration's own gaps.
struct CandidateSet {
    files: Vec<Candidate>,
    gaps: Vec<SymbolIndexGap>,
    truncated: bool,
    stop: Option<SymbolIndexStop>,
}

/// Every candidate path for `scopes`, sorted by path.
///
/// Project files come from the snapshot's frozen table. The dependency scope
/// enumerates each installed package's directory through the snapshot's input
/// view, because a project load publishes package **entries**, not every source
/// file of every installed package; a directory it cannot list is a gap, never
/// an empty package. The SDK surface comes from
/// [`SdkModel::declaration_surface`], the model's own content set.
fn candidates(
    snapshot: &AnalysisSnapshot,
    scopes: SymbolScopeSet,
    limits: SymbolIndexLimits,
    deadline: Option<Instant>,
) -> CandidateSet {
    let mut table: BTreeMap<PathBuf, Candidate> = BTreeMap::new();
    let mut gaps = Vec::new();
    let mut truncated = false;
    let mut stop = None;
    for path in snapshot.known_paths() {
        if snapshot.cancelled() {
            stop = Some(SymbolIndexStop::Cancelled);
            break;
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            stop = Some(SymbolIndexStop::Timeout);
            break;
        }
        if LanguageKind::from_path(&path).is_none() {
            continue;
        }
        let classified = if snapshot.sdk.owns_declaration_file(&path) {
            Some((SymbolScope::Sdk, None))
        } else if let Some(module) = snapshot.project.module_for_file(&path) {
            Some((SymbolScope::Project, Some(module.name.clone())))
        } else if snapshot
            .resolution_packages()
            .package_for_file(&path)
            .is_some()
        {
            Some((SymbolScope::Dependency, None))
        } else {
            None
        };
        let Some((scope, module)) = classified else {
            continue;
        };
        if !scopes.contains(scope) {
            continue;
        }
        table.insert(
            path.clone(),
            Candidate {
                path,
                module,
                scope,
            },
        );
    }
    if scopes.dependency && stop.is_none() {
        stop = enumerate_dependencies(
            snapshot,
            limits.max_files,
            deadline,
            &mut table,
            &mut gaps,
            &mut truncated,
        );
    }
    if scopes.sdk {
        for path in snapshot.sdk.declaration_surface().0 {
            if LanguageKind::from_path(&path).is_none() {
                continue;
            }
            table.entry(path.clone()).or_insert(Candidate {
                path,
                module: None,
                scope: SymbolScope::Sdk,
            });
        }
    }
    CandidateSet {
        files: table.into_values().collect(),
        gaps,
        truncated,
        stop,
    }
}

/// Add every source file below the installed package directories.
///
/// This is the dependency half of the scope contract: the table alone only
/// holds dependency files some import already reached. The walk is bounded by
/// `max_files` (the caller's budget then reports the truncation) and records an
/// unlistable directory instead of silently skipping it.
fn enumerate_dependencies(
    snapshot: &AnalysisSnapshot,
    max_files: usize,
    deadline: Option<Instant>,
    table: &mut BTreeMap<PathBuf, Candidate>,
    gaps: &mut Vec<SymbolIndexGap>,
    truncated: &mut bool,
) -> Option<SymbolIndexStop> {
    let view = snapshot.input_view();
    let mut seen: std::collections::BTreeSet<PathBuf> = std::collections::BTreeSet::new();
    let mut stack: Vec<PathBuf> = snapshot
        .resolution_packages()
        .entities()
        .into_iter()
        .map(|entity| entity.install_dir.clone())
        .collect();
    while let Some(dir) = stack.pop() {
        if snapshot.cancelled() {
            return Some(SymbolIndexStop::Cancelled);
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Some(SymbolIndexStop::Timeout);
        }
        if !seen.insert(path_key(&dir)) {
            continue;
        }
        if table.len() > max_files {
            *truncated = true;
            gaps.push(SymbolIndexGap {
                code: "index-budget-files".to_owned(),
                message: format!(
                    "the index budget reads {max_files} candidate file(s); later dependency \
                     directories were not searched"
                ),
            });
            return None;
        }
        match view.answer_dir(&dir) {
            DirAnswer::Listed(listing) => {
                if listing.truncated() {
                    *truncated = true;
                    gaps.push(SymbolIndexGap {
                        code: "dependency-dir-truncated".to_owned(),
                        message: format!(
                            "the listing of {} is a truncated prefix; dependency declarations \
                             below it may be missing",
                            dir.display()
                        ),
                    });
                }
                for file in &listing.files {
                    if table.len() > max_files {
                        break;
                    }
                    if LanguageKind::from_path(file).is_some() {
                        table.entry(file.clone()).or_insert_with(|| Candidate {
                            path: file.clone(),
                            module: None,
                            scope: SymbolScope::Dependency,
                        });
                    }
                }
                stack.extend(listing.dirs.iter().cloned());
            }
            DirAnswer::Missing => {}
            DirAnswer::Unavailable(error) => gaps.push(SymbolIndexGap {
                code: "dependency-dir-unreadable".to_owned(),
                message: format!(
                    "{} could not be listed ({error}); dependency declarations below it are \
                     unknown",
                    dir.display()
                ),
            }),
            DirAnswer::Unknown => gaps.push(SymbolIndexGap {
                code: "dependency-dir-unknown".to_owned(),
                message: format!(
                    "{} has no published listing and no provider to ask; dependency declarations \
                     below it are unknown",
                    dir.display()
                ),
            }),
        }
    }
    None
}

struct Builder<'a> {
    snapshot: &'a AnalysisSnapshot,
    entries: Vec<SymbolIndexEntry>,
    files: Vec<SymbolIndexFile>,
    gaps: Vec<SymbolIndexGap>,
    truncated: bool,
    stop: Option<SymbolIndexStop>,
    limits: SymbolIndexLimits,
    deadline: Option<Instant>,
    corpus_bytes: usize,
    previous: Option<&'a FileSlices>,
    next: FileSlices,
    files_reused: usize,
    files_built: usize,
    rebuilt_files: BTreeSet<PathBuf>,
}

impl Builder<'_> {
    fn gap(&mut self, code: &str, message: impl Into<String>) {
        let message = message.into();
        if self
            .gaps
            .iter()
            .any(|gap| gap.code == code && gap.message == message)
        {
            return;
        }
        self.gaps.push(SymbolIndexGap {
            code: code.to_owned(),
            message,
        });
    }

    fn index(&mut self, candidates: Vec<Candidate>) {
        if candidates.len() > self.limits.max_files {
            self.truncated = true;
            self.gap(
                "index-budget-files",
                format!(
                    "the index budget reads {} candidate file(s); {} were not searched",
                    self.limits.max_files,
                    candidates.len() - self.limits.max_files
                ),
            );
        }
        for candidate in candidates.iter().take(self.limits.max_files) {
            if self.snapshot.cancelled() {
                self.stop = Some(SymbolIndexStop::Cancelled);
                return;
            }
            if self
                .deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
            {
                self.stop = Some(SymbolIndexStop::Timeout);
                return;
            }
            if self.entries.len() >= self.limits.max_symbols {
                self.budget_symbols_gap(None);
                return;
            }
            if self.index_file(candidate) {
                return;
            }
        }
    }

    /// Record a symbol-budget cut. `file` names the file whose walk hit the
    /// limit, or `None` when the limit was already full before the next file.
    ///
    /// The within-file case is why this is a method called from both places: a
    /// limit reached inside the **last** candidate file has no next file to
    /// notice it, so the walk itself must report the skipped declarations or
    /// the index would claim completeness while withholding symbols.
    fn budget_symbols_gap(&mut self, file: Option<&Path>) {
        self.truncated = true;
        let message = match file {
            Some(file) => format!(
                "the index budget retains {} declaration(s); {} and later files were only \
                 partially searched",
                self.limits.max_symbols,
                file.display()
            ),
            None => format!(
                "the index budget retains {} declaration(s); later files were not searched",
                self.limits.max_symbols
            ),
        };
        self.gap("index-budget-symbols", message);
    }

    fn index_file(&mut self, candidate: &Candidate) -> bool {
        let Some(config) = self.snapshot.parse_config_for_path(&candidate.path) else {
            self.gap(
                "file-unparseable",
                format!(
                    "{} has no parser inputs or text in the frozen snapshot and was not searched",
                    candidate.path.display()
                ),
            );
            return false;
        };
        let held = self.previous.and_then(|rows| rows.get(&candidate.path));
        let input_revision = self.snapshot.input_revision(&candidate.path);
        let open_revision = self.snapshot.open_file_revision(&candidate.path);
        // A published/open file's snapshot revision is the cheapest possible
        // invalidation proof: the host moves it only when this file's text
        // moved, so a match reuses the rows without reading or hashing a byte.
        if let Some(held) = held
            && held.reusable_revision(
                candidate,
                input_revision,
                open_revision,
                config,
                self.limits.max_symbols,
            )
        {
            self.reuse(held, input_revision, open_revision);
            return self.install(held);
        }
        // A published/open file's text is already frozen in this snapshot:
        // hashing it decides reuse without parsing. SDK-only paths have no
        // published input, so they take the parse below (usually a parse-cache
        // hit across snapshots) and then the same identity check.
        if let Some(held) = held
            && let Some(digest) = self
                .snapshot
                .frozen_file_text(&candidate.path)
                .map(FileText::content_digest)
            && held.reusable(candidate, digest, config, self.limits.max_symbols)
        {
            self.reuse(held, input_revision, open_revision);
            return self.install(held);
        }
        let Some(parsed) = self.snapshot.parse_file(&candidate.path) else {
            self.gap(
                "file-unparseable",
                format!(
                    "{} has no parser inputs or text in the frozen snapshot and was not searched",
                    candidate.path.display()
                ),
            );
            return false;
        };
        let text = parsed.text.text();
        let digest = parsed.text.content_digest();
        if let Some(held) = held
            && held.reusable(candidate, digest, config, self.limits.max_symbols)
        {
            self.reuse(held, input_revision, open_revision);
            return self.install(held);
        }
        let content_version = format!("{:x}", sha2::digest::Output::<Sha256>::from(digest));
        let lines = LineIndex::new(text);
        let scope = self.snapshot.binder_scope_of(&parsed);
        let file_id = self.snapshot.file_id_for_path(&candidate.path);
        let mut entries = Vec::new();
        let mut walk = FileWalk {
            entries: &mut entries,
            path: &candidate.path,
            file_id,
            module: candidate.module.as_deref(),
            scope: candidate.scope,
            digest: &content_version,
            text,
            lines: &lines,
            limit: self.limits.max_symbols,
            limit_hit: false,
        };
        walk.scope(&scope, None, false);
        let limit_hit = walk.limit_hit;
        let slice = FileSlice {
            path: candidate.path.clone(),
            module: candidate.module.clone(),
            scope: candidate.scope,
            digest,
            content_version,
            input_revision,
            open_revision,
            config,
            bytes: text.len(),
            max_symbols: self.limits.max_symbols,
            limit_hit,
            entries: Arc::from(entries),
        };
        self.files_built += 1;
        self.rebuilt_files.insert(candidate.path.clone());
        self.next.insert(candidate.path.clone(), slice.clone());
        self.install(&slice)
    }

    fn reuse(&mut self, held: &FileSlice, input_revision: Option<u64>, open_revision: Option<u64>) {
        self.files_reused += 1;
        let mut slice = held.clone();
        slice.input_revision = input_revision;
        slice.open_revision = open_revision;
        self.next.insert(slice.path.clone(), slice);
    }

    /// Append one file's rows under the global declaration budget.
    ///
    /// The slice holds up to `max_symbols` rows of this file, built in walk
    /// order. Taking the first `remaining` rows is exactly what the original
    /// shared-vector walk did, so a reused slice and a fresh walk produce the
    /// same prefix; a cut inside the file is still the same budget gap.
    fn install(&mut self, slice: &FileSlice) -> bool {
        let remaining = self.limits.max_symbols.saturating_sub(self.entries.len());
        let take = slice.entries.len().min(remaining);
        let cut = slice.limit_hit || take < slice.entries.len();
        self.entries.extend_from_slice(&slice.entries[..take]);
        self.corpus_bytes += slice.bytes;
        self.files.push(SymbolIndexFile {
            path: slice.path.clone(),
            module: slice.module.clone(),
            scope: slice.scope,
            content_version: slice.content_version.clone(),
            bytes: slice.bytes,
            symbols: take,
        });
        if cut {
            self.budget_symbols_gap(Some(&slice.path));
        }
        cut
    }

    fn finish(
        mut self,
        scopes: SymbolScopeSet,
        completeness: crate::analysis::snapshot::InputCompleteness,
    ) -> (SymbolIndex, BTreeMap<PathBuf, FileSlice>) {
        self.entries.sort_by(|left, right| {
            left.scope
                .rank()
                .cmp(&right.scope.rank())
                .then_with(|| left.module.cmp(&right.module))
                .then_with(|| left.file.cmp(&right.file))
                .then_with(|| left.declaration.start().cmp(&right.declaration.start()))
                .then_with(|| left.declaration.end().cmp(&right.declaration.end()))
                .then_with(|| left.kind.cmp(&right.kind))
                .then_with(|| left.qualified_name.cmp(&right.qualified_name))
        });
        self.files.sort_by(|left, right| {
            left.scope
                .rank()
                .cmp(&right.scope.rank())
                .then_with(|| left.path.cmp(&right.path))
        });
        let mut hasher = Sha256::new();
        for file in &self.files {
            hasher.update(file.path.to_string_lossy().as_bytes());
            hasher.update([0]);
            hasher.update(file.content_version.as_bytes());
            hasher.update([b'\n']);
        }
        let index = SymbolIndex {
            entries: self.entries,
            files: self.files,
            gaps: self.gaps,
            scopes,
            limits: self.limits,
            inputs: SymbolIndexInputs {
                targets: completeness.targets,
                loaded: completeness.loaded,
                truncated: completeness.truncated,
                failures: completeness.failures,
                complete: completeness.is_complete(),
            },
            truncated: self.truncated,
            stop: self.stop,
            corpus_digest: format!("{:x}", hasher.finalize()),
            corpus_bytes: self.corpus_bytes,
            files_reused: self.files_reused,
            files_built: self.files_built,
            rebuilt_files: self.rebuilt_files,
        };
        (index, self.next)
    }
}

/// One file's walk state; split from [`Builder`] so the borrow of the entry
/// vector and the file facts stays local.
struct FileWalk<'a, 'b> {
    entries: &'a mut Vec<SymbolIndexEntry>,
    path: &'b Path,
    file_id: Option<FileId>,
    module: Option<&'b str>,
    scope: SymbolScope,
    digest: &'b str,
    text: &'b str,
    lines: &'b LineIndex,
    limit: usize,
    /// Whether the symbol budget was already full when a declaration was
    /// reached, so that declaration (or one of its children) was not indexed.
    limit_hit: bool,
}

impl FileWalk<'_, '_> {
    fn scope(&mut self, scope: &Scope, owner: Option<String>, local: bool) {
        for symbol in &scope.symbols {
            self.symbol(symbol, owner.as_deref(), local);
        }
        for child in &scope.child_scopes {
            if child.kind == ScopeKind::FunctionBody {
                let owner = deepest_owner(&scope.symbols, child.range).or_else(|| owner.clone());
                self.scope(child, owner, true);
            } else {
                self.scope(child, owner.clone(), local);
            }
        }
    }

    fn symbol(&mut self, symbol: &Symbol, owner: Option<&str>, local: bool) {
        // An import binding is a name a file uses, not a declaration it makes:
        // indexing it would report the alias file as the declaration site and
        // hide the real one.
        if symbol.kind == SymbolKind::Import {
            return;
        }
        if self.entries.len() >= self.limit {
            self.limit_hit = true;
            return;
        }
        let qualified = match owner {
            Some(owner) => format!("{owner}.{}", symbol.name),
            None => symbol.name.clone(),
        };
        self.entries.push(SymbolIndexEntry {
            name: symbol.name.clone(),
            qualified_name: qualified.clone(),
            kind: symbol.kind,
            file: self.path.to_path_buf(),
            file_id: self.file_id,
            owner: owner.map(str::to_owned),
            local,
            module: self.module.map(str::to_owned),
            scope: self.scope,
            declaration: symbol.range,
            selection: symbol.name_range,
            range: self.scalar_range(symbol.range),
            selection_range: self.scalar_range(symbol.name_range),
            declaration_utf16: self.utf16_range(symbol.range),
            selection_utf16: self.utf16_range(symbol.name_range),
            content_version: self.digest.to_owned(),
        });
        for child in &symbol.children {
            self.symbol(child, Some(&qualified), local);
        }
    }

    fn scalar_range(&self, range: TextRange) -> SymbolScalarRange {
        SymbolScalarRange {
            start: self.scalar_position(range.start()),
            end: self.scalar_position(range.end()),
        }
    }

    fn utf16_range(&self, range: TextRange) -> SymbolUtf16Range {
        let start = self.lines.position(self.text, range.start());
        let end = self.lines.position(self.text, range.end());
        SymbolUtf16Range {
            start_line: start.line,
            start_character: start.character,
            end_line: end.line,
            end_character: end.character,
        }
    }

    fn scalar_position(&self, offset: crate::text::TextPosition) -> SymbolScalarPosition {
        let line = self.lines.line_of(offset);
        let start = self
            .lines
            .line_start(line)
            .map(u32::from)
            .unwrap_or_default() as usize;
        let offset = u32::from(offset) as usize;
        let column = self
            .text
            .get(start..offset)
            .map(|prefix| prefix.chars().count() as u32)
            .unwrap_or_default();
        SymbolScalarPosition {
            line: line.saturating_add(1),
            column: column.saturating_add(1),
        }
    }
}

/// The deepest symbol whose span contains `range`, as its owner-qualified name.
///
/// A class member's body and a `const f = () => { … }` body both live inside a
/// larger declaration, so the smallest containing symbol is the declaration
/// that owns the function body; picking the class would qualify a method's
/// local as `User.local` instead of `User.method.local`.
fn deepest_owner(symbols: &[Symbol], range: TextRange) -> Option<String> {
    deepest_owner_in(symbols, range, None).map(|(name, _)| name)
}

fn deepest_owner_in(
    symbols: &[Symbol],
    range: TextRange,
    prefix: Option<&str>,
) -> Option<(String, u32)> {
    let mut best: Option<(String, u32)> = None;
    for symbol in symbols {
        if !symbol.range.contains_range(range) {
            continue;
        }
        let qualified = match prefix {
            Some(prefix) => format!("{prefix}.{}", symbol.name),
            None => symbol.name.clone(),
        };
        let candidate = deepest_owner_in(&symbol.children, range, Some(&qualified))
            .unwrap_or_else(|| (qualified, span(symbol.range)));
        if best.as_ref().is_none_or(|(_, width)| candidate.1 < *width) {
            best = Some(candidate);
        }
    }
    best
}

fn span(range: TextRange) -> u32 {
    u32::from(range.end()).saturating_sub(u32::from(range.start()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_names_round_trip() {
        for scope in [
            SymbolScope::Project,
            SymbolScope::Dependency,
            SymbolScope::Sdk,
        ] {
            assert_eq!(SymbolScope::from_name(scope.as_str()), Some(scope));
        }
        assert_eq!(SymbolScope::from_name("all"), None);
    }

    #[test]
    fn the_default_scope_is_project_source_only() {
        let default = SymbolScopeSet::default();
        assert!(default.contains(SymbolScope::Project));
        assert!(!default.contains(SymbolScope::Dependency));
        assert!(!default.contains(SymbolScope::Sdk));
        assert_eq!(
            default.iter().collect::<Vec<_>>(),
            vec![SymbolScope::Project]
        );
    }

    #[test]
    fn symbol_kind_spellings_round_trip() {
        for kind in [
            SymbolKind::Class,
            SymbolKind::Interface,
            SymbolKind::Function,
            SymbolKind::Const,
            SymbolKind::Field,
            SymbolKind::EnumMember,
            SymbolKind::TypeAlias,
        ] {
            assert_eq!(SymbolKind::from_name(kind.as_str()), Some(kind));
        }
        assert_eq!(SymbolKind::from_name("method"), Some(SymbolKind::Function));
        assert_eq!(SymbolKind::from_name("upper"), None);
    }
}
