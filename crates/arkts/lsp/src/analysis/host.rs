//! State owner (design §14.1): applies didOpen/didChange/didClose and loader
//! input transactions in order and hands out immutable [`AnalysisSnapshot`]s.
//!
//! All IO happens here, through the [`LoaderIo`] provider the host owns: the
//! editor state changes are pure bookkeeping, and [`AnalysisHost::load_reachable`]
//! is the explicit execution step that reads project text and directory
//! listings into one [`InputTransaction`]. Snapshots are read-only views of the
//! result.
//!
//! # The completeness claim and what withdraws it (roadmap R1 `R1-INPUT-POLICY`)
//!
//! [`input_completeness`](AnalysisHost::input_completeness) is the host's claim
//! that the published file table is the project's whole check-target set. The
//! claim is a statement about **the observation that produced it** — the last
//! project enumeration — and it is withdrawn, not silently restated, the moment
//! an applied transaction contradicts it:
//!
//! * a transaction that publishes a **source file below the source-root plan**
//!   the enumeration never enumerated (a file created on disk after the load
//!   and then observed by `didOpen`'s closure load, by a reload's walk, or by
//!   any other explicit load);
//! * a transaction that publishes a **directory listing** under that plan which
//!   holds such a file (the same evidence, arriving as a listing);
//! * a transaction that **withdraws** a target the enumeration did enumerate
//!   (`SetAbsentFile` of a target, `SetAbsentDir` covering one).
//!
//! Those are the only withdrawers, and all three are read off the transaction's
//! explicit [`InputChange`] steps — no timestamps, no hidden re-scan. A change
//! on disk that **no** observation has seen therefore leaves the claim alone:
//! the host runs no watcher of its own and takes no timestamps, so it cannot
//! know, and pretending otherwise would be a fabricated answer in the opposite
//! direction. The observation that *does* see such a change is the client's:
//! [`apply_watched_changes`](AnalysisHost::apply_watched_changes) turns one
//! `workspace/didChangeWatchedFiles` batch into the same kind of transaction a
//! load produces, and every rule above applies to it unchanged. Until an event
//! arrives, a whole-project answer is only as fresh as the last explicit load,
//! and `arkts/reloadProject` is the entry point that refreshes it atomically.
//!
//! # The watcher policy's degraded fact
//!
//! The server bounds the event stream with a policy
//! ([`crate::server::watcher::WatchBatcher`]): once the client's storm spends
//! its cap-sized flush budget, later events are held instead of applied. That
//! is a hole in the file table, so the host records it in
//! [`InputCompleteness::watcher_degraded`], which makes
//! [`project_inputs_complete`](AnalysisHost::project_inputs_complete) false and
//! fails every whole-project answer closed. It is a **policy** fact: a later
//! load does not clear it (the held events are still unapplied); only
//! [`clear_watcher_degraded`](AnalysisHost::clear_watcher_degraded), called by
//! the server after a successful `arkts/reloadProject`, does. A failed reload
//! never reaches that step, so the old snapshot and the incomplete mark stay.
//!
//! # Recording the claim moves the revision
//!
//! `input_completeness` is snapshot-visible state
//! ([`AnalysisSnapshot::input_completeness`]), so it is subject to the host's
//! one invalidation rule: two snapshots sharing a revision never disagree
//! about anything a snapshot can see. An observation that moves the claim
//! while publishing nothing — a re-read that failed for one target, where the
//! failed file keeps its last published text so the transaction is empty but
//! `failures` moves the claim to incomplete — therefore moves the revision
//! too ([`record_project_load`](AnalysisHost::record_project_load)). Without
//! that link a memoized reader keyed on the revision (the workspace index's
//! completeness verdict) would keep answering the older claim for a host that
//! has just failed closed (`R3-WORKSPACE-INDEX-STALE-COMPLETENESS`). A claim
//! that does **not** move is not a revision: an identical re-enumeration still
//! moves nothing.
//!
//! # Earning the claim before a whole-project answer
//!
//! [`prepare_project_answer`](AnalysisHost::prepare_project_answer) is one
//! bounded attempt to *earn* that claim for a rename that would otherwise
//! refuse on an unproven table (roadmap `R2-RENAME-INDEX-FIRST`): the declaring
//! module's reachable closure first, then the same project walk
//! [`preload_project`](AnalysisHost::preload_project) runs, both through one
//! loader and one [`LoadBudget`](super::loader::LoadBudget), and at most once
//! per revision. It publishes through the same
//! [`apply`](AnalysisHost::apply), so the answer stays the pure function of a
//! snapshot and the load is never inside a query.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use crate::analysis::build::{BuildInputs, BuildKind, BuildOutcome, BuildPlan, BuildResult};
use crate::analysis::dependencies::{DependencyEpochs, Epoch};
use crate::analysis::semantic_cache::SemanticCache;
use crate::base_db::{
    DirCursor, DirListing, DirPage, FileId, FsLoaderIo, InputChange, InputDelta, InputError,
    InputTransaction, Inputs, LoaderIo, ShardCopy, SourceRootConfig, SourceRootId,
    SourceRootRegistry, Vfs, path_key,
};
use crate::config_lang::schema::overlay_facts::build_sdk_facts;
use crate::config_lang::{
    ConfigLayout, ConfigLimits, ConfigRole, FsSchemaReader, NameDocument, NameInputs, NameLimits,
    NameModule, PathIndex, PathInputs, PathModule, ProjectNameIndex, RolePlan, RoleSchemaState,
    SchemaMirror, SchemaReader, SchemaRegistry, adapter_plan, build_name_index, build_path_index,
    detect_version, load_registry_with_mirror,
};
use crate::project::discover::is_project_manifest;
use crate::project::model::ProjectModel;
use crate::project::product::{ProductLimits, ProductPlan};
use crate::resolution::sdk::SdkModel;
use crate::resources::sys_table::{SysTableLimits, SysTableLoad, SysTablePlan};
use crate::resources::{
    ResourceDependencies, ResourceIndex, ResourceInputs, ResourceLimits, ResourceRoot,
    ResourceScope, app_scope_resource_root, build_index, module_resource_root,
};
use crate::syntax::incremental::{IncrementalCounters, ReparseStats};
use crate::text::document::Document;
use crate::text::edit::{ByteEdit, EditError, EditOutcome};
use crate::text::uri_to_path;
use crate::text::{DocumentKind, LanguageKind};

use super::imports::LiveSurfaceCell;
use super::inference_memo::InferenceMemo;
use super::loader::{BatchBudget, LoadBudget, LoadReport, LoadStep, ProjectLoad, ProjectLoader};
use super::member_candidates::{MemberCandidateCell, MemberCandidateLimits};
use super::module_graph::ModuleGraph;
use super::project_roots::ProjectSourceRoots;
use super::query::{DEFAULT_PARSE_CACHE_BYTES, ParseCache};
use super::snapshot::{
    AnalysisSnapshot, ConfigInputs, ImportPathIndexCell, InputCompleteness, InputObservation,
    LoadGeneration, SnapshotIdentity, SnapshotInputs, SnapshotPinStats, SpecifierResolutionCache,
};
use super::symbol_search::SymbolIndexCell;
use super::workspace_index::{WorkspaceIndex, WorkspaceIndexStats};
use crate::analysis::module_graph::ModuleLoadCache;

/// One step of a host-driven project build.
///
/// [`AnalysisHost::step_project_build`] answers this so a state owner can drive
/// a large load across turns without knowing the loader's phase machine:
/// `Suspended` means the step's work budget is spent and nothing was published,
/// `Finished` carries the load the terminal step published.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectBuildStep {
    /// The step's work budget is spent and more work remains. **Nothing was
    /// published**: the host still serves the generation it had, and the
    /// revision did not move.
    Suspended,
    /// The build reached a terminal step and published its generation whole.
    Finished(ProjectLoad),
    /// The build reached a terminal step, but the previous generation remains
    /// published because reclamation capacity could not be admitted.
    Refused(GenerationPublishError),
}

impl ProjectBuildStep {
    /// Whether the build suspended instead of finishing.
    pub const fn is_suspended(&self) -> bool {
        matches!(self, ProjectBuildStep::Suspended)
    }
}

/// The host's open overlays as an **owned** [`InputView`].
///
/// A resumable build owns what it plans from, so the overlay set is captured
/// into this map when the build starts rather than borrowed from the host for
/// the build's lifetime. Capturing is also the correct semantics: the closure a
/// build follows is the one its starting state described, exactly as the
/// pre- one-call load planned from one snapshot. A later edit moves the host
/// revision, and the next build (or the next `didOpen` closure load) sees it.
#[derive(Debug)]
pub(crate) struct OverlayDocuments {
    texts: BTreeMap<PathBuf, Arc<str>>,
}

impl OverlayDocuments {
    /// Capture `snapshot`'s open documents by canonical path, resolved through
    /// the snapshot's own overlay identity
    /// ([`AnalysisSnapshot::document_by_path`]).
    ///
    /// This is the text the borrowed `OpenDocuments` view answers, captured so
    /// a loader can own it: a load outlives the call that built its loader, and
    /// a background build owns one on another thread. The two views agree on
    /// `text` by construction — both resolve through `document_by_path` — so
    /// switching a one-call load to this view changes no planned text.
    pub(crate) fn from_snapshot(snapshot: &AnalysisSnapshot) -> OverlayDocuments {
        let mut texts = BTreeMap::new();
        for document in snapshot.documents() {
            let Some(path) = uri_to_path(document.uri()) else {
                continue;
            };
            let key = path_key(&path);
            if texts.contains_key(&key) {
                continue;
            }
            // The snapshot's own winner for this path, which is what the
            // borrowed view answers: two spellings of one path are one overlay
            // entry, chosen deterministically by the snapshot's index.
            if let Some(winner) = snapshot.document_by_path(&path) {
                texts.insert(key, winner.file_text().shared());
            }
        }
        OverlayDocuments { texts }
    }

    /// Capture `host`'s open documents by canonical path.
    fn from_host(host: &AnalysisHost) -> OverlayDocuments {
        let mut texts = BTreeMap::new();
        for state in host.documents.values() {
            let Some(path) = uri_to_path(state.doc.uri()) else {
                continue;
            };
            // The overlay's own generation, captured by refcount: a build plans
            // over the same allocation the document holds, not a copy of it.
            texts.insert(path_key(&path), state.doc.file_text().shared());
        }
        OverlayDocuments { texts }
    }
}

impl crate::base_db::InputView for OverlayDocuments {
    fn dir(&self, _dir: &Path) -> Option<DirListing> {
        None
    }

    fn text(&self, file: &Path) -> Option<Arc<str>> {
        self.texts.get(&path_key(file)).cloned()
    }

    fn holds_document(&self, file: &Path) -> bool {
        self.texts.contains_key(&path_key(file))
    }
}

/// An in-flight resumable project build: the loader cursor plus the seeds it
/// was started with.
///
/// The loader is `'static` in both lifetimes because it owns everything it
/// reads: the provider is the host's `Arc<dyn LoaderIo>`, the models are
/// `Arc<ProjectModel>`/`Arc<SdkModel>`, and the overlays and cancellation
/// predicate are `Arc`s the loader holds
/// ([`ProjectLoader::with_owned_documents`],
/// [`ProjectLoader::with_owned_cancellation`]). That is what lets the cursor
/// outlive the call that started it — the whole point of stepping a load across
/// state-owner turns instead of draining it in one.
struct ProjectCursor {
    loader: ProjectLoader<'static, 'static>,
    open: Vec<PathBuf>,
    /// [`DependencyEpochs::now`] when the build started: the publication drops
    /// every change whose path the state owner observed after this point, so a
    /// watcher batch or an overlay edit that landed while the build ran keeps
    /// its newer value instead of being written back over.
    base_epoch: Epoch,
    /// Reclamation capacity reserved at build start and consumed only by the
    /// terminal publication. Dropping the cursor releases unused capacity.
    retirement: super::retire::RetirementPermit,
}

impl std::fmt::Debug for ProjectCursor {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProjectCursor")
            .field("open", &self.open.len())
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone)]
pub struct DocumentState {
    pub doc: Arc<Document>,
}

/// The schema reader the host holds, wrapped so [`AnalysisHost`] can keep its
/// `Debug` derive: `Arc<dyn SchemaReader>` is not `Debug`, and giving the trait
/// a `Debug` supertrait would be an interface change in the schema module.
#[derive(Clone)]
struct SchemaReaderHandle(Arc<dyn SchemaReader>);

impl SchemaReaderHandle {
    fn as_ref(&self) -> &dyn SchemaReader {
        self.0.as_ref()
    }
}

impl std::fmt::Debug for SchemaReaderHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SchemaReader")
    }
}

/// The language a document declares for `path`: the client's recognized
/// `languageId` (or an explicit
/// [`Document::with_language`] statement), or — for a path whose extension this
/// platform cannot read at all (a `.jsx` buffer, an extensionless one, a
/// manifest opened as a document) — the language the document carries.
///
/// The second case is not a convenience: nothing else can decide such a path's
/// language, so the compatibility fallback the document already resolves *is*
/// the client's statement about it. Recording it is what keeps the closed file
/// parsing the way the open one did; leaving it undeclared would drop the path
/// out of the language model entirely the moment the buffer is closed
/// (`R1-LOADER-LANGUAGE-MODE`).
///
/// It deliberately does **not** cover a path the extension *can* describe: there
/// a document that declared nothing is not an observation about the language,
/// and the extension derivation — or an earlier declaration — stands.
///
/// It also never declares a source language for a **configuration** path
/// (`.json`/`.json5`): such a document is owned by the configuration
/// pipeline ([`DocumentKind::Json`]/[`DocumentKind::Json5`]) and has no ArkTS
/// parse config, so recording one would put the JSON buffer through the ArkTS
/// pipeline — the fallback the document-kind split exists to remove. A client
/// that spells `languageId: "json"` for a `.json5` manifest declares
/// *configuration*, not ArkTS.
fn declared_language_of(doc: &Document, path: &Path) -> Option<LanguageKind> {
    if DocumentKind::from_path(path).is_config() {
        return None;
    }
    doc.declared_language().or_else(|| {
        LanguageKind::from_path(path)
            .is_none()
            .then_some(doc.language())
    })
}

/// One client-reported filesystem event: the analysis layer's own vocabulary
/// for an LSP `FileEvent`, so no `lsp_types` type crosses this boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchedChange {
    /// Absolute path of the file or directory the client reported.
    pub path: PathBuf,
    /// What the client said happened to it.
    pub kind: WatchedChangeKind,
}

impl WatchedChange {
    pub fn new(path: impl Into<PathBuf>, kind: WatchedChangeKind) -> WatchedChange {
        WatchedChange {
            path: crate::text::normalize_path_spelling(path.into()),
            kind,
        }
    }
}

/// The three `FileChangeType` cases, spelled without the LSP enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchedChangeKind {
    Created,
    Changed,
    Deleted,
}

impl WatchedChangeKind {
    /// Whether the event says the path is there **now**: a creation and a
    /// change both mean "observe it again", while a deletion means "withdraw
    /// it".
    pub fn is_present(self) -> bool {
        matches!(
            self,
            WatchedChangeKind::Created | WatchedChangeKind::Changed
        )
    }
}

/// What one watcher batch observed and published.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WatchedChangeReport {
    /// Events the batch carried, as the client sent them.
    pub events: usize,
    /// Distinct paths the batch planned: a path the client named more than once
    /// is planned once, by its **last** event (last write wins; see
    /// [`AnalysisHost::apply_watched_changes`]).
    pub paths: usize,
    /// Events that named an open document and whose text the overlay therefore
    /// kept owning: a creation or a change of an open path publishes no disk
    /// text for it. A deletion of an open path *is* published (the overlay
    /// answers its text either way), so it is not counted here.
    pub open_documents: usize,
    /// The batch rediscovered the project because it named a manifest
    /// ([`PROJECT_MANIFESTS`](crate::project::discover::PROJECT_MANIFESTS)).
    pub manifest: bool,
    /// Why rediscovery failed, when it did: the old plan is kept and the rest of
    /// the batch still applies, so a malformed manifest never loses the project
    /// the server already has.
    pub manifest_error: Option<String>,
    /// The batch was not published because retired-generation admission was
    /// unavailable. Its events can be retried against the unchanged project.
    pub retirement_refused: bool,
    /// What the batch read: the loader's self-report, with every provider call
    /// counted ([`LoadReport::provider_reads`]).
    pub load: LoadReport,
    /// Published source inputs the batch **reclaimed**: files below the plan's
    /// source roots that the batch's own complete enumeration did not find and
    /// that therefore no longer exist (see
    /// [`AnalysisHost::unenumerated_sources`]). Non-zero only when the batch
    /// re-enumerated the project, and always bounded by the published table.
    pub reclaimed: usize,
    /// The host revision after the batch.
    pub revision: u64,
    /// [`InputCompleteness::is_complete`] after the batch.
    pub complete: bool,
}

/// What the batch should treat an event's path as. The client's `FileEvent`
/// carries no kind, so this is read from the store's own observations (see
/// [`AnalysisHost::watched_target`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WatchedTarget {
    File,
    Directory,
}

/// What one event needs the batch to do beyond the reads planned into the
/// loader.
enum WatchedPlan {
    /// The event's reads are planned; the loader's transaction carries them.
    Observed,
    /// The event named an open document whose text the overlay keeps owning.
    Overlay,
    /// The event announced a file that is gone: there is nothing to read, and
    /// the step is asserted after every read the batch planned.
    AbsentFile { path: PathBuf },
    /// The event announced a directory that is gone: there is nothing to read,
    /// and the store's own records below it are withdrawn by the caller.
    AbsentDirectory { path: PathBuf, index: usize },
}

/// What one [`AnalysisHost::prepare_project_answer`] attempt did (roadmap
/// `R2-RENAME-INDEX-FIRST`).
///
/// This is the whole of the attempt's return value, and deliberately so. It
/// used to be wrapped in a `PreparedProjectAnswer` carrying the post-attempt
/// snapshot, the [`ProjectLoad`] self-report and the completeness claim, with
/// an accessor for each — none of which any production caller read (the one
/// caller, the request path, only needs to know what the attempt did), so the
/// wrapper was a public surface earning nothing. The facts it carried are read
/// from the host *after* the call instead: [`AnalysisHost::snapshot`],
/// [`AnalysisHost::project_inputs_complete`], and for the provider traffic the
/// recording [`LoaderIo`](crate::base_db::LoaderIo) the host loads through
/// (task `R2-ANALYSIS-PUB-LEDGER`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectAnswerAttempt {
    /// The published table already proved completeness: nothing was loaded.
    AlreadyComplete,
    /// One bounded project load ran and published its transaction.
    Loaded,
    /// A load already ran for this revision and did not prove the table: a
    /// second attempt would read the same paths and prove the same thing, so it
    /// is not made.
    AlreadyAttempted,
    /// The load read the project, but its generation was not published because
    /// retired-generation admission was unavailable.
    Refused(GenerationPublishError),
}

/// What one [`AnalysisHost::prepare_import_surface`] step did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportSurfaceAttempt {
    /// Everything the import features need was already published: no read was
    /// made.
    NothingToDo,
    /// A bounded load ran and published its transaction.
    Loaded,
    /// Admission was unavailable before provider work. The normal attempt was
    /// not spent and no generation was published.
    Refused(GenerationPublishError),
}

/// The terminal result of a save notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum SaveOutcome {
    Saved,
    NotOpen,
    Refused(GenerationPublishError),
}

/// The terminal result of a close notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum CloseOutcome {
    Closed,
    NotOpen,
    Refused(GenerationPublishError),
}

/// One point-in-time reading of an [`AnalysisHost`] for the runtime metrics
/// contract.
///
/// The fields are the host's own kept state, not a query result. `workspace_index`
/// is `None` when no index is cached for the current revision, precisely because
/// a snapshot must not build one.
#[derive(Debug, Clone, PartialEq)]
pub struct HostMetricsStats {
    /// The host's published-inputs revision at collection time.
    pub revision: u64,
    /// Documents the client currently has open.
    pub open_documents: usize,
    /// Bytes of text held for those documents.
    pub open_document_text_bytes: usize,
    /// Times the host built a workspace index.
    pub workspace_index_builds: usize,
    /// Times the host built the published-inputs view.
    pub published_inputs_builds: usize,
    /// Times this session built an export catalog: the work a path
    /// completion must not do.
    pub export_catalog_builds: usize,
    /// Times this session built a path/package entry index: the
    /// work a path completion does instead.
    pub path_index_builds: usize,
    /// The cached workspace index's accounting, when one is held.
    pub workspace_index: Option<WorkspaceIndexStats>,
    /// The session's incremental-reparse counters.
    pub reparse: ReparseStats,
}

pub(crate) struct PublicationInputPaths {
    pub(crate) aliases: Vec<PathBuf>,
    pub(crate) retained: Vec<PathBuf>,
}

/// What the current configuration surface was derived from.
///
/// The surface is a function of the project, the SDK and the published inputs,
/// plus three loader-side reads that are not published inputs: the toolchain's
/// configuration schemas, the SDK's system-resource table, and the SDK facts /
/// model-version window derived from `sdk-pkg.json` and the vendor validator.
/// This value records the project/SDK replacement counters and the fingerprinted
/// shape of those three reads, so a load can prove whether its rebuild changed
/// anything a snapshot can see. It is measurement-free host state and is never
/// reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct ConfigFingerprint {
    project: u64,
    sdk: u64,
    registry: u64,
    sys_table: u64,
    sdk_facts: u64,
    model_version_window: u64,
}

/// A process-local hash of one configuration input, for [`ConfigFingerprint`].
fn config_hash<T: std::hash::Hash + ?Sized>(value: &T) -> u64 {
    use std::hash::Hasher;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

/// The single owner of mutable analysis state. Not `Sync`; only the state
/// owner thread may call mutating methods. Readers use snapshots.
#[derive(Debug)]
pub struct AnalysisHost {
    /// The identity every snapshot of this host (one LSP session) carries.
    ///
    /// A file revision or project path alone cannot tell two sessions apart:
    /// a second workspace can open the same path at the same version, and a
    /// client can echo an item from another connection. Request items include
    /// this value so a foreign session's identity is refused.
    session: u64,
    project: Arc<ProjectModel>,
    sdk: Arc<SdkModel>,
    /// Replaced project/SDK/config/input values awaiting off-thread drop
    /// Measurement plus ownership transfer; never read by a
    /// query.
    retired_generations: super::retire::RetiredGenerations,
    /// The latest internal publication that was refused before it could move
    /// live state. Setter callers normally receive the error directly; this
    /// record covers publication entrances that retain a compatibility return
    /// shape.
    last_retirement_refusal: Option<GenerationPublishError>,
    loader_io: Arc<dyn LoaderIo>,
    inputs: Arc<Inputs>,
    vfs: Arc<Vfs>,
    source_roots: Arc<SourceRootRegistry>,
    project_source_roots: ProjectSourceRoots,
    documents: HashMap<FileId, DocumentState>,
    file_revisions: HashMap<FileId, u64>,
    load_budget: LoadBudget,
    /// The load-time configuration surface every snapshot carries
    /// ([`ConfigInputs`]): the schema registry and the role layout. Rebuilt by
    /// each project load on the state-owner thread, never per query.
    config: Arc<ConfigInputs>,
    /// How many project models have been installed; part of the configuration
    /// fingerprint, not a `ModelVersion` axis.
    config_project_replacements: u64,
    /// How many SDK models have been installed; part of the configuration
    /// fingerprint, not a `ModelVersion` axis.
    config_sdk_replacements: u64,
    /// The sources the current [`config`](Self::config) was derived from.
    config_fingerprint: ConfigFingerprint,
    /// The reader the schema registry is loaded through. `FsSchemaReader` in
    /// production; a test injects a hermetic one so no test reads the user's
    /// DevEco installation.
    schema_reader: SchemaReaderHandle,
    /// The DevEco Studio root the schema adapter is driven with, when the
    /// server supplied one. `None` means no schema is loaded at all — never a
    /// search — and every role honestly reports `NoSchema`.
    toolchain_root: Option<PathBuf>,
    /// Warnings the last configuration build produced (an underivable version,
    /// a schema that failed to load). Observability only: never an answer.
    config_warnings: Vec<String>,
    /// An explicit adapter plan, for hermetic tests: `None` (production) drives
    /// the built-in allowlist plan, `Some` pins the roles and the verified
    /// SHA-256s a test's in-memory reader serves.
    schema_plan: Option<Arc<[RolePlan]>>,
    /// Where an archive-backed Schema's read-only definition representation is
    /// published. `None` — the default, and every hermetic test
    /// that does not ask for one — means a Schema inside an archive has **no**
    /// definition target at all: the vendor install is never written, and a
    /// file-backed Schema is unaffected.
    schema_mirror: Option<SchemaMirror>,
    /// The trusted SDK system-resource table the last load read.
    ///
    /// One load per publication: the table is read on the state-owner thread in
    /// [`build_config_inputs`](Self::build_config_inputs), and every later
    /// resource-surface refresh republishes the same frozen value instead of
    /// reading the SDK again. `None` means no table has been loaded yet **or**
    /// that the last load published none; the difference between "no SDK" and "a
    /// short table" is the [`SysTableLoad::inputs`] value, not this cell.
    sys_table: Option<Arc<SysTableLoad>>,
    /// The verified system-resource table plan the load is driven with. The
    /// built-in plan records the IDE build and the table digests the parser was
    /// verified against; a hermetic test replaces it so the success path runs
    /// the same digest verification against its own fixture bytes.
    sys_table_plan: SysTablePlan,
    /// The host's one cross-request parse cache, shared by every snapshot this
    /// host produces (see [`crate::analysis::query::ParseCache`]). It is
    /// created with the host and never shared with another host, so two hosts
    /// over the same project never answer from each other's entries.
    parse_cache: Arc<ParseCache>,
    /// The host's one cross-request specifier-resolution memory, shared by every
    /// snapshot this host produces (see
    /// [`crate::analysis::snapshot::SpecifierResolutionCache`]).
    specifier_resolutions: Arc<SpecifierResolutionCache>,
    /// Full-module loads shared by requests over one immutable analysis view.
    module_loads: Arc<ModuleLoadCache>,
    shared_inputs: Option<Arc<super::shared_inputs::SharedInputs>>,
    /// The host-owned semantic cache: per-file lowerings and binder bundles
    /// reused across requests and snapshots. See
    /// [`crate::analysis::semantic_cache`].
    semantic: Arc<SemanticCache>,
    /// The host-owned **inference memo**: one def's
    /// portable inference answer, reused across requests and snapshots while
    /// the def's text and every declaration surface it read stay put. See
    /// [`crate::analysis::inference_memo`].
    inference: Arc<InferenceMemo>,
    /// The single byte edit each open document last applied, kept so a later
    /// parse can reparse one top-level item instead of the whole file (see
    /// [`crate::syntax::incremental`]).
    ///
    /// One entry per open document, overwritten by the next edit: a reparse
    /// needs the *immediate* predecessor, and an older edit describes a text
    /// that no longer exists. `open` and `close` drop the entry, and a batch
    /// that is not one ranged change records none — in both cases there is no
    /// provable predecessor and the next parse is a whole-file one.
    applied_edits: HashMap<FileId, ByteEdit>,
    /// The session's incremental-reparse counters, shared with every snapshot
    /// (see [`IncrementalCounters`]). Measurement only: they report how much
    /// work a parse saved or refused, never what it returned.
    incremental_counters: Arc<IncrementalCounters>,
    /// The published-inputs view of the revision it was built for, with that
    /// revision. `None` until a caller asks for one. See
    /// [`published_inputs_for`](Self::published_inputs_for) for the rebuild
    /// policy and why the key is the *snapshot's* revision.
    published_inputs: RefCell<Option<(u64, Arc<AnalysisSnapshot>)>>,
    /// How many times this host built the published-inputs view: measurement
    /// state for rebuild evidence, never read by an answer.
    published_inputs_builds: Cell<usize>,
    /// The copy-on-write work the **last** published-inputs view cost (issue
    /// the shards its overlay writes copied, and the entries they held.
    /// Measurement state, never read by an answer.
    published_inputs_work: Cell<ShardCopy>,
    /// The copy-on-write work the **last** publication performed.
    /// Measurement state, never read by an answer.
    last_publish_work: Cell<ShardCopy>,
    /// The workspace index of the revision it was built for, with that
    /// revision. `None` until a caller asks for one. See
    /// [`workspace_index`](Self::workspace_index) for the rebuild policy.
    workspace_index: Option<Arc<WorkspaceIndex>>,
    workspace_index_revision: Option<u64>,
    /// How many times this host built a workspace index: measurement state for
    /// rebuild evidence, never read by an answer.
    workspace_index_builds: usize,
    /// Whether the one SDK-surface preparation attempt for this project state
    /// has run. Reset when the project or the SDK is replaced **or the frozen
    /// dependency generation moves**: an install, a manifest,
    /// a lock or an install-layout change must let the next demand load the new
    /// declared entries. A plain revision move still does not re-walk it.
    import_surface_attempted: bool,
    /// The dependency-fact generation the current surface attempt belongs to
    /// `None` until one is recorded.
    import_surface_generation: Option<hapx_project::config::ConfigGeneration>,
    /// The revision whose anchored import closure was already topped up. One
    /// attempt per revision, because a newly typed specifier has to be
    /// published before the query that reads it.
    ///
    /// # The bound, precisely
    ///
    /// The bound is **per revision of the host, not per anchor**: at most one
    /// anchored top-up runs for a given revision, whichever anchor asked first.
    /// The synchronous entry point
    /// ([`prepare_import_surface`](Self::prepare_import_surface)) records the
    /// revision the request was handled at. The production path — the
    /// background build the state owner starts from
    /// [`import_surface_seeds`](Self::import_surface_seeds) — records it at
    /// **publication**, in
    /// [`publish_background_build`](Self::publish_background_build), because
    /// only then are the gathered seeds published. That difference is real and
    /// deliberate:
    ///
    /// * a build coalesces the demands of one wave, so a second anchor that
    ///   parked on the same build does not get its own seeds added — the plan's
    ///   seeds were taken once, from the first demand;
    /// * the publication that follows usually *moves* the revision, so the
    ///   recorded revision is the published one and the top-up is therefore
    ///   bound to the generation a request can be answered from;
    /// * a request re-dispatched after that publication is answered from the
    ///   published table, and the catalog's own coverage ledger is what reports
    ///   an import the walk did not publish (`CompletionList.isIncomplete`), so
    ///   the narrowed bound is honest about what it did not read rather than
    ///   claiming a resolution.
    ///
    /// It is **not** a silent loop: the next revision that an edit creates
    /// re-arms the anchor top-up for whatever anchor asks then, and the SDK half
    /// is once per project state, not per revision.
    import_anchor_revision: Option<u64>,
    /// The host-owned **live public-surface generation**: one
    /// generation shared by every snapshot, maintained across revision moves
    /// from the change the move was attributed to. A body-only edit assembles
    /// nothing; a surface edit reassembles only the modules that consumed the
    /// moved file. It also owns the session's catalog build/assembly counters.
    surface_cell: Arc<LiveSurfaceCell>,
    /// The host-owned path/package entry inventory cell: the
    /// module list a path completion reads, keyed by
    /// [`PathInventoryKey`](crate::analysis::imports::PathInventoryKey) rather
    /// than by revision, so a body-only edit reuses it.
    import_path_index_cell: Arc<ImportPathIndexCell>,
    /// The host-owned **member-spelling candidate index**: the
    /// in-memory generation a type-body member's reverse query consults. It
    /// survives revision moves (only changed files are re-lexed) and is shared
    /// by every snapshot the host produces, including the published-inputs
    /// view the rename gate builds.
    member_candidate_cell: Arc<MemberCandidateCell>,
    /// The project-wide declaration index cell, shared by every
    /// snapshot this host produces so one revision builds it once.
    symbol_index_cell: Arc<SymbolIndexCell>,
    /// The session's path/package index build total, shared like the catalog's.
    path_index_builds: Arc<AtomicUsize>,
    input_completeness: InputCompleteness,
    /// Which generation of the project input table this host serves, and whether
    /// a newer one is being built.
    ///
    /// Snapshot-visible state exactly like
    /// [`input_completeness`](Self::input_completeness): it is captured into
    /// every [`AnalysisSnapshot`], and a change to it moves the revision
    /// through the same `record_project_load`/`bump_revision` discipline, so
    /// two snapshots sharing one revision never disagree about it.
    ///
    /// It is deliberately **not** derived from `input_completeness`. A load that
    /// a batch limit suspended leaves the served generation complete and
    /// unchanged while a newer one is in flight; folding the two would describe
    /// the in-flight load's provisional counts as if they were the served
    /// table's.
    load_generation: LoadGeneration,
    /// The last project load that **settled** — its targets and its whole
    /// report, retained verbatim.
    ///
    /// A caller that steps a build which is not in flight asks what the last
    /// finished load observed, and the only honest answer is the load's own
    /// report. Reconstructing one from the host's summary state cannot work: the
    /// summary keeps counts and a claim, not the things a caller traces a
    /// problem with — which closure round the walk got to, which paths were
    /// withdrawn, how much provider traffic it cost, and above all *why* a path
    /// failed. The reconstruction this replaced invented
    /// [`InputError::NotFound`] for every failed path, turning "this file exists
    /// and could not be read" into "this file is not there".
    ///
    /// [`ProjectLoad`] is cheap to keep: its target list and
    /// [`LoadReport`] are both `Clone`, and there is one of them per settled
    /// build. Cleared when a new build starts, so it always describes the
    /// generation the host actually serves.
    last_settled_load: Option<ProjectLoad>,
    /// The in-flight project load, when one has been started and has suspended
    /// between batches ([`LoadGeneration::Building`]).
    ///
    /// The cursor is host state, not a local, because the whole point of issue
    /// 's batching is that a load outlives one state-owner turn: the host
    /// starts it, steps it under a bounded per-step work budget, and answers
    /// every query in between from the previously published generation.
    ///
    /// `None` means no build is in flight. A build that reaches a terminal step
    /// is published whole and the cursor is dropped.
    project_cursor: Option<ProjectCursor>,
    /// Admission failure of the most recent `begin_project_build` call. The
    /// next bounded step reports it as the build's terminal refusal.
    pending_build_refusal: Option<GenerationPublishError>,
    /// Whether the cursor standing right now is the one whose **abandonment** is
    /// the host's lifecycle fact.
    ///
    /// Set by [`begin_project_build`](Self::begin_project_build), cleared by
    /// every settled generation move
    /// ([`set_load_generation`](Self::set_load_generation)). It is what
    /// distinguishes the two reasons a cursor can be dropped without finishing:
    /// a build the state owner gave up on (server shutdown — the host's last
    /// load really was cancelled, and the state must say so) from a build
    /// superseded by a synchronous load that publishes its own state
    /// immediately ([`prepare_project_answer`](Self::prepare_project_answer) —
    /// stamping `Cancelled` there would describe a table that was in fact
    /// observed in full).
    project_cursor_is_lifecycle_fact: bool,
    /// The per-step work budget a stepped build consumes before the host
    /// suspends it and returns to its caller.
    ///
    /// [`BatchBudget::default`](crate::analysis::loader::BatchBudget::default)
    /// in production; a test sets a tiny one to force a multi-step build over a
    /// small fixture without materialising a large project.
    step_budget: BatchBudget,
    /// The check targets the last project enumeration enumerated, canonicalized
    /// by [`path_key`] and deduplicated: the evidence
    /// [`input_completeness`](Self::input_completeness) is a claim about. Empty
    /// while no claim is standing (never preloaded, a project replacement, or a
    /// claim a later observation withdrew).
    enumerated_targets: BTreeSet<PathBuf>,
    /// The revision at which an index-first preparation already ran and did not
    /// prove the table (roadmap `R2-RENAME-INDEX-FIRST`). One attempt runs per
    /// revision: a request that arrives again at this same revision reads
    /// nothing, and any state move licenses a fresh attempt.
    project_answer_attempt_revision: Option<u64>,
    revision: u64,
    /// The index of when each input last moved (,
    /// [`crate::analysis::dependencies`]).
    ///
    /// Every revision move is attributed here by the one method that moves the
    /// revision ([`bump_revision`](Self::bump_revision)), so an answer's read
    /// set can be checked against exactly the moves that happened after it was
    /// captured instead of against one global counter. Shared with every
    /// snapshot this host produces ([`snapshot`](Self::snapshot)).
    dependency_epochs: Arc<DependencyEpochs>,
    /// Load-time canonical identity for every published file path.
    ///
    /// Query-time projection uses this map to collapse symlink aliases without
    /// asking the filesystem again.
    canonical_paths: Arc<BTreeMap<PathBuf, PathBuf>>,
    /// The revision the **current** publication step started at: written by
    /// [`publish_observation`](Self::publish_observation) immediately before
    /// its `apply`, read by
    /// [`record_project_load`](Self::record_project_load) to decide whether the
    /// completeness claim rides that step's revision move or owes one of its
    /// own.
    ///
    /// It is host state rather than a parameter because the rule belongs to the
    /// step, not to the caller: the two entrances to a publication step are
    /// `publish_observation` alone, so no caller can capture the value late (a
    /// second move for one observation) or forget it (a stale claim under a
    /// moved revision).
    publication_revision: u64,
    /// How many atomic publication steps are **in flight** right now: armed when
    /// a mutating entrance begins ([`publishing`](Self::publishing)) and cleared
    /// when that step **returns**. This is the host's own commit record, and the
    /// only evidence a caller may use to decide whether its last step published
    /// everything it set out to (see [`publication_state`]).
    ///
    /// It is a depth rather than a flag because a publication step is re-entrant:
    /// [`apply`](Self::apply) is one step *inside* the observation
    /// [`publish_observation`](Self::publish_observation) runs, and the inner
    /// step returning must not disarm the outer one.
    publication_depth: u32,
    /// A `#[cfg(test)]`-only failure to inject inside the next publication step,
    /// after it has mutated the host and before it commits. See
    /// [`inject_publication_failure`](Self::inject_publication_failure).
    #[cfg(test)]
    torn_publication: bool,
}

/// What [`AnalysisHost::publication_state`] can prove about the host's
/// published state.
///
/// The distinction is **the transaction's own commit**, never a heuristic: the
/// host reports what its last atomic publication step did, and nothing else.
/// "It probably did not get far" is not evidence, and a state owner that
/// inferred consistency that way would serve the next request from state it
/// cannot account for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublicationState {
    /// No publication step was in flight: the host holds exactly what the last
    /// step that **returned** committed.
    Committed,
    /// A publication step began and did not return: the host may be half-written
    /// and a snapshot taken now could publish it.
    Torn,
}

/// Why a project/SDK/configuration generation could not be published.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GenerationPublishError {
    /// Every bounded reclamation slot was occupied, so the old generation was
    /// retained rather than dropped on the state owner.
    RetirementSaturated,
    /// The resident reclaimer could not be started.
    RetirementUnavailable,
}

impl std::fmt::Display for GenerationPublishError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GenerationPublishError::RetirementSaturated => formatter.write_str(
                "retired-generation admission is saturated; the previous generation is still active",
            ),
            GenerationPublishError::RetirementUnavailable => formatter.write_str(
                "the retired-generation worker is unavailable; the previous generation is still active",
            ),
        }
    }
}

impl std::error::Error for GenerationPublishError {}

/// One deterministic reading of retired-generation admission and execution.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RetiredGenerationStats {
    pub retired: u64,
    pub dropped: u64,
    pub panics: u64,
    pub rejected_saturated: u64,
    pub rejected_unavailable: u64,
    pub queued: usize,
    pub reserved: usize,
    pub resident_values_peak: usize,
    pub running_peak: usize,
    pub threads: usize,
}

/// What a revision move can be attributed to, for the dependency index
/// See [`AnalysisHost::bump_revision_caused`].
enum RevisionCause {
    /// The move is fully described by these paths, and a recorded read set that
    /// names none of them is unaffected.
    Paths(Vec<PathBuf>),
    /// Only the fallback of an unchanged open overlay was persisted.
    StoredOverlay,
    /// The move cannot be named as a set of paths, so it stales every recorded
    /// read set.
    Structural,
}

/// The next host identity: a per-process counter mixed with the current time,
/// so hosts inside one process differ by both axes and a restarted process is
/// very unlikely to reuse the same value. This is an identity, not a secret.
static NEXT_SESSION: AtomicU64 = AtomicU64::new(1);

fn next_session() -> u64 {
    let counter = NEXT_SESSION.fetch_add(1, Ordering::Relaxed);
    let started_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(counter, |elapsed| elapsed.as_nanos() as u64);
    started_at.rotate_left(17) ^ counter
}

impl AnalysisHost {
    /// A host that reads through the production filesystem provider.
    pub fn new(project: Arc<ProjectModel>, sdk: Arc<SdkModel>) -> AnalysisHost {
        AnalysisHost::with_loader_io(project, sdk, Arc::new(FsLoaderIo))
    }

    /// A host whose loads read through `io` (hermetic fixtures, recorded
    /// replay, an editor-backed input source).
    pub fn with_loader_io(
        project: Arc<ProjectModel>,
        sdk: Arc<SdkModel>,
        loader_io: Arc<dyn LoaderIo>,
    ) -> AnalysisHost {
        let project_source_roots = ProjectSourceRoots::from_project(&project);
        let source_roots = Arc::new(project_source_roots.registry());
        let inputs = Arc::new(Inputs::new());
        let config = Arc::new(ConfigInputs::default());
        let config_fingerprint = ConfigFingerprint {
            project: 0,
            sdk: 0,
            registry: config.registry.fingerprint(),
            sys_table: config.sys_table.fingerprint(),
            sdk_facts: config_hash(&config.sdk_facts_digest),
            model_version_window: config.model_version_window.as_ref().map_or(
                0,
                crate::config_lang::schema::overlay_facts::ModelVersionWindow::fingerprint,
            ),
        };
        AnalysisHost {
            session: next_session(),
            retired_generations: super::retire::RetiredGenerations::default(),
            last_retirement_refusal: None,
            project,
            sdk,
            loader_io,
            inputs,
            vfs: Arc::new(Vfs::new()),
            source_roots,
            project_source_roots,
            documents: HashMap::new(),
            file_revisions: HashMap::new(),
            load_budget: LoadBudget::default(),
            config,
            config_project_replacements: 0,
            config_sdk_replacements: 0,
            config_fingerprint,
            schema_reader: SchemaReaderHandle(Arc::new(FsSchemaReader)),
            toolchain_root: None,
            config_warnings: Vec::new(),
            schema_plan: None,
            schema_mirror: None,
            sys_table: None,
            sys_table_plan: SysTablePlan::verified(),
            parse_cache: Arc::new(ParseCache::new(DEFAULT_PARSE_CACHE_BYTES)),
            specifier_resolutions: Arc::new(SpecifierResolutionCache::new()),
            module_loads: Arc::new(ModuleLoadCache::new()),
            shared_inputs: None,
            semantic: Arc::new(SemanticCache::new(DEFAULT_PARSE_CACHE_BYTES)),
            applied_edits: HashMap::new(),
            incremental_counters: Arc::new(IncrementalCounters::new()),
            published_inputs: RefCell::new(None),
            published_inputs_builds: Cell::new(0),
            published_inputs_work: Cell::new(ShardCopy::default()),
            last_publish_work: Cell::new(ShardCopy::default()),
            workspace_index: None,
            workspace_index_revision: None,
            workspace_index_builds: 0,
            import_surface_attempted: false,
            import_surface_generation: None,
            import_anchor_revision: None,
            surface_cell: Arc::new(LiveSurfaceCell::new()),
            inference: Arc::new(InferenceMemo::default()),
            import_path_index_cell: Arc::new(ImportPathIndexCell::new()),
            member_candidate_cell: Arc::new(MemberCandidateCell::new()),
            symbol_index_cell: Arc::new(SymbolIndexCell::new()),
            path_index_builds: Arc::new(AtomicUsize::new(0)),
            input_completeness: InputCompleteness::default(),
            load_generation: LoadGeneration::NotAttempted,
            last_settled_load: None,
            project_cursor: None,
            pending_build_refusal: None,
            project_cursor_is_lifecycle_fact: false,
            step_budget: BatchBudget::default(),
            enumerated_targets: BTreeSet::new(),
            project_answer_attempt_revision: None,
            revision: 0,
            dependency_epochs: Arc::new(DependencyEpochs::new()),
            canonical_paths: Arc::new(BTreeMap::new()),
            publication_revision: 0,
            publication_depth: 0,
            #[cfg(test)]
            torn_publication: false,
        }
    }

    /// Replace the read budget every load of this host uses.
    pub fn with_load_budget(mut self, budget: LoadBudget) -> AnalysisHost {
        self.load_budget = budget;
        self
    }

    /// Install only the process-owned physical input/raw syntax layer. Host
    /// ParseCache and semantic identities remain private to this host.
    pub fn with_shared_inputs(
        mut self,
        inputs: Arc<super::shared_inputs::SharedInputs>,
    ) -> AnalysisHost {
        self.shared_inputs = Some(inputs);
        self
    }

    /// Replace this host's cross-request parse cache. A cache built with a
    /// different byte budget is how "cache on" and "cache off" are compared
    /// without a second code path: `ParseCache::new(0)` caches nothing.
    pub fn with_parse_cache(mut self, cache: Arc<ParseCache>) -> AnalysisHost {
        self.parse_cache = cache;
        self
    }

    /// Bound this host's parse cache to `bytes` accounted bytes.
    pub fn with_parse_cache_budget(self, bytes: usize) -> AnalysisHost {
        // The semantic cache's budget follows the parse cache's: the two retain
        // the same class of memory (a parse and its derived summary), and a host
        // that bounded one without the other would report a bound it does not
        // have. `with_semantic_cache_budget` overrides it.
        self.with_semantic_cache_budget(bytes)
            .with_parse_cache(Arc::new(ParseCache::new(bytes)))
    }

    /// Share the config-keyed derived caches while leaving the parse-cache
    /// owner independent.
    pub fn with_semantic_and_inference_caches(
        mut self,
        semantic_cache: Arc<SemanticCache>,
        inference_memo: Arc<InferenceMemo>,
    ) -> AnalysisHost {
        self.semantic = semantic_cache;
        self.inference = inference_memo;
        self
    }

    /// Replace the derived-summary budget alone.
    ///
    /// A budget of `0` retains no summary: every ask rebuilds it, and every
    /// answer is the one a resident cache would have served, which is what makes
    /// "cache off" a byte-budget difference rather than a second code path.
    pub fn with_semantic_cache_budget(mut self, bytes: usize) -> AnalysisHost {
        self.semantic = Arc::new(SemanticCache::new(bytes));
        self
    }

    /// The host's cross-request semantic cache, for measurement.
    pub fn semantic_cache(&self) -> &Arc<SemanticCache> {
        &self.semantic
    }

    /// Replace the inference memo's byte budget.
    pub fn with_inference_memo_budget(mut self, bytes: usize) -> AnalysisHost {
        self.inference = Arc::new(InferenceMemo::new(bytes));
        self
    }

    /// Replace the resident member-candidate generation budget.
    ///
    /// A zero budget disables that accelerator and selects the exact
    /// full-table fallback for every query.
    pub fn with_member_candidate_budget(mut self, bytes: usize) -> AnalysisHost {
        self.member_candidate_cell = Arc::new(MemberCandidateCell::with_limits(
            MemberCandidateLimits::new(bytes),
        ));
        self
    }

    /// Bound the host-owned full-module shell cache to `bytes`.
    ///
    /// A zero budget disables only this cache. Module queries still build the
    /// same answer, and the parse and semantic caches retain their separately
    /// configured partitions.
    pub fn with_module_load_budget(mut self, bytes: usize) -> AnalysisHost {
        self.module_loads = Arc::new(ModuleLoadCache::with_budget(bytes));
        self
    }

    /// Change the full-module cache partition without replacing the cache
    /// shared by snapshots that are already in flight.
    pub fn set_module_load_budget(&mut self, bytes: usize) {
        self.module_loads.set_budget_bytes(bytes);
    }

    pub(crate) fn module_load_cache_stats(&self) -> super::module_graph::ModuleLoadCacheStats {
        self.module_loads.stats()
    }

    /// Replace this project's parse-cache partition without replacing the Arc
    /// already held by its snapshots.
    pub fn set_parse_cache_budget(&mut self, bytes: usize) {
        self.parse_cache.set_budget_bytes(bytes);
    }

    /// Rebalance one project slot's share of the session's member-candidate
    /// partition.
    ///
    /// Session code calls this only when the number of project slots changes.
    /// Changing the cell's limit reaches snapshots already published by this
    /// host, so old in-flight views cannot keep the previous, larger share.
    pub fn set_member_candidate_budget(&mut self, bytes: usize) {
        self.member_candidate_cell.set_max_bytes(bytes);
    }

    /// Permanently retire this project slot's byte-writable parse and member
    /// candidate admission.
    ///
    /// Snapshot Arcs may outlive the host. They keep immutable answers, but a
    /// late worker cannot re-enable or populate the retired caches.
    pub(crate) fn retire_cache_admission(&self) {
        self.parse_cache.retire();
        self.member_candidate_cell.retire();
    }

    /// The host's cross-snapshot inference memo, for measurement and for the
    /// tests that pin its hit/miss accounting.
    pub fn inference_memo(&self) -> &Arc<InferenceMemo> {
        &self.inference
    }

    /// The SDK model this host was built with.
    ///
    /// Read-only: the model is frozen at construction, so a caller can name its
    /// declaration roots or content generation without taking a snapshot.
    pub fn sdk_model(&self) -> &Arc<SdkModel> {
        &self.sdk
    }

    /// Set the DevEco Studio root the configuration schema adapter is driven
    /// with — the directory holding `tools/` and `plugins/`, as the server
    /// layer resolved it through
    /// [`ServerConfig::deveco_root`](crate::config::ServerConfig::deveco_root).
    ///
    /// `None` (the default) means **no schema is loaded at all**: the registry
    /// is [`SchemaRegistry::empty`] and every role honestly reports
    /// `NoSchema`. The adapter is never pointed at a guessed parent directory
    /// and no fallback search runs, which is what keeps a machine with no
    /// verified installation from being answered with a borrowed schema.
    ///
    /// A hermetic test sets this directly (with
    /// [`with_schema_reader`](Self::with_schema_reader)) so no test reads the
    /// user's DevEco installation.
    pub fn with_deveco_root(mut self, root: Option<PathBuf>) -> AnalysisHost {
        self.toolchain_root = root;
        self
    }

    /// Replace the reader the schema registry is loaded through. Production
    /// keeps [`FsSchemaReader`]; a hermetic test injects a
    /// [`MemSchemaReader`](crate::config_lang::MemSchemaReader) so the load is
    /// driven end to end without touching a real installation.
    pub fn with_schema_reader(mut self, reader: Arc<dyn SchemaReader>) -> AnalysisHost {
        self.schema_reader = SchemaReaderHandle(reader);
        self
    }

    /// Drive the schema adapter with an explicit [`RolePlan`] list instead of
    /// the built-in allowlist. A hermetic test pairs this with
    /// [`with_schema_reader`](Self::with_schema_reader): the plan names the
    /// exact relative path and the SHA-256 of the bytes the in-memory reader
    /// serves, so the load path (hash verification included) is exercised
    /// without the user's DevEco installation.
    pub fn with_schema_plan(mut self, plan: Vec<RolePlan>) -> AnalysisHost {
        self.schema_plan = Some(Arc::from(plan));
        self
    }

    /// Drive the SDK system-resource table load with an explicit
    /// [`SysTablePlan`] instead of the verified built-in one.
    ///
    /// A hermetic test records its fixture table's digest here, so the success
    /// path exercises the loader's real digest verification and publishes a
    /// **complete** system surface — which is the only state in which missing
    /// `sys.*` diagnostics are allowed to speak.
    pub fn with_sys_table_plan(mut self, plan: SysTablePlan) -> AnalysisHost {
        self.sys_table_plan = plan;
        self
    }

    /// Publish archive-backed Schemas into `mirror` at load time so a field of
    /// one has a read-only, editor-openable definition target.
    ///
    /// The mirror is the caller's directory: production passes a subdirectory of
    /// [`ServerConfig::cache_root`](crate::config::ServerConfig::cache_root), and
    /// nothing is ever written inside the toolchain root the adapter reads. A
    /// host without a mirror still answers field definitions for file-backed
    /// Schemas and answers **nothing** for archive-backed ones, which is the
    /// fail-closed half of the contract rather than a silent gap.
    pub fn with_schema_mirror(mut self, mirror: SchemaMirror) -> AnalysisHost {
        self.schema_mirror = Some(mirror);
        self
    }

    /// The warnings the last configuration build produced (a DevEco root whose
    /// version could not be derived, a schema that failed to load). The state
    /// owner traces them; an answer never reads them.
    pub fn config_warnings(&self) -> &[String] {
        &self.config_warnings
    }

    /// The sources a configuration surface was derived from.
    fn config_fingerprint_of(&self, config: &ConfigInputs) -> ConfigFingerprint {
        ConfigFingerprint {
            project: self.config_project_replacements,
            sdk: self.config_sdk_replacements,
            registry: config.registry.fingerprint(),
            sys_table: config.sys_table.fingerprint(),
            sdk_facts: config_hash(&config.sdk_facts_digest),
            model_version_window: config.model_version_window.as_ref().map_or(
                0,
                crate::config_lang::schema::overlay_facts::ModelVersionWindow::fingerprint,
            ),
        }
    }

    /// Install a configuration surface and record what it was derived from.
    fn replace_config(
        &mut self,
        config: ConfigInputs,
        retirement: &mut super::retire::RetirementPermit,
    ) {
        let config = Arc::new(config);
        self.config_fingerprint = self.config_fingerprint_of(&config);
        let previous = std::mem::replace(&mut self.config, config);
        retirement.retire(previous);
    }

    /// The configuration surface a load publishes: the role layout and the
    /// schema registry from the DevEco root the server supplied, plus the
    /// resource index derived from the just-published inputs.
    ///
    /// This is the only place the schema adapter is driven, and it runs on the
    /// state-owner thread inside a load — never from a query
    /// (`R1-NO-QUERY-IO`). When no DevEco root is known, `load_registry` is
    /// **not called** and every role is `NoSchema`. When a root *is* known but
    /// its version cannot be derived, nothing is guessed: every role becomes
    /// `Unavailable` with the reason, and the reason is recorded for the log.
    fn build_config_inputs(
        &mut self,
        retirement: &mut super::retire::RetirementPermit,
    ) -> ConfigInputs {
        let plan = self.product_plan();
        // The layout carries the source sets the served product activates, so
        // the configuration roles of `<module>/src/<name>/module.json5` and of
        // their resource documents are derived from the same build facts the
        // resource index is. A plan that could not prove its facts is recorded
        // here for the log; the index reports it as a degradation of an answer.
        self.config_warnings.extend(plan.degraded().iter().cloned());
        let layout = ConfigLayout::new(
            self.project.root.clone(),
            self.project
                .modules
                .iter()
                .map(|module| module.root.clone())
                .collect(),
        )
        .with_source_set_roots(
            self.project
                .modules
                .iter()
                .flat_map(|module| {
                    plan.source_sets_of(&module.name)
                        .iter()
                        .map(|source_set| source_set.root.clone())
                })
                .collect(),
        )
        .with_module_facts(
            self.module_startup_profiles(),
            self.module_types(),
            self.module_resource_dirs(),
        );
        let registry = match self.toolchain_root.as_deref() {
            Some(root) => match detect_version(root) {
                Ok(version) => {
                    let limits = ConfigLimits::default();
                    // Cloned so the mirror is a value the load borrows, not a
                    // field the load holds: the warnings the load produced are
                    // the host's to record immediately after.
                    let mirror = self.schema_mirror.clone();
                    let load = match &self.schema_plan {
                        Some(plan) => load_registry_with_mirror(
                            root,
                            plan,
                            &version,
                            self.schema_reader.as_ref(),
                            &limits,
                            mirror.as_ref(),
                        ),
                        None => load_registry_with_mirror(
                            root,
                            &adapter_plan(),
                            &version,
                            self.schema_reader.as_ref(),
                            &limits,
                            mirror.as_ref(),
                        ),
                    };
                    self.config_warnings.extend(load.warnings.iter().cloned());
                    load.registry
                }
                Err(error) => {
                    self.config_warnings.push(format!(
                        "deveco root {}: {error}; every role is Unavailable and no schema was                          guessed",
                        root.display()
                    ));
                    unavailable_registry(&error)
                }
            },
            None => SchemaRegistry::empty(),
        };
        // The trusted SDK system-resource table is read **once** here, on the
        // state-owner thread, and frozen into the same publication as the
        // resource index. Every later surface refresh republishes
        // this value instead of reading the SDK again, and a replaced SDK clears
        // it in `set_sdk` so an old table cannot outlive the model it came from.
        let sys_table = Arc::new(crate::analysis::sys_table::load_sys_table(
            &self.sdk,
            self.loader_io.as_ref(),
            &self.sys_table_plan,
            &SysTableLimits::default(),
        ));
        self.config_warnings
            .extend(sys_table.warnings.iter().cloned());
        // One `Arc` is shared by the index build, the snapshot record and the
        // source accessor: the table is read once and every projection of it is
        // the same frozen value.
        let previous_table = self.sys_table.replace(Arc::clone(&sys_table));
        if let Some(previous_table) = previous_table {
            retirement.retire(previous_table);
        }
        // The dependency plan is derived once here, from the published inputs:
        // the per-module package indexes, the declared edges, the package
        // contexts and the configurations all belong to one observation. The
        // resource index and the dependency edges it was built from are then
        // projections of that one plan, published together.
        let dependency_plan = self.dependency_plan();
        let dependencies = dependency_plan.resource_dependencies();
        let (resources, dependencies) = self.build_resource_surface(&dependencies);
        // The SDK facts are the same class of load-time fact as the vendor
        // schemas: component/API level from the project model and the matrix
        // rows from the vendor validator's own bytes, both frozen here.
        let sdk = build_sdk_facts(
            &self.project,
            self.inputs.as_ref(),
            self.schema_reader.as_ref(),
            self.toolchain_root.as_deref(),
        );
        self.config_warnings.extend(sdk.warnings.iter().cloned());
        ConfigInputs {
            registry: Arc::new(registry),
            layout,
            resources: Arc::new(resources),
            dependencies: Arc::new(dependencies),
            dependency_plan: Arc::new(dependency_plan),
            paths: Arc::new(self.build_path_index()),
            names: Arc::new(self.project_name_index()),
            sys_table: self.sys_table_record(),
            sdk_facts: Arc::new(sdk.facts),
            sdk_facts_digest: sdk.digest,
            model_version_window: sdk.model_version_window,
        }
    }

    /// The last load's system-resource table, or the honest empty record.
    fn sys_table_record(&self) -> Arc<SysTableLoad> {
        self.sys_table
            .clone()
            .unwrap_or_else(|| Arc::new(SysTableLoad::unpublished()))
    }

    /// The path of `uri` when it is under a project resource root.
    fn resource_path_of(&self, uri: &str) -> Option<PathBuf> {
        let path = uri_to_path(uri)?;
        self.is_resource_path(&path).then_some(path)
    }

    /// Whether `path` is below one of the project's resource roots.
    fn is_resource_path(&self, path: &Path) -> bool {
        crate::analysis::loader::resource_root_paths(
            &self.project,
            &self.resource_dependencies(),
            &self.product_plan(),
        )
        .iter()
        .any(|root| path.starts_with(root))
    }

    /// Whether `uri` is a `build-profile.json5` document the name index reads
    /// (project-level or any module-level).
    ///
    /// A change, open, save or close of one of these documents must rebuild the
    /// index because it carries the vocabulary (target names, build options,
    /// build modes, products, signing configs) that the index is derived from
    fn is_build_profile_uri(&self, uri: &str) -> bool {
        let Some(path) = uri_to_path(uri) else {
            return false;
        };
        self.is_build_profile_path(&path)
    }

    /// Whether `path` is a `build-profile.json5` at the project root or any
    /// module root.
    fn is_build_profile_path(&self, path: &Path) -> bool {
        path.file_name().and_then(|n| n.to_str()) == Some("build-profile.json5")
            && (path == self.project.root.join("build-profile.json5")
                || self
                    .project
                    .modules
                    .iter()
                    .any(|m| path == m.root.join("build-profile.json5")))
    }

    /// The declared dependency map this host's resource inputs are built from.
    ///
    /// A pure function of the discovered project and the **published** inputs,
    /// so it reads no file: the manifests and the `oh_modules` listings it reads
    /// are the ones a load already published.
    fn resource_dependencies(&self) -> ResourceDependencies {
        self.dependency_plan().resource_dependencies()
    }

    /// The load's dependency plan, derived purely from the discovered project
    /// and the **published** inputs.
    ///
    /// This is the one place the per-module package indexes, the declared edges
    /// and the package contexts are derived; the configuration surface freezes
    /// the result and every query reads it. Pure and IO-free: a manifest or a
    /// listing a load never published simply contributes nothing.
    fn dependency_plan(&self) -> crate::analysis::dependency_plan::DependencyPlan {
        crate::analysis::dependency_plan::DependencyPlan::of(&self.project, self.inputs.as_ref())
    }

    /// The product/source-set plan this host's configuration surface is built
    /// from.
    ///
    /// A pure function of the discovered project and the **published** inputs —
    /// the project `build-profile.json5` a load published and the directory
    /// listings it read — so a query never touches the provider. When no load
    /// has published the manifest yet (or a budget refused it) the plan is
    /// honestly degraded and serves `src/main` only, which is the same
    /// fail-closed shape every other unread input has.
    fn product_plan(&self) -> ProductPlan {
        ProductPlan::of(
            &self.project,
            self.inputs.as_ref(),
            &ProductLimits::default(),
        )
    }

    /// Refresh the resource surface (index **and** declared dependency edges)
    /// from the currently published inputs, leaving the schema registry
    /// untouched.
    ///
    /// Called when a document in the resource tree is opened, edited, saved or
    /// closed: the editor overlay is authoritative for resource discovery
    /// exactly as it is for configuration text, and the re-derivation is pure
    /// (frozen inputs only), so an edit costs no provider read. The surface is
    /// replaced as one atomic `ConfigInputs` — a half-refreshed pair (new index,
    /// old edges) would let a visibility answer use a graph its resources were
    /// not indexed from.
    /// Re-derive the frozen dependency plan and the surfaces projected from it,
    /// leaving the schema registry (a load-time surface) untouched.
    ///
    /// Pure with respect to the provider: every fact comes from the published
    /// inputs, so a step that published a manifest, a lock or an install listing
    /// can call it without a read. It is the one refresh a dependency-fact
    /// publication performs, and it runs on the thread that owns that step.
    fn refresh_dependency_surface_with(
        &mut self,
        retirement: &mut super::retire::RetirementPermit,
    ) {
        let dependency_plan = self.dependency_plan();
        self.note_dependency_generation(dependency_plan.generation());
        let dependencies = dependency_plan.resource_dependencies();
        let (resources, dependencies) = self.build_resource_surface(&dependencies);
        self.replace_config(
            ConfigInputs {
                registry: Arc::clone(&self.config.registry),
                layout: self.config.layout.clone(),
                resources: Arc::new(resources),
                dependencies: Arc::new(dependencies),
                dependency_plan: Arc::new(dependency_plan),
                paths: Arc::new(self.build_path_index()),
                names: Arc::new(self.project_name_index()),
                sys_table: self.sys_table_record(),
                sdk_facts: Arc::clone(&self.config.sdk_facts),
                sdk_facts_digest: self.config.sdk_facts_digest.clone(),
                model_version_window: self.config.model_version_window.clone(),
            },
            retirement,
        );
        self.note_structural_change();
    }

    /// Withdraw the "surface already attempted" fact when the dependency
    /// generation moved: a new install/declaration must load
    /// its entries on the next demand instead of waiting for a project reload.
    fn note_dependency_generation(&mut self, generation: &hapx_project::config::ConfigGeneration) {
        if self.import_surface_attempted
            && self.import_surface_generation.as_ref() != Some(generation)
        {
            self.import_surface_attempted = false;
            self.import_surface_generation = None;
        }
    }

    fn refresh_resource_index_with(&mut self, retirement: &mut super::retire::RetirementPermit) {
        let dependency_plan = self.dependency_plan();
        let dependencies = dependency_plan.resource_dependencies();
        let (resources, dependencies) = self.build_resource_surface(&dependencies);
        self.replace_config(
            ConfigInputs {
                registry: Arc::clone(&self.config.registry),
                layout: self.config.layout.clone(),
                resources: Arc::new(resources),
                dependencies: Arc::new(dependencies),
                dependency_plan: Arc::new(dependency_plan),
                paths: Arc::new(self.build_path_index()),
                names: Arc::new(self.project_name_index()),
                sys_table: self.sys_table_record(),
                sdk_facts: Arc::clone(&self.config.sdk_facts),
                sdk_facts_digest: self.config.sdk_facts_digest.clone(),
                model_version_window: self.config.model_version_window.clone(),
            },
            retirement,
        );
        // The replacement is a snapshot-visible surface of its own: a query
        // that read the resource index or the name index depends on it, and the
        // revision move the caller already made named only the edited path.
        // Attributed here so such an answer cannot outlive the surface it read
        self.note_structural_change();
    }

    /// The frozen path-reference target universe the currently published
    /// inputs imply.
    ///
    /// Pure and IO-free, like [`build_resource_surface`](Self::build_resource_surface):
    /// every file and directory comes from a published input or listing — the
    /// file entries of a listing included. Nothing here opens a path, and an
    /// editor overlay contributes no target: the overlay is authoritative for a
    /// document's *text*, while a target exists because a load proved it, so
    /// opening or closing a buffer cannot change what a path resolves to.
    ///
    /// A directory whose listing a load truncated is **not** an enumerated
    /// directory: its name set is a prefix, so a name missing from it proves
    /// nothing and the field degrades to "unprovable" instead of reporting a
    /// target absent.
    ///
    /// # A frozen listing outranks a stale file input
    ///
    /// A published file input is sticky: a plain reload re-reads the
    /// directories and drops the name from the fresh listing, but the previous
    /// generation's file input is not withdrawn (the loader only withdraws the
    /// paths it probed and found gone). For a *target universe* that input is
    /// not evidence any more — the directory's own, untruncated listing is the
    /// newer and stronger observation — so a file is taken from
    /// [`Inputs::file_paths`] only when its own directory's membership is not
    /// frozen (or when the frozen listing still names it). A truncated listing
    /// proves nothing and therefore never displaces a published input.
    /// The startup profile documents the published module manifests declare.
    ///
    /// Load-time only: the text comes from the published inputs, and a module
    /// whose manifest is unpublished or does not name `module.appStartup`
    /// contributes nothing. The path is the one the vendor resolves
    /// (`<module>/src/main/resources/base/profile/<name>.json`).
    fn module_startup_profiles(&self) -> Vec<PathBuf> {
        let resource_dirs = self.module_resource_dirs();
        let mut profiles = Vec::new();
        for module in &self.project.modules {
            let path = crate::project::layout::module_manifest_path(&module.root);
            let Some(text) = self.inputs.text(&path) else {
                continue;
            };
            let Ok(manifest) = crate::project::manifest::parse_module_json5(&text, &path) else {
                continue;
            };
            let Some(name) = manifest
                .app_startup
                .as_deref()
                .and_then(startup_profile_name)
            else {
                continue;
            };
            let Some((_, directories)) =
                resource_dirs.iter().find(|(root, _)| *root == module.root)
            else {
                continue;
            };
            for directory in directories {
                profiles.push(directory.join("base/profile").join(format!("{name}.json")));
            }
        }
        profiles
    }

    /// Each module's effective target resource directories.
    ///
    /// The module build profile is read from the published inputs. A target
    /// that declares no directory uses `<module>/src/main/resources`; a module
    /// whose profile is unpublished contributes no entry, so a caller answers
    /// `Unknown` instead of inventing the default.
    fn module_resource_dirs(&self) -> Vec<(PathBuf, Vec<PathBuf>)> {
        let mut result = Vec::new();
        for module in &self.project.modules {
            let path = module.root.join("build-profile.json5");
            let Some(text) = self.inputs.text(&path) else {
                continue;
            };
            let Some(targets) = crate::project::manifest::parse_module_target_resource_dirs(&text)
            else {
                continue;
            };
            let default = module.root.join("src/main/resources");
            let mut directories: Vec<PathBuf> = Vec::new();
            if targets.is_empty() {
                directories.push(default);
            } else {
                for declared in targets {
                    if declared.is_empty() {
                        directories.push(default.clone());
                        continue;
                    }
                    for directory in declared {
                        directories.push(declared_directory(&module.root, &directory));
                    }
                }
            }
            directories.sort();
            directories.dedup();
            result.push((module.root.clone(), directories));
        }
        result
    }

    fn module_types(&self) -> Vec<(PathBuf, String)> {
        let mut types = Vec::new();
        for module in &self.project.modules {
            let path = crate::project::layout::module_manifest_path(&module.root);
            let Some(text) = self.inputs.text(&path) else {
                continue;
            };
            let Ok(manifest) = crate::project::manifest::parse_module_json5(&text, &path) else {
                continue;
            };
            if let Some(kind) = manifest.module_type {
                types.push((module.root.clone(), kind));
            }
        }
        types
    }

    fn build_path_index(&self) -> PathIndex {
        let snapshot = self.snapshot();
        let inputs = snapshot.inputs();
        let mut files: BTreeSet<PathBuf> = BTreeSet::new();
        let mut dirs: BTreeSet<PathBuf> = BTreeSet::new();
        let mut enumerated: BTreeSet<PathBuf> = BTreeSet::new();
        let mut absent: BTreeSet<PathBuf> = BTreeSet::new();
        for dir in inputs.dir_paths() {
            let dir = path_key(dir);
            dirs.insert(dir.clone());
            let Some(listing) = inputs.dir(&dir) else {
                continue;
            };
            if !listing.truncated() {
                enumerated.insert(dir);
            }
            for file in &listing.files {
                files.insert(path_key(file));
            }
            for child in &listing.dirs {
                dirs.insert(path_key(child));
            }
        }
        for file in inputs.file_paths() {
            let path = path_key(file);
            let listed_parent = path
                .parent()
                .is_some_and(|parent| enumerated.contains(parent));
            if !listed_parent {
                files.insert(path);
            }
        }
        for path in inputs.absent_file_paths().chain(inputs.absent_dir_paths()) {
            absent.insert(path_key(path));
        }
        build_path_index(&PathInputs {
            project_root: path_key(&self.project.root),
            modules: self
                .project
                .modules
                .iter()
                .map(|module| PathModule {
                    name: module.name.clone(),
                    root: path_key(&module.root),
                })
                .collect(),
            files,
            dirs,
            enumerated,
            absent,
        })
    }

    /// The frozen project-level **name** declarations the currently published
    /// configuration texts imply.
    ///
    /// Pure and IO-free, like [`build_path_index`](Self::build_path_index): every
    /// text is the one a load published for that path (the editor overlay first,
    /// exactly as a query reads it), and nothing here opens a path. A project
    /// whose `build-profile.json5` no load published therefore proves no
    /// project-level name — the index says so through
    /// [`degraded`](ProjectNameIndex::degraded) instead of guessing from a text
    /// nobody read.
    fn project_name_index(&self) -> ProjectNameIndex {
        let snapshot = self.snapshot();
        let profile_at = |dir: &PathBuf| -> Option<NameDocument> {
            let path = path_key(&dir.join("build-profile.json5"));
            let text = snapshot.text_for_path(&path)?;
            Some(NameDocument {
                path,
                text: text.to_string(),
            })
        };
        let modules: Vec<NameModule> = self
            .project
            .modules
            .iter()
            .map(|module| NameModule {
                name: module.name.clone(),
                root: path_key(&module.root),
            })
            .collect();
        let mut module_profiles = Vec::new();
        for module in &self.project.modules {
            if let Some(profile) = profile_at(&module.root) {
                module_profiles.push(profile);
            }
        }
        build_name_index(&NameInputs {
            project_profile: profile_at(&self.project.root),
            modules,
            module_profiles,
            limits: NameLimits::default(),
        })
    }

    /// The resource index **and** the declared dependency map the currently
    /// published inputs imply.
    ///
    /// Pure and IO-free: every file path comes from a published directory
    /// listing and every element/profile text from a published input (the
    /// editor overlay first), so this never reads the filesystem. A binary
    /// media file is present with an empty text — the index needs its
    /// **existence**, not its bytes.
    ///
    /// The declared dependency map is re-derived here rather than cached: it is
    /// a pure function of the project's manifests and the published package
    /// listings, and the roots it names are exactly the roots the index needs.
    /// Caching it would let a project whose `oh_modules` layout changed leave a
    /// dependency's resources unindexed until the next full load.
    ///
    /// The two travel **together**: they are published as one atomic
    /// `ConfigInputs` replacement, because a
    /// [`ResourceVisibility`](crate::resources::ResourceVisibility) answer is
    /// only as honest as the pair — an index without the edges that produced it
    /// would claim completeness over a dependency graph a query was never shown.
    fn build_resource_surface(
        &self,
        dependencies: &ResourceDependencies,
    ) -> (ResourceIndex, ResourceDependencies) {
        let snapshot = self.snapshot();
        let plan = self.product_plan();
        let (roots, degraded) = resource_roots(&snapshot, dependencies, &plan);
        let mut files: BTreeMap<PathBuf, Arc<str>> = BTreeMap::new();
        let mut directories: BTreeSet<PathBuf> = BTreeSet::new();
        for root in &roots {
            for dir in snapshot.inputs().dir_paths() {
                if dir != &root.dir && !is_below(dir, &root.dir) {
                    continue;
                }
                directories.insert(dir.clone());
                let Some(listing) = snapshot.inputs().dir(dir) else {
                    continue;
                };
                for file in &listing.files {
                    let path = path_key(file);
                    let text = snapshot
                        .text_for_path(&path)
                        .unwrap_or_else(|| Arc::from(""));
                    files.insert(path, text);
                }
            }
        }
        (
            build_index(
                &ResourceInputs {
                    roots,
                    files,
                    directories,
                    degraded,
                    // The trusted SDK table the last load read.
                    // `None` is the honest `Missing` state — a machine without
                    // an SDK (or without a table this adapter verified) never
                    // claims every system resource is absent; a table with
                    // reasons is `Partial`. Both are read by the same queries
                    // `resources::sys_raw` already ships.
                    sys: self.sys_table.as_ref().and_then(|load| load.inputs.clone()),
                },
                &ResourceLimits::default(),
            ),
            dependencies.clone(),
        )
    }

    /// This host's cross-request parse cache: measurement accessors only
    /// (`len`, `resident_bytes`, `evictions`, `holds_path`).
    pub fn parse_cache(&self) -> &Arc<ParseCache> {
        &self.parse_cache
    }

    /// The session's incremental-reparse counters: how many reparses after an
    /// edit reused the previous tree's subtrees, and how many fell back to a
    /// whole-file parse, with the reason for each (see
    /// [`crate::syntax::incremental::FallbackReason`]).
    ///
    /// The same numbers every snapshot of this host reports through
    /// [`AnalysisSnapshot::incremental_reparse_stats`]; measurement only.
    pub fn incremental_reparse_stats(&self) -> ReparseStats {
        self.incremental_counters.stats()
    }

    /// The workspace index of this host's **current** revision, built on first
    /// request and reused until the revision moves (roadmap
    /// `R3-WORKSPACE-INDEX`, first slice).
    ///
    /// # Rebuild policy, stated plainly
    ///
    /// This slice rebuilds the **whole** index once per revision: there is no
    /// incremental update and no per-file reuse. The index makes *repeat*
    /// lookups on one revision cheap — one build answers every later query —
    /// not an edit cheap. A body-only edit that moves no import still costs
    /// one full rebuild; incremental rebuilds are a registered residual
    /// (`R2-RENAME-INDEX-FIRST` and later slices), not an implied promise.
    ///
    /// # Cache key
    ///
    /// The index is keyed by [`revision`](Self::revision), which every
    /// mutating entry point moves when it changes anything a snapshot can see
    /// (inputs, documents, project, SDK, source roots, and the completeness
    /// claim a load records — a claim that moves moves the revision, see the
    /// module docs). A revision therefore cannot serve an index built over
    /// different content, and the first call after a change rebuilds — a stale
    /// index is never answered, including a stale fail-closed *verdict*.
    /// Measured by `tests/project/workspace_index.rs`: N repeated lookups on one
    /// revision build once, an unrelated edit rebuilds once and the answer
    /// moves with it, and a re-read that fails for one target rebuilds with
    /// `coverage.complete` following the host's new claim.
    ///
    /// # Cost and lifetime
    ///
    /// The build loads every file in the snapshot's file table through one
    /// [`crate::analysis::module_graph::ModuleGraph`]; after a
    /// [`preload_project`](Self::preload_project) it performs no provider read
    /// at all (the frozen inputs answer every parse and every resolution
    /// probe). The index retains only paths, spellings and spans, so the
    /// cached index of the previous revision is cheap to keep until the next
    /// build replaces it. The graph's own memory — documents, ItemTrees,
    /// scopes, DefMaps — does **not** survive the build.
    pub fn workspace_index(&mut self) -> Arc<WorkspaceIndex> {
        if let Some(index) = &self.workspace_index
            && self.workspace_index_revision == Some(self.revision)
        {
            return index.clone();
        }
        let index = Arc::new(WorkspaceIndex::build(&self.snapshot()));
        self.workspace_index = Some(index.clone());
        self.workspace_index_revision = Some(self.revision);
        self.workspace_index_builds += 1;
        index
    }

    /// How many times this host has built a workspace index: measurement state
    /// for rebuild evidence, never read by an answer.
    pub fn workspace_index_builds(&self) -> usize {
        self.workspace_index_builds
    }

    /// The workspace index cached for the host's **current** revision, if one is
    /// held — or `None` when no build has run for it.
    ///
    /// The counterpart of [`workspace_index`](Self::workspace_index) for
    /// measurement: it never builds one. Reading a metric must not run a query
    /// and a workspace index build is a whole-snapshot
    /// module-graph pass, so a snapshot asks only whether one is already
    /// cached. `None` is reported as an unavailable metric, never as a zero.
    pub fn cached_workspace_index_stats(&self) -> Option<WorkspaceIndexStats> {
        match &self.workspace_index {
            Some(index) if self.workspace_index_revision == Some(self.revision) => {
                Some(index.stats())
            }
            _ => None,
        }
    }

    /// This host's URI interner, for the runtime metrics contract's VFS reading
    /// The accessor is measurement-only; nothing on the answer
    /// path reads the interner through it.
    pub fn vfs(&self) -> &Vfs {
        &self.vfs
    }

    /// The live public-surface generation's counters: the session's
    /// catalog builds, module/SDK assemblies, rows visited, entries
    /// materialised, candidate queries, cache hits/misses and
    /// exact/fallback/targeted rebuilds.
    ///
    /// A plain `Copy` reading from atomics: it does not take the cell's
    /// generation lock, builds nothing, and never changes an answer. These are
    /// request-level deterministic counts ('s report consumes them), not
    /// sampler metrics.
    pub fn surface_counters(&self) -> crate::analysis::imports::SurfaceCounters {
        self.surface_cell.counters()
    }

    /// One point-in-time reading of this host for the runtime metrics contract
    ///
    /// It reads only state the host already keeps: the revision, the open
    /// documents map (one pass over the documents the client has open, summing
    /// their text lengths — no query, no IO, no cache fill), three counters, and
    /// the cached workspace index when one is held. It cannot change an answer,
    /// build an index, or load anything.
    /// Install the session trace tap for host retirement stages.
    #[cfg(debug_assertions)]
    pub(crate) fn set_retire_tap(&mut self, tap: crate::trace::Tap) {
        self.retired_generations.set_tap(tap);
    }

    /// Wait until every generation retired before this call has been dropped.
    ///
    /// Test/shutdown barrier over [`RetiredGenerations::quiesce`]: an offload
    /// path is asynchronous, so a test must not assert on the absence of an
    /// old `Arc` before the dropper ran.
    pub fn quiesce_retired_generations(&self, timeout: std::time::Duration) -> bool {
        self.retired_generations.quiesce(timeout)
    }

    /// Deterministic admission, occupancy and completion counters for retired
    /// generation reclamation.
    pub fn retired_generation_stats(&self) -> RetiredGenerationStats {
        let stats = self.retired_generations.stats();
        RetiredGenerationStats {
            retired: stats.retired,
            dropped: stats.dropped,
            panics: stats.panics,
            rejected_saturated: stats.rejected_saturated,
            rejected_unavailable: stats.rejected_unavailable,
            queued: stats.queued,
            reserved: stats.reserved,
            resident_values_peak: stats.resident_values_peak,
            running_peak: stats.running_peak,
            threads: stats.threads,
        }
    }

    /// Compact compatibility reading: `(retired, dropped, rejected_saturated,
    /// panics, rejected_unavailable)`.
    pub fn retired_generation_counts(&self) -> (u64, u64, u64, u64, u64) {
        let stats = self.retired_generation_stats();
        (
            stats.retired,
            stats.dropped,
            stats.rejected_saturated,
            stats.panics,
            stats.rejected_unavailable,
        )
    }

    /// The latest internal generation publication refused for reclamation
    /// admission. A successful publication clears it.
    pub fn last_retirement_refusal(&self) -> Option<GenerationPublishError> {
        self.last_retirement_refusal
    }

    fn reserve_retirements(
        &mut self,
        count: usize,
    ) -> Result<super::retire::RetirementPermit, GenerationPublishError> {
        match self.retired_generations.try_reserve(count) {
            Ok(permit) => Ok(permit),
            Err(super::retire::AdmissionError::Saturated) => {
                let error = GenerationPublishError::RetirementSaturated;
                self.last_retirement_refusal = Some(error);
                Err(error)
            }
            Err(super::retire::AdmissionError::Unavailable) => {
                let error = GenerationPublishError::RetirementUnavailable;
                self.last_retirement_refusal = Some(error);
                Err(error)
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn saturate_retirement_for_test(&self) -> std::sync::mpsc::Sender<()> {
        struct BlockingDrop {
            started: Option<std::sync::mpsc::Sender<()>>,
            release: std::sync::mpsc::Receiver<()>,
        }
        impl Drop for BlockingDrop {
            fn drop(&mut self) {
                if let Some(started) = self.started.take() {
                    let _ = started.send(());
                }
                let _ = self.release.recv();
            }
        }

        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let mut active = self
            .retired_generations
            .try_reserve(1)
            .expect("the test blocks the resident dropper");
        active.retire(BlockingDrop {
            started: Some(started_tx),
            release: release_rx,
        });
        started_rx
            .recv()
            .expect("the resident dropper starts the blocking value");

        let stats = self.retired_generations.stats();
        let remaining = super::retire::RETIRE_QUEUE.saturating_sub(stats.queued + stats.reserved);
        let mut queue = self
            .retired_generations
            .try_reserve(remaining)
            .expect("the test fills every remaining queue slot");
        for _ in 0..remaining {
            queue.retire(Arc::new(()));
        }
        release_tx
    }

    fn note_publication_success(&mut self) {
        self.last_retirement_refusal = None;
    }

    /// Check capacity before production loads an SDK for a detached project.
    pub fn preflight_sdk_capacity(&mut self) -> Result<(), GenerationPublishError> {
        self.preflight_retirement_capacity(2)
    }

    /// Check capacity for one watcher batch's complete publication.
    ///
    /// The batch can replace the SDK, then the project and configuration. Six
    /// slots cover that upper bound. The reservation is released immediately:
    /// the state owner performs both reserved publications before any other
    /// publisher can occupy the released slots.
    pub fn preflight_watched_batch(&mut self) -> Result<(), GenerationPublishError> {
        self.preflight_retirement_capacity(6)
    }

    fn preflight_retirement_capacity(
        &mut self,
        count: usize,
    ) -> Result<(), GenerationPublishError> {
        let permit = self.reserve_retirements(count)?;
        drop(permit);
        Ok(())
    }

    fn project_and_sdk_retirement_slots(
        &self,
        project: &Arc<ProjectModel>,
        sdk: &Arc<SdkModel>,
    ) -> usize {
        let sdk_moves = self.sdk != *sdk;
        let project_moves = self.project != *project;
        usize::from(sdk_moves)
            + usize::from(project_moves) * 3
            + usize::from(self.sys_table.is_some())
    }

    pub fn metrics_stats(&self) -> HostMetricsStats {
        let open_document_text_bytes = self
            .documents
            .values()
            .map(|state| state.doc.text().len())
            .sum();
        HostMetricsStats {
            revision: self.revision,
            open_documents: self.documents.len(),
            open_document_text_bytes,
            workspace_index_builds: self.workspace_index_builds,
            published_inputs_builds: self.published_inputs_builds.get(),
            export_catalog_builds: self.surface_counters().catalog_builds,
            path_index_builds: self.path_index_builds.load(Ordering::Relaxed),
            workspace_index: self.cached_workspace_index_stats(),
            reparse: self.incremental_counters.stats(),
        }
    }

    /// One reading of the host's published-inputs snapshot for the lifecycle
    /// contract.
    ///
    /// `None` when no published-inputs view is held for the current revision.
    /// When one is, every field is the **host's semantic cache's** own state
    /// read
    /// through [`AnalysisSnapshot::lowering_stats`]; the `cache_external_*`
    /// pair walks the cache's entries (O(entries), no allocation), which is why
    /// the metrics contract reads this only at the detailed level and deeper.
    ///
    /// Measurement only: it borrows the published-inputs cell (the host is
    /// single-threaded, and this never runs while a rebuild holds it), reads no
    /// query and changes no answer.
    pub fn snapshot_pin_stats(&self) -> Option<SnapshotPinStats> {
        self.published_inputs
            .borrow()
            .as_ref()
            .map(|(_, snapshot)| snapshot.lowering_stats())
    }

    /// Run the one import-surface preparation this project state gets: publish
    /// the anchored document's not-yet-published import targets (so a specifier
    /// the user has *just typed* resolves), and publish every SDK package entry
    /// the SDK model indexes together with the closure its re-exports need (so
    /// the catalog can index the kit/`@ohos.*` surface at all).
    ///
    /// This is the host half of the import features' read boundary: the
    /// catalog query itself never reads, and a request whose inputs are already
    /// published pays nothing.
    ///
    /// # This is the synchronous entry point, not the session's
    ///
    /// Production never calls this: the state owner demands the import surface
    /// through [`import_surface_seeds`](Self::import_surface_seeds) and runs the
    /// load on a [`BackgroundBuild`](crate::analysis::build::BackgroundBuild)
    /// precisely because running it here would hold the message
    /// loop inside a provider read. It is kept — and registered in
    /// `tests/architecture/api_ledger.rs`'s detector-blind table, because the
    /// identifier it shares with `ServerState::prepare_import_surface` hides it
    /// from the scan — as the synchronous driver the hermetic
    /// import tests use (`tests/features/completion.rs`,
    /// `tests/resolution/import_candidate_ranking.rs`,
    /// `tests/process/real_sdk_e2e.rs`).
    ///
    /// The two paths record the anchor bound at *different* moments — this one
    /// at the revision the call runs at, the background one at publication —
    /// which is documented once, on
    /// [`import_anchor_revision`](Self::import_surface_seeds)'s own field.
    ///
    /// # The two gates, and why they differ
    ///
    /// The **anchor** top-up runs at most once per revision: an edit can
    /// introduce a specifier nothing has published, and the query that follows
    /// must be able to resolve it. The read is scoped to the pending targets
    /// themselves — a document whose imports are all published reads nothing.
    ///
    /// The **SDK surface** runs at most once per project state, not per
    /// revision: what it publishes is ordinary input state that survives an
    /// edit, so keying it on the revision would re-walk the whole SDK on every
    /// keystroke. [`set_project`](Self::set_project) and
    /// [`set_sdk`](Self::set_sdk) reset it, which is exactly when the SDK's
    /// package set can have changed.
    ///
    /// # Bounds
    ///
    /// Both loads go through the same [`LoadBudget`] and the same atomic
    /// [`apply`](Self::apply) every other load uses; whatever the budget
    /// refuses stays unpublished and is reported by the catalog's coverage
    /// ledger, which the feature layer projects into
    /// `CompletionList.isIncomplete`.
    pub fn prepare_import_surface(&mut self, anchor: &Path) -> ImportSurfaceAttempt {
        let pending = if self.import_anchor_revision == Some(self.revision) {
            Vec::new()
        } else {
            self.unpublished_import_targets(anchor)
        };
        let sdk_surface = !self.import_surface_attempted && self.has_import_surface_to_load();
        if pending.is_empty() && !sdk_surface {
            return ImportSurfaceAttempt::NothingToDo;
        }
        let retirement = if sdk_surface {
            match self.reserve_retirements(1) {
                Ok(retirement) => Some(retirement),
                Err(error) => {
                    self.record_import_surface_refusal();
                    return ImportSurfaceAttempt::Refused(error);
                }
            }
        } else {
            None
        };
        let mut loaded = false;
        if !pending.is_empty() {
            self.load_reachable(&pending);
            self.import_anchor_revision = Some(self.revision);
            loaded = true;
        }
        if let Some(retirement) = retirement {
            match self.load_import_surface_with(retirement) {
                Ok(_) => loaded = true,
                Err(error) => return ImportSurfaceAttempt::Refused(error),
            }
        }
        debug_assert!(loaded, "an admitted import-surface attempt did work");
        ImportSurfaceAttempt::Loaded
    }

    /// Whether a whole-project preparation is still owed at the current
    /// revision.
    ///
    /// This is [`prepare_project_answer`](Self::prepare_project_answer)'s two
    /// cheap early returns, exposed so the state owner can decide *before* any
    /// IO whether a background build has anything to prove: a table that is
    /// already complete needs nothing, and a revision whose one attempt already
    /// ran must not run another (the bound that keeps a budget-truncated project
    /// from being re-walked once per request). `false` means "answer from what
    /// is published"; the capability's own completeness gate then decides
    /// between an answer and its honest refusal.
    #[must_use]
    pub fn project_preparation_owed(&self) -> bool {
        !(self.input_completeness.is_complete()
            || self.project_answer_attempt_revision == Some(self.revision))
    }

    /// The seeds an import-surface build would gather for `anchor`, or `None`
    /// when the host already holds everything it would read.
    ///
    /// [`prepare_import_surface`](Self::prepare_import_surface)'s two gates,
    /// separated from the load itself so the state owner can answer "nothing is
    /// owed" without touching the provider — which is what keeps the hot path
    /// (an anchor whose imports are all published, a project whose SDK surface
    /// is already loaded) a pure query.
    ///
    /// Read-only: the anchor bound is **recorded at publication**, not here, so
    /// a demand that parks and is discarded has not spent it. The bound itself
    /// — one anchored top-up per revision, not per anchor — is documented on
    /// the `import_anchor_revision` field.
    #[must_use]
    pub fn import_surface_seeds(&self, anchor: &Path) -> Option<Vec<PathBuf>> {
        let pending = if self.import_anchor_revision == Some(self.revision) {
            Vec::new()
        } else {
            self.unpublished_import_targets(anchor)
        };
        let sdk_surface = !self.import_surface_attempted && self.has_import_surface_to_load();
        if pending.is_empty() && !sdk_surface {
            return None;
        }
        Some(pending)
    }

    /// Whether the SDK/package import surface has already been attempted for
    /// this project state: the half of
    /// [`import_surface_seeds`](Self::import_surface_seeds) that survives an
    /// edit, because what it publishes is ordinary input state.
    #[must_use]
    pub fn import_surface_attempted(&self) -> bool {
        self.import_surface_attempted
    }

    /// Capture a background build plan for `kind`, anchored at `seeds`
    ///
    /// Reserves the reclamation capacity the eventual publication needs.
    /// Admission refusal happens before any provider read or thread spawn.
    /// After admission, capture performs no provider read and publishes
    /// nothing.
    /// Every input the worker needs is an `Arc` shared with this host — the
    /// provider, the project and SDK models, the input store and the overlay
    /// view — and the plan records [`DependencyEpochs::now`] so a publication
    /// can tell what the state owner has moved since.
    ///
    /// [`DependencyEpochs::now`]: crate::analysis::dependencies::DependencyEpochs::now
    pub fn background_build_plan(
        &mut self,
        kind: BuildKind,
        seeds: Vec<PathBuf>,
    ) -> Result<BuildPlan, GenerationPublishError> {
        let slots = match kind {
            BuildKind::Project => 2,
            BuildKind::ImportSurface | BuildKind::StartupImportSurface => 1,
        };
        let retirement = match self.reserve_retirements(slots) {
            Ok(retirement) => retirement,
            Err(error) => {
                match kind {
                    BuildKind::Project => {
                        self.project_answer_attempt_revision = Some(self.revision);
                    }
                    BuildKind::ImportSurface | BuildKind::StartupImportSurface => {
                        self.record_import_surface_refusal();
                    }
                }
                return Err(error);
            }
        };
        let snapshot = self.snapshot();
        let documents: Arc<dyn crate::base_db::InputView + Send + Sync> =
            Arc::new(OverlayDocuments::from_snapshot(&snapshot));
        let inputs = BuildInputs::new(
            Arc::clone(&self.loader_io),
            Arc::clone(&self.project),
            Arc::clone(&self.sdk),
            documents,
            Arc::clone(&self.inputs),
            self.load_budget,
            self.step_budget,
        );
        let open: Vec<PathBuf> = self
            .documents
            .values()
            .filter_map(|state| uri_to_path(state.doc.uri()))
            .collect();
        Ok(BuildPlan::new(
            inputs,
            kind,
            seeds,
            open,
            self.dependency_epochs.now(),
            retirement,
        ))
    }

    /// Publish a finished background build — or discard it as stale
    ///
    /// This is the state owner's half of the split: the worker did the IO, and
    /// the transaction it produced is applied here, in one atomic publication
    /// step, exactly like every other load.
    ///
    /// Three staleness rules run first, and all of them are about not
    /// publishing over knowledge the state owner gained while the build ran:
    ///
    /// * the plan's **project and SDK models** are compared by identity — a
    ///   replacement during the build makes the whole plan meaningless, so the
    ///   outcome is discarded and the caller answers the requests that waited on
    ///   it honestly;
    /// * a **structural move** — a revision whose cause the state
    ///   owner could not attribute to a path: a replaced configuration surface,
    ///   the re-derived resource and name indexes a watcher batch installs, a
    ///   project or SDK replacement that left both `Arc` identities above
    ///   unchanged — stales *every* read the plan recorded at once, so the whole
    ///   outcome is discarded. This is the same rule
    ///   [`DependencyLog::verdict`](crate::analysis::dependencies::DependencyLog::verdict)
    ///   applies to a request's read set, moved to where a build's staleness is
    ///   decided: enumerating the trigger points and arguing that each one also
    ///   moves a path is exactly the argument that stops being true when a new
    ///   trigger appears;
    /// * every change's **path** is compared against the dependency epoch the
    ///   plan was taken at — a path the state owner has moved since (an overlay
    ///   edit, a watcher-applied disk change, another publication) keeps its
    ///   newer value and the stale entry is dropped. That is the rule that keeps
    ///   an old overlay from being written back over a new one.
    pub fn publish_background_build(&mut self, outcome: BuildOutcome) -> BuildPublication {
        if !Arc::ptr_eq(&self.project, &outcome.project) {
            return BuildPublication::Discarded {
                reason: "the project model was replaced while the build ran",
            };
        }
        if !Arc::ptr_eq(&self.sdk, &outcome.sdk) {
            return BuildPublication::Discarded {
                reason: "the SDK model was replaced while the build ran",
            };
        }
        if self.dependency_epochs.structural_epoch() > outcome.base_epoch {
            return BuildPublication::Discarded {
                reason: "a configuration, project or SDK input moved while the build ran",
            };
        }
        let BuildOutcome {
            kind,
            transaction,
            result,
            base_epoch,
            retirement,
            ..
        } = outcome;
        let before = self.revision;
        let (targets, report, dropped) = match result {
            BuildResult::Project(load) => {
                let generation = earned_load_generation(&load);
                let carried = (Some(load.targets.clone()), load.report.clone());
                let dropped = match self.try_publish_project_load_with(
                    transaction,
                    &load,
                    generation,
                    base_epoch,
                    retirement,
                ) {
                    Ok(dropped) => dropped,
                    Err(error) => {
                        self.project_answer_attempt_revision = Some(self.revision);
                        return BuildPublication::Refused(error);
                    }
                };
                // The completed background attempt is this revision's one
                // attempt, exactly as the synchronous shape recorded: a later
                // request at this revision reads nothing and answers from what
                // this build published.
                self.project_answer_attempt_revision = Some(self.revision);
                (carried.0, carried.1, dropped)
            }
            BuildResult::ImportSurface(report) => {
                let mut retirement = retirement;
                // An import-surface build publishes SDK/package inputs and no
                // completeness claim: keep the same path-level staleness rule
                // the project publication applies.
                let (transaction, dropped) = self.retain_unmoved(transaction, base_epoch);
                // No completeness claim and **no target enumeration**: what an
                // import-surface load adds is SDK and dependency inputs. `None`
                // tells the caller to keep the enumeration it holds; a project
                // build that enumerated nothing says so with `Some(vec![])`
                // instead, which replaces it.
                self.publish_observation(transaction, None, self.load_generation);
                // An import-surface build publishes package entries and their
                // listings: the frozen dependency plan is re-derived here, on
                // the state owner, after the publication and never inside it
                self.publishing(|host| host.refresh_dependency_surface_with(&mut retirement));
                // Both once-per bounds are taken **here**, at publication: the
                // anchors this build published are no longer pending, and a
                // later request at this revision has nothing left to top up.
                if kind != BuildKind::StartupImportSurface {
                    self.import_anchor_revision = Some(self.revision);
                }
                self.import_surface_attempted = true;
                self.import_surface_generation = Some(self.dependency_plan().generation().clone());
                (None, report, dropped)
            }
        };
        BuildPublication::Published {
            moved: self.revision != before,
            dropped,
            targets,
            report,
        }
    }

    /// Drop every change whose path the state owner has moved since `base`, and
    /// say how many were dropped.
    fn retain_unmoved(
        &self,
        transaction: InputTransaction,
        base: Epoch,
    ) -> (InputTransaction, usize) {
        let epochs = self.dependency_epochs();
        let mut kept = InputTransaction::new();
        let mut dropped = 0usize;
        for change in transaction.changes() {
            let path: &Path = match change {
                InputChange::SetFile { path, .. }
                | InputChange::SetFileText { path, .. }
                | InputChange::SetDir { path, .. }
                | InputChange::SetAbsentFile { path }
                | InputChange::SetAbsentDir { path }
                | InputChange::SetDeclaredLanguage { path, .. } => path,
            };
            if epochs.path_epoch(path) > base {
                dropped += 1;
                continue;
            }
            match change {
                InputChange::SetFile {
                    path,
                    text,
                    source_root,
                    language,
                } => {
                    kept.set_file(path.clone(), text.clone(), *source_root, *language);
                }
                InputChange::SetFileText {
                    path,
                    text,
                    source_root,
                    language,
                } => {
                    kept.set_file_text(path.clone(), text.clone(), *source_root, *language);
                }
                InputChange::SetDir { path, listing } => {
                    kept.set_dir(path.clone(), listing.clone());
                }
                InputChange::SetAbsentFile { path } => {
                    kept.set_absent_file(path.clone());
                }
                InputChange::SetAbsentDir { path } => {
                    kept.set_absent_dir(path.clone());
                }
                InputChange::SetDeclaredLanguage { path, language } => {
                    kept.declare_language(path.clone(), *language);
                }
            }
        }
        (kept, dropped)
    }

    /// The import targets of `path` the frozen inputs do not publish yet.
    ///
    /// Read-free: the document's own imports are resolved against the current
    /// inputs through the query-phase module graph, and a target whose text is
    /// already published is not pending. A specifier the ladder cannot resolve
    /// at all contributes nothing — there is no file to read.
    pub fn unpublished_import_targets(&self, path: &Path) -> Vec<PathBuf> {
        let snapshot = self.snapshot();
        let graph = ModuleGraph::new(&snapshot);
        let Some(file) = graph.load(&path_key(path)) else {
            return Vec::new();
        };
        let mut pending: BTreeSet<PathBuf> = BTreeSet::new();
        for binding in &file.tree.imports {
            let Some(target) = graph.resolve_specifier(
                &file,
                &binding.specifier,
                crate::text::TextRange::empty(0u32.into()),
            ) else {
                continue;
            };
            if snapshot.text_for_path(&target).is_none() {
                pending.insert(target);
            }
        }
        pending.into_iter().collect()
    }

    /// Whether this project has an import surface a load could publish: an SDK
    /// that indexes at least one package, or a module with an `oh_modules`
    /// root.
    ///
    /// Read-free and deliberately conservative: it decides whether the one
    /// per-project-state surface load is worth running at all. A project with
    /// neither has nothing to index, so no read is made.
    pub fn has_import_surface_to_load(&self) -> bool {
        if !self.sdk.packages().is_empty() {
            return true;
        }
        // A root that appeared (or vanished) after discovery is observed by the
        // **published listings**, not by the discovered model's historical
        // `oh_modules_roots` probe: an install after startup
        // publishes its listing, and the stale model vector alone would keep
        // the whole surface from ever loading. All checks are read-free.
        let project_oh_modules = self.project.root.join("oh_modules");
        if self.inputs.dir(&project_oh_modules).is_some() {
            return true;
        }
        if self.project.modules.iter().any(|module| {
            !module.oh_modules_roots.is_empty()
                || self.inputs.dir(&module.root.join("oh_modules")).is_some()
                // A module that declares any package may have an install the
                // discovery-time probe never saw: attempt the surface rather
                // than deadlock on the stale model vector.
                || !module.dependencies.is_empty()
        }) {
            return true;
        }
        // The project-root manifest is a declaration source of its own; when a
        // load published it, root-declared packages may need entries.
        if self
            .inputs
            .text(&self.project.root.join("oh-package.json5"))
            .is_some()
        {
            return true;
        }
        // A plan built from a previous publication already states the installed
        // roots; use it as the last read-free witness.
        let plan = &self.config.dependency_plan;
        plan.module_names().any(|module| {
            plan.packages().for_module(module).is_some_and(|packages| {
                !packages.roots().is_empty() || packages.entities().next().is_some()
            })
        })
    }

    /// Run [`ProjectLoader::load_import_surface`] through this host's provider
    /// and publish the whole batch in one transaction.
    ///
    /// The publication carries **no completeness claim**: what it adds is SDK
    /// and dependency inputs, not project check targets, so the last project
    /// enumeration's claim stays exactly as it was.
    ///
    /// [`ProjectLoader::load_import_surface`]: super::loader::ProjectLoader::load_import_surface
    pub fn load_import_surface(&mut self) -> Result<LoadReport, GenerationPublishError> {
        let retirement = match self.reserve_retirements(1) {
            Ok(retirement) => retirement,
            Err(error) => {
                self.record_import_surface_refusal();
                return Err(error);
            }
        };
        self.load_import_surface_with(retirement)
    }

    fn record_import_surface_refusal(&mut self) {
        self.import_anchor_revision = Some(self.revision);
        self.import_surface_attempted = true;
        self.import_surface_generation = Some(self.dependency_plan().generation().clone());
    }

    fn load_import_surface_with(
        &mut self,
        mut retirement: super::retire::RetirementPermit,
    ) -> Result<LoadReport, GenerationPublishError> {
        let (transaction, report) = {
            let snapshot = self.snapshot();
            let mut loader = ProjectLoader::new(self.loader_io.as_ref(), &self.project, &self.sdk)
                .with_owned_documents(Arc::new(OverlayDocuments::from_snapshot(&snapshot)))
                .with_declarations(&self.inputs)
                .with_budget(self.load_budget);
            let report = loader.load_import_surface();
            (loader.transaction(), report)
        };
        self.publish_observation(transaction, None, self.load_generation);
        // The surface read manifests and listings, so the frozen plan must be
        // re-derived from the inputs this load just published (-F,
        // a query after the load must see the new declared surface and
        // the new install layout without a provider read.
        self.refresh_dependency_surface_with(&mut retirement);
        self.import_surface_attempted = true;
        self.import_surface_generation = Some(self.dependency_plan().generation().clone());
        self.note_publication_success();
        Ok(report)
    }

    /// The read budget every load of this host uses.
    pub fn load_budget(&self) -> LoadBudget {
        self.load_budget
    }

    /// How complete the project input database is, as of the last project
    /// preload (roadmap R1). See [`InputCompleteness`].
    ///
    /// The value is a claim about the last project **observation**: it stops
    /// being claimed when an applied transaction contradicts the enumeration
    /// (see the module docs and [`apply`](Self::apply)). A withdrawn claim
    /// reads [`InputCompleteness::default`], which is not complete.
    pub fn input_completeness(&self) -> InputCompleteness {
        self.input_completeness
    }

    /// [`InputCompleteness::is_complete`] for this host: whether the published
    /// inputs are the whole project's check targets.
    ///
    /// See [`input_completeness`](Self::input_completeness) for when this stops
    /// being claimed; callers that make a whole-project decision (rename,
    /// workspace-wide references) must fail closed on `false`.
    pub fn project_inputs_complete(&self) -> bool {
        self.input_completeness.is_complete()
    }

    /// [`InputCompleteness::sdk_ambient_complete`] for this host: the last
    /// load's ambient bootstrap published everything it should, and the SDK
    /// model the host carries observed its ambient declaration surface
    /// completely.
    ///
    /// See
    /// [`AnalysisSnapshot::sdk_ambient_complete`](crate::analysis::snapshot::AnalysisSnapshot::sdk_ambient_complete)
    /// for why the two observations are separate from
    /// [`project_inputs_complete`](Self::project_inputs_complete).
    pub fn sdk_ambient_complete(&self) -> bool {
        self.input_completeness.sdk_ambient_complete() && self.sdk.ambient_index().is_complete()
    }

    /// [`InputCompleteness::dynamic_imports_complete`] for this host: the last
    /// load established a published target for every expression-position
    /// dynamic import it saw.
    ///
    /// See
    /// [`AnalysisSnapshot::dynamic_imports_complete`](crate::analysis::snapshot::AnalysisSnapshot::dynamic_imports_complete)
    /// for why this is a separate axis from
    /// [`project_inputs_complete`](Self::project_inputs_complete).
    pub fn dynamic_imports_complete(&self) -> bool {
        self.input_completeness.dynamic_imports_complete()
    }

    /// The provider this host loads through.
    pub fn loader_io(&self) -> &Arc<dyn LoaderIo> {
        &self.loader_io
    }

    /// The traceable source record of every SDK system-resource table the last
    /// load published.
    ///
    /// One entry per verified table: the exact absolute file, the plan's
    /// relative spelling, the SDK's stable identity and API level, the verified
    /// SHA-256, and the adapter/licensing tokens. A load that published nothing
    /// answers an empty slice; the reasons live in the published
    /// [`SysResourceInputs`](crate::resources::SysResourceInputs) and in the
    /// load's warnings. This is the record an operator reads to answer "which
    /// SDK file produced this `sys.*` answer", and the one a test pins against a
    /// fixture's bytes.
    pub fn sys_table_sources(&self) -> &[crate::resources::sys_table::SysTableSource] {
        // Read the **published** record, not the load-in-progress cell: a
        // snapshot still serving the previous generation keeps answering from
        // the table that generation published, and this accessor must describe
        // the same surface a query sees.
        self.config.sys_table.sources.as_slice()
    }

    /// The inputs published so far (not including open documents).
    pub fn inputs(&self) -> &Inputs {
        &self.inputs
    }

    /// Apply a loader transaction atomically: every file and directory in the
    /// batch becomes visible to the next snapshot, or none does.
    ///
    /// Files are interned (stable [`FileId`]) and bound to their source root
    /// here, so the text, revision, root and derived `ParseConfig` of a closed
    /// file enter the database together. Only inputs whose content actually
    /// changed get a new revision.
    ///
    /// The rebinding runs first, the input store second, and both are host
    /// state: [`revision`](Self::revision) moves when *either* did. The
    /// returned [`InputDelta`] describes the store alone, so a transaction
    /// whose text is unchanged reports an empty delta even when it rebound a
    /// file to another source root — and that rebinding moves the host
    /// revision, because a snapshot pair sharing one revision must not
    /// disagree about a file's parse config.
    ///
    /// None can fail or be observed half-done: `apply` takes `&mut
    /// self`, and a snapshot is only captured after it returns.
    ///
    /// The step runs inside the host's commit record
    /// ([`publishing`](Self::publishing)), so a caller that unwound out of here
    /// can ask [`publication_state`](Self::publication_state) whether this
    /// transaction committed. It has not: the record is cleared only on a return.
    ///
    /// The completeness claim is host state like the root bindings: a
    /// transaction that contradicts the last project enumeration withdraws it
    /// ([`revoke_contradicted_completeness`](Self::revoke_contradicted_completeness)),
    /// and that withdrawal — like a rebinding — moves [`revision`](Self::revision),
    /// because two snapshots sharing one revision must not disagree about
    /// whether a whole-project answer may be trusted.
    pub fn apply(&mut self, transaction: InputTransaction) -> InputDelta {
        let delta = if transaction.is_empty() {
            InputDelta::default()
        } else {
            self.publishing(|host| host.apply_committed(transaction, None))
        };
        // Measurement state for publication report: the work this
        // publication did, kept where a caller that does not thread the delta
        // (a save, a watched-file flush) can read it.
        self.last_publish_work.set(delta.store_work);
        delta
    }

    /// The copy-on-write work the **last** publication performed on the input
    /// store and the URI interner.
    ///
    /// Measurement state, never read by an answer: how many shards were
    /// duplicated because an older generation still held them, and how many
    /// metadata entries those shards held. A publication the caller drives
    /// through [`apply`](Self::apply) can also read it from the returned
    /// [`InputDelta`]; this accessor is what a caller inside the host — a save,
    /// a watched-file flush — leaves behind for a benchmark or a test.
    ///
    /// It reports **one publication's** work and nothing else: the mutations
    /// that touch the same sharded stores outside a publication
    /// ([`open`](Self::open), [`set_file_source_root`](Self::set_file_source_root),
    /// [`set_project`](Self::set_project)) drain their own copy work at the
    /// site, so a report is never inflated by a different step's cost (issue
    pub fn last_publish_work(&self) -> ShardCopy {
        self.last_publish_work.get()
    }

    /// [`apply`](Self::apply)'s body: the two steps, run with the host's commit
    /// record already armed by the caller.
    fn apply_committed(
        &mut self,
        transaction: InputTransaction,
        saved_overlay: Option<&Path>,
    ) -> InputDelta {
        for change in transaction.changes() {
            match change {
                crate::base_db::InputChange::SetFile { path, .. }
                | crate::base_db::InputChange::SetFileText { path, .. } => {
                    let canonical = crate::project::scope::canonical_identity(path);
                    Arc::make_mut(&mut self.canonical_paths)
                        .insert(path_key(path), path_key(&canonical));
                }
                crate::base_db::InputChange::SetAbsentFile { path }
                | crate::base_db::InputChange::SetAbsentDir { path } => {
                    Arc::make_mut(&mut self.canonical_paths).remove(&path_key(path));
                }
                _ => {}
            }
        }
        let mut rebound = false;
        for change in transaction.changes() {
            // Both file steps intern the path and bind its source root: a
            // `SetFileText` publishes the same file as a `SetFile`, it only
            // arrives as a generation instead of a shared `Arc<str>` (issue
            // so the identity and root bookkeeping is the same.
            if let crate::base_db::InputChange::SetFile {
                path, source_root, ..
            }
            | crate::base_db::InputChange::SetFileText {
                path, source_root, ..
            } = change
            {
                let file_id = Arc::make_mut(&mut self.vfs).intern(crate::text::path_to_uri(path));
                if let Some(root_id) = source_root {
                    let previous =
                        Arc::make_mut(&mut self.source_roots).set_file_root(file_id, *root_id);
                    if previous != Some(*root_id) {
                        rebound = true;
                    }
                }
            }
        }
        let mut delta = transaction.apply(Arc::make_mut(&mut self.inputs));
        // The interning loop above is part of the same publication: its
        // copy-on-write work rides the delta's ledger, so one publication's
        // metadata copying is one report.
        delta
            .store_work
            .add(Arc::make_mut(&mut self.vfs).take_publish_work());
        // Invalidation is precise and explicit: a path whose text was
        // published or withdrawn, and the paths a declaration moved, lose
        // their cached parses; nothing else does. This is a memory and
        // hit-rate policy — the cache key would already miss on every moved
        // revision — and dropping an entry can only make the next request
        // recompute the same value (see `analysis::query`).
        for path in delta
            .changed_files
            .iter()
            .chain(delta.absent.iter())
            .chain(delta.declared.iter())
        {
            self.parse_cache.invalidate_path(path);
        }
        let revoked = self.revoke_contradicted_completeness(&transaction);
        if !delta.is_empty() || rebound || revoked {
            let moved: Vec<PathBuf> = delta
                .changed_files
                .iter()
                .chain(&delta.changed_dirs)
                .chain(&delta.absent)
                .chain(&delta.declared)
                .cloned()
                .collect();
            if moved.is_empty() {
                // A withdrawn completeness claim moves what a whole-project
                // answer may claim, which no path names — and a rebind with a
                // delta that moved nothing is the same shape — so both take the
                // conservative attribution.
                self.bump_revision();
            } else {
                // A **rebound root** is attributable: the interning loop above
                // walks exactly this transaction's `SetFile*` steps, so every
                // path whose `ParseConfig` it moved is in this delta, and
                // staling those paths is what keeps the answer contract exact.
                // It is also what keeps
                // [`structural_epoch`](crate::analysis::dependencies::DependencyEpochs::structural_epoch)
                // meaning "a change no path can name": the background build's
                // whole-outcome rule reads that epoch, and a
                // conservative rebind there would discard a running project
                // build on every overlay load that publishes a new file
                // (`server/dispatch.rs`'s
                // `the_state_owner_serves_control_messages_while_a_preparation_blocks`
                // measures the shape).
                let stored_overlay = !rebound
                    && delta.changed_dirs.is_empty()
                    && delta.absent.is_empty()
                    && delta.declared.is_empty()
                    && saved_overlay.is_some_and(|path| moved.as_slice() == [path.to_path_buf()]);
                if stored_overlay {
                    self.bump_revision_caused(RevisionCause::StoredOverlay);
                } else {
                    self.bump_revision_for_paths(moved);
                }
                if revoked {
                    // The claim move rides this same revision but is still a
                    // fact no path names: note it, so whole-project readers
                    // stale too — and so a build publication that lands later
                    // can tell the paths this newer observation moved from its
                    // own stale entries.
                    self.note_structural_change();
                }
            }
        }
        delta
    }

    /// Run one atomic publication step with the host's commit record armed.
    ///
    /// The record is **cleared only when `step` returns**: an unwind out of it
    /// leaves the host reporting [`PublicationState::Torn`], which is the whole
    /// point. A drop guard would disarm on the unwind too and make the host
    /// claim a commit that never happened, so the disarm is written out here
    /// rather than hidden in a `Drop`.
    ///
    /// Every mutating entrance of this host runs inside this one helper, so
    /// "the state is torn" is a fact the host can answer rather than a property
    /// a caller has to re-derive from which method it happened to be inside.
    fn publishing<T>(&mut self, step: impl FnOnce(&mut Self) -> T) -> T {
        self.publication_depth += 1;
        let published = step(self);
        #[cfg(test)]
        if self.torn_publication {
            // The one injected torn commit: the step above has mutated this host
            // and its result has not been committed to the record, so a snapshot
            // taken now would publish whatever the step got through.
            self.torn_publication = false;
            panic!("analysis::host: injected failure inside the publication step");
        }
        self.publication_depth -= 1;
        published
    }

    /// What this host can prove about the state it would publish right now.
    ///
    /// The only question the answer exists for is the state owner's recovery
    /// decision (design §8.4): after a step ended in a panic, may the session
    /// serve the next request from this host, or does consistency have to be
    /// treated as unprovable? The evidence is the publication step's own commit
    /// — nothing is inferred from how far the step probably got — and the host
    /// holds it so no caller keeps a parallel "did we panic already" flag that
    /// could disagree with the transactions.
    ///
    /// A caller that reads `Torn` must not take a snapshot: the state this host
    /// would publish may be half-written, and publishing it is worse than
    /// ending the session.
    pub fn publication_state(&self) -> PublicationState {
        if self.publication_depth == 0 {
            PublicationState::Committed
        } else {
            PublicationState::Torn
        }
    }

    /// Arm an injected failure inside the **next** publication step: the step
    /// runs, mutates this host, and then unwinds before its commit is recorded.
    ///
    /// Test-only, and armed through the protocol rather than a handle, because
    /// the state owner's host is not reachable from outside its message loop. It
    /// is the one way to produce a genuinely torn host — every other fault point
    /// unwinds between steps, which is exactly the case where consistency is
    /// provable.
    #[cfg(test)]
    pub fn inject_publication_failure(&mut self) {
        self.torn_publication = true;
    }

    /// Withdraw the completeness claim when `transaction` proves it can no
    /// longer hold; `true` when it was withdrawn.
    ///
    /// The policy, stated once (the module docs carry the rationale):
    ///
    /// * **a source file the enumeration never saw.** A `SetFile` for a path
    ///   below the project's source-root plan, spelled as source text
    ///   ([`LanguageKind::from_path`]), that is not one of
    ///   [`enumerated_targets`](Self::enumerated_targets): the enumeration's
    ///   target set was a proper prefix of the project's check targets the
    ///   moment the file existed, so `loaded == targets` no longer means what
    ///   it says.
    /// * **the same evidence as a listing.** A `SetDir` whose listing holds
    ///   such a file: the listing is the enumeration's own instrument, so a
    ///   name it holds that the enumeration did not record is the same proof.
    /// * **a target withdrawn.** `SetAbsentFile` of an enumerated target, or
    ///   `SetAbsentDir` of a directory one of them lives under: the claim "every
    ///   enumerated target is in the database" is now false.
    ///
    /// A claim that is already withdrawn (or was never complete) is left alone:
    /// it already fails closed, and the counts of a truncated or failed
    /// enumeration are still the honest report of that enumeration.
    fn revoke_contradicted_completeness(&mut self, transaction: &InputTransaction) -> bool {
        if !self.input_completeness.is_complete() {
            return false;
        }
        let contradicted = transaction.changes().iter().any(|change| match change {
            InputChange::SetFile { path, .. } | InputChange::SetFileText { path, .. } => {
                self.is_unenumerated_target(path)
            }
            InputChange::SetDir { listing, .. } => listing
                .files
                .iter()
                .any(|file| self.is_unenumerated_target(file)),
            InputChange::SetAbsentFile { path } => {
                self.enumerated_targets.contains(&path_key(path))
            }
            InputChange::SetAbsentDir { path } => {
                let key = path_key(path);
                self.enumerated_targets
                    .iter()
                    .any(|target| target.starts_with(&key))
            }
            // A declared language is not an observation of the filesystem: it
            // publishes no file, listing or absence, so it neither adds a check
            // target the enumeration missed nor withdraws one it recorded.
            InputChange::SetDeclaredLanguage { .. } => false,
        });
        if contradicted {
            self.withdraw_input_completeness();
            self.enumerated_targets.clear();
        }
        contradicted
    }

    /// Whether `path` is a project check target the last enumeration never
    /// enumerated: source text below one of the plan's source roots, and not a
    /// member of [`enumerated_targets`](Self::enumerated_targets).
    ///
    /// The predicate is exactly the enumeration's
    /// ([`ProjectLoader::source_targets`](super::loader::ProjectLoader::source_targets)):
    /// a language the path spells and a root that owns it. A file no source root
    /// owns (a scratch buffer, a generated declaration outside the plan) is not
    /// a check target and never withdraws the claim.
    fn is_unenumerated_target(&self, path: &Path) -> bool {
        let key = path_key(path);
        !self.enumerated_targets.contains(&key)
            && LanguageKind::from_path(&key).is_some()
            && self.project_source_roots.root_for_path(&key).is_some()
    }

    /// Read the import closure reachable from `seeds` through the loader and
    /// publish it in one transaction.
    ///
    /// Discovery (which files the closure contains) is planned against the
    /// inputs already gathered, the reads go through the host's provider, and
    /// the execution step is one [`AnalysisHost::apply`]. Bounded by
    /// [`super::loader::LoadBudget`]; the returned report says what was read
    /// and whether the budget cut the walk short.
    pub fn load_reachable(&mut self, seeds: &[PathBuf]) -> LoadReport {
        let (transaction, report) = {
            let snapshot = self.snapshot();
            let mut loader = ProjectLoader::new(self.loader_io.as_ref(), &self.project, &self.sdk)
                .with_owned_documents(Arc::new(OverlayDocuments::from_snapshot(&snapshot)))
                .with_declarations(&self.inputs)
                .with_budget(self.load_budget);
            let report = loader.load_reachable(seeds);
            (loader.transaction(), report)
        };
        self.apply(transaction);
        report
    }

    /// Preload the project (roadmap R1): enumerate every check target below the
    /// source-root plan plus the open documents, read their import closure
    /// through the loader, and publish the whole batch in one
    /// [`apply`](Self::apply).
    ///
    /// This is the server's initialization step. Afterwards the file table
    /// holds every project source file, so definition/references/hover and the
    /// diagnostic stages answer from inputs, and a closed file falls back to
    /// its published text — the editor overlay is authoritative only while a
    /// document is open.
    ///
    /// The returned [`ProjectLoad`] is the load's self-report, and its numbers
    /// become this host's [`input_completeness`](Self::input_completeness).
    /// A closure-only [`load_reachable`](Self::load_reachable) never changes
    /// that signal: it enumerates no targets, so it proves nothing about the
    /// whole project.
    pub fn preload_project(&mut self) -> ProjectLoad {
        self.load_project_inputs()
    }

    /// Strict preload entry for callers that branch on admission failure.
    pub fn try_preload_project(&mut self) -> Result<ProjectLoad, GenerationPublishError> {
        self.begin_project_build();
        self.try_run_project_build()
    }

    /// Make one bounded attempt to complete the project file table for a
    /// whole-project answer anchored at `path`, then return the snapshot that
    /// answer must be computed from (roadmap `R2-RENAME-INDEX-FIRST`).
    ///
    /// Rename is otherwise a pure function of one snapshot: when the table
    /// cannot prove completeness the layer refuses, because a partial edit is
    /// worse than none. This is the host-level step that lets the request try
    /// to *earn* the complete table first — and then answer the unchanged pure
    /// function of the snapshot it published.
    ///
    /// # What one attempt is
    ///
    /// The declaring module first, then the project: one [`ProjectLoader`]
    /// seeds the reachable closure of `path` (an open document is planned from
    /// its buffer and costs no read) and then runs the same bounded
    /// enumeration-and-walk [`preload_project`](Self::preload_project) runs. The
    /// declaring file is therefore in the table even when the walk stops early.
    /// Both steps share the loader's memo and one host [`LoadBudget`], so a read
    /// the first step already made is a memo hit for the second and the
    /// attempt's provider calls never exceed the budget. The transaction
    /// publishes atomically through [`apply`](Self::apply); a truncated or
    /// failed walk leaves the table honestly incomplete, and the returned
    /// snapshot's own [`InputCompleteness`] says so.
    ///
    /// # The bound
    ///
    /// One attempt runs per host revision. A request that arrives after an
    /// attempt that did not prove the table reads nothing at all, so a project
    /// the budget cannot complete is walked once per state, not once per
    /// request; every state-moving step
    /// moves the revision and licenses one fresh attempt. A table that is
    /// already complete is never loaded again.
    ///
    /// One exception is deliberate: a request that arrives while a
    /// **stepped** build is in flight takes that build's cursor over and runs
    /// the load it was going to run. The bounds above are per-revision and
    /// per-completeness facts about *published* state, and a build in flight has
    /// published nothing — so honouring them there would answer over the older
    /// generation the build was started to replace. Superseding the cursor is
    /// what keeps the two loads from interleaving, and the request paying for
    /// one load is what makes the `Ready` it then serves true.
    ///
    /// # The query stays pure
    ///
    /// The load happens here, on the host, and every call it makes goes through
    /// the host's [`LoaderIo`](crate::base_db::LoaderIo) — a recording provider
    /// in tests, so the attempt's reads are countable there; the state it
    /// publishes performs zero provider reads of its own (`R1-NO-QUERY-IO`).
    /// Answering from the post-attempt snapshot is the unchanged pure function,
    /// so no query ever loads.
    pub fn prepare_project_answer(&mut self, path: &Path) -> ProjectAnswerAttempt {
        // A synchronous, request-scoped load must not **overlap** the stepped
        // build the state owner may be advancing. The two plan from
        // different overlay snapshots, so whichever finished last would publish
        // the older plan over the newer one. The request's load is the superset
        // — it also anchors the declaring module, so the budget spends itself on
        // the file the answer is about first — so the in-flight build is
        // abandoned before this one runs. It had published nothing, so nothing
        // is lost by discarding it.
        //
        // This runs **before** the two early returns below. "A load is already
        // running" is the one situation where returning without doing anything
        // is the wrong answer even though the host has nothing more to prove:
        // nothing has published the new provider state yet, and the cursor
        // holding the older plan is still there. When no build is in flight
        // this is a no-op and the returns behave exactly as before.
        let was_in_flight = self.build_in_flight();
        let will_load = was_in_flight
            || (!self.input_completeness.is_complete()
                && self.project_answer_attempt_revision != Some(self.revision));
        if will_load && let Err(error) = self.preflight_retirement_capacity(2) {
            return ProjectAnswerAttempt::Refused(error);
        }
        self.abandon_project_build();
        if !was_in_flight {
            // Nothing was in flight, so this call is **bounded exactly as
            // before**: the two early returns
            // below are the per-revision and per-completeness bound the rename
            // gate relies on, and neither reads anything.
            if self.input_completeness.is_complete() {
                return ProjectAnswerAttempt::AlreadyComplete;
            }
            if self.project_answer_attempt_revision == Some(self.revision) {
                return ProjectAnswerAttempt::AlreadyAttempted;
            }
        } else {
            // A build **was** in flight, and this request just took over its
            // cursor. The two bounds above are then the wrong answer, because
            // neither is about this load: the abandoned build had published
            // nothing, so the generation standing here is the *older* one, and
            // the completeness claim describing it says nothing about the plan
            // that was just dropped. Both would let the caller read a table the
            // superseded build was started to refresh — a stale-but-`Ready`
            // generation, which is the failure mode this whole slice exists to
            // prevent. So the request pays for one load, and the `Ready` that
            // load publishes is real: every table this method returns over has
            // just been observed.
            self.set_load_generation(LoadGeneration::Ready);
        }
        let open: Vec<PathBuf> = self
            .documents
            .values()
            .filter_map(|state| uri_to_path(state.doc.uri()))
            .collect();
        let declaring = path_key(path);
        let base_epoch = self.dependency_epochs.now();
        let (transaction, load) = {
            let snapshot = self.snapshot();
            let mut loader = ProjectLoader::new(self.loader_io.as_ref(), &self.project, &self.sdk)
                .with_owned_documents(Arc::new(OverlayDocuments::from_snapshot(&snapshot)))
                .with_declarations(&self.inputs)
                .with_budget(self.load_budget);
            // The declaring module first: the file the answer anchors in is in
            // the table before the whole-project walk can spend the budget.
            loader.load_reachable(std::slice::from_ref(&declaring));
            let load = loader.load_project_with_resources(&open);
            (loader.transaction(), load)
        };
        let earned_generation = earned_load_generation(&load);
        // The attempt is a whole-project load like any other, so it records the
        // generation it **earned** — unconditionally, on the publication step,
        // exactly like a preload or a reload. A table the total
        // budget cut, or one whose walk lost a path, can never be the whole
        // project, so that attempt settles `Failed`; anything else settles
        // `Ready` and **clears** an earlier `Failed`, because that state
        // described the previous load and not this one (B3: `Failed` is not a
        // latch).
        //
        // The attempt runs to completion rather than stepping: a rename/code
        // action gate is one bounded attempt inside a request, and refusing to
        // answer because a *build the request itself started* is in flight would
        // be a deadlock.
        match self.try_publish_project_load(transaction, &load, earned_generation, base_epoch) {
            Ok(_) => {
                self.project_answer_attempt_revision = Some(self.revision);
                ProjectAnswerAttempt::Loaded
            }
            Err(error) => ProjectAnswerAttempt::Refused(error),
        }
    }

    /// Replace the discovered project and SDK, then preload the new project.
    ///
    /// The caller's next snapshot sees the new content while an earlier
    /// snapshot keeps the old project, the old inputs and its own completeness
    /// value. Publication is one [`apply`](Self::apply) of one
    /// [`InputTransaction`] (empty when nothing changed), so a request either
    /// observes the old state or the new one, never a half-updated table.
    ///
    /// # Source compatibility
    ///
    /// This analysis-layer API became fallible so admission refusal cannot be
    /// mistaken for a published generation. Downstream callers must propagate
    /// or explicitly decide on [`GenerationPublishError`]; the repository
    /// treats this as an intentional source-incompatible change.
    pub fn reload_project(
        &mut self,
        project: Arc<ProjectModel>,
        sdk: Arc<SdkModel>,
    ) -> Result<ProjectLoad, GenerationPublishError> {
        self.begin_project_reload(project, sdk)?;
        self.try_run_project_build()
    }

    /// Atomically admit and install a project/SDK pair, then start a stepped
    /// load whose terminal publication uses the same reservation.
    pub fn begin_project_reload(
        &mut self,
        project: Arc<ProjectModel>,
        sdk: Arc<SdkModel>,
    ) -> Result<(), GenerationPublishError> {
        let sdk_moves = self.sdk != sdk;
        let project_moves = self.project != project;
        let slots = self.project_and_sdk_retirement_slots(&project, &sdk) + 2;
        let mut retirement = self.reserve_retirements(slots)?;
        self.publishing(|host| {
            host.apply_project_and_sdk_with(
                project,
                sdk,
                sdk_moves,
                project_moves,
                &mut retirement,
            );
            host.start_project_build_with_admission(|| false, retirement);
        });
        self.note_publication_success();
        Ok(())
    }

    /// The shared discovery → plan → execution step behind
    /// [`preload_project`](Self::preload_project) and
    /// [`reload_project`](Self::reload_project), run **to completion**.
    ///
    /// This is the synchronous shape every existing caller wants: it steps the
    /// cursor until it reaches a terminal state, so the returned report
    /// describes a finished generation. [`begin_project_build`](Self::begin_project_build)
    /// is the stepped shape a state owner that must stay responsive uses.
    ///
    /// [`begin_project_build`]: Self::begin_project_build
    fn load_project_inputs(&mut self) -> ProjectLoad {
        self.begin_project_build();
        self.run_project_build()
    }

    /// Start a project load and suspend it after its first step.
    ///
    /// A host that must keep answering — the LSP state owner — starts a build
    /// here, steps it with [`step_project_build`](Self::step_project_build), and
    /// serves every query in between from the generation it already published.
    /// Nothing is published until the cursor reaches a terminal step, so a
    /// query never sees a half-built table, and the previously published
    /// generation keeps answering for as long as the build runs.
    ///
    /// [`build_project`](Self::build_project) is the one-call shape for a caller
    /// that wants the finished report instead.
    ///
    /// [`step_project_build`]: Self::step_project_build
    pub fn begin_project_build(&mut self) {
        self.begin_project_build_with_cancellation(|| false);
    }

    /// [`begin_project_build`](Self::begin_project_build) with a cancellation
    /// predicate the loader observes at every batch checkpoint.
    ///
    /// The predicate is consulted by
    /// [`ProjectLoader::step_project`](crate::analysis::loader::ProjectLoader::step_project),
    /// so a cancelled build stops at a deterministic checkpoint and answers
    /// [`LoadStep::Cancelled`](crate::analysis::loader::LoadStep::Cancelled)
    /// instead of running to the end. A cancelled build publishes nothing: the
    /// host keeps serving the generation it had, which is why
    /// [`LoadGeneration::Cancelled`] is a lifecycle fact and not a table state.
    pub fn begin_project_build_with_cancellation(
        &mut self,
        cancel: impl Fn() -> bool + Send + Sync + 'static,
    ) {
        match self.reserve_retirements(2) {
            Ok(retirement) => {
                self.start_project_build_with_admission(cancel, retirement);
            }
            Err(error) => {
                self.pending_build_refusal = Some(error);
            }
        }
    }

    fn start_project_build_with_admission(
        &mut self,
        cancel: impl Fn() -> bool + Send + Sync + 'static,
        retirement: super::retire::RetirementPermit,
    ) {
        // The overlays are snapshotted **now**, at the start of the build: the
        // loader owns what it plans from, so an edit that arrives while the
        // build runs cannot change the closure the build is following. That is
        // the same rule the pre- one-call load obeyed (it read a snapshot's
        // own view), and it is why a build in flight never has to be restarted
        // by a keystroke.
        let overlays = Arc::new(OverlayDocuments::from_host(self));
        let loader = ProjectLoader::owned(
            self.loader_io.clone(),
            self.project.clone(),
            self.sdk.clone(),
        )
        .with_owned_documents(overlays)
        .with_owned_declarations(self.inputs.clone())
        .with_budget(self.load_budget)
        .with_batch(self.step_budget)
        .with_owned_cancellation(Arc::new(cancel));
        let open: Vec<PathBuf> = self
            .documents
            .values()
            .filter_map(|state| uri_to_path(state.doc.uri()))
            .collect();
        self.last_settled_load = None;
        let base_epoch = self.dependency_epochs.now();
        let mut cursor = ProjectCursor {
            loader,
            open,
            base_epoch,
            retirement,
        };
        cursor.loader.start_project(&cursor.open, true);
        // Installing the cursor is what makes the build in flight, and
        // [`load_generation`](Self::load_generation) derives `Building` from it:
        // a request arriving while the build runs sees why a whole-project
        // answer is being refused. Nothing is *stored* and no revision moves —
        // a build in flight publishes no observation, so there is nothing for a
        // revision move to invalidate. The state moves when the build settles.
        self.project_cursor = Some(cursor);
        self.pending_build_refusal = None;
        self.project_cursor_is_lifecycle_fact = true;
    }

    /// Run the in-flight build to completion.
    ///
    /// The synchronous shape: every batch the cursor takes, until it reaches a
    /// terminal step. Returns the load's self-report and publishes it whole.
    pub fn run_project_build(&mut self) -> ProjectLoad {
        match self.try_run_project_build() {
            Ok(load) => load,
            Err(error) => ProjectLoad::refused(error),
        }
    }

    /// Strict synchronous build entry. Admission refusal is an `Err`, while a
    /// cancellation returns the partial terminal load and `was_cancelled()`.
    pub fn try_run_project_build(&mut self) -> Result<ProjectLoad, GenerationPublishError> {
        loop {
            match self.step_project_build() {
                ProjectBuildStep::Suspended => continue,
                ProjectBuildStep::Finished(load) => return Ok(load),
                ProjectBuildStep::Refused(error) => return Err(error),
            }
        }
    }

    /// Run **one** bounded step of the in-flight build.
    ///
    /// The step consumes at most [`step_budget`](Self::with_step_budget) of work
    /// before suspending, so a state owner that calls this once per turn stays
    /// responsive on a project of any size: each call is bounded, and the
    /// cursor resumes exactly where the last one stopped.
    ///
    /// Nothing is published until the cursor reaches a terminal step, at which
    /// point the whole transaction is applied once and the generation becomes
    /// [`Ready`](LoadGeneration::Ready), [`Failed`](LoadGeneration::Failed) or
    /// [`Cancelled`](LoadGeneration::Cancelled). A suspended step publishes
    /// nothing at all — not even an empty transaction — so a query in between
    /// reads the previous generation and the revision does not move.
    ///
    /// [`step_budget`]: Self::with_step_budget
    pub fn step_project_build(&mut self) -> ProjectBuildStep {
        if let Some(error) = self.pending_build_refusal.take() {
            return ProjectBuildStep::Refused(error);
        }
        let Some(cursor) = self.project_cursor.as_mut() else {
            // No build in flight: the host is already at a terminal generation
            // and owes nothing. The report is what the *last* finished load
            // published, which is the honest answer to "step a build that is
            // not running".
            return ProjectBuildStep::Finished(self.last_project_load());
        };
        let step = cursor.loader.step_project();
        match step {
            LoadStep::Suspended => ProjectBuildStep::Suspended,
            LoadStep::Complete(load) => {
                match self.finish_project_build(&load, LoadGeneration::Ready) {
                    Ok(()) => ProjectBuildStep::Finished(load),
                    Err(error) => ProjectBuildStep::Refused(error),
                }
            }
            LoadStep::Failed(load) => {
                match self.finish_project_build(&load, LoadGeneration::Failed) {
                    Ok(()) => ProjectBuildStep::Finished(load),
                    Err(error) => ProjectBuildStep::Refused(error),
                }
            }
            // A cancelled build publishes **nothing**: the host keeps the
            // generation it had, and only the lifecycle fact moves. The load
            // the cursor had read so far is reported as the partial shape it is
            // — truncated, so a caller cannot mistake it for a finished one.
            LoadStep::Cancelled => {
                let mut load = cursor.loader.partial_load();
                // A partial observation is a truncated one: the loader's own
                // report only carries what it read, so the caller that asked
                // for the cancellation records the shape (`partial_load`'s
                // contract).
                load.report.truncated = true;
                load.terminal = crate::analysis::loader::ProjectLoadTerminal::Cancelled;
                self.project_cursor = None;
                self.set_load_generation(LoadGeneration::Cancelled);
                ProjectBuildStep::Finished(load)
            }
        }
    }

    /// Whether a build is in flight ([`LoadGeneration::Building`]).
    #[must_use]
    pub fn build_in_flight(&self) -> bool {
        self.project_cursor.is_some() || self.pending_build_refusal.is_some()
    }

    /// Drop an in-flight build without publishing it, recording the
    /// cancellation as the lifecycle fact.
    ///
    /// The server calls this at `shutdown`: a build that would otherwise keep
    /// reading after the session ended is abandoned. Nothing is published, so
    /// the last published generation keeps serving until the host is dropped.
    ///
    /// The recorded state is `Cancelled` **only when the cursor was the
    /// standing generation fact**. A build that is superseded by a synchronous,
    /// request-scoped load ([`prepare_project_answer`](Self::prepare_project_answer),
    /// or any [`load_project_inputs`](Self::load_project_inputs) call) is a
    /// different situation: that load publishes its own state immediately
    /// afterwards, and stamping `Cancelled` here would put a "the last load was
    /// cancelled" fact over a table that is about to be observed in full — and
    /// would move the revision for a fact nothing can observe. So an abandoned
    /// cursor that is not the fact simply disappears.
    /// The recorded state is `Cancelled` **only when the cursor was the
    /// standing generation fact** — the cursor a
    /// [`begin_project_build`](Self::begin_project_build) installed. A cursor
    /// left by an earlier abandonment is not, and neither is one a synchronous
    /// load has already superseded: those are dropped silently, and the
    /// generation stays what it was.
    pub fn abandon_project_build(&mut self) {
        // The flag is read **before** the cursor is taken, and the move it
        // licenses is dispatched after: the flag belongs to the cursor that is
        // being taken, so it cannot be consulted once that cursor is gone.
        self.pending_build_refusal = None;
        let was_fact = self.project_cursor_is_lifecycle_fact;
        let abandoned = self.project_cursor.take().is_some();
        self.project_cursor_is_lifecycle_fact = false;
        if abandoned && was_fact {
            self.set_load_generation(LoadGeneration::Cancelled);
        }
    }

    /// The host's current [`LoadGeneration`].
    ///
    /// [`Building`](LoadGeneration::Building) is **derived** from an in-flight
    /// cursor rather than stored, because it is a statement about work in
    /// progress and not about anything the host has published. That keeps the
    /// revision honest: a build that starts and settles without moving what the
    /// host serves (the common case — a reload of unchanged inputs, or a step
    /// loop that has not finished) publishes no observation, so it owes the
    /// revision nothing. The stored generation is the *settled* one: `Ready`,
    /// `Failed`, `Cancelled` or the initial `NotAttempted`.
    #[must_use]
    pub fn load_generation(&self) -> LoadGeneration {
        if self.project_cursor.is_some() || self.pending_build_refusal.is_some() {
            return LoadGeneration::Building;
        }
        self.load_generation
    }

    /// Replace the per-step work budget a stepped build consumes
    /// ([`step_budget`](Self::step_budget)).
    ///
    /// A test sets a tiny budget to force a multi-step build over a small
    /// fixture: the batching behavior is a property of the host's step loop, not
    /// of a large corpus.
    pub fn with_step_budget(mut self, budget: BatchBudget) -> AnalysisHost {
        self.step_budget = budget;
        self
    }

    /// Apply the terminal step of a build: the load is published whole and the
    /// generation the host serves becomes `generation`.
    ///
    /// The generation rides the **publication**, not a move after it. One
    /// observation is at most one revision move
    /// ([`record_project_load`](Self::record_project_load)), and a terminal step
    /// that applied its transaction and then bumped again would break exactly
    /// that: the client would see two revisions for one load, which is the
    /// "spurious revision move" `tests/project/workspace_index.rs` exists to forbid.
    fn finish_project_build(
        &mut self,
        load: &ProjectLoad,
        generation: LoadGeneration,
    ) -> Result<(), GenerationPublishError> {
        let Some(cursor) = self.project_cursor.take() else {
            return Ok(());
        };
        let ProjectCursor {
            loader,
            base_epoch,
            retirement,
            ..
        } = cursor;
        let transaction = loader.transaction();
        drop(loader);
        self.try_publish_project_load_with(transaction, load, generation, base_epoch, retirement)
            .map(|_| ())
    }

    /// The load the last finished build published, for a caller that steps a
    /// build that is not in flight.
    ///
    /// Returned **verbatim** from the record the build left when it settled
    /// ([`last_settled_load`](Self::last_settled_load)), because that record is
    /// the load's own report and nothing else can substitute for it. Before the
    /// build settles the answer is the empty load: a host that never preloaded
    /// has no load to report, and inventing one would be the same fabrication
    /// this method used to perform.
    fn last_project_load(&self) -> ProjectLoad {
        self.last_settled_load.clone().unwrap_or_default()
    }

    /// Move the host's **settled** [`LoadGeneration`], moving the revision with
    /// it.
    ///
    /// This is snapshot-visible state, so the host invariant "two snapshots
    /// sharing one revision do not disagree about anything a snapshot can see"
    /// covers it: a generation move that the publication step did not already
    /// ride owes a revision move of its own, exactly like a completeness-claim
    /// move ([`record_project_load`](Self::record_project_load)).
    ///
    /// Only terminal states reach here. [`Building`](LoadGeneration::Building)
    /// is derived from the in-flight cursor by
    /// [`load_generation`](Self::load_generation), never stored: a build that is
    /// running has published nothing, so the host has nothing new to serve and
    /// no revision to move. It also means a build that settles back where it
    /// started — a reload of unchanged inputs ends `Ready` → `Ready` — is not a
    /// state move at all and moves no revision.
    ///
    /// [`Ready`](LoadGeneration::Ready) is set **after** the terminal step
    /// publishes the load, so a snapshot taken once the build is done sees the
    /// published inputs and the generation that describes them together; no
    /// snapshot can interleave, because the whole terminal step runs on the
    /// state-owner thread behind one `&mut self`.
    fn set_load_generation(&mut self, generation: LoadGeneration) {
        if self.load_generation == generation {
            return;
        }
        self.load_generation = generation;
        self.project_cursor_is_lifecycle_fact = false;
        self.bump_revision();
    }

    /// Publish a project load: one [`apply`](Self::apply), then the
    /// completeness claim the load supports — including the revision move the
    /// claim itself owes, and the `Ready` generation every publication
    /// establishes (see [`record_project_load`](Self::record_project_load)).
    ///
    /// The configuration surface ([`ConfigInputs`]) is rebuilt here too, after
    /// the published inputs are in place: **once per load**, on the state-owner
    /// thread, so a config query reads an immutable snapshot and no request
    /// ever drives the schema adapter. A watcher batch deliberately does *not*
    /// rebuild the registry (schemas are load-time-only; only a toolchain
    /// rediscovery would change them), though it does refresh the resource
    /// index the new published inputs imply.
    ///
    /// `base_epoch` is [`DependencyEpochs::now`] when the load's plan was taken.
    /// Every change whose path the state owner observed after that point is
    /// **dropped** by [`retain_unmoved`](Self::retain_unmoved) before the
    /// publication: a build in flight may finish after a
    /// watcher batch published a created file or a refreshed listing, and the
    /// load's older `SetFile`/`SetDir` must not write that newer observation
    /// back over. The returned count is the number of dropped steps.
    fn try_publish_project_load(
        &mut self,
        transaction: InputTransaction,
        load: &ProjectLoad,
        generation: LoadGeneration,
        base_epoch: Epoch,
    ) -> Result<usize, GenerationPublishError> {
        let retirement = self.reserve_retirements(2)?;
        self.try_publish_project_load_with(transaction, load, generation, base_epoch, retirement)
    }

    fn try_publish_project_load_with(
        &mut self,
        transaction: InputTransaction,
        load: &ProjectLoad,
        generation: LoadGeneration,
        base_epoch: Epoch,
        mut retirement: super::retire::RetirementPermit,
    ) -> Result<usize, GenerationPublishError> {
        let (transaction, dropped) = self.retain_unmoved(transaction, base_epoch);
        self.publishing(|host| {
            host.publish_observation(transaction, Some(load), generation);
            // The configuration surface is **not** a pure function of the
            // project, SDK and published inputs: it also reads the SDK's
            // system-resource table and the toolchain's schema files through
            // the loader, and neither is a published input. A reload is how a
            // session picks those up, so it re-derives them even when the
            // transaction published nothing.
            let rebuilt = host.build_config_inputs(&mut retirement);
            let fingerprint = host.config_fingerprint_of(&rebuilt);
            let changed = fingerprint != host.config_fingerprint;
            host.replace_config(rebuilt, &mut retirement);
            let publication_moved = host.revision != host.publication_revision;
            if changed && !publication_moved {
                // A loader-side input moved with no published input, claim or
                // generation move. The surface is snapshot-visible, so a
                // revision must move with it: otherwise two snapshots sharing a
                // revision would disagree, no client-visible revision would
                // change, and the diagnostic-refresh funnel (which keys on that
                // move) could not tell the client to re-pull.
                host.bump_revision();
            } else if publication_moved {
                // The rebuilt configuration surface is derived state the
                // transaction's own delta does not name.
                host.note_structural_change();
            }
        });
        self.note_publication_success();
        Ok(dropped)
    }

    /// Publish one observation: apply its transaction, then record the
    /// completeness claim a load it carried supports — and, for a load, the
    /// generation that claim belongs to.
    ///
    /// This is the **one** entrance to [`record_project_load`], and the reason
    /// is that the claim's revision rule needs the revision the *step* started
    /// at: this method captures it into
    /// [`publication_revision`](Self::publication_revision) before its own
    /// `apply`, so `record_project_load` reads the host's record of where the
    /// step began instead of taking it from a caller. The old shape took a
    /// `revision_before` parameter at both call sites — the single `apply` of a
    /// preload/reload and the one `apply` of a watcher batch — and a call site
    /// that captured it after the `apply`, or not at all, moved the revision
    /// twice for one observation, or never. Neither call site passes a
    /// revision now.
    fn publish_observation(
        &mut self,
        transaction: InputTransaction,
        load: Option<&ProjectLoad>,
        generation: LoadGeneration,
    ) {
        self.publishing(|host| {
            host.publication_revision = host.revision;
            host.apply(transaction);
            if let Some(load) = load {
                host.record_project_load(load, generation);
            }
        });
    }

    /// Record the completeness claim one enumeration supports, the target set
    /// it is a claim about, and the revision move the claim owes.
    ///
    /// Called after the load's transaction has been applied — either on its own
    /// ([`publish_project_load`](Self::publish_project_load)) or inside a
    /// watcher batch that carried the events the client reported alongside the
    /// manifest change that forced the rediscovery.
    ///
    /// # What one publication says about the generation
    ///
    /// A published load answers the generation question as well: its table has
    /// just been observed in full, so the host serves `Ready` from here on, and
    /// the move is recorded here rather than at each caller so that every
    /// publication path — preload, reload, watcher batch, request-scoped
    /// attempt — agrees. It is *this* method, not its callers, because the move
    /// must ride the publication step's own revision
    /// ([`publication_revision`](Self::publication_revision)); a caller that set
    /// it afterwards would move the revision a second time for one observation.
    ///
    /// # Why recording the claim can move the revision
    ///
    /// `input_completeness` is **snapshot-visible state**
    /// ([`AnalysisSnapshot::input_completeness`]), so the host invariant
    /// "two snapshots sharing one revision do not disagree about anything a
    /// snapshot can see" covers it. A re-read that fails for one target is the
    /// case that makes this concrete: the failed file keeps its last published
    /// text, so the transaction is empty and [`apply`](Self::apply) moves no
    /// revision, while `failures` moves the claim from complete to incomplete.
    /// Recording the newer claim under the standing revision would let a
    /// memoized reader (the workspace index's completeness verdict) keep
    /// answering the older one — a fail-open stale verdict
    /// (`R3-WORKSPACE-INDEX-STALE-COMPLETENESS`).
    ///
    /// The step it belongs to is the publication step
    /// [`publish_observation`](Self::publish_observation) ran: the single
    /// `apply` of a preload/reload, or the one `apply` of a watcher batch. That
    /// method captures the revision the step started at into
    /// [`publication_revision`](Self::publication_revision), and this method
    /// reads it from there — no caller threads a revision. When the step
    /// already moved the revision (a published input, a rebound root, a
    /// withdrawn claim, a replaced project), the claim move rides the same
    /// revision, so one observation stays at most one revision move for the
    /// claim; otherwise the claim moves the revision itself. Either way, no
    /// snapshot that saw the old claim shares a revision with one that sees the
    /// new claim.
    fn record_project_load(&mut self, load: &ProjectLoad, generation: LoadGeneration) {
        // The load this publication carries becomes the record a later
        // [`last_project_load`](Self::last_project_load) hands back, whatever
        // route published it: a completed stepped build, a request-scoped
        // attempt, or a watcher batch's rediscovery. Keying it to the
        // publication rather than to the build machinery is what keeps "the
        // last finished load" from going stale while the table it describes is
        // current.
        self.last_settled_load = Some(load.clone());
        let mut completeness = self.completeness_for(load);
        // The degraded fact is a **policy** fact, not an enumeration fact: a
        // fresh load does not apply the events the watcher held, so recording
        // the load's counts must not silently clear it. Only a successful
        // `arkts/reloadProject` does, through
        // [`clear_watcher_degraded`](Self::clear_watcher_degraded).
        completeness.watcher_degraded = self.input_completeness.watcher_degraded;
        // The claim and its evidence move together: `enumerated_targets` is the
        // target set `input_completeness` counts, so a later transaction that
        // publishes a source file outside it withdraws the claim. A moved
        // evidence set is recorded as a claim move too — the two are one piece
        // of host state even when the counts happen to be equal.
        let targets: BTreeSet<PathBuf> = load.targets.iter().map(|path| path_key(path)).collect();
        let mut moved =
            completeness != self.input_completeness || targets != self.enumerated_targets;
        // The generation is a fact this publication answers for, so the settled
        // state the caller earned is recorded **here**, on the publication step,
        // and never by a move after it: one observation is at most one revision
        // move, and a terminal step that applied its transaction and then bumped
        // again would give the client two revisions for one load.
        //
        // It is set unconditionally rather than only when it differs from
        // `Ready`. That is what makes `Failed` and `Cancelled` describe **one
        // load** instead of latching: a later load that fits its budget settles
        // `Ready` again, however far the previous one had fallen (B3).
        if self.load_generation != generation {
            self.load_generation = generation;
            moved = true;
        }
        // A settled generation that is not `Ready` is not the one the publication
        // establishes, so it is not "the cursor a begin installed" either: the
        // flag that licenses citing a cancellation is cleared with it.
        self.project_cursor_is_lifecycle_fact = false;
        self.input_completeness = completeness;
        self.enumerated_targets = targets;
        // The revision this publication step started at, read from the host's
        // own record of the step ([`publication_revision`], written by
        // [`publish_observation`](Self::publish_observation) before its
        // `apply`): no caller threads it, so it cannot be captured late or
        // forgotten. The name is kept because the bump below is the mechanism
        // whose removal serves a stale `complete` verdict, and
        // `tests/project/workspace_index.rs` pins it as such.
        let revision_before = self.publication_revision;
        if moved && self.revision == revision_before {
            self.bump_revision();
        }
    }

    /// The completeness signal one load reports: how many of its enumerated
    /// targets the published inputs (or an open overlay) answer, and whether
    /// the walk was cut short or lost a path.
    fn completeness_for(&self, load: &ProjectLoad) -> InputCompleteness {
        let open: BTreeSet<PathBuf> = self
            .documents
            .values()
            .filter_map(|state| uri_to_path(state.doc.uri()))
            .map(|path| path_key(&path))
            .collect();
        let loaded = load
            .targets
            .iter()
            .filter(|path| open.contains(*path) || self.inputs.file(path).is_some())
            .count();
        InputCompleteness {
            targets: load.targets.len(),
            loaded,
            truncated: load.report.truncated,
            failures: load.report.failures.len(),
            sdk_ambient_incomplete: load.report.ambient_incomplete,
            dynamic_imports_incomplete: load.report.dynamic_import_incomplete,
            // Filled from the host's policy state by `record_project_load`:
            // this function only knows the load, and a load cannot observe the
            // watcher's held events.
            watcher_degraded: false,
        }
    }

    /// Withdraw the project-table completeness claim, keeping the SDK-ambient
    /// and dynamic-import ones.
    ///
    /// The axes are withdrawn for different reasons: a transaction that
    /// publishes an unenumerated target invalidates the *enumeration*, while the
    /// SDK surface the last load observed is unaffected by it. Resetting the
    /// SDK field too would silently upgrade "an ambient name may be unknown" to
    /// "positively absent". The dynamic-import axis is preserved for the same
    /// reason: a transaction that contradicts the enumeration does not prove
    /// that a dynamic import the last load could not resolve has since become
    /// resolvable, so dropping the fact would upgrade "unknown" to "resolved
    /// to nothing" — the opposite of failing closed.
    fn withdraw_input_completeness(&mut self) {
        let sdk_ambient_incomplete = self.input_completeness.sdk_ambient_incomplete
            || !self.sdk.ambient_index().is_complete();
        self.input_completeness = InputCompleteness {
            sdk_ambient_incomplete,
            dynamic_imports_incomplete: self.input_completeness.dynamic_imports_incomplete,
            // The watcher-policy fact is orthogonal to the enumeration: a
            // transaction that withdraws the claim does not apply the events
            // the policy held, so the degraded fact survives it.
            watcher_degraded: self.input_completeness.watcher_degraded,
            ..InputCompleteness::default()
        };
    }

    /// Mark the project's file table as degraded by the watcher policy: the
    /// client's event storm spent the allowed cap-sized flush budget, so later
    /// events are held in the policy's bounded pending set instead of applied.
    ///
    /// This is snapshot-visible state
    /// ([`AnalysisSnapshot::input_completeness`] and
    /// [`project_inputs_complete`](Self::project_inputs_complete)), so the
    /// first time it is set it moves the revision exactly like any other claim
    /// move. It is deliberately **not** cleared by a later load: a load does
    /// not apply the held events. Only
    /// [`clear_watcher_degraded`](Self::clear_watcher_degraded), called by the
    /// server after a successful `arkts/reloadProject`, does.
    pub fn mark_watcher_degraded(&mut self) {
        self.publishing(|host| {
            if !host.input_completeness.watcher_degraded {
                host.input_completeness.watcher_degraded = true;
                host.bump_revision();
            }
        });
    }

    /// Withdraw the watcher-policy degraded fact after a **successful**
    /// `arkts/reloadProject` re-observed the whole project.
    ///
    /// The reload supersedes the events the policy held (its fresh enumeration
    /// covers them), which is why the recovery entry point, not a load, is what
    /// clears this. A failed reload never calls it, so the old snapshot and the
    /// incomplete mark both survive.
    pub fn clear_watcher_degraded(&mut self) {
        self.publishing(|host| {
            if host.input_completeness.watcher_degraded {
                host.input_completeness.watcher_degraded = false;
                host.bump_revision();
            }
        });
    }

    // ---------------------------------------------------------- file watching

    /// Apply one `workspace/didChangeWatchedFiles` batch: observe what the
    /// events name through the loader, and publish the whole batch as **one**
    /// [`InputTransaction`] (ra-architecture §5.1/§12).
    ///
    /// The batch is the observation unit and the budget unit: one
    /// [`LoadBudget`] and one [`SeamMemo`](crate::base_db::SeamMemo) serve every
    /// read it plans. The server loop feeds notifications into the watched-file
    /// policy ([`crate::server::watcher::WatchBatcher`]) and calls this with one
    /// flush at a time, so a burst of N notifications that lands in one window
    /// costs one budget rather than N; this method's contract is unchanged —
    /// one call is one atomic transaction.
    ///
    /// An event is an observation, not an edit, so it takes the same path a load
    /// takes: discovery, a plan (which reads
    /// answer them, through the same [`LoaderIo`] seam and the same
    /// [`LoadBudget`]), and one [`apply`](Self::apply) that publishes everything
    /// at once. A snapshot captured before the batch keeps its old inputs, its
    /// old answers and its own completeness value; a snapshot captured after it
    /// sees the whole batch, or — when the batch changed nothing — the same
    /// state with no new revision.
    ///
    /// # The mapping
    ///
    /// * **created/changed file** (not open): `SetFile` of the re-read text,
    ///   the import closure it now spells, and the parent's refreshed
    ///   `SetDir` — a listing-based probe (a package entry, a resolver
    ///   candidate ladder) must see the new name;
    /// * **created/changed file that is open**: only the parent's refreshed
    ///   `SetDir` (see "open documents" below);
    /// * **deleted file**: `SetAbsentFile` of the path (the client's event *is*
    ///   the observation — there is nothing left to read) plus the parent's
    ///   refreshed `SetDir`;
    /// * **created/changed directory**: `SetDir` of the directory itself and of
    ///   its parent. Directories are first-class here because a file-only event
    ///   leaves every listing stale: `oh_modules` package entries, source-root
    ///   enumeration and the resolver's candidate ladders all read listings;
    /// * **deleted directory**: `SetAbsentDir` of the directory,
    ///   `SetAbsentFile`/`SetAbsentDir` of every input the store published below
    ///   it, and the parent's refreshed `SetDir`;
    /// * **a manifest** (`build-profile.json5`, `module.json5`,
    ///   `oh-package.json5`): the project is rediscovered first, so every path
    ///   the batch names is classified against the plan it will be published
    ///   under. A plan that keeps every source-root directory where it was is
    ///   published **without re-enumerating**: the project swap re-binds every
    ///   published input to the new plan (source root, language, parse config)
    ///   and rebuilds the configuration surface, the last enumeration remains
    ///   the honest target set of the same directories, and the completeness
    ///   claim stays. Only a plan whose source-root directories moved — a
    ///   module added, removed or rebased — re-enumerates in this same batch,
    ///   through the same atomic publication [`reload_project`](Self::reload_project)
    ///   uses. A rediscovery that fails keeps the old plan and reports why; it
    ///   never loses the project.
    ///
    /// # Unprobed paths
    ///
    /// A deletion event withdraws the path it names, but a source file nothing
    /// imports is never *probed*: it is published by the enumeration and no
    /// later generation has a reason to read it again. When the batch's own
    /// rediscovery re-enumerates the project, that complete walk is also the
    /// proof for the files it did not find: a published source input below one
    /// of the plan's source roots that is not one of the new targets no longer
    /// exists, so the batch withdraws it as well
    /// ([`unenumerated_sources`](Self::unenumerated_sources),
    /// [`Inputs::source_file_paths`]). The sweep is bounded by the published
    /// table and performs no read; a truncated or failed walk proves nothing
    /// about the paths it never reached and is left alone. Old snapshots keep
    /// the old text for as long as they hold it, and the withdrawn slot's
    /// generation is released when the last of them is dropped.
    ///
    /// The client's `FileEvent` carries no kind, so a file/directory decision is
    /// read off the store's own observations ([`watched_target`](Self::watched_target)).
    ///
    /// # Open documents
    ///
    /// A creation or a change naming an **open** document's path publishes no
    /// disk text for it: the editor's buffer is the newer truth for that file's
    /// content while it is open, and a watcher event must never turn a disk
    /// write into an edit the user did not make. The path's parent listing is
    /// still refreshed (a directory observation the overlay does not model), and
    /// the disk text becomes the published input again through the transitions
    /// that make the buffer and the file agree: `didSave` republishes it, and
    /// after `didClose` the next observation of the path does. A **deletion** of
    /// an open path *is* published as an absence — the overlay answers the
    /// path's text either way (documents are consulted before inputs), so
    /// recording the disk fact contradicts nothing the user sees.
    ///
    /// # Last write wins
    ///
    /// A path the batch names more than once is planned **once**, by its last
    /// event: `[Created(p), Deleted(p)]` withdraws `p`, `[Deleted(p),
    /// Created(p)]` reads it. Planning each path once is what makes the order of
    /// a batch's steps irrelevant to its result, so a client that reports one
    /// path through two overlapping watchers gets one observation instead of two
    /// contradicting ones. A descendant a deleted directory would withdraw is
    /// left to its own event when that event is **newer** than the deletion.
    ///
    /// # What it never does
    ///
    /// No background thread, no timer, no periodic scan: the only reads are the
    /// ones the batch's events name, they happen here, and they are counted in
    /// the returned report. A path no event named is never re-read, so an
    /// unwatched root — or a client that never sends
    /// `workspace/didChangeWatchedFiles` — keeps the honest "reload required"
    /// answer of [`input_completeness`](Self::input_completeness).
    pub fn apply_watched_changes(&mut self, changes: &[WatchedChange]) -> WatchedChangeReport {
        let mut report = WatchedChangeReport {
            events: changes.len(),
            ..WatchedChangeReport::default()
        };
        if changes.is_empty() {
            // Not an observation at all: no read, no transaction, no revision.
            report.revision = self.revision;
            report.complete = self.input_completeness.is_complete();
            return report;
        }

        // Last write wins, decided before anything is read: the index of a
        // path's last event is the event that plans it.
        let mut last: BTreeMap<PathBuf, usize> = BTreeMap::new();
        for (index, change) in changes.iter().enumerate() {
            last.insert(path_key(&change.path), index);
        }
        let planned: Vec<(usize, &WatchedChange)> = changes
            .iter()
            .enumerate()
            .filter(|(index, change)| last.get(&path_key(&change.path)) == Some(index))
            .collect();
        report.paths = planned.len();

        // A manifest event means the plan itself may have moved. Rediscovery
        // comes first, so every path the batch names is classified against the
        // plan it will be published under.
        report.manifest = planned
            .iter()
            .any(|(_, change)| is_project_manifest(&change.path));
        let mut reload = false;
        let mut retirement = None;
        if report.manifest {
            match ProjectModel::discover_with_error(&self.project.root) {
                Ok(project) => {
                    // Rediscovery must keep the session's explicit grammar
                    // choice. Project inference may legitimately change with
                    // the manifest, but an override is a property of this
                    // host, not of the file it just re-read.
                    let project = Arc::new(project.with_language_mode_override(
                        self.project.effective.language_mode_override,
                    ));
                    // A re-read that answers the model the host already serves is
                    // not a change: nothing is rebound, nothing is rebuilt and no
                    // revision moves.
                    if project != self.project {
                        // A manifest change re-decides the plan's configuration
                        // and its module set, but only a plan whose source-root
                        // **directories** moved changes which paths are check
                        // targets. When they did not move, the last enumeration is
                        // still the honest target set: the project swap re-binds
                        // every published input to the new plan (its source root,
                        // language and parse config) and rebuilds the configuration
                        // surface, and no file is re-read — which is exactly the
                        // incremental identity update a manifest write owes. When
                        // one did move, the target set moved with it and the batch
                        // enumerates the new plan before publishing.
                        let moved = ProjectSourceRoots::from_project(&project).root_paths()
                            != self.project_source_roots.root_paths();
                        let slots = 4 + usize::from(self.sys_table.is_some());
                        let mut permit = match self.reserve_retirements(slots) {
                            Ok(permit) => permit,
                            Err(error) => {
                                report.manifest_error = Some(error.to_string());
                                report.retirement_refused = true;
                                report.revision = self.revision;
                                report.complete = self.input_completeness.is_complete();
                                return report;
                            }
                        };
                        self.publishing(|host| {
                            host.set_project_committed(project, !moved, &mut permit)
                        });
                        retirement = Some(permit);
                        reload = moved;
                    }
                }
                Err(error) => report.manifest_error = Some(error.to_string()),
            }
        }

        let open: BTreeSet<PathBuf> = self
            .documents
            .values()
            .filter_map(|state| uri_to_path(state.doc.uri()))
            .map(|path| path_key(&path))
            .collect();
        let (transaction, load, project_load) = {
            let snapshot = self.snapshot();
            let mut loader = ProjectLoader::new(self.loader_io.as_ref(), &self.project, &self.sdk)
                .with_owned_documents(Arc::new(OverlayDocuments::from_snapshot(&snapshot)))
                .with_declarations(&self.inputs)
                .with_budget(self.load_budget);
            // The fresh enumeration shares this batch's loader, read memo and
            // budget: its reads are the batch's reads and land in the same
            // transaction.
            let project_load =
                reload.then(|| loader.load_project(&open.iter().cloned().collect::<Vec<_>>()));
            // A **complete** enumeration is also the proof for the paths it did
            // not find: it walked every source root of the plan it was given,
            // so a published source file below those roots that is not one of
            // its targets does not exist any more. That is the unprobed path a
            // generation leaves behind — a deleted file nothing imports is
            // never probed as an import target — and the enumeration, not the
            // absence of an event, is what withdraws it.
            let reclaimed = project_load
                .as_ref()
                .filter(|load| !load.report.truncated && load.report.failures.is_empty())
                .map(|load| self.unenumerated_sources(load, &open, &last))
                .unwrap_or_default();
            let mut absent_files: Vec<PathBuf> = Vec::new();
            let mut absent_dirs: Vec<(PathBuf, usize)> = Vec::new();
            for (index, change) in &planned {
                match self.plan_watched_change(&mut loader, &open, *index, change) {
                    WatchedPlan::Observed => {}
                    WatchedPlan::Overlay => report.open_documents += 1,
                    WatchedPlan::AbsentFile { path } => absent_files.push(path),
                    WatchedPlan::AbsentDirectory { path, index } => absent_dirs.push((path, index)),
                }
            }
            let mut transaction = loader.transaction();
            // The steps the events themselves assert come after every read the
            // batch planned; there is exactly one planned event per path, so
            // each of these is that path's last word.
            for path in &absent_files {
                transaction.set_absent_file(path);
            }
            for (path, index) in &absent_dirs {
                self.withdraw_directory(&mut transaction, path, *index, &last);
            }
            // The enumeration's own withdrawals come after them: a path the
            // batch names is never reclaimed (the event is the newer
            // observation), so no step here contradicts an event step.
            for path in &reclaimed {
                transaction.set_absent_file(path);
            }
            report.reclaimed = reclaimed.len();
            (transaction, loader.report(), project_load)
        };
        // The batch's publication step, with the claim the rediscovery records
        // riding the batch's own revision move when there is one and moving the
        // revision itself when there is not
        // ([`publish_observation`](Self::publish_observation)).
        if retirement.is_none() {
            retirement = match self.reserve_retirements(1) {
                Ok(permit) => Some(permit),
                Err(error) => {
                    report.manifest_error = Some(error.to_string());
                    report.retirement_refused = true;
                    report.revision = self.revision;
                    report.complete = self.input_completeness.is_complete();
                    return report;
                }
            };
        }
        let revision_before = self.revision;
        self.publish_observation(transaction, project_load.as_ref(), self.load_generation);
        // The resource surface (index and the declared dependency edges it was
        // built from) is refreshed from the just-published inputs, but only
        // when the batch actually moved the store: a batch that changed nothing
        // must leave the snapshot's configuration surface identical at the same
        // revision (the host's one invalidation rule).
        //
        // The refresh is a **pure rebuild from published inputs** — no provider
        // read, so it cannot rescan an unrelated shard. The schema registry is
        // deliberately *not* rebuilt: schemas are a load-time surface and only
        // a toolchain rediscovery could change one.
        if self.revision != revision_before {
            // Part of the same publication step, so an unwind out of the rebuild
            // reports the batch as torn rather than as committed: the inputs and
            // the configuration surface they imply are one publication.
            self.publishing(|host| {
                let dependency_plan = host.dependency_plan();
                host.note_dependency_generation(dependency_plan.generation());
                let dependencies = dependency_plan.resource_dependencies();
                let (resources, dependencies) = host.build_resource_surface(&dependencies);
                let retirement = retirement
                    .as_mut()
                    .expect("the batch reserved its configuration retirement");
                host.replace_config(
                    ConfigInputs {
                        registry: Arc::clone(&host.config.registry),
                        layout: host.config.layout.clone(),
                        resources: Arc::new(resources),
                        dependencies: Arc::new(dependencies),
                        dependency_plan: Arc::new(dependency_plan),
                        paths: Arc::new(host.build_path_index()),
                        names: Arc::new(host.project_name_index()),
                        sys_table: host.sys_table_record(),
                        sdk_facts: Arc::clone(&host.config.sdk_facts),
                        sdk_facts_digest: host.config.sdk_facts_digest.clone(),
                        model_version_window: host.config.model_version_window.clone(),
                    },
                    retirement,
                );
            });
        }
        report.load = load;
        report.revision = self.revision;
        report.complete = self.input_completeness.is_complete();
        self.note_publication_success();
        report
    }

    /// Plan the reads one event needs into the batch's loader, and say what the
    /// event means beyond them.
    fn plan_watched_change(
        &self,
        loader: &mut ProjectLoader,
        open: &BTreeSet<PathBuf>,
        index: usize,
        change: &WatchedChange,
    ) -> WatchedPlan {
        let path = change.path.as_path();
        match (change.kind, self.watched_target(loader, change)) {
            // A removed directory: the event is the whole observation. Nothing
            // is read — the path is gone — and the caller withdraws the store's
            // records for it and for the tree it held.
            (WatchedChangeKind::Deleted, WatchedTarget::Directory) => {
                self.refresh_parent(loader, path);
                WatchedPlan::AbsentDirectory {
                    path: path.to_path_buf(),
                    index,
                }
            }
            // A removed file: likewise, the event is the observation, and
            // publishing it explicitly (instead of letting a read's `NotFound`
            // do it) is what keeps a later event for the same path decisive.
            (WatchedChangeKind::Deleted, WatchedTarget::File) => {
                self.refresh_parent(loader, path);
                WatchedPlan::AbsentFile {
                    path: path.to_path_buf(),
                }
            }
            // A directory observation: its own listing — the answer a package
            // entry and every child probe read — and its parent's.
            (_, WatchedTarget::Directory) => {
                let _ = loader.load_dir(path);
                self.refresh_parent(loader, path);
                WatchedPlan::Observed
            }
            // A file an open document owns: the overlay is the newer truth for
            // its text, so the batch makes only the directory observation.
            (_, WatchedTarget::File) if open.contains(&path_key(path)) => {
                self.refresh_parent(loader, path);
                WatchedPlan::Overlay
            }
            // A present file: read it and the imports it now spells.
            (_, WatchedTarget::File) => {
                loader.load_reachable(&[path.to_path_buf()]);
                self.refresh_parent(loader, path);
                WatchedPlan::Observed
            }
        }
    }

    /// Read the directory that holds `path`.
    ///
    /// A name appearing in a listing or disappearing from it is a change no file
    /// event carries, and every listing-based probe reads the parent: the
    /// resolver's candidate ladder asks it whether a candidate is a file, the
    /// package scan asks `oh_modules` what it holds, and the next enumeration
    /// walks it.
    fn refresh_parent(&self, loader: &mut ProjectLoader, path: &Path) {
        if let Some(parent) = path_key(path).parent()
            && parent != Path::new("/")
            && !parent.as_os_str().is_empty()
        {
            let _ = loader.load_dir(parent);
        }
    }

    /// Classify a watched path as a file or a directory from the observations
    /// the store already holds, falling back to a probe only when they decide
    /// nothing.
    ///
    /// The client's `FileEvent` says neither, and the order below is the order
    /// of the evidence:
    ///
    /// 1. a published **directory listing** for the path: the store listed it,
    ///    so the event is a directory question;
    /// 2. a published **file input** for it: a file;
    /// 3. what the parent's published listing last recorded for the name (a
    ///    directory it holds as a directory is a directory; a name it holds as
    ///    a file, or does not hold at all, is a file);
    /// 4. a path that spells source text ([`LanguageKind::from_path`]): a file,
    ///    with no probe — which keeps the common created/changed source file at
    ///    one read;
    /// 5. otherwise, for a creation or a change, one **probe**: a directory
    ///    answers a text read with "unreadable: is a directory", and that text
    ///    read is the input the batch needs anyway, so trying the text first
    ///    costs nothing for a file and one failed read for a directory (an
    ///    entry-less directory — a package root, a source directory — has no
    ///    extension to tell it apart). A **deletion** cannot be probed (the path
    ///    is gone), so an unknown deleted path is withdrawn as a file: the
    ///    narrow claim, and one that answers the directory question about the
    ///    same path negatively as well.
    fn watched_target(&self, loader: &mut ProjectLoader, change: &WatchedChange) -> WatchedTarget {
        let path = change.path.as_path();
        if self.inputs.dir(path).is_some() {
            return WatchedTarget::Directory;
        }
        if self.inputs.is_published_file(path) {
            return WatchedTarget::File;
        }
        if let Some(target) = self.listing_kind(path) {
            return target;
        }
        if LanguageKind::from_path(path).is_some() {
            return WatchedTarget::File;
        }
        if change.kind.is_present()
            && loader.load_file(path).is_err()
            && loader.load_dir(path).is_ok()
        {
            return WatchedTarget::Directory;
        }
        WatchedTarget::File
    }

    /// What the published listing of `path`'s parent says about `path`'s name:
    /// `Some(Directory)` when it holds the name as a directory, `Some(File)`
    /// when it holds it as a file, `None` when no published listing decides (a
    /// name held as neither — a dangling symlink — is left to the provider, as
    /// [`Inputs::dir_answer`](crate::base_db::Inputs::dir_answer) does).
    fn listing_kind(&self, path: &Path) -> Option<WatchedTarget> {
        let key = path_key(path);
        let (parent, name) = (key.parent()?, key.file_name()?);
        let listing = self.inputs.dir(parent)?;
        if holds_name(&listing.dirs, name) {
            return Some(WatchedTarget::Directory);
        }
        holds_name(&listing.files, name).then_some(WatchedTarget::File)
    }

    /// Withdraw a deleted directory and every input the store published below
    /// it.
    ///
    /// The event is the observation, so there is nothing to read: the
    /// directory's own listing is dropped (`SetAbsentDir` removes it), which is
    /// what makes the directory probes and the direct children answer "gone",
    /// and every file and directory input below it is withdrawn with it — the
    /// tree that held them is the thing the client says is gone. A descendant
    /// the **same batch** named in a *newer* event is left to that event: the
    /// client's newer observation decides, and this one withdraws only what
    /// nothing newer speaks for.
    fn withdraw_directory(
        &self,
        transaction: &mut InputTransaction,
        dir: &Path,
        index: usize,
        last: &BTreeMap<PathBuf, usize>,
    ) {
        let key = path_key(dir);
        transaction.set_absent_dir(&key);
        let newer = |path: &Path| last.get(path).is_some_and(|later| *later > index);
        for path in self.inputs.file_paths() {
            let path = path_key(path);
            if is_below(&path, &key) && !newer(&path) {
                transaction.set_absent_file(&path);
            }
        }
        for path in self.inputs.dir_paths() {
            let path = path_key(path);
            if is_below(&path, &key) && !newer(&path) {
                transaction.set_absent_dir(&path);
            }
        }
    }

    /// The published source files a **complete** enumeration proves are gone:
    /// below one of the plan's source roots, spelled as source text, not a
    /// target of `load`, not named by an event in the batch that carried it,
    /// and not an open document.
    ///
    /// The evidence is the enumeration itself. `load` walked every source-root
    /// directory of the plan and published the paths it found; a source file
    /// below those same roots that the walk did not find therefore does not
    /// exist. That is the one case no *event* has to name: a deleted file
    /// nothing imports is never probed as an import target, so a generation
    /// that only withdrew what it probed would keep answering its old text
    /// forever. The caller only reaches this with a load that is neither
    /// truncated nor failed, because a prefix of a walk proves nothing about
    /// the paths it did not reach.
    ///
    /// Bounded and IO-free by construction: the candidates are the store's own
    /// file slots ([`Inputs::source_file_paths`]), the evidence is the target
    /// set the load already enumerated, and nothing here reads a provider. An
    /// open document is deliberately not withdrawn: its buffer keeps answering
    /// either way, and the disk fact can be recorded by the transitions that
    /// make the buffer and the file agree.
    fn unenumerated_sources(
        &self,
        load: &ProjectLoad,
        open: &BTreeSet<PathBuf>,
        named: &BTreeMap<PathBuf, usize>,
    ) -> Vec<PathBuf> {
        let targets: BTreeSet<PathBuf> = load.targets.iter().map(|path| path_key(path)).collect();
        self.inputs
            .source_file_paths()
            .filter(|path| !targets.contains(*path))
            .filter(|path| !named.contains_key(*path))
            .filter(|path| !open.contains(*path))
            .filter(|path| self.project_source_roots.root_for_path(path).is_some())
            .cloned()
            .collect()
    }

    /// Open a document for the server: the editor overlay, preceded by one
    /// loader read when the file is not already a database input.
    ///
    /// A path the project preload published costs nothing — the overlay is the
    /// only change, and the file's imports were already followed when it was
    /// published. Any other path is read once *before* the overlay takes over,
    /// so its imports join the graph and a later [`close`](Self::close) falls
    /// back to the disk text instead of losing the file entirely.
    ///
    /// A **published absence** for the path is not an exception to that read
    /// (roadmap R1 `R1-INPUT-POLICY`). An absence is a negative observation with
    /// a revision, and the editor opening the path is a newer observation: if
    /// the file appeared after the load that recorded it absent, trusting the
    /// record would answer "absent" for as long as the host lives, and the
    /// resolution ladder of every file importing that path would keep reporting
    /// a missing target that is on disk (the pre-fix baseline: `didOpen`
    /// performed zero provider reads, `is_absent_file` stayed `true` and the
    /// input view answered `text = None`). The read this performs is an explicit
    /// loader step, so it is counted by the load report and by the provider's
    /// log, and the transaction carrying it revokes the absence exactly as a
    /// recreated file's `SetFile` does. A path that is still missing is simply
    /// re-published as absent by that transaction; the cost is one read per
    /// `didOpen` of a path that does not exist.
    ///
    /// The document's text is bounded by the per-file input limit
    /// ([`crate::base_db::MAX_INPUT_FILE_BYTES`]) before it reaches here on
    /// every route the server owns: the notification boundary refuses an
    /// oversized `didOpen` before a document is built, and
    /// [`Document::apply_changes`](crate::text::Document::apply_changes)
    /// refuses a change whose result would cross the limit (and one whose
    /// running text does). So the overlay this
    /// opens, and every text it publishes ([`Self::save`],
    /// `publish_open_documents`), is text the loader seam would have accepted
    /// from a provider. A caller that built a larger `Document` through the
    /// public constructors bypasses that, and the text model says so rather
    /// than this method absorbing it silently.
    /// Compatibility open-with-read entry. A refusal is recorded by
    /// [`last_retirement_refusal`](Self::last_retirement_refusal); production
    /// callers use [`try_open_document`](Self::try_open_document).
    pub fn open_document(&mut self, doc: Document) {
        if let Err(error) = self.try_open_document(doc) {
            self.last_retirement_refusal = Some(error);
        }
    }

    /// Strict open-with-read entry.
    pub fn try_open_document(&mut self, doc: Document) -> Result<(), GenerationPublishError> {
        let mut retirement = self.reserve_document_retirement(doc.uri())?;
        if let Some(path) = uri_to_path(doc.uri()) {
            // The declaration is an input, so it lands **before** the closure
            // load: the load plans the file's imports with the declaration-aware
            // config (`ProjectLoader::with_declarations`) and publishes the file
            // under the declared language, instead of being corrected after the
            // fact.
            if let Some(declared) = declared_language_of(&doc, &path) {
                self.declare_language(&path, Some(declared));
            }
            if self.inputs.file(&path).is_none() {
                self.load_reachable(&[path]);
            }
        }
        self.publishing(|host| host.open_committed_with(doc, retirement.as_mut()));
        Ok(())
    }

    /// Declare the language `path` is read as, or withdraw the declaration with
    /// `None`: one atomic [`InputTransaction`] step into the input layer, where
    /// the declaration is sticky by path and re-applied to every later
    /// publication of that path (see [`Inputs`]).
    ///
    /// Returns whether the store changed. A declaration is path-scoped, so
    /// nothing else moves: no other path's language, input revision,
    /// `ParseConfig` or diagnostic fingerprint is touched, and the *declared*
    /// path's own input revision moves with its language (a
    /// [`ParseConfig`](crate::syntax::ParseConfig) is part of the identity of
    /// the input that carries it).
    ///
    /// A declaration is not an observation of the filesystem: it publishes no
    /// file, listing or absence, so it can neither support nor withdraw the
    /// completeness claim ([`input_completeness`](Self::input_completeness)).
    pub fn declare_language(&mut self, path: &Path, language: Option<LanguageKind>) -> bool {
        let mut transaction = InputTransaction::new();
        transaction.declare_language(path, language);
        !self.apply(transaction).is_empty()
    }

    /// The language a client declared for `path`, when one was declared.
    pub fn declared_language(&self, path: &Path) -> Option<LanguageKind> {
        self.inputs.declared_language(path)
    }

    /// Publish an open document's text as its file's input.
    ///
    /// A save makes the buffer and the file agree, so the published input must
    /// become the saved text: after a [`close`](Self::close) the file's
    /// fallback is the saved text, not the pre-save one. Returns `false` when
    /// [`SaveOutcome::NotOpen`] when `uri` is not an open document, and
    /// [`SaveOutcome::Refused`] when its resource/config surface cannot reserve
    /// reclamation capacity.
    ///
    /// The text published is the document's, and a document the server owns is
    /// bounded by the per-file input limit before it is built
    /// ([`open_document`](Self::open_document) carries the argument), so a save
    /// cannot put into the input table a text the seam would refuse; the
    /// protocol's own `text` field is not read at all, so there is no second
    /// text to measure.
    pub fn save(&mut self, uri: &str) -> bool {
        match self.try_save(uri) {
            SaveOutcome::Saved => true,
            SaveOutcome::NotOpen => false,
            SaveOutcome::Refused(error) => {
                self.last_retirement_refusal = Some(error);
                false
            }
        }
    }

    /// Strict save entry that distinguishes no overlay from admission refusal.
    pub fn try_save(&mut self, uri: &str) -> SaveOutcome {
        let Some(file_id) = self.vfs.file_id(uri) else {
            return SaveOutcome::NotOpen;
        };
        let Some(state) = self.documents.get(&file_id) else {
            return SaveOutcome::NotOpen;
        };
        let Some(path) = uri_to_path(uri) else {
            return SaveOutcome::NotOpen;
        };
        // The saved text is the document's own generation; publishing it hands
        // on that generation instead of copying the file (`set_file_text`, so a
        // mapped generation stays mapped).
        let text = state.doc.file_text().clone();
        let language = state.doc.language();
        let resource = self.is_resource_path(&path);
        let profile = self.is_build_profile_path(&path);
        let mut retirement = if resource || profile {
            match self.reserve_retirements(1) {
                Ok(retirement) => Some(retirement),
                Err(error) => return SaveOutcome::Refused(error),
            }
        } else {
            None
        };
        let mut transaction = InputTransaction::new();
        let previous = self.inputs.file(&path);
        let source_root = previous.and_then(|input| input.source_root);
        let preserves_overlay =
            !resource && !profile && previous.is_some_and(|input| input.language == Some(language));
        transaction.set_file_text(path.clone(), text, source_root, Some(language));
        // Saving persists the fallback, while queries still see this exact
        // open buffer. Keep the publication revision but do not invalidate a
        // request for unchanged effective inputs. New/configuration files and
        // completeness/root changes retain ordinary invalidation.
        let delta = self.publishing(|host| {
            host.apply_committed(transaction, preserves_overlay.then_some(path.as_path()))
        });
        self.last_publish_work.set(delta.store_work);
        if let Some(retirement) = retirement.as_mut() {
            self.refresh_resource_index_with(retirement);
        }
        SaveOutcome::Saved
    }

    /// Open (or re-open) a document; bumps the revision.
    ///
    /// The document is an overlay: it does not change the file's identity, and
    /// its `source root` is the same deepest-root assignment a closed file at
    /// that path gets.
    ///
    /// A document that carries the client's [declared
    /// language](Document::declared_language) records it as this path's sticky
    /// declaration (see [`declare_language`](Self::declare_language)): that is
    /// what makes the closed file at the same path parse the way the open one
    /// did, and it is the *only* way an open document influences its path's
    /// language — the snapshot never reads the language off the overlay. A path
    /// the extension cannot describe at all is declared by the document's own
    /// language, because nothing else can decide it (see the module-private
    /// `declared_language_of`); a document that declared nothing for a path the
    /// extension *can* describe is not an observation about the language and
    /// leaves any existing declaration standing.
    /// Compatibility open entry. A refusal is recorded by
    /// [`last_retirement_refusal`](Self::last_retirement_refusal); production
    /// callers use [`try_open`](Self::try_open).
    pub fn open(&mut self, doc: Document) {
        if let Err(error) = self.try_open(doc) {
            self.last_retirement_refusal = Some(error);
        }
    }

    /// Strict open entry.
    pub fn try_open(&mut self, doc: Document) -> Result<(), GenerationPublishError> {
        let mut retirement = self.reserve_document_retirement(doc.uri())?;
        self.publishing(|host| host.open_committed_with(doc, retirement.as_mut()));
        Ok(())
    }

    /// Check admission for an open without changing document state.
    pub(crate) fn preflight_document_retirement(
        &mut self,
        uri: &str,
    ) -> Result<(), GenerationPublishError> {
        drop(self.reserve_document_retirement(uri)?);
        Ok(())
    }

    fn reserve_document_retirement(
        &mut self,
        uri: &str,
    ) -> Result<Option<super::retire::RetirementPermit>, GenerationPublishError> {
        if self.resource_path_of(uri).is_some() || self.is_build_profile_uri(uri) {
            self.reserve_retirements(1).map(Some)
        } else {
            Ok(None)
        }
    }

    /// [`open`](Self::open)'s body, with the commit record already armed. The
    /// declaration and the reachable load it performs are steps of their own; the
    /// overlay write below is what this step commits.
    fn open_committed_with(
        &mut self,
        doc: Document,
        retirement: Option<&mut super::retire::RetirementPermit>,
    ) {
        let mut retirement = retirement;
        if let Some(path) = uri_to_path(doc.uri())
            && let Some(declared) = declared_language_of(&doc, &path)
        {
            self.declare_language(&path, Some(declared));
        }
        let overlay_path = uri_to_path(doc.uri());
        let file_id = {
            // An open is **not** a publication: interning copies a
            // shard, and leaving that work in the ledger would make the next
            // publication report a different step's cost as its own.
            // [`last_publish_work`](Self::last_publish_work) therefore drains it
            // here — the ledger is measurement state, so no answer moves.
            let vfs = Arc::make_mut(&mut self.vfs);
            let file_id = vfs.intern(doc.uri());
            let _ = vfs.take_publish_work();
            file_id
        };
        if let Some(root_id) = overlay_path
            .as_deref()
            .and_then(|path| self.source_roots.root_for_path(path))
        {
            Arc::make_mut(&mut self.source_roots).set_file_root(file_id, root_id);
        }
        self.documents
            .insert(file_id, DocumentState { doc: Arc::new(doc) });
        // A freshly opened document has no recorded edit: whatever produced the
        // text the client sent is not an edit over a text this host holds.
        self.applied_edits.remove(&file_id);
        Self::bump_file_revision(&mut self.file_revisions, file_id);
        // The overlay is a change to exactly this path: a recorded
        // read of it is staled, and a read of any other file is not.
        match &overlay_path {
            Some(path) => self.bump_revision_for_path(path),
            None => self.bump_revision(),
        }
        // An open resource or build-profile document's text wins over the disk
        // for resource discovery and the name index: the surface is re-derived
        // from the overlay below.
        if let Some(retirement) = retirement.as_mut() {
            self.refresh_resource_index_with(retirement);
        }
    }

    /// Apply LSP content changes to an open document; bumps the revision.
    ///
    /// The document is mutated through [`Arc::make_mut`]: once a snapshot has
    /// been taken it owns a clone of the same `Arc`, so the immutable
    /// [`Document`] it holds keeps its text while the host edits its own
    /// copy.
    ///
    /// When `uri` is not open, returns [`EditError::NotOpen`]: there is no
    /// overlay to apply the edit to, which is a different statement from "the
    /// edit arrived too late" — the caller can only tell the client which
    /// document the server has not opened, and the answer is a `didOpen`, not a
    /// newer version.
    ///
    /// The [`EditOutcome`] an applied batch returns carries the positions it
    /// had to clamp — the one out-of-range shape LSP 3.17 defines, a
    /// `character` past its line's length — so the caller can report each clamp
    /// instead of applying it silently (`Document::apply_changes` carries the
    /// argument). A refused batch returns `Err` and no outcome: nothing was
    /// applied, so nothing was clamped.
    pub fn change(
        &mut self,
        uri: &str,
        version: i32,
        changes: &[lsp_types::TextDocumentContentChangeEvent],
    ) -> Result<EditOutcome, EditError> {
        self.change_with_admission(uri, version, changes, |_| Ok(()))
    }

    /// Check the staged immutable text before publishing an edit or its revision.
    pub(crate) fn change_with_admission(
        &mut self,
        uri: &str,
        version: i32,
        changes: &[lsp_types::TextDocumentContentChangeEvent],
        admit: impl FnOnce(&Document) -> Result<(), EditError>,
    ) -> Result<EditOutcome, EditError> {
        self.publishing(|host| {
            let refresh_config =
                host.resource_path_of(uri).is_some() || host.is_build_profile_uri(uri);
            let mut retirement = if refresh_config {
                Some(
                    host.reserve_retirements(1)
                        .map_err(|error| EditError::TransientRefused {
                            reason: error.to_string(),
                        })?,
                )
            } else {
                None
            };
            let Some(file_id) = host.vfs.file_id(uri) else {
                return Err(EditError::NotOpen { expected: version });
            };
            let Some(state) = host.documents.get_mut(&file_id) else {
                return Err(EditError::NotOpen { expected: version });
            };
            let mut doc = state.doc.as_ref().clone();
            let outcome = doc.apply_changes(version, changes)?;
            admit(&doc)?;
            state.doc = Arc::new(doc);
            // The one edit this batch replaced, when it was exactly one ranged
            // change: the record a later parse needs to reparse one top-level item
            // instead of the whole file. Anything else — a full replacement, a batch
            // of several changes — records nothing, so there is no provable
            // predecessor and the next parse is a whole-file one. `open` and
            // `close` clear it for the same reason.
            match outcome.edits.as_slice() {
                [edit] => {
                    host.applied_edits.insert(file_id, edit.clone());
                }
                _ => {
                    host.applied_edits.remove(&file_id);
                }
            }
            Self::bump_file_revision(&mut host.file_revisions, file_id);
            // An edit moves exactly the edited document's input revision
            // the file's parse key moves with it, and no other
            // path's dependency epoch does.
            match uri_to_path(uri) {
                Some(path) => host.bump_revision_for_path(&path),
                None => host.bump_revision(),
            }
            if let Some(retirement) = retirement.as_mut() {
                host.refresh_resource_index_with(retirement);
            }
            Ok(outcome)
        })
    }

    /// Close a document; bumps the revision when one was open. Returns whether
    /// an overlay was actually dropped, so a caller can report a `didClose` for
    /// a URI the server has nothing open for as the no-op it is (W5-F4's
    /// "every drop is observable").
    pub fn close(&mut self, uri: &str) -> bool {
        match self.try_close(uri) {
            CloseOutcome::Closed => true,
            CloseOutcome::NotOpen => false,
            CloseOutcome::Refused(error) => {
                self.last_retirement_refusal = Some(error);
                false
            }
        }
    }

    /// Strict close entry that distinguishes no overlay from admission refusal.
    pub fn try_close(&mut self, uri: &str) -> CloseOutcome {
        self.publishing(|host| {
            let Some(file_id) = host.vfs.file_id(uri) else {
                return CloseOutcome::NotOpen;
            };
            let config_moves =
                host.resource_path_of(uri).is_some() || host.is_build_profile_uri(uri);
            let mut retirement = if config_moves {
                match host.reserve_retirements(1) {
                    Ok(retirement) => Some(retirement),
                    Err(error) => return CloseOutcome::Refused(error),
                }
            } else {
                None
            };
            if host.documents.remove(&file_id).is_some() {
                // Closing falls back to the published disk text, whose predecessor
                // is not the overlay this host was editing.
                host.applied_edits.remove(&file_id);
                // A close withdraws exactly this path's overlay.
                match uri_to_path(uri) {
                    Some(path) => host.bump_revision_for_path(&path),
                    None => host.bump_revision(),
                }
                // Closing falls back to the published disk text, so an element
                // shard's declarations or the name index can change with it.
                if let Some(retirement) = retirement.as_mut() {
                    host.refresh_resource_index_with(retirement);
                }
                CloseOutcome::Closed
            } else {
                CloseOutcome::NotOpen
            }
        })
    }

    /// Replace the discovered project and SDK **without loading**: the pair a
    /// caller installs before starting a stepped build.
    ///
    /// [`reload_project`](Self::reload_project) is the one-call shape and does
    /// the load itself. A state owner that starts the build separately — so the
    /// message loop stays responsive while the project is read — needs the two
    /// halves apart, and this is the first half. Both setters are public for
    /// that reason and for no other; the load that follows is what publishes.
    pub fn set_project_and_sdk(
        &mut self,
        project: Arc<ProjectModel>,
        sdk: Arc<SdkModel>,
    ) -> Result<(), GenerationPublishError> {
        let sdk_moves = self.sdk != sdk;
        let project_moves = self.project != project;
        if !sdk_moves && !project_moves {
            return Ok(());
        }
        let slots = self.project_and_sdk_retirement_slots(&project, &sdk);
        let mut retirement = self.reserve_retirements(slots)?;
        self.publishing(|host| {
            host.apply_project_and_sdk_with(
                project,
                sdk,
                sdk_moves,
                project_moves,
                &mut retirement,
            );
        });
        self.note_publication_success();
        Ok(())
    }

    fn apply_project_and_sdk_with(
        &mut self,
        project: Arc<ProjectModel>,
        sdk: Arc<SdkModel>,
        sdk_moves: bool,
        project_moves: bool,
        retirement: &mut super::retire::RetirementPermit,
    ) {
        if sdk_moves {
            self.set_sdk_committed(sdk, retirement);
        }
        if project_moves {
            self.set_project_committed(project, false, retirement);
        }
    }

    /// Replace the SDK model (config change); bumps the revision when the model
    /// actually moved.
    ///
    /// Returns an admission error before changing live state. This fallible
    /// signature is an intentional source-incompatible analysis-layer API
    /// change; downstream callers must propagate the result.
    ///
    /// A rediscovery of unchanged inputs builds a **new** model that is equal
    /// to the held one. That is not a change: the model is a value (its
    /// lifecycle account is excluded from equality), so every fact derived from
    /// it — the published SDK inputs, the surface rows assembled from them, and
    /// a background build that compares the model by `Arc` identity — still
    /// holds. Moving the revision anyway would stale in-flight answers and
    /// rebuild the revision-keyed workspace index for nothing, which is why the
    /// equal case returns here exactly as [`set_project`](Self::set_project)
    /// already does.
    pub fn set_sdk(&mut self, sdk: Arc<SdkModel>) -> Result<(), GenerationPublishError> {
        if self.sdk == sdk {
            return Ok(());
        }
        let slots = 1 + usize::from(self.sys_table.is_some());
        let mut retirement = self.reserve_retirements(slots)?;
        self.publishing(|host| {
            host.set_sdk_committed(sdk, &mut retirement);
        });
        self.note_publication_success();
        Ok(())
    }

    fn set_sdk_committed(
        &mut self,
        sdk: Arc<SdkModel>,
        retirement: &mut super::retire::RetirementPermit,
    ) {
        let previous_sdk = std::mem::replace(&mut self.sdk, sdk);
        retirement.retire(previous_sdk);
        self.config_sdk_replacements = self
            .config_sdk_replacements
            .checked_add(1)
            .expect("config SDK generation overflow");
        // A new SDK has a new package set: the one surface preparation attempt
        // belongs to the old one.
        self.import_surface_attempted = false;
        self.import_surface_generation = None;
        // The system-resource table was read from the **previous** SDK:
        // withdraw it here so no surface refresh between this swap and the
        // next load can publish a table that outlived its model. The next
        // `build_config_inputs` reads the new SDK's table.
        if let Some(previous_table) = self.sys_table.take() {
            retirement.retire(previous_table);
        }
        self.bump_revision();
    }

    /// Atomically replace the discovered project and all derived source-root
    /// inputs.
    ///
    /// Returns an admission error before changing live state. This fallible
    /// signature is an intentional source-incompatible analysis-layer API
    /// change; downstream callers must propagate the result.
    ///
    /// The replacement state is fully constructed before any live field is
    /// changed. Open (and previously interned) files are then assigned using
    /// the new deepest-root plan. Existing snapshots retain the old project,
    /// registry, and file ownership through their `Arc`s.
    pub fn set_project(
        &mut self,
        project: Arc<ProjectModel>,
    ) -> Result<(), GenerationPublishError> {
        if self.project == project {
            return Ok(());
        }
        let slots = 3 + usize::from(self.sys_table.is_some());
        let mut retirement = self.reserve_retirements(slots)?;
        self.publishing(|host| host.set_project_committed(project, false, &mut retirement));
        self.note_publication_success();
        Ok(())
    }

    /// [`set_project`](Self::set_project)'s body, with the commit record armed.
    ///
    /// The whole replacement is one step: the new root plan, the rebound inputs,
    /// the withdrawn completeness claim and the rebuilt configuration surface
    /// describe **one** project, and a snapshot that saw some of them and not the
    /// rest would be a state no client sent.
    ///
    /// `keep_enumeration` is for the one caller that has proved the replacement
    /// does **not** move the target set: a watcher batch's manifest event whose
    /// new plan keeps every source-root directory where the old one had it
    /// ([`apply_watched_changes`](Self::apply_watched_changes)). Rebinding the
    /// published inputs to the new roots and rebuilding the configuration is
    /// still required — the plan's *configuration* may have moved — but the last
    /// enumeration remains the honest target set of the same directories, so the
    /// claim and its evidence stay instead of being withdrawn until a reload.
    fn set_project_committed(
        &mut self,
        project: Arc<ProjectModel>,
        keep_enumeration: bool,
        retirement: &mut super::retire::RetirementPermit,
    ) {
        let project_source_roots = ProjectSourceRoots::from_project(&project);
        let mut source_roots = project_source_roots.registry();
        for raw in 0..self.vfs.len() {
            let raw = u32::try_from(raw).expect("VFS length already fits FileId");
            let file_id = FileId::from_raw(raw);
            let Some(uri) = self.vfs.uri(file_id) else {
                continue;
            };
            if let Some(root_id) = uri_to_path(uri)
                .as_deref()
                .and_then(|path| project_source_roots.root_for_path(path))
            {
                source_roots.set_file_root(file_id, root_id);
            }
        }

        // Closed-file inputs follow the same rule as open documents: the new
        // plan re-binds every published path, and a root change moves the
        // input's revision because its parse config moved with it.
        let paths: Vec<PathBuf> = self.inputs.file_paths().cloned().collect();
        let mut rebound = false;
        let inputs = Arc::make_mut(&mut self.inputs);
        for path in paths {
            let Some(input) = inputs.file(&path) else {
                continue;
            };
            let root = project_source_roots.root_for_path(&path);
            if input.source_root != root {
                let text = input.text.clone();
                let language = input.language;
                inputs.set_file_text(&path, text, root, language);
                rebound = true;
            }
        }
        if rebound {
            inputs.touch();
        }
        // A project replacement is not a publication: rebinding
        // every published path can copy many shards, and that work must never
        // be reported as the next publication's own.
        let _ = inputs.take_publish_work();

        let previous_project = std::mem::replace(&mut self.project, project);
        retirement.retire(previous_project);
        self.config_project_replacements = self
            .config_project_replacements
            .checked_add(1)
            .expect("config project generation overflow");
        self.project_source_roots = project_source_roots;
        let previous_roots = std::mem::replace(&mut self.source_roots, Arc::new(source_roots));
        retirement.retire(previous_roots);
        // A new project's importable target set is a different set: the one SDK
        // surface preparation attempt (and its generation) belongs to the old
        // project.
        self.import_surface_attempted = false;
        self.import_surface_generation = None;
        // The new project's targets have not been enumerated yet: until a
        // preload publishes them the table must not claim completeness. The
        // enumeration the old claim rested on is gone with it — except when the
        // caller proved the target set did not move (`keep_enumeration`).
        if !keep_enumeration {
            self.withdraw_input_completeness();
            self.enumerated_targets.clear();
        }
        // Source-root identities are only meaningful inside one project
        // registry, so a project replacement drops every entry rather than
        // trusting an id to mean the same root.
        self.parse_cache.clear();
        // The configuration surface is a function of the project model, so the
        // replacement rebuilds it here: the new layout takes effect before the
        // next load, and the registry is re-driven for the new project's
        // toolchain on this (state-owner) thread.
        let rebuilt = self.build_config_inputs(retirement);
        self.replace_config(rebuilt, retirement);
        self.bump_revision();
    }

    /// Set the resolved syntax inputs for one source root.
    pub fn set_source_root_config(&mut self, root_id: SourceRootId, config: SourceRootConfig) {
        if self.source_roots.config(root_id) == Some(config) {
            return;
        }
        Arc::make_mut(&mut self.source_roots).set_config(root_id, config);
        // A source-root move changes the `ParseConfig` of every file the root
        // owns while moving **no** input revision and **no** file revision
        // (measured: `tests/database/query_cache.rs`), so it is exactly the case the key
        // covers and an explicit drop makes the memory move too. Only that
        // root's entries go.
        self.parse_cache.invalidate_source_root(root_id);
        self.bump_revision();
    }

    /// Associate a URI with a source root, interning it when project loading
    /// discovers the file before the editor opens it.
    pub fn set_file_source_root(&mut self, uri: &str, root_id: SourceRootId) -> FileId {
        // A root binding is not a publication: the interning it
        // performs is drained here so the next publication's report stays that
        // publication's own work.
        let file_id = {
            let vfs = Arc::make_mut(&mut self.vfs);
            let file_id = vfs.intern(uri);
            let _ = vfs.take_publish_work();
            file_id
        };
        if self.source_roots.file_root(file_id) != Some(root_id) {
            Arc::make_mut(&mut self.source_roots).set_file_root(file_id, root_id);
            self.bump_revision();
        }
        file_id
    }

    /// Capture an immutable snapshot of the current state.
    pub fn snapshot(&self) -> AnalysisSnapshot {
        let documents = self
            .documents
            .iter()
            .map(|(file_id, state)| (*file_id, state.doc.clone()))
            .collect();
        let file_revisions = self
            .documents
            .keys()
            .map(|file_id| {
                let revision = self.file_revisions.get(file_id).copied().unwrap_or(0);
                (*file_id, revision)
            })
            .collect();
        AnalysisSnapshot::new(
            self.project.clone(),
            self.sdk.clone(),
            SnapshotInputs {
                loader_io: self.loader_io.clone(),
                inputs: self.inputs.clone(),
                vfs: self.vfs.clone(),
                source_roots: self.source_roots.clone(),
                parse_cache: self.parse_cache.clone(),
                specifier_resolutions: self.specifier_resolutions.clone(),
                module_loads: self.module_loads.clone(),
                shared_inputs: self.shared_inputs.clone(),
                semantic: self.semantic.clone(),
                inference: self.inference.clone(),
                surface: self.surface_cell.clone(),
                import_path_index: self.import_path_index_cell.clone(),
                member_candidates: self.member_candidate_cell.clone(),
                symbol_index: self.symbol_index_cell.clone(),
                config: self.config.clone(),
                incremental_counters: self.incremental_counters.clone(),
                applied_edits: self.applied_edits.clone(),
            },
            SnapshotIdentity {
                revision: self.revision,
                session: self.session,
            },
            InputObservation::new(self.input_completeness, self.load_generation()),
            documents,
            file_revisions,
        )
        // The host's input-move index travels with the snapshot: it is what
        // lets the answer's read set be judged against the moves that follow
        // The epoch is captured here, with the frozen inputs.
        .with_dependency_epochs(self.dependency_epochs.clone())
        .with_canonical_paths(self.canonical_paths.clone())
    }

    /// Paths whose provider/private-input charges survive the current host
    /// generation. This is the snapshot-free source for publication
    /// maintenance; a full snapshot is only needed for analysis answers.
    pub(crate) fn publication_input_paths(&self) -> PublicationInputPaths {
        let mut aliases: BTreeSet<_> = self.inputs.file_paths().cloned().collect();
        let mut retained = aliases.clone();
        for state in self.documents.values() {
            match uri_to_path(state.doc.uri()) {
                Some(path) => {
                    aliases.insert(path.clone());
                    retained.insert(path);
                }
                None => {
                    retained.insert(PathBuf::from(state.doc.uri()));
                }
            }
        }
        PublicationInputPaths {
            aliases: aliases.into_iter().collect(),
            retained: retained.into_iter().collect(),
        }
    }

    /// The host's input-move index. It exists once per host and is
    /// shared by every snapshot, so a test can move a path and ask the same
    /// index a snapshot judged against.
    pub fn dependency_epochs(&self) -> &Arc<DependencyEpochs> {
        &self.dependency_epochs
    }

    pub fn project(&self) -> &ProjectModel {
        &self.project
    }

    pub fn document(&self, uri: &str) -> Option<&DocumentState> {
        let file_id = self.vfs.file_id(uri)?;
        self.documents.get(&file_id)
    }

    pub fn file_id(&self, uri: &str) -> Option<FileId> {
        self.vfs.file_id(uri)
    }

    pub fn file_revision(&self, file_id: FileId) -> Option<u64> {
        self.file_revisions.get(&file_id).copied()
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Move the host revision: the one place a revision moves.
    ///
    /// Every snapshot-visible change goes through here — a published input, a
    /// rebound root, a document edit, a project or SDK replacement, a
    /// withdrawn completeness claim — so "two snapshots sharing one revision
    /// do not disagree about anything a snapshot can see" (module docs) is one
    /// rule at one site rather than a statement each mutating method repeats.
    /// A new mutating entry point that forgets it is the failure mode the
    /// single site exists to make visible.
    ///
    /// Nothing else has to happen on a move: every revision-keyed memo the
    /// host keeps ([`workspace_index`](Self::workspace_index),
    /// [`published_inputs_for`](Self::published_inputs_for),
    /// [`prepare_project_answer`](Self::prepare_project_answer)) stores the
    /// revision it was built for and compares, so the bump *is* the
    /// invalidation.
    ///
    /// The move is also attributed to the dependency index. This
    /// entry is the **conservative** default — a change that cannot be named
    /// as a set of paths — and the entrances whose cause *is* a set of paths
    /// refine it ([`bump_revision_for_path`](Self::bump_revision_for_path),
    /// [`bump_revision_for_paths`](Self::bump_revision_for_paths)). A new
    /// mutating entrance that uses the default therefore over-invalidates
    /// in-flight answers, which is the safe direction; one that refines it
    /// must be able to name every input it moved.
    fn bump_revision(&mut self) {
        self.bump_revision_caused(RevisionCause::Structural);
    }

    /// Move the revision for a change fully described by one path (a document
    /// overlay open, edit or close).
    fn bump_revision_for_path(&mut self, path: &Path) {
        self.bump_revision_caused(RevisionCause::Paths(vec![path.to_path_buf()]));
    }

    /// Move the revision for a change fully described by `paths` — an input
    /// transaction's delta. `paths` must not be empty: an empty list would move
    /// the revision without moving any dependency epoch, which is the one state
    /// the index must not reach.
    fn bump_revision_for_paths(&mut self, paths: Vec<PathBuf>) {
        debug_assert!(
            !paths.is_empty(),
            "a path-attributed revision move names at least one path"
        );
        self.bump_revision_caused(RevisionCause::Paths(paths));
    }

    fn bump_revision_caused(&mut self, cause: RevisionCause) {
        self.revision = self.revision.checked_add(1).expect("revision overflow");
        // The live public-surface generation survives the move:
        // it is told *what* moved, not merely that a revision moved, so the next
        // ask can decide whether any module's published surface did. A
        // path-attributed move names the files; the conservative default is
        // structural (it can move every module's identity).
        match cause {
            RevisionCause::Paths(paths) => {
                self.surface_cell.note_paths(self.revision, &paths);
                self.member_candidate_cell.note_paths(self.revision, &paths);
                self.dependency_epochs
                    .note_paths(paths.iter().map(PathBuf::as_path));
            }
            RevisionCause::StoredOverlay => {
                self.surface_cell.note_paths(self.revision, &[]);
                self.member_candidate_cell.note_paths(self.revision, &[]);
            }
            RevisionCause::Structural => {
                self.surface_cell.note_structural(self.revision);
                self.member_candidate_cell.note_structural(self.revision);
                self.dependency_epochs.note_structural();
            }
        }
    }

    /// Record that a snapshot-visible derived surface moved with a revision
    /// move that was already attributed to paths: the configuration surface a
    /// watcher batch or an overlay re-derived. See
    /// [`crate::analysis::dependencies`] for why an unattributable move stales
    /// every recorded read set.
    fn note_structural_change(&self) {
        self.dependency_epochs.note_structural();
        // The same move can arrive inside an already-attributed revision (a
        // refreshed resource index riding an overlay publication): the live
        // surface must treat it as structural too, or it would keep a
        // generation the new configuration surface no longer describes.
        self.surface_cell.note_structural(self.revision);
        self.member_candidate_cell.note_structural(self.revision);
    }

    fn bump_file_revision(revisions: &mut HashMap<FileId, u64>, file_id: FileId) {
        let revision = revisions.entry(file_id).or_insert(0);
        *revision = revision.checked_add(1).expect("file revision overflow");
    }
}

/// Whether one listing group holds an entry with this file name. Comparison is
/// by name, not by full path, because a listing records the paths the provider
/// returned while the store's keys are canonicalized ([`path_key`]).
fn holds_name(entries: &[PathBuf], name: &std::ffi::OsStr) -> bool {
    entries.iter().any(|entry| entry.file_name() == Some(name))
}

/// Whether `key` is strictly below `dir`; both are already canonicalized by
/// [`path_key`], and `Path::starts_with` compares path components, so `/a/bc`
/// is not below `/a/b`.
fn is_below(key: &Path, dir: &Path) -> bool {
    key != dir && key.starts_with(dir)
}

/// A registry in which every role is `Unavailable` for `reason`.
///
/// Used when a DevEco root *is* known but its version cannot be derived: the
/// adapter must not guess a version-stamped path, so nothing is loaded and the
/// reason is recorded on every role rather than silently degrading to `NoSchema`
/// (which would claim "no schema exists" instead of "this one could not be
/// read").
fn unavailable_registry(reason: &str) -> SchemaRegistry {
    let states: BTreeMap<ConfigRole, RoleSchemaState> = ConfigRole::ALL
        .iter()
        .map(|role| {
            (
                *role,
                RoleSchemaState::Unavailable {
                    reason: reason.to_string(),
                },
            )
        })
        .collect();
    SchemaRegistry::from_states(states, ConfigLimits::default())
}

/// The resource roots a published snapshot can actually answer for, in the
/// **definition-priority order** the index records, plus the reasons the caller
/// knows the set is short.
///
/// For each module: the `<source set>/resources` of every source set the served
/// product activates, then `<module>/src/main/resources`; then
/// `<project>/AppScope/resources`; then the resource root of every **declared**
/// dependency ([`ResourceDependencies`]) that the load observed.
///
/// # The priority order
///
/// The order is the priority: [`build_index`] ranks a declaration's file by the
/// **first** root that contains it, so a source-set file outranks a `src/main`
/// file of the same module, and `AppScope` is last. Nothing else re-sorts the
/// layers — [`ResourceVisibility::variants`] preserves this order — so the
/// recorded rule ("a name-specific source set overlays the base layer, source
/// sets order by target name, `AppScope` is farthest") has exactly one
/// implementation, here.
///
/// # Omission and degradation
///
/// A root no load observed (no listing and no published file below it) is
/// **omitted**: including it would make a project without an
/// `AppScope/resources` directory report a permanently incomplete index, which
/// would suppress the missing-resource diagnostics that a complete index is
/// allowed to emit. An observed but empty root stays in — it is the project's
/// own statement that the directory exists.
///
/// The omission is not the end of the story for a **dependency**: the
/// visibility query compares the declared dependency scopes against the roots
/// this function kept and reports a dependency it never saw as
/// [`VisibilityCompleteness::Incomplete`]. A project with no `AppScope` is
/// simply empty at the bottom tier, which is not a gap.
///
/// A **degraded plan** is different, and it is why this returns reasons: a plan
/// that could not read the project's build-profile, or that hit its per-module
/// target bound, may be missing a source set whose resources the project does
/// declare. The reasons make the index `Partial`, which is what stops a
/// missing-resource diagnostic from being emitted over a set that may be short.
/// A source set the plan *did* prove is observed by construction — the plan's
/// proof is the same published listing this function checks — so it never
/// contributes a reason here.
///
/// [`VisibilityCompleteness::Incomplete`]: crate::resources::VisibilityCompleteness::Incomplete
/// [`ResourceVisibility::variants`]: crate::resources::ResourceVisibility::variants
fn resource_roots(
    snapshot: &AnalysisSnapshot,
    dependencies: &ResourceDependencies,
    plan: &ProductPlan,
) -> (Vec<ResourceRoot>, Vec<String>) {
    let mut roots = Vec::new();
    let mut pushed: BTreeSet<(PathBuf, ResourceScope)> = BTreeSet::new();
    let mut push = |dir: PathBuf, scope: ResourceScope| {
        if !pushed.insert((dir.clone(), scope.clone())) {
            return;
        }
        let observed = snapshot.inputs().dir(&dir).is_some()
            || snapshot
                .inputs()
                .file_paths()
                .any(|path| path == &dir || is_below(path, &dir));
        if observed {
            roots.push(ResourceRoot { dir, scope });
        }
    };
    for module in &snapshot.project.modules {
        for source_set in plan.source_sets_of(&module.name) {
            push(
                path_key(&source_set.resource_root),
                ResourceScope::Module(module.name.clone()),
            );
        }
        push(
            path_key(&module_resource_root(&module.root)),
            ResourceScope::Module(module.name.clone()),
        );
    }
    push(
        path_key(&app_scope_resource_root(&snapshot.project.root)),
        ResourceScope::AppScope,
    );
    for module in &snapshot.project.modules {
        for dependency in dependencies.of_module(&module.name) {
            let Some(root) = dependency.resource_root.as_deref() else {
                // An unresolved dependency has no directory to walk; the
                // visibility query reports it as missing rather than the load
                // inventing one.
                continue;
            };
            push(path_key(root), dependency.scope());
        }
    }
    let mut degraded: Vec<String> = plan.degraded().to_vec();
    degraded.sort();
    degraded.dedup();
    (roots, degraded)
}

impl AnalysisHost {
    /// The published-inputs view ([`published_inputs_snapshot`]) for
    /// `snapshot`'s revision, built **at most once per revision**.
    ///
    /// # Why this is cached here
    ///
    /// Building the view is a deep copy of the whole published input table
    /// ([`Inputs`] is five `BTreeMap`s) plus a fresh [`Vfs`] and source-root
    /// registry, and the request layer asks for it on **every**
    /// `textDocument/prepareRename` and `textDocument/rename` — a request the
    /// editor sends as the caret moves. Nothing about the answer changes
    /// between two requests at one revision, so paying that copy once per
    /// revision rather than once per request is the whole point.
    ///
    /// # Why the key is the snapshot's revision
    ///
    /// Not the host's own. The caller passes the snapshot it is about to
    /// decide against, and a caller holding a *stale* snapshot must not be
    /// answered from a view built for a newer one. The view is a pure function
    /// of the snapshot's own visible state, and the host invariant "two
    /// snapshots sharing one revision do not disagree about anything a
    /// snapshot can see" is what makes the revision a sufficient key: same
    /// revision, same inputs, same documents, same view. A snapshot from an
    /// older revision simply misses and is served by the rebuild below — and
    /// the cache holds one entry, so it does not accumulate.
    ///
    /// # Cost
    ///
    /// One extra published input table is retained until the revision moves
    /// (the parse cache inside is shared, not copied). That is the price of the
    /// cache; [`published_inputs_builds`](Self::published_inputs_builds)
    /// measures the trade, and the rename pins assert it.
    pub fn published_inputs_for(&self, snapshot: &AnalysisSnapshot) -> Arc<AnalysisSnapshot> {
        let mut cached = self.published_inputs.borrow_mut();
        if let Some((revision, view)) = cached.as_ref()
            && *revision == snapshot.revision
        {
            return Arc::clone(view);
        }
        self.published_inputs_builds
            .set(self.published_inputs_builds.get() + 1);
        let (view, work) = published_inputs_snapshot(snapshot);
        self.published_inputs_work.set(work);
        let view = Arc::new(view);
        *cached = Some((snapshot.revision, Arc::clone(&view)));
        view
    }

    /// The generation the gate's own view carries, read **live** from the host
    /// rather than from a revision-keyed cache.
    ///
    /// [`published_inputs_for`](Self::published_inputs_for) is keyed by
    /// revision, and `Building` deliberately moves no revision: a snapshot in
    /// flight is derived state, not a published fact. So a gate that read the
    /// generation out of a cached view could hold a stale `Ready` across the
    /// start of a build. Reading the host's live answer is what keeps that from
    /// happening, and it is cheap — the generation is a copy of a `Copy` enum.
    pub fn gate_load_generation(&self) -> LoadGeneration {
        self.load_generation()
    }

    /// How many times this host built the published-inputs view: measurement
    /// state for the "once per revision" evidence, never read by an answer.
    pub fn published_inputs_builds(&self) -> usize {
        self.published_inputs_builds.get()
    }

    /// The copy-on-write work the **last** published-inputs view cost (issue
    ///
    /// Measurement state, like [`published_inputs_builds`](Self::published_inputs_builds).
    /// The gate's input table **shares** the host's shards with the request's
    /// own snapshot, so the only entries a gate build copies are the ones its
    /// overlay writes; this reports them, and a test or a benchmark checks the
    /// bound against it.
    pub fn published_inputs_work(&self) -> ShardCopy {
        self.published_inputs_work.get()
    }
}

/// What a background build's outcome did to the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildPublication {
    /// The outcome was applied. `moved` says whether the publication moved the
    /// host revision (a load that published nothing did not); `dropped` counts
    /// the changes the state owner had already moved past, which are the stale
    /// entries the dependency-epoch rule refused to write; `targets` is the
    /// check-target enumeration a project build carried — `Some`, even when it
    /// is empty, because an enumeration of nothing is a project fact that must
    /// **replace** the previous generation's list, and `None` for an
    /// import-surface build, which carries no enumeration at all and leaves the
    /// held one alone — and `report` is what the load read, for
    /// the session's own reporting.
    Published {
        moved: bool,
        dropped: usize,
        targets: Option<Vec<PathBuf>>,
        report: LoadReport,
    },
    /// Admission changed before the worker's reserved commit. Nothing was
    /// applied; the attempted generation is now a terminal refusal for this
    /// revision, so waiters must be answered rather than re-dispatched.
    Refused(GenerationPublishError),
    /// The plan's world was replaced while the build ran, so nothing was
    /// applied: the outcome describes a project or SDK the host no longer has,
    /// or state the plan's epoch cannot speak for.
    Discarded { reason: &'static str },
}

/// The generation a whole-project load **earned**, from its own report.
///
/// One rule for every whole-project load — the request-scoped attempt, the
/// stepped build's terminal step and a background build would drift apart if
/// each spelled it: a load the budget cut, or one whose walk lost a path,
/// cannot be the whole project and settles
/// [`Failed`](LoadGeneration::Failed); anything else settles
/// [`Ready`](LoadGeneration::Ready).
fn earned_load_generation(load: &ProjectLoad) -> LoadGeneration {
    if load.report.truncated || !load.report.failures.is_empty() {
        LoadGeneration::Failed
    } else {
        LoadGeneration::Ready
    }
}

/// A snapshot that sees exactly what a load has published — the open documents
/// and the frozen input table — and **no provider**: the view the read-free
/// `features::rename::index_first_path` gate decides from (roadmap
/// `R2-RENAME-INDEX-FIRST`).
///
/// It is built from the very published state `snapshot` captured, so every
/// question whose inputs are published answers exactly as `snapshot` answers
/// it; the one difference is that a question whose text or listing no load
/// published answers "unpublished" instead of reading the provider. That is
/// what makes the gate's decisions a lower bound on what `snapshot` proves: a
/// decision this view can make is a decision no provider read would have
/// changed, and a decision that would need an unpublished input is not made —
/// the gate leaves it to the bounded attempt.
///
/// The open documents are also *published into* the input table
/// ([`publish_open_documents`]) because a specifier ladder reads directory
/// listings through the input view, not through the overlay: without that, an
/// import of an open file would be resolved by the provider (the
/// pre-index-first behavior) rather than by the file the editor holds, and the
/// gate could not decide an in-file shape anchored elsewhere.
///
/// The parser inputs are derived from an empty source-root plan, so a project
/// whose source roots configure the parser differently would parse the files
/// differently; the gate therefore refuses to decide anything when the anchor
/// file's own parser inputs differ from this snapshot's.
///
/// It carries **no** input-move index and no cancellation token of its own
/// its file ids are re-interned under a fresh VFS, so a read set
/// recorded here would name identities the host's index does not know. A
/// freshness question asked of this view therefore answers `Unproven` — the
/// conservative refusal — which is the safe direction for a view that exists to
/// *decide* whether a read-free attempt is warranted, never to answer a
/// request. The request's own snapshot is the one a worker answers from, and it
/// carries both.
pub(crate) fn published_inputs_snapshot(
    snapshot: &AnalysisSnapshot,
) -> (AnalysisSnapshot, ShardCopy) {
    let mut vfs = Vfs::new();
    // The documents and their revisions are one derivation (the snapshot's own
    // table pair, re-interned under this VFS): building the two maps by hand
    // here is how they could drift out of step.
    let (documents, file_revisions) = documents_under(snapshot, &mut vfs);
    // The base input table is **shared** with the request's snapshot: with the
    // sharded store this clone is refcounts on the shards, and the
    // overlay writes below copy only the shards they touch — the whole-table
    // copy every new revision used to pay is gone.
    let mut inputs = snapshot.inputs().clone();
    publish_open_documents(&mut inputs, snapshot);
    let work = inputs.take_publish_work();
    let view = AnalysisSnapshot::new(
        snapshot.project.clone(),
        snapshot.sdk.clone(),
        SnapshotInputs {
            loader_io: Arc::new(PublishedInputsOnly),
            inputs: Arc::new(inputs),
            vfs: Arc::new(vfs),
            source_roots: Arc::new(SourceRootRegistry::new()),
            parse_cache: snapshot.parse_cache().clone(),
            // This view has a different frozen input table and visibility.
            specifier_resolutions: Arc::new(SpecifierResolutionCache::new()),
            module_loads: Arc::new(ModuleLoadCache::new()),
            shared_inputs: snapshot.shared_inputs().cloned(),
            // The gate's view shares the host's semantic cache: the files it
            // loads are the same generations the request's snapshot reads, so a
            // summary built for one is a hit for the other.
            semantic: snapshot.semantic_cache().clone(),
            // The gate's view shares the host's inference memo too: the
            // rename gate answers type questions through the same query, so a
            // def it infers is an entry the request's snapshot can hit.
            inference: snapshot.inference_memo().clone(),
            // The same revision's cell, so the gate's view and the request's
            // own snapshot share one catalog build.
            surface: snapshot.surface_cell(),
            import_path_index: snapshot.import_path_index_cell(),
            member_candidates: snapshot.member_candidate_cell(),
            symbol_index: snapshot.symbol_index_cell(),
            config: Arc::clone(snapshot.config()),
            incremental_counters: snapshot.incremental_reparse_counters(),
            // Empty on purpose: the file ids in this view are re-interned under a
            // fresh VFS, so it has no edit record to key them by, and this view
            // exists for the rename gate rather than for interactive reparsing.
            // An empty record means no provable predecessor, which is a
            // whole-file parse — never a wrong one.
            applied_edits: HashMap::new(),
        },
        SnapshotIdentity {
            revision: snapshot.revision,
            session: snapshot.session(),
        },
        InputObservation::new(snapshot.input_completeness(), snapshot.load_generation()),
        documents,
        file_revisions,
    );
    (view, work)
}

/// `snapshot`'s open documents **re-interned** into `vfs`, with each
/// document's file revision beside it: the two tables
/// [`AnalysisSnapshot::new`] takes, built by one derivation.
///
/// The document table and the revision table are one piece of state — a
/// document whose revision row was forgotten would answer a different parse key
/// than the same document in `snapshot` does — so the pairing is one helper
/// rather than a loop each caller repeats. A revision `snapshot` cannot name
/// defaults to 0, which is what a document it never revised carries.
fn documents_under(
    snapshot: &AnalysisSnapshot,
    vfs: &mut Vfs,
) -> (HashMap<FileId, Arc<Document>>, HashMap<FileId, u64>) {
    let mut documents = HashMap::new();
    let mut file_revisions = HashMap::new();
    for document in snapshot.documents() {
        let file_id = vfs.intern(document.uri());
        let revision = snapshot
            .file_id(document.uri())
            .and_then(|real| snapshot.file_revision(real))
            .unwrap_or(0);
        documents.insert(file_id, document);
        file_revisions.insert(file_id, revision);
    }
    (documents, file_revisions)
}

/// Publish the open documents into a cloned input table, so the input **view**
/// (which the specifier ladder and the module graph read, and which an overlay
/// is not part of) can find them: each buffer becomes a file input, and each
/// parent directory gains a listing that names it.
///
/// A load publishes the same text, so the view and the overlay cannot disagree
/// about a file the editor holds; a directory that no load listed gains exactly
/// the names the editor has open, which is a *subset* of what a provider would
/// list. A specifier ladder that would have needed one of the missing names
/// therefore cannot resolve here, which keeps the gate's resolution a lower
/// bound (the gate answers `Some` and the attempt reads).
///
/// No size check of its own is needed here: a document's text is bounded by
/// [`MAX_INPUT_FILE_BYTES`] before it is ever built from a client's text (the
/// notification boundary refuses an oversized `didOpen`, and
/// [`Document::apply_changes`](crate::text::Document::apply_changes) refuses a
/// change whose result would cross the limit, as well as one whose running
/// text does), which is what keeps the overlay
/// and the seam publishing under one limit. An in-process host that opens a
/// larger `Document` through the public API is outside that story and is
/// reported as such by the text model, not silently absorbed here.
fn publish_open_documents(inputs: &mut Inputs, snapshot: &AnalysisSnapshot) {
    let mut by_dir: BTreeMap<PathBuf, Vec<PathBuf>> = BTreeMap::new();
    for document in snapshot.documents() {
        publish_document(inputs, snapshot, &document, &mut by_dir);
    }
    publish_listings(inputs, by_dir);
}

/// Publish one overlay document into `base`'s input table, recurring its parent
/// directory into `by_dir` for [`publish_listings`].
///
/// The source root and the language are `base`'s answers, not the document's:
/// an overlay changes a file's **text**, never which root owns it or how the
/// project parses it.
fn publish_document(
    inputs: &mut Inputs,
    base: &AnalysisSnapshot,
    document: &Document,
    by_dir: &mut BTreeMap<PathBuf, Vec<PathBuf>>,
) {
    let Some(path) = uri_to_path(document.uri()) else {
        return;
    };
    let source_root = base.file_input(&path).and_then(|input| input.source_root);
    let language = base.language_for_path(&path);
    // The overlay's own generation: publishing an open buffer into the frozen
    // inputs hands on the very generation and line index the document holds
    // (`Arc::from(document.text)` would copy the file). Since that
    // is `set_file_text`, so the rule holds for a mapped generation too — a
    // provider that published one does not pay a shared-allocation copy the
    // moment a client opens the buffer.
    inputs.set_file_text(&path, document.file_text().clone(), source_root, language);
    if let Some(parent) = path.parent() {
        by_dir.entry(parent.to_path_buf()).or_default().push(path);
    }
}

/// Add the overlay's files to their parent listings.
fn publish_listings(inputs: &mut Inputs, by_dir: BTreeMap<PathBuf, Vec<PathBuf>>) {
    for (dir, files) in by_dir {
        // The listing is kept whole, truncation flag included: publishing an
        // open document into a directory must not upgrade a truncated
        // enumeration into a complete one.
        let mut listing = inputs.dir(&dir).cloned().unwrap_or_default();
        for file in files {
            if !listing.files.contains(&file) {
                listing.files.push(file);
            }
        }
        listing.sort();
        inputs.set_dir(&dir, listing);
    }
}

/// Build one connection's query snapshot from a shared project base (issue
///
/// The base snapshot is the project's disk-only frozen state, shared by every
/// connection that resolved the same [`ProjectContextIdentity`]. This function
/// returns the same facts with `overlay` — one connection's open documents —
/// published on top:
///
/// * **The base is never mutated.** The input table is a shard-wise copy
///   so publishing an overlay path copies only the shards that
///   path hashes to; the base snapshot that other connections read keeps its
///   own entries.
/// * **The identity space is the base's.** The VFS is cloned and the overlay's
///   URIs are interned into it, so every [`FileId`] the base's source-root
///   table and caches name still names the same URI. Nothing from the document
///   overlay becomes a new global identity.
/// * **The query phase stays IO-free.** The derived view's provider is
///   [`PublishedInputsOnly`], exactly like
///   [`published_inputs_snapshot`]: a path neither the base nor the overlay
///   holds answers "not an input" instead of reading the filesystem.
///
/// `revision` is the connection's own revision (it moves on every overlay
/// edit), and `session` its identity, so two connections that open the same URI
/// at the same version still carry different snapshot identities.
///
/// [`ProjectContextIdentity`]: crate::shared_host::ProjectContextIdentity
pub(crate) fn overlay_snapshot(
    base: &AnalysisSnapshot,
    overlay: &[(Arc<Document>, u64)],
    revision: u64,
    session: u64,
) -> AnalysisSnapshot {
    debug_assert!(
        base.document_count() == 0,
        "a project base snapshot is disk-only; its overlay is per connection"
    );
    let mut vfs = base.vfs().clone();
    let mut inputs = base.inputs().clone();
    let mut by_dir: BTreeMap<PathBuf, Vec<PathBuf>> = BTreeMap::new();
    let mut documents = HashMap::with_capacity(overlay.len());
    let mut file_revisions = HashMap::with_capacity(overlay.len());
    {
        let interner = Arc::make_mut(&mut vfs);
        for (document, file_revision) in overlay {
            publish_document(&mut inputs, base, document, &mut by_dir);
            let file_id = interner.intern(document.uri());
            documents.insert(file_id, document.clone());
            file_revisions.insert(file_id, *file_revision);
        }
    }
    publish_listings(&mut inputs, by_dir);
    AnalysisSnapshot::new(
        base.project.clone(),
        base.sdk.clone(),
        SnapshotInputs {
            loader_io: Arc::new(PublishedInputsOnly),
            inputs: Arc::new(inputs),
            vfs,
            source_roots: base.source_roots().clone(),
            parse_cache: base.parse_cache().clone(),
            // This view has a different frozen input table and visibility.
            specifier_resolutions: Arc::new(SpecifierResolutionCache::new()),
            module_loads: Arc::new(ModuleLoadCache::new()),
            shared_inputs: base.shared_inputs().cloned(),
            semantic: base.semantic_cache().clone(),
            inference: base.inference_memo().clone(),
            surface: base.surface_cell(),
            import_path_index: base.import_path_index_cell(),
            member_candidates: base.member_candidate_cell(),
            symbol_index: base.symbol_index_cell(),
            config: Arc::clone(base.config()),
            incremental_counters: base.incremental_reparse_counters(),
            // Empty on purpose: this view is a derived query snapshot, not the
            // host that applies the edit, so it has no single predecessor for
            // an incremental reparse.
            applied_edits: HashMap::new(),
        },
        SnapshotIdentity { revision, session },
        InputObservation::new(base.input_completeness(), base.load_generation()),
        documents,
        file_revisions,
    )
}

/// The provider seam of [`published_inputs_snapshot`]: it answers nothing, so a
/// path the frozen inputs do not hold is *unpublished* rather than read. It
/// performs no IO of its own and is never the request's provider, so using it
/// cannot add a provider call to the request.
#[derive(Debug)]
struct PublishedInputsOnly;

impl LoaderIo for PublishedInputsOnly {
    /// `NotFound` for every path, including a path the frozen inputs hold: this
    /// view answers only what it already has, and a miss must reach no provider.
    /// It therefore also has no size to report — the trait's default (`None`)
    /// says exactly that — and can never return text, so the seam's per-file
    /// size cap (`MAX_INPUT_FILE_BYTES`) has nothing to refuse here.
    fn read_text(&self, file: &Path) -> Result<Arc<str>, InputError> {
        Err(InputError::not_found(file))
    }

    fn read_dir_page(
        &self,
        dir: &Path,
        _limit: usize,
        _after: Option<&DirCursor>,
    ) -> Result<DirPage, InputError> {
        Err(InputError::not_found(dir))
    }
}

/// Resolve a declared resource directory: an absolute spelling stays as
/// declared, a relative one is relative to the module root.
fn declared_directory(module_root: &Path, text: &str) -> PathBuf {
    // The path model treats both separators as separators, so a Windows-spelled
    // declaration must normalize to the same candidate the rule resolves.
    let text = text.replace('\\', "/");
    let absolute = text.starts_with('/')
        || (text.len() >= 3
            && text.as_bytes()[0].is_ascii_alphabetic()
            && text.as_bytes()[1] == b':'
            && matches!(text.as_bytes()[2], b'/'));
    // The published inputs use the normalized lexical form, so a declared
    // `./src/main/resources` must compare equal to the document path without
    // the `.` component.
    if absolute {
        path_key(Path::new(&text))
    } else {
        path_key(&module_root.join(&text))
    }
}

/// The profile name a `module.appStartup` value names, when it is a
/// `$profile:` reference. Only that spelling names a profile document; an
/// unexpanded template or a plain string stays unclaimed rather than guessing a
/// file.
fn startup_profile_name(value: &str) -> Option<&str> {
    let name = value.strip_prefix("$profile:")?;
    if name.is_empty()
        || !name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '.'))
    {
        return None;
    }
    Some(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::SdkVersions;
    use crate::project::model::ModuleModel;
    use crate::syntax::{LanguageMode, SyntaxFeature};
    use crate::text::LanguageKind;
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};

    const URI: &str = "file:///workspace/project/a.ets";

    #[test]
    fn derived_input_views_do_not_reuse_a_same_revision_specifier_resolution() {
        let host = AnalysisHost::new(test_project(), Arc::new(SdkModel::empty()));
        let base = host.snapshot();
        let importer = Path::new("/workspace/project/a.ets");
        let target = PathBuf::from("/workspace/project/b.ets");
        base.remember_specifier_resolution(importer, "./b", &Arc::from([target.clone()]));

        let (published, _) = published_inputs_snapshot(&base);
        assert_eq!(published.revision, base.revision);
        assert!(
            published
                .remembered_specifier_resolution(importer, "./b")
                .is_none()
        );
        published.remember_specifier_resolution(importer, "./b", &Arc::from([]));
        assert_eq!(
            base.remembered_specifier_resolution(importer, "./b")
                .as_deref(),
            Some(std::slice::from_ref(&target))
        );
    }

    #[test]
    fn cancelled_specifier_resolution_does_not_publish_a_negative_entry() {
        let host = AnalysisHost::new(test_project(), Arc::new(SdkModel::empty()));
        let base = host.snapshot();
        let token = crate::cancel::CancelToken::new();
        token.cancel();
        let cancelled = base.clone().with_cancellation(token);
        let importer = Path::new("/workspace/project/a.ets");

        cancelled.remember_specifier_resolution(importer, "./b", &Arc::from([]));
        assert!(
            base.remembered_specifier_resolution(importer, "./b")
                .is_none()
        );
    }

    #[test]
    fn an_old_specifier_resolution_cannot_evict_the_current_revision() {
        let cache = SpecifierResolutionCache::new();
        let importer = Path::new("/workspace/project/a.ets");
        let target = PathBuf::from("/workspace/project/b.ets");
        cache.insert(2, importer, "./b", &Arc::from([target.clone()]));
        cache.insert(1, importer, "./b", &Arc::from([]));
        assert_eq!(
            cache.get(2, importer, "./b").as_deref(),
            Some(std::slice::from_ref(&target))
        );
        assert!(cache.get(1, importer, "./b").is_none());
    }

    fn test_project() -> Arc<ProjectModel> {
        Arc::new(ProjectModel {
            effective: Default::default(),
            root: PathBuf::from("/workspace/project"),
            workspace_uri: "file:///workspace/project".to_string(),
            modules: Vec::new(),
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "test".to_string(),
        })
    }

    fn project_with_arkts_module() -> Arc<ProjectModel> {
        Arc::new(ProjectModel {
            effective: Default::default(),
            root: PathBuf::from("/workspace/project"),
            workspace_uri: "file:///workspace/project".to_string(),
            modules: vec![ModuleModel {
                name: "entry".to_string(),
                root: PathBuf::from("/workspace/project/entry"),
                source_root: PathBuf::from("/workspace/project/entry/src/main/ets"),
                language: crate::text::LanguageKind::ArkTs,
                dependencies: BTreeMap::new(),
                oh_modules_roots: Vec::new(),
                sdk: None,
            }],
            products: Vec::new(),
            sdk: SdkVersions {
                compile: Some("5.0.0(12)".to_string()),
                compatible: Some("4.1.0(11)".to_string()),
                target: Some("5.0.0(12)".to_string()),
            },
            issues: Vec::new(),
            config_digest: "test".to_string(),
        })
    }

    fn change(
        range: Option<lsp_types::Range>,
        text: &str,
    ) -> lsp_types::TextDocumentContentChangeEvent {
        lsp_types::TextDocumentContentChangeEvent {
            range,
            range_length: None,
            text: text.to_string(),
        }
    }

    fn range(start: (u32, u32), end: (u32, u32)) -> lsp_types::Range {
        lsp_types::Range {
            start: lsp_types::Position {
                line: start.0,
                character: start.1,
            },
            end: lsp_types::Position {
                line: end.0,
                character: end.1,
            },
        }
    }

    #[test]
    fn open_inserts_and_bumps_revision() {
        let mut host = AnalysisHost::new(test_project(), Arc::new(SdkModel::empty()));
        assert_eq!(host.revision(), 0);
        assert!(host.document(URI).is_none());
        host.open(Document::new(URI, 1, "hello"));
        assert_eq!(host.revision(), 1);
        let state = host.document(URI).expect("open document");
        assert_eq!(state.doc.text(), "hello");
        assert_eq!(state.doc.version(), 1);
        // Re-opening replaces the document (e.g. server open with newer text).
        host.open(Document::new(URI, 2, "world"));
        assert_eq!(host.revision(), 2);
        assert_eq!(host.document(URI).expect("reopened").doc.text(), "world");
    }

    #[test]
    fn change_applies_edits_and_bumps_revision() {
        let mut host = AnalysisHost::new(test_project(), Arc::new(SdkModel::empty()));
        host.open(Document::new(URI, 1, "hello, world"));
        host.change(URI, 2, &[change(Some(range((0, 5), (0, 5))), " there")])
            .unwrap();
        let state = host.document(URI).expect("open document");
        assert_eq!(state.doc.text(), "hello there, world");
        assert_eq!(state.doc.version(), 2);
        assert_eq!(host.revision(), 2);
        // Full replacement also works.
        host.change(URI, 3, &[change(None, "fresh")]).unwrap();
        assert_eq!(host.document(URI).expect("doc").doc.text(), "fresh");
        assert_eq!(host.revision(), 3);
    }

    #[test]
    fn change_rejects_stale_version_without_bumping() {
        let mut host = AnalysisHost::new(test_project(), Arc::new(SdkModel::empty()));
        host.open(Document::new(URI, 5, "text"));
        let err = host
            .change(URI, 5, &[change(None, "x")])
            .expect_err("equal version is stale");
        assert_eq!(err, EditError::VersionTooOld { current: 5, new: 5 });
        assert_eq!(host.document(URI).expect("doc").doc.text(), "text");
        assert_eq!(host.revision(), 1);
    }

    #[test]
    fn change_missing_document_is_not_open() {
        let mut host = AnalysisHost::new(test_project(), Arc::new(SdkModel::empty()));
        let err = host
            .change("file:///workspace/project/closed.ets", 3, &[])
            .expect_err("closed document");
        assert_eq!(err, EditError::NotOpen { expected: 3 });
    }

    #[test]
    fn close_removes_and_bumps_only_when_open() {
        let mut host = AnalysisHost::new(test_project(), Arc::new(SdkModel::empty()));
        host.open(Document::new(URI, 1, "text"));
        host.close(URI);
        assert_eq!(host.revision(), 2);
        assert!(host.document(URI).is_none());
        // Closing again is a no-op: revision stays put.
        host.close(URI);
        assert_eq!(host.revision(), 2);
    }

    #[test]
    fn snapshot_stays_immutable_across_changes() {
        let mut host = AnalysisHost::new(test_project(), Arc::new(SdkModel::empty()));
        host.open(Document::new(URI, 1, "old text"));
        let before = host.snapshot();
        host.change(URI, 2, &[change(None, "new text")]).unwrap();
        // The captured snapshot keeps the pre-edit document.
        assert_eq!(
            before.document(URI).expect("snapshot doc").text(),
            "old text"
        );
        assert_eq!(before.revision, 1);
        let after = host.snapshot();
        assert_eq!(
            after.document(URI).expect("snapshot doc").text(),
            "new text"
        );
        assert_eq!(after.revision, 2);
    }

    #[test]
    fn file_id_survives_close_and_reopen() {
        let mut host = AnalysisHost::new(test_project(), Arc::new(SdkModel::empty()));
        host.open(Document::new(URI, 1, "first"));
        let file_id = host.file_id(URI).expect("interned file");
        let first_revision = host.file_revision(file_id).expect("file revision");

        host.close(URI);
        assert_eq!(host.file_id(URI), Some(file_id));
        assert!(host.document(URI).is_none());

        host.open(Document::new(URI, 2, "second"));
        assert_eq!(host.file_id(URI), Some(file_id));
        assert!(host.file_revision(file_id).expect("file revision") > first_revision);
        let snapshot = host.snapshot();
        assert_eq!(snapshot.file_id(URI), Some(file_id));
        assert_eq!(snapshot.uri(file_id), Some(URI));
        assert_eq!(
            snapshot
                .document_by_id(file_id)
                .expect("open document")
                .text(),
            "second"
        );
    }

    #[test]
    fn changing_one_file_only_bumps_its_file_revision() {
        let uri_b = "file:///workspace/project/b.ets";
        let mut host = AnalysisHost::new(test_project(), Arc::new(SdkModel::empty()));
        host.open(Document::new(URI, 1, "a"));
        host.open(Document::new(uri_b, 1, "b"));
        let a = host.file_id(URI).expect("a id");
        let b = host.file_id(uri_b).expect("b id");
        let a_revision = host.file_revision(a).expect("a revision");
        let b_revision = host.file_revision(b).expect("b revision");

        host.change(uri_b, 2, &[change(None, "changed b")]).unwrap();

        assert_eq!(host.file_revision(a), Some(a_revision));
        assert!(host.file_revision(b).expect("b revision") > b_revision);
    }

    #[test]
    fn set_sdk_bumps_revision_and_reaches_snapshot() {
        let mut host = AnalysisHost::new(test_project(), Arc::new(SdkModel::empty()));
        let replacement = Arc::new(SdkModel::load(
            &crate::base_db::MemLoaderIo::new(),
            std::path::PathBuf::from("/workspace/sdk"),
        ));
        host.set_sdk(Arc::clone(&replacement))
            .expect("the SDK generation publishes");
        assert_eq!(host.revision(), 1);
        assert!(
            Arc::ptr_eq(&host.snapshot().sdk, &replacement),
            "the snapshot carries the replacement model"
        );
    }

    /// The input store's old generation is owned by the snapshots that pin it:
    /// a publication copies while a snapshot exists, and dropping the last
    /// snapshot releases the old store. It deliberately does not go through
    /// the host retirement queue (that would force copy-on-write and is not
    /// the ownership shape).
    #[test]
    fn dropping_a_snapshot_releases_the_old_input_generation() {
        let mut host = AnalysisHost::new(test_project(), Arc::new(SdkModel::empty()));
        publish_files(&mut host, "/workspace/project", 16);
        let pinned = host.snapshot();
        let weak = Arc::downgrade(pinned.inputs_arc());
        let mut change = InputTransaction::new();
        change.set_file(
            "/workspace/project/feature_000/file_000001.ets",
            Arc::from("export const released = 1;\n"),
            None,
            Some(LanguageKind::ArkTs),
        );
        let work = host.apply(change).store_work;
        assert!(
            work.copied_entries > 0,
            "the pinned snapshot forces the copy: {work:?}"
        );
        assert!(
            weak.upgrade().is_some(),
            "the old generation is still owned by the snapshot"
        );
        drop(pinned);
        assert!(
            weak.upgrade().is_none(),
            "the last snapshot releases the old input store"
        );
        assert_eq!(
            host.retired_generation_counts().0,
            0,
            "the input store is not routed through host_retire"
        );
    }

    /// The configuration surface is retired on replacement.
    #[test]
    fn replacing_config_retires_the_old_surface() {
        use crate::analysis::snapshot::ConfigInputs;
        let mut host = AnalysisHost::new(test_project(), Arc::new(SdkModel::empty()));
        let before = host.retired_generation_counts();
        let mut retirement = host.reserve_retirements(1).expect("retirement admission");
        host.replace_config(ConfigInputs::default(), &mut retirement);
        let after = host.retired_generation_counts();
        assert!(
            after.0 > before.0,
            "the replaced configuration is retired: {before:?} -> {after:?}"
        );
        assert!(host.quiesce_retired_generations(std::time::Duration::from_secs(30)));
        assert!(host.retired_generation_counts().1 >= after.0);
        assert_eq!(host.retired_generation_counts().2, 0);
        assert_eq!(host.retired_generation_counts().3, 0);
    }

    /// `set_sdk` retires the old SDK **and** the system-resource table read
    /// from it.
    #[test]
    fn replacing_sdk_retires_the_old_model_and_system_table() {
        let mut host = AnalysisHost::new(test_project(), Arc::new(SdkModel::empty()));
        // The build reads and installs the system-resource table, so the SDK
        // replacement has both an old model and an old table to retire.
        let mut retirement = host.reserve_retirements(1).expect("retirement admission");
        let _ = host.build_config_inputs(&mut retirement);
        let before = host.retired_generation_counts();
        host.set_sdk(Arc::new(SdkModel::load(
            &crate::base_db::MemLoaderIo::new(),
            std::path::PathBuf::from("/workspace/sdk"),
        )))
        .expect("the SDK generation publishes");
        let after = host.retired_generation_counts();
        assert!(
            after.0 >= before.0 + 2,
            "the SDK and its system table are retired: {before:?} -> {after:?}"
        );
        assert!(host.quiesce_retired_generations(std::time::Duration::from_secs(30)));
        assert_eq!(host.retired_generation_counts().2, 0);
        assert_eq!(host.retired_generation_counts().3, 0);
    }

    /// Replacing the SDK retires the old model; the quiesce barrier is the
    /// deterministic point at which the old allocation is gone.
    #[test]
    fn replacing_sdk_retires_the_old_model_and_quiesce_drops_it() {
        let mut host = AnalysisHost::new(test_project(), Arc::new(SdkModel::empty()));
        let replacement = Arc::new(SdkModel::load(
            &crate::base_db::MemLoaderIo::new(),
            std::path::PathBuf::from("/workspace/sdk"),
        ));
        let before = host.retired_generation_counts();
        host.set_sdk(replacement)
            .expect("the SDK generation publishes");
        let after = host.retired_generation_counts();
        assert!(
            after.0 > before.0,
            "the replaced SDK is retired: {before:?} -> {after:?}"
        );
        assert!(
            host.quiesce_retired_generations(std::time::Duration::from_secs(30)),
            "the dropper converges: {:?}",
            host.retired_generation_counts()
        );
        assert!(
            host.retired_generation_counts().1 >= after.0,
            "every retired value is dropped: {:?}",
            host.retired_generation_counts()
        );
        assert_eq!(host.retired_generation_counts().2, 0, "no auxiliary drops");
        assert_eq!(host.retired_generation_counts().3, 0, "no drop panics");
    }

    #[test]
    fn saturated_reclamation_refuses_publication_and_keeps_the_old_generation() {
        use std::sync::mpsc;

        struct BlockingDrop {
            started: Option<mpsc::Sender<()>>,
            release: mpsc::Receiver<()>,
        }
        impl Drop for BlockingDrop {
            fn drop(&mut self) {
                if let Some(started) = self.started.take() {
                    started.send(()).expect("the test observes the active drop");
                }
                let _ = self.release.recv();
            }
        }

        let initial = project_with_arkts_module();
        let initial_sdk = Arc::new(SdkModel::empty());
        let mut host = AnalysisHost::new(Arc::clone(&initial), Arc::clone(&initial_sdk));
        let before_revision = host.revision();
        let before_snapshot = host.snapshot();
        let before_pinned = host.semantic.pinned_parse_bytes();
        let before_parse_cache = host.parse_cache().resident_bytes();

        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let mut active = host
            .retired_generations
            .try_reserve(1)
            .expect("the worker admits the blocker");
        active.retire(BlockingDrop {
            started: Some(started_tx),
            release: release_rx,
        });
        started_rx
            .recv()
            .expect("the worker begins the deterministic drop");

        let mut queue = host
            .retired_generations
            .try_reserve(crate::analysis::retire::RETIRE_QUEUE)
            .expect("the queue fills exactly to its bound");
        for _ in 0..crate::analysis::retire::RETIRE_QUEUE {
            queue.retire(Arc::new(()));
        }
        drop(queue);

        let mut replacement = (*initial).clone();
        replacement.config_digest = "must-not-publish".to_owned();
        let replacement = Arc::new(replacement);
        assert_eq!(
            host.set_project(Arc::clone(&replacement)),
            Err(GenerationPublishError::RetirementSaturated)
        );
        assert!(
            Arc::ptr_eq(&host.snapshot().project, &initial),
            "the old project remains live"
        );
        assert_eq!(host.revision(), before_revision);
        assert_eq!(
            host.snapshot().project.config_digest,
            before_snapshot.project.config_digest
        );

        let replacement_sdk = Arc::new(SdkModel::load(
            &crate::base_db::MemLoaderIo::new(),
            PathBuf::from("/workspace/saturated-sdk"),
        ));
        assert_eq!(
            host.set_sdk(replacement_sdk),
            Err(GenerationPublishError::RetirementSaturated)
        );
        assert!(Arc::ptr_eq(&host.snapshot().sdk, &initial_sdk));
        assert_eq!(host.revision(), before_revision);

        let _ = host.preload_project();
        assert_eq!(
            host.last_retirement_refusal(),
            Some(GenerationPublishError::RetirementSaturated)
        );
        assert_eq!(host.revision(), before_revision);
        assert_eq!(host.semantic.pinned_parse_bytes(), before_pinned);
        assert_eq!(host.parse_cache().resident_bytes(), before_parse_cache);
        assert!(
            host.semantic.pinned_parse_bytes() <= DEFAULT_PARSE_CACHE_BYTES,
            "semantic pins remain inside their declared byte budget"
        );
        assert!(
            host.parse_cache().resident_bytes() <= DEFAULT_PARSE_CACHE_BYTES,
            "the parse cache remains inside its declared byte budget"
        );

        let stats = host.retired_generation_stats();
        assert_eq!(stats.threads, 1, "saturation creates no extra worker");
        assert_eq!(stats.running_peak, 1);
        assert!(stats.resident_values_peak <= crate::analysis::retire::RETIRE_QUEUE);
        assert!(stats.rejected_saturated >= 3);

        release_tx.send(()).expect("release the active drop");
        assert!(host.quiesce_retired_generations(std::time::Duration::from_secs(30)));
        host.set_project(replacement)
            .expect("the project publishes after capacity returns");
        assert_ne!(host.revision(), before_revision);
    }

    #[test]
    fn stepped_reload_holds_its_reservation_through_terminal_publication() {
        let initial = project_with_arkts_module();
        let mut host = AnalysisHost::new(Arc::clone(&initial), Arc::new(SdkModel::empty()));
        let old_snapshot = host.snapshot();
        let mut replacement = (*initial).clone();
        replacement.config_digest = "reserved-through-build".to_owned();
        let replacement_sdk = Arc::new(SdkModel::load(
            &crate::base_db::MemLoaderIo::new(),
            PathBuf::from("/workspace/reserved-sdk"),
        ));

        host.begin_project_reload(Arc::new(replacement), replacement_sdk)
            .expect("the reload admits its full generation");
        assert!(
            host.retired_generation_stats().reserved >= 2,
            "the terminal publication keeps its slots reserved"
        );
        let release = host.saturate_retirement_for_test();

        let load = host.run_project_build();
        assert_eq!(load.publication_refusal(), None);
        assert_eq!(
            load.terminal,
            crate::analysis::loader::ProjectLoadTerminal::Published
        );
        assert!(
            !host.build_in_flight(),
            "the terminal publication used the held reservation"
        );
        assert_ne!(host.snapshot().project.config_digest, "test");
        assert_eq!(old_snapshot.project.config_digest, "test");

        drop(release);
        assert!(host.quiesce_retired_generations(std::time::Duration::from_secs(30)));
    }

    #[test]
    fn background_and_sync_preparation_fail_before_io_and_do_not_retry() {
        let io = Arc::new(crate::base_db::MemLoaderIo::new());
        let mut host = AnalysisHost::with_loader_io(
            project_with_arkts_module(),
            Arc::new(SdkModel::empty()),
            io.clone(),
        );
        let release = host.saturate_retirement_for_test();

        let refusal = match host.background_build_plan(BuildKind::Project, Vec::new()) {
            Ok(_) => panic!("the saturated plan must be refused"),
            Err(error) => error,
        };
        assert_eq!(refusal, GenerationPublishError::RetirementSaturated);
        assert!(!host.project_preparation_owed());
        assert_eq!(io.read_count(), 0, "admission failed before provider IO");

        assert_eq!(
            host.load_import_surface().unwrap_err(),
            GenerationPublishError::RetirementSaturated
        );
        assert!(host.import_surface_attempted());
        assert_eq!(io.read_count(), 0, "the import scan was never started");
        assert_eq!(
            host.prepare_import_surface(Path::new("/workspace/project/main.ets")),
            ImportSurfaceAttempt::NothingToDo,
            "the refusal is a terminal fact for this project state"
        );

        drop(release);
        assert!(host.quiesce_retired_generations(std::time::Duration::from_secs(30)));
    }

    #[test]
    fn compatibility_load_wrappers_carry_an_explicit_refusal_terminal() {
        let mut host = AnalysisHost::new(test_project(), Arc::new(SdkModel::empty()));
        let release = host.saturate_retirement_for_test();

        let preload = host.preload_project();
        assert_eq!(
            preload.publication_refusal(),
            Some(GenerationPublishError::RetirementSaturated)
        );
        assert!(preload.targets.is_empty());

        host.begin_project_build();
        let stepped = host.run_project_build();
        assert_eq!(
            stepped.publication_refusal(),
            Some(GenerationPublishError::RetirementSaturated)
        );
        assert!(matches!(
            host.try_preload_project(),
            Err(GenerationPublishError::RetirementSaturated)
        ));

        drop(release);
        assert!(host.quiesce_retired_generations(std::time::Duration::from_secs(30)));
    }

    #[test]
    fn resource_open_save_close_refusals_keep_document_state_unchanged() {
        let uri = "file:///workspace/project/build-profile.json5";
        let mut host = AnalysisHost::new(test_project(), Arc::new(SdkModel::empty()));
        let document = Document::from_lsp(uri, "json5", 1, "{ \"app\": {} }\n");
        host.try_open(document).expect("the profile opens");
        let revision = host.revision();

        let release = host.saturate_retirement_for_test();
        assert_eq!(
            host.try_save(uri),
            SaveOutcome::Refused(GenerationPublishError::RetirementSaturated)
        );
        assert_eq!(host.revision(), revision);
        assert_eq!(
            host.try_close(uri),
            CloseOutcome::Refused(GenerationPublishError::RetirementSaturated)
        );
        assert_eq!(host.revision(), revision);
        assert!(host.document(uri).is_some());

        drop(release);
        assert!(host.quiesce_retired_generations(std::time::Duration::from_secs(30)));
        assert_eq!(host.try_save(uri), SaveOutcome::Saved);
        assert_eq!(host.try_close(uri), CloseOutcome::Closed);
    }

    #[test]
    fn an_equal_sdk_model_moves_no_revision() {
        let mut host = AnalysisHost::new(test_project(), Arc::new(SdkModel::empty()));
        // The shape a rediscovery of unchanged inputs produces: equal by value,
        // a different allocation.
        host.set_sdk(Arc::new(SdkModel::empty()))
            .expect("the equal SDK is accepted");
        assert_eq!(host.revision(), 0, "an equal model is not a replacement");
    }

    #[test]
    fn source_root_inputs_are_snapshotted_and_document_language_wins() {
        let ts_uri = "file:///workspace/project/model.ts";
        let root = SourceRootId::from_raw(7);
        let mut host = AnalysisHost::new(test_project(), Arc::new(SdkModel::empty()));
        host.open(Document::new(URI, 1, "struct Model {}"));
        host.open(Document::new(ts_uri, 1, "interface Model {}"));
        host.set_file_source_root(URI, root);
        host.set_file_source_root(ts_uri, root);
        host.set_source_root_config(
            root,
            SourceRootConfig {
                api_level: Some(12),
                syntax_features: SourceRootConfig::arkts()
                    .syntax_features
                    .without(SyntaxFeature::ArkUiDsl),
                ..SourceRootConfig::arkts()
            },
        );
        let before = host.snapshot();
        let arkts = before.parse_config_for_uri(URI).expect("ArkTS config");
        assert_eq!(arkts.language_mode, LanguageMode::ArkTs);
        assert_eq!(arkts.api_level, Some(12));
        assert!(!arkts.supports(SyntaxFeature::ArkUiDsl));

        let typescript = before
            .parse_config_for_uri(ts_uri)
            .expect("TypeScript config");
        assert_eq!(typescript.language_mode, LanguageMode::TypeScript);
        assert_eq!(typescript.api_level, Some(12));
        assert!(!typescript.supports(SyntaxFeature::StructDeclaration));

        host.set_source_root_config(root, SourceRootConfig::arkts());
        assert_eq!(
            before.parse_config_for_uri(URI).expect("old config"),
            arkts,
            "captured snapshots must retain their source-root inputs"
        );
        assert!(
            host.snapshot()
                .parse_config_for_uri(URI)
                .expect("new config")
                .supports(SyntaxFeature::ArkUiDsl)
        );
    }

    #[test]
    fn project_source_roots_are_loaded_and_open_document_language_wins() {
        let ets_uri = "file:///workspace/project/entry/src/main/ets/page.ets";
        let ts_uri = "file:///workspace/project/entry/src/main/ets/helper.ts";
        let outside_uri = "file:///workspace/project/scripts/tool.ets";
        let mut host = AnalysisHost::new(project_with_arkts_module(), Arc::new(SdkModel::empty()));

        host.open(Document::from_lsp(ets_uri, "arkts", 1, "struct Page {}"));
        host.open(Document::from_lsp(
            ts_uri,
            "typescript",
            1,
            "interface Helper {}",
        ));
        host.open(Document::from_lsp(
            outside_uri,
            "arkts",
            1,
            "struct Tool {}",
        ));

        let snapshot = host.snapshot();
        let ets = snapshot
            .parse_config_for_uri(ets_uri)
            .expect("ArkTS config");
        assert_eq!(ets.language_mode, LanguageMode::ArkTs);
        assert_eq!(ets.api_level, Some(12));
        assert!(ets.supports(SyntaxFeature::ArkUiDsl));

        let ts = snapshot
            .parse_config_for_uri(ts_uri)
            .expect("TypeScript config");
        assert_eq!(ts.language_mode, LanguageMode::TypeScript);
        assert_eq!(ts.api_level, Some(12));
        assert!(!ts.supports(SyntaxFeature::StructDeclaration));

        let outside = snapshot
            .parse_config_for_uri(outside_uri)
            .expect("outside config");
        assert_eq!(outside.language_mode, LanguageMode::ArkTs);
        assert_eq!(outside.api_level, None);
    }

    #[test]
    fn an_input_transaction_publishes_closed_files_with_root_and_revision() {
        use crate::base_db::{InputTransaction, MemLoaderIo};
        let uri = "file:///workspace/project/entry/src/main/ets/lib.ets";
        let text: Arc<str> = Arc::from("export const helper = 1;\n");
        let mut host = AnalysisHost::new(project_with_arkts_module(), Arc::new(SdkModel::empty()));
        let mut transaction = InputTransaction::new();
        transaction.set_file(
            "/workspace/project/entry/src/main/ets/lib.ets",
            text.clone(),
            Some(SourceRootId::from_raw(0)),
            Some(LanguageKind::ArkTs),
        );

        let delta = host.apply(transaction);
        assert!(delta.changed_file(Path::new("/workspace/project/entry/src/main/ets/lib.ets")));
        assert_eq!(host.revision(), 1);

        let snapshot = host.snapshot();
        assert_eq!(snapshot.file_id(uri), Some(FileId::from_raw(0)));
        assert_eq!(
            snapshot.text_for_path(Path::new("/workspace/project/entry/src/main/ets/lib.ets")),
            Some(text)
        );
        // The published file is a closed file: no document, but a config.
        assert!(snapshot.document(uri).is_none());
        assert_eq!(
            snapshot
                .parse_config_for_uri(uri)
                .expect("config")
                .language_mode,
            LanguageMode::ArkTs
        );
        assert_eq!(
            snapshot.input_revision(Path::new("/workspace/project/entry/src/main/ets/lib.ets")),
            Some(1)
        );
        // The published input is enough: the transaction, not the provider,
        // carries the text.
        assert_eq!(host.inputs().file_count(), 1);
        let _ = MemLoaderIo::new();
    }

    #[test]
    fn reapplying_identical_inputs_does_not_move_the_revision() {
        use crate::base_db::{InputTransaction, MemLoaderIo};
        let path = "/workspace/project/entry/src/main/ets/lib.ets";
        let mut host = AnalysisHost::with_loader_io(
            project_with_arkts_module(),
            Arc::new(SdkModel::empty()),
            Arc::new(MemLoaderIo::new()),
        );
        let mut first = InputTransaction::new();
        first.set_file(path, Arc::from("export const a = 1;\n"), None, None);
        host.apply(first);
        let revision = host.inputs().revision_of(Path::new(path));

        let mut again = InputTransaction::new();
        again.set_file(path, Arc::from("export const a = 1;\n"), None, None);
        let delta = host.apply(again);
        assert!(delta.is_empty(), "identical content is not a change");
        assert_eq!(host.inputs().revision_of(Path::new(path)), revision);
    }

    #[test]
    fn publication_input_paths_separate_file_aliases_from_untitled_retention() {
        use crate::base_db::InputTransaction;

        let closed = "/workspace/project/entry/src/main/ets/closed.ets";
        let open = "file:///workspace/project/entry/src/main/ets/open.ets";
        let untitled = "untitled:Untitled-1";
        let mut host = AnalysisHost::new(project_with_arkts_module(), Arc::new(SdkModel::empty()));
        let mut transaction = InputTransaction::new();
        transaction.set_file(closed, Arc::from("export const closed = 1;\n"), None, None);
        host.apply(transaction);
        host.open(Document::from_lsp(open, "arkts", 1, "struct Open {}"));
        host.open(Document::from_lsp(
            untitled,
            "arkts",
            1,
            "struct Untitled {}",
        ));

        let paths = host.publication_input_paths();
        let expected_aliases: std::collections::BTreeSet<_> =
            host.snapshot().known_paths().into_iter().collect();
        let mut expected_retained = expected_aliases.clone();
        expected_retained.insert(PathBuf::from(untitled));
        assert_eq!(
            paths
                .aliases
                .iter()
                .cloned()
                .collect::<std::collections::BTreeSet<_>>(),
            expected_aliases
        );
        assert_eq!(
            paths
                .retained
                .iter()
                .cloned()
                .collect::<std::collections::BTreeSet<_>>(),
            expected_retained
        );
        assert!(!paths.aliases.contains(&PathBuf::from(untitled)));
        assert!(paths.aliases.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(paths.retained.windows(2).all(|pair| pair[0] < pair[1]));
    }

    ///  acceptance 7: dropping the host releases the member-candidate
    /// generation (its texts, spellings and postings), and a reopened host starts
    /// with no resident generation. The budget-reset release is unit-tested in
    /// `member_candidates`, but the host's own drop path had no direct
    /// assertion; this is it.
    #[test]
    fn dropping_the_host_releases_the_member_candidate_generation() {
        use crate::base_db::{InputTransaction, MemLoaderIo};

        let path = PathBuf::from("/workspace/project/entry/src/main/ets/lib.ets");
        let mut host = AnalysisHost::with_loader_io(
            project_with_arkts_module(),
            Arc::new(SdkModel::empty()),
            Arc::new(MemLoaderIo::new()),
        );
        let mut inputs = InputTransaction::new();
        inputs.set_file(
            path.clone(),
            Arc::from("export class C {\n  static readonly sampleKey: string = 'x';\n}\n"),
            None,
            None,
        );
        host.apply(inputs);

        let snapshot = host.snapshot();
        // Prepare the generation through the same membership query a request
        // uses; the answer is the file that spells the name.
        let candidates = snapshot
            .member_candidate_paths("sampleKey")
            .expect("a complete table answers the membership");
        assert_eq!(candidates, vec![path.clone()]);
        let stats = snapshot.member_candidate_stats();
        assert!(
            stats.resident_bytes > 0,
            "the generation is resident: {stats:?}"
        );
        assert_eq!(stats.resident_files, 1);

        // The generation and the text it pins are owned by the host. Dropping
        // the last snapshot and then the host must drop the cell itself.
        let cell = Arc::downgrade(&host.member_candidate_cell);
        drop(snapshot);
        drop(host);
        assert!(
            cell.upgrade().is_none(),
            "dropping the host drops the member-candidate generation and its texts"
        );

        // Reopening starts from an empty cell: nothing survives the drop in a
        // process-global store.
        let reopened = AnalysisHost::with_loader_io(
            project_with_arkts_module(),
            Arc::new(SdkModel::empty()),
            Arc::new(MemLoaderIo::new()),
        );
        let stats = reopened.snapshot().member_candidate_stats();
        assert_eq!(stats.resident_bytes, 0);
        assert_eq!(stats.resident_files, 0);
        assert_eq!(stats.first_preparations, 0);
    }

    #[test]
    fn every_byte_cache_observes_its_profile_partition_and_zero_disables_candidates() {
        use crate::base_db::{InputTransaction, MemLoaderIo};

        let path = PathBuf::from("/workspace/project/entry/src/main/ets/lib.ets");
        let mut host = AnalysisHost::with_loader_io(
            project_with_arkts_module(),
            Arc::new(SdkModel::empty()),
            Arc::new(MemLoaderIo::new()),
        )
        .with_parse_cache_budget(1_024)
        .with_semantic_cache_budget(2_048)
        .with_inference_memo_budget(512)
        .with_member_candidate_budget(0);
        let mut inputs = InputTransaction::new();
        inputs.set_file(
            path,
            Arc::from("export class C {\n  static readonly sampleKey: string = 'x';\n}\n"),
            None,
            None,
        );
        host.apply(inputs);

        assert_eq!(host.parse_cache().budget_bytes(), 1_024);
        assert_eq!(host.semantic_cache().budget_bytes(), 2_048);
        assert_eq!(host.inference_memo().budget_bytes(), 512);
        let snapshot = host.snapshot();
        assert!(
            snapshot.member_candidate_paths("sampleKey").is_none(),
            "a zero candidate budget keeps the exact fallback"
        );
        let stats = snapshot.member_candidate_stats();
        assert_eq!(stats.resident_bytes, 0);
        assert!(stats.disabled_lookups > 0);
    }

    #[test]
    fn project_slots_share_derived_caches_but_keep_parse_wrappers_independent() {
        use crate::base_db::MemLoaderIo;

        let semantic = Arc::new(SemanticCache::new(2_048));
        let inference = Arc::new(InferenceMemo::new(512));
        let build = || {
            AnalysisHost::with_loader_io(
                project_with_arkts_module(),
                Arc::new(SdkModel::empty()),
                Arc::new(MemLoaderIo::new()),
            )
            .with_parse_cache_budget(1_024)
            .with_semantic_and_inference_caches(semantic.clone(), inference.clone())
        };
        let first = build();
        let second = build();
        assert!(Arc::ptr_eq(first.semantic_cache(), &semantic));
        assert!(Arc::ptr_eq(first.inference_memo(), &inference));
        assert!(Arc::ptr_eq(second.semantic_cache(), &semantic));
        assert!(Arc::ptr_eq(second.inference_memo(), &inference));
        assert!(!Arc::ptr_eq(first.parse_cache(), second.parse_cache()));
    }

    #[test]
    fn load_reachable_publishes_the_closure_and_leaves_queries_io_free() {
        use crate::analysis::module_graph::ModuleGraph;
        use crate::base_db::{InputTransaction, MemLoaderIo};
        let io = Arc::new(MemLoaderIo::new());
        io.add_file(
            "/workspace/project/entry/src/main/ets/main.ets",
            "import { helper } from './lib';\n",
        )
        .add_file(
            "/workspace/project/entry/src/main/ets/lib.ets",
            "export const helper = 1;\n",
        );
        let mut host = AnalysisHost::with_loader_io(
            project_with_arkts_module(),
            Arc::new(SdkModel::empty()),
            io.clone(),
        );

        let report = host.load_reachable(&[PathBuf::from(
            "/workspace/project/entry/src/main/ets/main.ets",
        )]);
        assert_eq!(report.files, 2);
        assert!(report.failures.is_empty());
        let loads = io.read_count();
        assert!(loads >= 2);

        // A query on the resulting snapshot reads no provider at all.
        let snapshot = host.snapshot();
        let graph = ModuleGraph::new(&snapshot);
        let main = graph
            .load(Path::new("/workspace/project/entry/src/main/ets/main.ets"))
            .expect("main loaded from inputs");
        let binding = main.tree.imports.first().expect("import").clone();
        let resolved = graph.resolve_binding(&main, &binding).expect("resolved");
        assert_eq!(
            resolved.path,
            PathBuf::from("/workspace/project/entry/src/main/ets/lib.ets")
        );
        assert_eq!(graph.seam_reads(), 0, "the closure was preloaded");
        assert_eq!(snapshot.provider_reads(), 0);
        assert_eq!(io.read_count(), loads, "no read happened during the query");

        // A second graph on the same snapshot answers identically.
        let again = ModuleGraph::new(&snapshot);
        let main = again
            .load(Path::new("/workspace/project/entry/src/main/ets/main.ets"))
            .expect("main");
        let binding = main.tree.imports.first().expect("import").clone();
        assert_eq!(
            again.resolve_binding(&main, &binding).map(|it| it.path),
            Some(PathBuf::from(
                "/workspace/project/entry/src/main/ets/lib.ets"
            ))
        );
        assert_eq!(io.read_count(), loads);
        let _ = InputTransaction::new();
    }

    #[test]
    fn a_closed_files_second_load_bumps_only_its_own_input_revision() {
        use crate::base_db::MemLoaderIo;
        let main = "/workspace/project/entry/src/main/ets/main.ets";
        let lib = "/workspace/project/entry/src/main/ets/lib.ets";
        let io = Arc::new(MemLoaderIo::new());
        io.add_file(main, "import { helper } from './lib';\n")
            .add_file(lib, "export const helper = 1;\n");
        let mut host = AnalysisHost::with_loader_io(
            project_with_arkts_module(),
            Arc::new(SdkModel::empty()),
            io.clone(),
        );
        host.load_reachable(&[PathBuf::from(main)]);
        let before = host.snapshot();
        let lib_revision = before.input_revision(Path::new(lib)).expect("lib revision");
        let main_revision = before
            .input_revision(Path::new(main))
            .expect("main revision");

        // The closed dependency changes on disk between two loads.
        io.set_text(lib, "export const helper = 2;\nexport const extra = 3;\n");
        let report = host.load_reachable(&[PathBuf::from(main)]);
        assert_eq!(report.files, 2);
        let after = host.snapshot();
        assert!(
            after.input_revision(Path::new(lib)).expect("lib") > lib_revision,
            "the changed file got a new revision"
        );
        assert_eq!(
            after.input_revision(Path::new(main)),
            Some(main_revision),
            "the unchanged importer kept its revision"
        );
        assert_eq!(
            after.text_for_path(Path::new(lib)).as_deref(),
            Some("export const helper = 2;\nexport const extra = 3;\n")
        );
        // The old snapshot keeps the old text.
        assert_eq!(
            before.text_for_path(Path::new(lib)).as_deref(),
            Some("export const helper = 1;\n")
        );
    }

    #[test]
    fn a_deleted_closed_file_is_dropped_by_the_next_load() {
        use crate::base_db::MemLoaderIo;
        let lib = "/workspace/project/entry/src/main/ets/lib.ets";
        let io = Arc::new(MemLoaderIo::new());
        io.add_file(lib, "export const helper = 1;\n");
        let mut host = AnalysisHost::with_loader_io(
            project_with_arkts_module(),
            Arc::new(SdkModel::empty()),
            io.clone(),
        );
        host.load_reachable(&[PathBuf::from(lib)]);
        assert!(host.snapshot().text_for_path(Path::new(lib)).is_some());

        io.remove(lib);
        let report = host.load_reachable(&[PathBuf::from(lib)]);
        assert_eq!(report.removed, vec![PathBuf::from(lib)]);
        assert!(
            host.inputs().is_absent_file(Path::new(lib)),
            "the deletion is an input, not a repeated probe"
        );
        assert!(host.snapshot().text_for_path(Path::new(lib)).is_none());
    }

    #[test]
    fn project_reload_rebinds_published_inputs_too() {
        let path = "/workspace/project/entry/src/main/ets/lib.ets";
        let initial = project_with_arkts_module();
        let mut host = AnalysisHost::with_loader_io(
            initial.clone(),
            Arc::new(SdkModel::empty()),
            Arc::new(crate::base_db::MemLoaderIo::new()),
        );
        let mut transaction = crate::base_db::InputTransaction::new();
        transaction.set_file(path, Arc::from("export const a = 1;\n"), None, None);
        host.apply(transaction);
        assert_eq!(
            host.snapshot()
                .parse_config_for_path(Path::new(path))
                .expect("config")
                .api_level,
            Some(12)
        );

        let inputs_revision = host.inputs().revision();
        let mut reloaded = (*initial).clone();
        reloaded.sdk.compile = Some("18".to_string());
        reloaded.config_digest = "reloaded".to_string();
        host.set_project(Arc::new(reloaded))
            .expect("the project generation publishes");
        assert!(
            host.inputs().revision() > inputs_revision,
            "a root rebinding moves the input store revision"
        );
        assert_eq!(
            host.snapshot()
                .parse_config_for_path(Path::new(path))
                .expect("reloaded config")
                .api_level,
            Some(18),
            "a closed input follows the new source-root plan"
        );
    }

    /// Replacing a generation hands the old value to the retirement queue and
    /// an in-flight snapshot keeps it alive independently.
    #[test]
    fn replacing_a_generation_retires_the_old_value_off_the_host_thread() {
        let initial = project_with_arkts_module();
        let mut host = AnalysisHost::new(initial.clone(), Arc::new(SdkModel::empty()));
        let before = host.snapshot();
        let before_counts = host.retired_generation_counts();
        let mut reloaded = (*initial).clone();
        reloaded.config_digest = "retired-generation".to_owned();
        host.set_project(Arc::new(reloaded))
            .expect("the project generation publishes");
        let after_counts = host.retired_generation_counts();
        assert!(
            after_counts.0 > before_counts.0,
            "the replaced project/registry are retired: {before_counts:?} -> {after_counts:?}"
        );
        assert_eq!(
            before.project.config_digest, initial.config_digest,
            "the in-flight snapshot still pins the old project"
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while host.retired_generation_counts().1 < after_counts.0 {
            assert!(
                std::time::Instant::now() < deadline,
                "the retirement dropper ran: {:?}",
                host.retired_generation_counts()
            );
            std::thread::yield_now();
        }
        assert!(
            host.retired_generation_counts().2 == 0,
            "no generation needed an auxiliary drop"
        );
        assert!(
            host.retired_generation_counts().3 == 0,
            "no generation drop panicked"
        );
    }

    #[test]
    fn project_reload_rebinds_open_files_atomically_and_preserves_old_snapshot() {
        let uri = "file:///workspace/project/entry/src/main/ets/page.ets";
        let initial = project_with_arkts_module();
        let mut host = AnalysisHost::new(initial.clone(), Arc::new(SdkModel::empty()));
        host.open(Document::from_lsp(uri, "arkts", 1, "struct Page {}"));
        let before = host.snapshot();
        let before_config = before.parse_config_for_uri(uri).expect("initial config");
        assert_eq!(before_config.api_level, Some(12));
        assert!(before_config.supports(SyntaxFeature::StructDeclaration));

        let mut reloaded = (*initial).clone();
        reloaded.modules[0].language = crate::text::LanguageKind::TypeScript;
        reloaded.sdk.compile = Some("18".to_string());
        reloaded.config_digest = "reloaded".to_string();
        host.set_project(Arc::new(reloaded))
            .expect("the project generation publishes");

        assert_eq!(
            before.parse_config_for_uri(uri),
            Some(before_config),
            "an existing snapshot must retain the old project inputs"
        );
        let after = host.snapshot();
        let after_config = after.parse_config_for_uri(uri).expect("reloaded config");
        assert_eq!(after_config.language_mode, LanguageMode::ArkTs);
        assert_eq!(after_config.api_level, Some(18));
        assert!(!after_config.supports(SyntaxFeature::StructDeclaration));
        assert_eq!(after.project.config_digest, "reloaded");
    }

    // ------------------------------------------- sharded input publication

    /// `files` published inputs under `root`, one path per index.
    fn publish_files(host: &mut AnalysisHost, root: &str, files: usize) {
        let mut transaction = InputTransaction::new();
        for index in 0..files {
            transaction.set_file(
                format!("{root}/feature_{:03}/file_{index:06}.ets", index % 64),
                std::sync::Arc::from(format!("export const value_{index} = {index};\n").as_str()),
                None,
                Some(LanguageKind::ArkTs),
            );
        }
        host.apply(transaction);
    }

    /// The one-file change the publication-report tests compare: a path the
    /// corpus already holds, so the publication's own writes copy nothing once
    /// the store is sole-owned and a non-empty report can only be a preceding
    /// step's leftover.
    fn one_file_change(target: &str) -> InputTransaction {
        let mut edit = InputTransaction::new();
        edit.set_file(
            target,
            std::sync::Arc::from("export const changed = 1;\n"),
            None,
            Some(LanguageKind::ArkTs),
        );
        edit
    }

    /// One single-file publication while an older generation is pinned copies a
    /// **bounded slice** of the metadata table, not the table (,
    /// acceptance criterion 1).
    ///
    /// The bound is structural: the write touches the file's shard, the
    /// revision shard, and the interner's lookup shard and URI chunk — four
    /// populated shards at most, each one shard's worth of entries. The
    /// `copied_entries * 8 < files` assertion is the criterion itself: the
    /// copied metadata stays a small fraction of the corpus at every size,
    /// instead of growing to `files`.
    #[test]
    fn a_single_file_publication_copies_a_bounded_slice_of_the_table() {
        use crate::base_db::SHARD_COUNT;

        for files in [10_000usize, 50_000, 100_000] {
            let mut host = AnalysisHost::new(test_project(), Arc::new(SdkModel::empty()));
            publish_files(&mut host, "/workspace/project", files);
            assert_eq!(host.snapshot().inputs().file_count(), files);

            // Pin a generation, then publish exactly one file's change.
            let pinned = host.snapshot();
            let mut edit = InputTransaction::new();
            edit.set_file(
                "/workspace/project/feature_000/file_000000.ets",
                std::sync::Arc::from("export const changed = 1;\n"),
                None,
                Some(LanguageKind::ArkTs),
            );
            let delta = host.apply(edit);
            let work = delta.store_work;
            let shard = files.div_ceil(SHARD_COUNT);
            println!(
                "input_publish files={files} copied_shards={} copied_entries={} \
                 shard={shard} whole_table={files}",
                work.copied_shards, work.copied_entries
            );
            assert!(
                work.copied_shards <= 4,
                "one file writes at most four populated shards: {work:?} at files={files}"
            );
            assert!(
                work.copied_entries <= 4 * shard * 2,
                "each shard is one shard's worth of entries (with hash skew): {work:?} at files={files}"
            );
            assert!(
                work.copied_entries * 8 < files,
                "the copied metadata is a small fraction of the table, not the table: \
                 {work:?} at files={files}"
            );

            // The pinned generation is untouched, the new one observes the edit.
            assert_eq!(pinned.inputs().file_count(), files);
            assert_eq!(
                pinned.input_revision(Path::new("/workspace/project/feature_000/file_000000.ets")),
                Some(1),
                "the pinned generation keeps the old input revision"
            );
        }
    }

    /// A publication reports **its own** work: the `open` that preceded it no
    /// longer rides into the count.
    ///
    /// The two hosts publish the same one-file change over the same corpus; the
    /// opened one additionally opens a document first. The shape is chosen so
    /// that the open is the *only* step that can leave copy work in the ledger
    ///
    /// * the open runs with a generation pinned, so interning its new URI is a
    ///   copy-on-write over shards the pinned snapshot still holds — without a
    ///   pin the interner is sole-owned and the open would leave nothing
    ///   behind;
    /// * its document declares no language for a path the extension already
    ///   decides (`plaintext` on `.ets` is not a declaration), so the open runs
    ///   no nested declaration publication whose own drain would consume that
    ///   work first;
    /// * the pin is dropped before the publication, so **both** publications run
    ///   on a sole-owned store and copy nothing themselves.
    ///
    /// Both reports are therefore `0 shards / 0 entries`, and the only thing the
    /// opened host's ledger can carry besides its own (empty) work is the open's
    /// leftover: without the drain in `open_committed` it reports the open's two
    /// copied interner shards as its own publication's cost
    /// (`2 shards / 62 entries` here against the clean host's `0 / 0`), which is
    /// exactly the overstatement removes.
    #[test]
    fn a_publication_reports_its_own_work_not_the_open_before_it() {
        let files = 10_000usize;
        let target = "/workspace/project/feature_000/file_000000.ets";

        let mut clean = AnalysisHost::new(test_project(), Arc::new(SdkModel::empty()));
        publish_files(&mut clean, "/workspace/project", files);
        let clean_work = clean.apply(one_file_change(target)).store_work;

        let mut opened = AnalysisHost::new(test_project(), Arc::new(SdkModel::empty()));
        publish_files(&mut opened, "/workspace/project", files);
        {
            // The pin is what makes the open's interning copy: `intern` needs
            // the store to itself and the snapshot holds it too.
            let _pinned = opened.snapshot();
            opened.open(Document::from_lsp(
                "file:///workspace/project/open/anchor.ets",
                "plaintext",
                1,
                "export const anchor = 1;\n",
            ));
        }
        let opened_work = opened.apply(one_file_change(target)).store_work;

        println!(
            "a_publication_reports_its_own_work files={files} clean={clean_work:?} \
             opened={opened_work:?}"
        );
        assert_eq!(
            clean_work,
            ShardCopy::default(),
            "the comparison publication must not copy anything of its own, or the \
             opened host's report could not be attributed: {clean_work:?}"
        );
        assert_eq!(
            opened_work, clean_work,
            "the same publication reports the same work whether or not a document was opened first"
        );
    }

    /// A root binding reports **its own** work too: the two interner shards
    /// `set_file_source_root` copies while a generation is pinned do not ride
    /// into the next publication's report.
    ///
    /// Same discriminating shape as the test above, with `set_file_source_root`
    /// in the `open`'s place: the corpus is published, a generation is pinned so
    /// interning the newly discovered URI is a copy-on-write, the pin is
    /// dropped, and one existing file is republished. With the drain both
    /// reports are `0 shards / 0 entries`; without it the binding's two copied
    /// shards are reported as the publication's own.
    #[test]
    fn a_root_binding_reports_no_work_to_the_next_publication() {
        let files = 10_000usize;
        let target = "/workspace/project/feature_000/file_000000.ets";

        let mut clean = AnalysisHost::new(test_project(), Arc::new(SdkModel::empty()));
        publish_files(&mut clean, "/workspace/project", files);
        let clean_work = clean.apply(one_file_change(target)).store_work;

        let mut bound = AnalysisHost::new(test_project(), Arc::new(SdkModel::empty()));
        publish_files(&mut bound, "/workspace/project", files);
        {
            let _pinned = bound.snapshot();
            bound.set_file_source_root(
                "file:///workspace/project/discovered/new.ets",
                SourceRootId::from_raw(7),
            );
        }
        let bound_work = bound.apply(one_file_change(target)).store_work;

        println!(
            "a_root_binding_reports_no_work files={files} clean={clean_work:?} \
             bound={bound_work:?}"
        );
        assert_eq!(
            clean_work,
            ShardCopy::default(),
            "the comparison publication must not copy anything of its own: {clean_work:?}"
        );
        assert_eq!(
            bound_work, clean_work,
            "a root binding must not inflate the next publication's report"
        );
    }

    /// A project replacement reports **its own** work too: the shards rebinding
    /// every published path copies while a generation is pinned do not ride into
    /// the next publication's report.
    ///
    /// Same discriminating shape as the test above, with `set_project` in the
    /// `open`'s place. The corpus lives under the module's source root, so the
    /// replacement really rebinds it (`None` -> the new plan's root) instead of
    /// being a no-op.
    #[test]
    fn a_project_replacement_reports_no_work_to_the_next_publication() {
        let files = 10_000usize;
        let root = "/workspace/project/entry/src/main/ets";
        let target = "/workspace/project/entry/src/main/ets/feature_000/file_000000.ets";

        let mut clean = AnalysisHost::new(project_with_arkts_module(), Arc::new(SdkModel::empty()));
        publish_files(&mut clean, root, files);
        let clean_work = clean.apply(one_file_change(target)).store_work;

        let mut replaced =
            AnalysisHost::new(project_with_arkts_module(), Arc::new(SdkModel::empty()));
        publish_files(&mut replaced, root, files);
        {
            let _pinned = replaced.snapshot();
            let mut reloaded = (*project_with_arkts_module()).clone();
            reloaded.config_digest = "reloaded".to_string();
            replaced
                .set_project(Arc::new(reloaded))
                .expect("the project generation publishes");
        }
        let replaced_work = replaced.apply(one_file_change(target)).store_work;

        println!(
            "a_project_replacement_reports_no_work files={files} clean={clean_work:?} \
             replaced={replaced_work:?}"
        );
        assert_eq!(
            clean_work,
            ShardCopy::default(),
            "the comparison publication must not copy anything of its own: {clean_work:?}"
        );
        assert_eq!(
            replaced_work, clean_work,
            "a project replacement must not inflate the next publication's report"
        );
    }

    /// A publication leaves the pinned generation **exactly** as it was — text,
    /// language, directories, absences, source root, `FileId` and revision —
    /// while the new one observes only the committed transaction (,
    /// acceptance criterion 3).
    #[test]
    fn a_publication_leaves_the_pinned_generation_exactly_as_it_was() {
        let mut host = AnalysisHost::new(project_with_arkts_module(), Arc::new(SdkModel::empty()));
        let kept = "/workspace/project/entry/src/main/ets/pages/kept.ets";
        let gone = "/workspace/project/entry/src/main/ets/pages/gone.ets";
        let dir = "/workspace/project/entry/src/main/ets/pages";
        let mut install = InputTransaction::new();
        install.set_file(
            kept,
            Arc::from("export const kept = 1;\n"),
            None,
            Some(LanguageKind::ArkTs),
        );
        install.set_file(
            gone,
            Arc::from("export const gone = 1;\n"),
            None,
            Some(LanguageKind::ArkTs),
        );
        host.apply(install);
        host.apply({
            let mut dirs = InputTransaction::new();
            dirs.set_dir(
                dir,
                crate::base_db::DirListing::new(
                    vec![PathBuf::from(kept), PathBuf::from(gone)],
                    Vec::new(),
                    Vec::new(),
                ),
            );
            dirs
        });

        let pinned = host.snapshot();
        let pinned_revision = pinned.revision;
        let pinned_file_id = pinned.file_id_for_path(Path::new(kept));
        let pinned_kept_revision = pinned.input_revision(Path::new(kept));

        // One text edit, one withdrawal, one directory change.
        let mut edit = InputTransaction::new();
        edit.set_file(
            kept,
            Arc::from("export const kept = 2;\n"),
            None,
            Some(LanguageKind::ArkTs),
        );
        edit.set_absent_file(gone);
        host.apply(edit);

        let fresh = host.snapshot();
        assert_eq!(
            fresh.revision,
            pinned_revision + 1,
            "one transaction, one revision move"
        );
        assert_eq!(
            pinned.revision, pinned_revision,
            "the pinned snapshot keeps its revision"
        );
        assert_eq!(
            pinned.text_for_path(Path::new(kept)).as_deref(),
            Some("export const kept = 1;\n"),
            "the pinned snapshot keeps its text"
        );
        assert_eq!(
            fresh.text_for_path(Path::new(kept)).as_deref(),
            Some("export const kept = 2;\n"),
            "the new snapshot observes the committed text"
        );
        assert_eq!(
            pinned.file_id_for_path(Path::new(kept)),
            pinned_file_id,
            "a FileId is stable across a publication"
        );
        assert_eq!(
            pinned.input_revision(Path::new(kept)),
            pinned_kept_revision,
            "the pinned input revision does not move"
        );
        assert_eq!(
            pinned.language_for_path(Path::new(kept)),
            Some(LanguageKind::ArkTs),
            "the pinned language does not move"
        );
        assert!(
            pinned.inputs().dir(Path::new(dir)).is_some(),
            "the pinned listing stays"
        );
        assert!(
            pinned.file_input(Path::new(gone)).is_some(),
            "the pinned store still holds the file the new generation withdrew"
        );
        assert!(
            fresh.file_input(Path::new(gone)).is_none(),
            "the new store observes the withdrawal"
        );
        assert_eq!(
            fresh.file_id_for_path(Path::new(kept)),
            pinned_file_id,
            "the new snapshot reuses the interned identity"
        );
    }

    /// Dropping the pinned generation makes the next publication copy
    /// **nothing**: the shards are the writer's own again, so the ledger is how
    /// "the old generation was released" becomes observable (,
    /// acceptance criterion 5).
    #[test]
    fn dropping_the_pinned_generation_makes_the_next_publication_copy_nothing() {
        let mut host = AnalysisHost::new(test_project(), Arc::new(SdkModel::empty()));
        publish_files(&mut host, "/workspace/project", 5_000);

        let pinned = host.snapshot();
        let mut first = InputTransaction::new();
        first.set_file(
            "/workspace/project/feature_000/file_000000.ets",
            Arc::from("export const first = 1;\n"),
            None,
            Some(LanguageKind::ArkTs),
        );
        let while_pinned = host.apply(first).store_work;
        assert!(
            while_pinned.copied_entries > 0,
            "a pinned generation forces the copy: {while_pinned:?}"
        );

        drop(pinned);
        let mut second = InputTransaction::new();
        second.set_file(
            "/workspace/project/feature_000/file_000001.ets",
            Arc::from("export const second = 1;\n"),
            None,
            Some(LanguageKind::ArkTs),
        );
        let released = host.apply(second).store_work;
        assert!(
            released.is_empty(),
            "with the old generation released the write is in place: {released:?}"
        );
    }

    /// The gate's published-inputs view **shares** the base table and copies
    /// only its overlay: the first build
    /// for a revision costs a handful of shards however large the project is,
    /// the second build for the same revision is the cached one, and the view
    /// answers exactly what the base snapshot answers.
    #[test]
    fn the_gate_view_shares_the_base_table_and_copies_only_its_overlay() {
        use crate::base_db::SHARD_COUNT;

        let files = 50_000usize;
        let mut host = AnalysisHost::new(test_project(), Arc::new(SdkModel::empty()));
        publish_files(&mut host, "/workspace/project", files);
        // Two open documents: the overlay the gate publishes on top of the
        // shared base table.
        host.open(Document::from_lsp(
            "file:///workspace/project/open_a.ets",
            "arkts",
            1,
            "export const open_a = 1;\n",
        ));
        host.open(Document::from_lsp(
            "file:///workspace/project/open_b.ets",
            "arkts",
            1,
            "export const open_b = 1;\n",
        ));

        let base = host.snapshot();
        let gate = host.published_inputs_for(&base);
        let work = host.published_inputs_work();
        let shard = files.div_ceil(SHARD_COUNT);
        println!(
            "gate_prepare files={files} copied_shards={} copied_entries={} shard={shard}",
            work.copied_shards, work.copied_entries
        );
        assert!(
            work.copied_shards <= 8,
            "only the overlay's shards are copied: {work:?} at files={files}"
        );
        assert!(
            work.copied_entries <= 8 * shard * 2,
            "the copy is the overlay's shards, not the table: {work:?} at files={files}"
        );
        assert!(
            work.copied_entries * 8 < files,
            "the base table is shared, so the gate build does not copy it: {work:?}"
        );

        // The same revision is the cached view: no second build.
        let builds = host.published_inputs_builds();
        let _again = host.published_inputs_for(&base);
        assert_eq!(
            host.published_inputs_builds(),
            builds,
            "a gate view is built once per revision"
        );

        // The gate answers exactly what the base snapshot answers, for the
        // files it did not overlay as much as for the ones it did.
        for index in [0usize, 17, 4_999, 49_999] {
            let path = format!(
                "/workspace/project/feature_{:03}/file_{index:06}.ets",
                index % 64
            );
            let path = Path::new(&path);
            assert_eq!(
                gate.text_for_path(path).as_deref(),
                base.text_for_path(path).as_deref(),
                "the gate's input view agrees with the base"
            );
            assert_eq!(
                gate.language_for_path(path),
                base.language_for_path(path),
                "the gate's language derivation agrees with the base"
            );
            assert_eq!(
                gate.input_revision(path),
                base.input_revision(path),
                "the gate's input revision agrees with the base"
            );
            // The whole `FileInput`, field by field: path, URI, text
            // generation, revision, source root and language. The `FileId` is
            // deliberately *not* compared: the gate re-interns its own identity
            // space under a fresh VFS (a pre-existing rule of
            // `published_inputs_snapshot`), so the two views name the same files
            // through different interners.
            assert_eq!(
                gate.file_input(path),
                base.file_input(path),
                "the gate's published input is field-by-field the base's"
            );
        }
    }

    // ------------------------------------------ background build staleness

    use crate::analysis::build::{BackgroundBuild, BuildOutcome};

    /// Wait for a spawned build's worker and hand back its outcome.
    ///
    /// An observable event, not a sleep: `is_settled` is the worker's own
    /// terminal state, and the deadline only keeps a broken build from hanging
    /// the suite.
    fn settled_outcome(build: &BackgroundBuild) -> Box<BuildOutcome> {
        use crate::analysis::build::BuildSettlement;

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            match build.try_settle() {
                BuildSettlement::Running => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "the fixture's worker never settled"
                    );
                    std::thread::yield_now();
                }
                BuildSettlement::Finished(outcome) => return outcome,
                BuildSettlement::Failed(failure) => {
                    panic!("the fixture's build failed instead of finishing: {failure:?}")
                }
            }
        }
    }

    #[test]
    fn startup_surface_does_not_spend_the_foreground_anchor_allowance() {
        use crate::analysis::build::{BackgroundBuild, BuildKind};
        use crate::base_db::MemLoaderIo;
        for kind in [BuildKind::StartupImportSurface, BuildKind::ImportSurface] {
            let mut host = AnalysisHost::with_loader_io(
                project_with_arkts_module(),
                Arc::new(SdkModel::empty()),
                Arc::new(MemLoaderIo::new()),
            );
            let build = BackgroundBuild::spawn(
                host.background_build_plan(kind, Vec::new())
                    .expect("the test admits the background plan"),
            );
            assert!(matches!(
                host.publish_background_build(*settled_outcome(&build)),
                BuildPublication::Published { .. }
            ));
            assert!(host.import_surface_attempted());
            assert_eq!(
                host.import_anchor_revision,
                (kind == BuildKind::ImportSurface).then_some(host.revision())
            );
        }
    }

    /// A structural move — a revision the state owner cannot attribute to a
    /// path — discards a running build's **whole** outcome, not just the entries
    /// whose own path moved.
    #[test]
    fn a_structural_move_discards_the_whole_background_outcome() {
        use crate::analysis::build::{BackgroundBuild, BuildKind};
        use crate::base_db::MemLoaderIo;

        let mut host = AnalysisHost::with_loader_io(
            project_with_arkts_module(),
            Arc::new(SdkModel::empty()),
            Arc::new(MemLoaderIo::new()),
        );
        let plan = host
            .background_build_plan(BuildKind::ImportSurface, Vec::new())
            .expect("the test admits the background plan");
        let build = BackgroundBuild::spawn(plan);
        let outcome = settled_outcome(&build);

        // The state owner re-derives a surface the plan's own paths do not name
        // every read the plan recorded is unattributable, so the outcome cannot
        // be published in part.
        host.dependency_epochs().note_structural();
        match host.publish_background_build(*outcome) {
            BuildPublication::Discarded { reason } => assert!(
                reason.contains("configuration, project or SDK"),
                "the discard names the structural move: {reason}"
            ),
            other => panic!("a structural move must discard the whole outcome: {other:?}"),
        }

        // Control: the same shape without a structural move does publish, so the
        // assertion above is about the move and not about the fixture.
        let plan = host
            .background_build_plan(BuildKind::ImportSurface, Vec::new())
            .expect("the test admits the background plan");
        let build = BackgroundBuild::spawn(plan);
        let outcome = settled_outcome(&build);
        assert!(
            matches!(
                host.publish_background_build(*outcome),
                BuildPublication::Published { .. }
            ),
            "a plan whose epoch still holds publishes"
        );
    }

    /// A background build's outcome is planned from the state at
    /// [`background_build_plan`](AnalysisHost::background_build_plan); a watcher
    /// batch may publish a **new** source file before that outcome lands. The
    /// terminal publication must not withdraw the newer observation (
    /// its target set predates the file, but a build publication is
    /// not an enumeration that may reclaim paths it never saw.
    #[test]
    fn a_background_build_keeps_a_file_a_watcher_event_published_while_it_ran() {
        use crate::analysis::build::{BackgroundBuild, BuildKind, BuildResult};
        use crate::base_db::MemLoaderIo;

        let root = "/workspace/project/entry/src/main/ets";
        let page = format!("{root}/page.ets");
        let fresh = format!("{root}/fresh.ets");
        let io = Arc::new(MemLoaderIo::new());
        io.add_file(&page, "export const page = 1;\n");
        let mut host = AnalysisHost::with_loader_io(
            project_with_arkts_module(),
            Arc::new(SdkModel::empty()),
            io.clone(),
        );
        let build = BackgroundBuild::spawn(
            host.background_build_plan(BuildKind::Project, Vec::new())
                .expect("the test admits the background plan"),
        );
        let outcome = settled_outcome(&build);
        let BuildResult::Project(load) = &outcome.result else {
            panic!("a project build carries a project load");
        };
        assert!(
            !load.targets.iter().any(|path| path == Path::new(&fresh)),
            "the build predates the file the event will publish"
        );

        // The state owner observes the new file while the outcome is still
        // unpublished.
        io.add_file(&fresh, "export const fresh = 1;\n");
        let report =
            host.apply_watched_changes(&[WatchedChange::new(&fresh, WatchedChangeKind::Created)]);
        assert_eq!(
            host.snapshot().text_for_path(Path::new(&fresh)).as_deref(),
            Some("export const fresh = 1;\n")
        );
        assert_eq!(report.reclaimed, 0);

        // The event moved the file's path and its parent listing, so the
        // outcome's stale entries are dropped and the newer observation is the
        // one the publication keeps.
        match host.publish_background_build(*outcome) {
            BuildPublication::Published { dropped, .. } => assert!(
                dropped > 0,
                "the build's stale entries for the newer observation are dropped"
            ),
            other => {
                panic!("the outcome publishes without discarding its stale entries: {other:?}")
            }
        }
        let after = host.snapshot();
        assert!(
            after.file_input(Path::new(&fresh)).is_some(),
            "the build publication did not withdraw the event's file"
        );
        assert_eq!(
            after.text_for_path(Path::new(&fresh)).as_deref(),
            Some("export const fresh = 1;\n")
        );
        assert!(
            !after.inputs().is_absent_file(Path::new(&fresh)),
            "a path the build never observed is not recorded absent by it"
        );
        assert!(
            after
                .inputs()
                .dir(Path::new(root))
                .expect("the batch published the parent listing")
                .has_file("fresh.ets"),
            "the newer listing survived the build's stale one"
        );
    }

    /// What a publication carries about check targets: a project
    /// build carries its enumeration **including an empty one** — which is what
    /// lets the session clear the previous generation's list — while an
    /// import-surface build carries none and must leave the held list alone.
    #[test]
    fn a_project_build_carries_its_enumeration_and_an_import_surface_carries_none() {
        use crate::analysis::build::{BackgroundBuild, BuildKind};
        use crate::base_db::MemLoaderIo;

        let mut host = AnalysisHost::with_loader_io(
            project_with_arkts_module(),
            Arc::new(SdkModel::empty()),
            Arc::new(MemLoaderIo::new()),
        );

        // A provider that holds nothing enumerates nothing, and that empty
        // enumeration is a fact: `Some(vec![])`, never `None`.
        let plan = host
            .background_build_plan(BuildKind::Project, Vec::new())
            .expect("the test admits the background plan");
        let build = BackgroundBuild::spawn(plan);
        let outcome = settled_outcome(&build);
        match host.publish_background_build(*outcome) {
            BuildPublication::Published { targets, .. } => assert_eq!(
                targets,
                Some(Vec::new()),
                "an empty enumeration is carried, not dropped"
            ),
            other => panic!("a project build publishes: {other:?}"),
        }

        let plan = host
            .background_build_plan(BuildKind::ImportSurface, Vec::new())
            .expect("the test admits the background plan");
        let build = BackgroundBuild::spawn(plan);
        let outcome = settled_outcome(&build);
        match host.publish_background_build(*outcome) {
            BuildPublication::Published { targets, .. } => assert_eq!(
                targets, None,
                "an import-surface build carries no enumeration at all"
            ),
            other => panic!("an import-surface build publishes: {other:?}"),
        }
    }

    /// A publication's own **root assignment** is attributable to the paths it
    /// moved: the structural epoch is reserved for changes no path can name,
    /// which is what makes the background build's whole-outcome rule precise
    /// instead of discarding a running project build on every overlay load that
    /// publishes a new file.
    #[test]
    fn a_newly_rooted_publication_is_attributable() {
        use crate::base_db::{InputTransaction, MemLoaderIo};

        let mut host = AnalysisHost::with_loader_io(
            project_with_arkts_module(),
            Arc::new(SdkModel::empty()),
            Arc::new(MemLoaderIo::new()),
        );
        let path = PathBuf::from("/workspace/project/entry/src/main/ets/newly_rooted.ets");
        let before = host.dependency_epochs().structural_epoch();

        // The file was never interned, so this publication assigns its source
        // root for the first time — the rebind that used to take the
        // conservative attribution.
        let mut transaction = InputTransaction::new();
        transaction.set_file(
            &path,
            std::sync::Arc::from("export const a = 1;\n"),
            Some(SourceRootId::from_raw(0)),
            Some(LanguageKind::ArkTs),
        );
        host.apply(transaction);
        assert_eq!(
            host.dependency_epochs().structural_epoch(),
            before,
            "the publication's own root assignment is attributable to the path it moved"
        );
        assert!(
            host.dependency_epochs().path_epoch(&path) > 0,
            "the moved path is what carries the invalidation"
        );

        // A change no path names still takes the conservative attribution.
        host.dependency_epochs().note_structural();
        assert!(
            host.dependency_epochs().structural_epoch() > before,
            "an unattributable move still moves the structural epoch"
        );
    }

    /// An explicit session grammar is host state, not project state: a
    /// manifest watcher event may rediscover the project and change the
    /// declaration, but it must not silently undo the operator's override.
    #[test]
    fn a_watched_manifest_rediscovery_keeps_the_explicit_language_mode() {
        for (version, override_mode, expected) in [
            (None, LanguageMode::EtsStatic, LanguageMode::EtsStatic),
            (Some("1.2"), LanguageMode::ArkTs, LanguageMode::ArkTs),
        ] {
            let temp = tempfile::tempdir().expect("tempdir");
            let root = temp.path().canonicalize().expect("canonical root");
            let write_profile = |extra: bool| {
                let version = version
                    .map(|value| format!(", arkTSVersion: '{value}'"))
                    .unwrap_or_default();
                let extra_product = if extra {
                    format!(", {{ name: 'variant', modules: ['entry']{version} }}")
                } else {
                    String::new()
                };
                std::fs::write(
                    root.join("build-profile.json5"),
                    format!(
                        "{{ modules: [{{ name: 'entry', srcPath: './entry' }}], \
                         products: [{{ name: 'default', modules: ['entry']{version} }}{extra_product}] }}\n"
                    ),
                )
                .expect("build profile");
            };
            write_profile(false);
            std::fs::create_dir_all(root.join("entry/src/main/ets")).expect("source root");
            let page = root.join("entry/src/main/ets/page.ets");
            let project = ProjectModel::discover_with_error(&root)
                .expect("the fixture project discovers")
                .with_language_mode_override(Some(override_mode));
            let mut host = AnalysisHost::new(Arc::new(project), Arc::new(SdkModel::empty()));
            assert_eq!(
                host.snapshot()
                    .parse_config_for_path(&page)
                    .expect("the page has a parse config")
                    .language_mode,
                expected,
                "the fixture starts in the overridden mode ({version:?})"
            );

            write_profile(true);
            let report = host.apply_watched_changes(&[WatchedChange::new(
                root.join("build-profile.json5"),
                WatchedChangeKind::Changed,
            )]);
            assert!(report.manifest, "the batch names a project manifest");
            assert!(
                report.manifest_error.is_none(),
                "the changed manifest re-discovers cleanly: {:?}",
                report.manifest_error
            );
            assert_eq!(
                host.project().effective.language_mode_override,
                Some(override_mode),
                "the host keeps its explicit choice across rediscovery"
            );
            assert_eq!(
                host.snapshot()
                    .parse_config_for_path(&page)
                    .expect("the page has a parse config")
                    .language_mode,
                expected,
                "a watcher rediscovery must not drop the explicit mode ({version:?})"
            );
        }
    }
}
