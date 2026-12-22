//! Immutable per-request analysis snapshot (design §14.2).
//!
//! A snapshot owns the inputs the request reads: the project and SDK models,
//! the file table (open documents plus the frozen [`Inputs`] a load published),
//! the source-root registry, and the [`LoaderIo`] provider a miss falls back
//! to. Everything a query reads is immutable, so repeating a query on one
//! snapshot repeats its answer.
//!
//! # A snapshot is not an observation
//!
//! The read memo is created per snapshot, so a *miss* is read again by a new
//! snapshot — but nothing else is. Taking a snapshot never looks at the disk:
//! a path the frozen inputs answer (a published file input, a published
//! listing, a recorded absence, or anything the inputs derive from those) is
//! answered from the inputs, and the provider is not consulted, however new
//! the snapshot is. That is what makes a preloaded query IO-free, and it is
//! also the limit of the guarantee: **a snapshot alone does not observe a
//! changed filesystem.** Disk changes become visible only through an explicit
//! observation that publishes an [`InputTransaction`] — a load
//! ([`AnalysisHost::load_reachable`](crate::analysis::host::AnalysisHost::load_reachable),
//! `preload_project`, `reload_project`), a `didOpen`/`didSave`, or a
//! client-reported watcher event
//! ([`AnalysisHost::apply_watched_changes`](crate::analysis::host::AnalysisHost::apply_watched_changes),
//! one `workspace/didChangeWatchedFiles` batch as one transaction). A change
//! with **no** observation at all still leaves the snapshot answering from the
//! last observation: an unwatched root, or a client that never sends the
//! notification, is served by the last explicit load and by
//! `arkts/reloadProject`.
//!
//! [`InputTransaction`]: crate::base_db::InputTransaction

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use crate::analysis::body::{BodyMap, BodyReuse, OwnerHirReport};
use crate::analysis::dependencies::{DependencyEpochs, DependencyLog, DependencyVerdict, Epoch};
use crate::analysis::diagnostics::Diagnostic;
use crate::analysis::doc_links::{DocLinkIndex, DocLinkMemo};
use crate::analysis::imports::path_index::PathInventoryKey;
use crate::analysis::imports::{
    ImportCatalog, ImportPathIndex, LiveSurfaceCell, SurfaceCounters, SurfaceLimits,
};
use crate::analysis::inference_memo::InferenceMemo;
use crate::analysis::member_candidates::{
    CachedMemberReference, MemberCandidateCell, MemberCandidateLimits, MemberCandidateStats,
};
use crate::analysis::module_graph::{ModuleLoadCache, ModuleLoadViewKey};
use crate::analysis::query::{
    CacheTier, LoweredFile, ParseCache, ParseKey, ParsedFile, QueryCounters, QueryKind, QueryStat,
};
use crate::analysis::semantic_cache::{
    BinderBundle, Provided, ProvidedFrom, SemanticCache, SemanticSummary,
};
use crate::analysis::symbol_catalog::SymbolCatalog;
use crate::analysis::symbol_search::{
    CatalogAccess, CatalogCounters, CatalogPrewarmTicket, SymbolIndex, SymbolIndexCell,
    SymbolIndexLimits, SymbolScopeSet,
};
use crate::analysis::version::{INPUT_DIGEST_SEED, LoadState, ModelVersion, mix_input_digest};
use crate::base_db::{
    FileId, InputView, Inputs, LoaderIo, SeamMemo, SeamView, SourceRootRegistry, Vfs,
    parse_config_for, path_key,
};
use crate::cancel::CancelToken;
use crate::config_lang::schema::overlay::FrozenSdkFacts;
use crate::config_lang::schema::overlay_facts::ModelVersionWindow;
use crate::config_lang::{
    ConfigLayout, NameInputs, PathIndex, PathInputs, ProjectNameIndex, SchemaRegistry,
    build_name_index, build_path_index,
};
use crate::metrics::lifecycle::{LifecycleClass, LifecycleGuard};
use crate::project::compiler_settings::CompilerSettings;
use crate::project::model::ProjectModel;
use crate::resolution::sdk::SdkModel;
use crate::resources::{
    ResourceDependencies, ResourceIndex, ResourceInputs, ResourceLimits, ResourceVisibility,
    build_index,
};
use crate::syntax::incremental::{FallbackReason, IncrementalCounters, ReparseStats};
use crate::syntax::{ParseConfig, parse_file_with_config};
use crate::text::LanguageKind;
use crate::text::document::Document;
use crate::text::edit::ByteEdit;
use crate::text::{FileText, TextRange, path_to_uri, uri_to_path};

/// How many context-filtered applicability answers one snapshot retains.
///
/// The key includes the context id, so a configuration switch cannot reuse an
/// entry; the bound only keeps a long editing session's working set finite.
const APPLICABILITY_CACHE_CAPACITY: usize = 8192;

/// Which **generation** of the project input table a snapshot answers from, and
/// whether the host is still building the next one.
///
/// # Why this is separate from [`InputCompleteness`]
///
/// The two answer different questions, and conflating them was the bug issue
///  fixes. [`InputCompleteness`] is what the *last finished load* observed
/// about the project — its counts, its truncation, its failures. This is the
/// *lifecycle* of the load itself: is the table the host serves the product of a
/// load that finished, or is one still running, or did the last one fail or get
/// cancelled?
///
/// A load that a batch limit suspended is the case that forces the split. While
/// it runs, the host keeps serving the **previous** generation — a complete,
/// self-consistent table — and a query over that table must be answered
/// normally, exactly as it was before the new load started. Reporting the
/// in-flight load's provisional counts through
/// [`InputCompleteness`](Self::is_complete) would instead describe a table that
/// is not the one being served.
///
/// # The four states
///
/// * [`NotAttempted`](Self::NotAttempted) — no project load has run on this
///   host. This is the pre- behavior and is deliberately **not** an error:
///   a host built only to answer in-file questions (a unit test, a session that
///   never had a project root) answers from whatever inputs it has and reports
///   `isIncomplete` honestly. It is not `Building`, because nothing is owed.
/// * [`Building`](Self::Building) — a load is running and has suspended between
///   batches. The generation being served is still the last finished one; this
///   state says a *newer* one is coming. It is **derived** from the host's
///   in-flight cursor rather than stored, so entering or leaving it publishes
///   nothing and moves no revision; the settled states below are the ones the
///   host records.
/// * [`Ready`](Self::Ready) — the last load finished inside its total budget.
/// * [`Failed`](Self::Failed) — the last load could not be shown to be the whole
///   project: it hit the declared **total** budget (including the directory
///   page budget,
///   [`LoadBudget::max_dir_pages`](crate::analysis::loader::LoadBudget::max_dir_pages)),
///   a directory page the provider could not continue, or a path it needed
///   could not be read or a module manifest could not be parsed
///   (`LoadReport::failures`). The table can never be shown to be the whole
///   project for this project shape.
/// * [`Cancelled`](Self::Cancelled) — the last load observed a cancellation
///   token at a checkpoint.
///
/// `Failed` and `Cancelled` are **explicit refusals** for a whole-project
/// answer: the host publishes what it read (so every in-file and
/// partial-navigation answer keeps working) but a capability that needs the
/// whole project must refuse rather than present a partial list as the answer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LoadGeneration {
    /// No project load has run on this host (see the type docs).
    #[default]
    NotAttempted,
    /// A load is running and suspended between batches.
    Building,
    /// The last load finished inside the declared total budget.
    Ready,
    /// The last load could not be shown to be the whole project.
    Failed,
    /// The last load observed a cancellation at a checkpoint.
    Cancelled,
}

impl LoadGeneration {
    /// Whether the host is still building a newer generation than the one it
    /// serves.
    pub const fn is_building(self) -> bool {
        matches!(self, LoadGeneration::Building)
    }

    /// Whether a whole-project answer may be computed at all.
    ///
    /// `true` for [`NotAttempted`](Self::NotAttempted) — the pre-
    /// degraded-but-answered behavior — and for [`Ready`](Self::Ready). `false`
    /// for the three states where the host knows a whole-project answer cannot
    /// be earned: a build in flight, a load past the total budget, and a
    /// cancelled load.
    pub const fn serves_whole_project_answers(self) -> bool {
        matches!(self, LoadGeneration::NotAttempted | LoadGeneration::Ready)
    }

    /// The name a refusal uses: this state as the reason a whole-project answer
    /// is not being computed.
    pub const fn refusal(self) -> Option<&'static str> {
        match self {
            LoadGeneration::NotAttempted | LoadGeneration::Ready => None,
            LoadGeneration::Building => Some(
                "the project file table is still being built (the previous complete generation \
                 is being served for in-file answers, but a whole-project answer could be \
                 missing files the build has not published yet)",
            ),
            LoadGeneration::Failed => Some(
                "the project file table could not be completed — a configured budget, a \
                 truncated directory listing, or a path that could not be read — so a \
                 whole-project answer would be a partial one",
            ),
            LoadGeneration::Cancelled => Some("the project file table build was cancelled"),
        }
    }
}

/// What one project load observed: how complete the table it produced is, and
/// which generation of it the host now serves.
///
/// The two are one value because neither answers a whole-project question on
/// its own. [`InputCompleteness`] describes the table the load built;
/// [`LoadGeneration`] says whether that load finished, is still running, failed
/// or was cancelled. A caller that reads only the counts would treat a
/// suspended build's predecessor as the newest observation, and one that reads
/// only the generation would not know what the completed load actually covered.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InputObservation {
    /// What the load observed about the project's check targets.
    pub completeness: InputCompleteness,
    /// Which generation of the table the host serves after that load.
    pub generation: LoadGeneration,
}

impl InputObservation {
    /// The observation `completeness` and `generation` describe.
    pub const fn new(completeness: InputCompleteness, generation: LoadGeneration) -> Self {
        InputObservation {
            completeness,
            generation,
        }
    }
}

/// How complete a snapshot's project input database is, as of the preload that
/// produced it (roadmap R1).
///
/// The value is captured with the snapshot and never moves afterwards: a later
/// load or a project reload cannot change what an existing snapshot reports.
/// A snapshot whose host never ran a project preload carries
/// [`InputCompleteness::default`], which is not complete.
///
/// # What the claim means, and when it stops being claimed
///
/// `is_complete` answers "may a whole-project answer be trusted over this file
/// table". The table it describes is the product of one **observation** — the
/// last project enumeration — so the claim is about that observation and not
/// about the disk:
///
/// * a change on disk that **no observation** has seen does not move the value.
///   The host takes no timestamps and runs no scan of its own, so it cannot
///   know; a snapshot may therefore claim completeness over a table that no
///   longer matches the disk, and a whole-project answer is only as fresh as the
///   last observation — an explicit load (`arkts/reloadProject`, or the closure
///   load a `didOpen` performs) or a client-reported watcher event
///   ([`AnalysisHost::apply_watched_changes`](crate::analysis::host::AnalysisHost::apply_watched_changes),
///   whose own steps are subject to this same withdrawal rule);
/// * an **explicit observation** that contradicts the claim withdraws it:
///   [`AnalysisHost::apply`](crate::analysis::host::AnalysisHost::apply) resets
///   the value to [`InputCompleteness::default`] as soon as a transaction
///   publishes a source file below the source-root plan that the enumeration
///   never enumerated (as a file input or inside a published listing) or
///   withdraws one it did. The withdrawn value is the default, not the old
///   counts with a flag: those counts can no longer be justified.
///
/// Both halves are pinned in `tests/project/input_policy.rs`; a caller that makes a
/// whole-project decision must fail closed on `false` and may ask the host to
/// reload.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InputCompleteness {
    /// Check targets the preload enumerated: every source file below the
    /// project's source-root plan, plus the open documents it planned from.
    pub targets: usize,
    /// Targets the published inputs, or an open overlay, answer today.
    pub loaded: usize,
    /// The load budget cut the target enumeration or the closure walk short.
    pub truncated: bool,
    /// Paths the load needed but could not read or list.
    pub failures: usize,
    /// The load's ambient/prelude bootstrap could not publish everything it
    /// should, so an SDK name may be missing a declaration the surface has
    /// (`LoadReport::ambient_incomplete`).
    ///
    /// This is deliberately **not** part of [`is_complete`](Self::is_complete):
    /// that claim is about the project's check targets, and an SDK-surface gap
    /// neither adds nor withdraws a target. It is a separate question with its
    /// own answer ([`sdk_ambient_complete`](Self::sdk_ambient_complete)),
    /// because a caller that must fail closed over the SDK (a rename or a
    /// whole-project check that reads ambient declarations) has to ask it.
    pub sdk_ambient_incomplete: bool,
    /// The watcher policy degraded: the client's event storm spent the
    /// allowed consecutive full-flush budget, so later observations are held
    /// in a bounded pending set instead of applied
    /// ([`WatchBatcher`](crate::server::watcher::WatchBatcher)).
    ///
    /// This **is** part of [`is_complete`](Self::is_complete), unlike the SDK
    /// axis: a degraded policy means events the client reported were not
    /// published, so the file table is no longer the whole observation it
    /// claims to be. The fact is host state, not load state — a re-enumeration
    /// does not clear it (the pending events are still unapplied) — and only
    /// [`AnalysisHost::clear_watcher_degraded`](crate::analysis::host::AnalysisHost::clear_watcher_degraded),
    /// called after a successful `arkts/reloadProject`, does.
    pub watcher_degraded: bool,
    /// The last load could not establish a published target for every
    /// **expression-position dynamic import** it saw
    /// (`LoadReport::dynamic_import_incomplete`): a non-literal argument, a
    /// built-in or a lexically impossible specifier, a target the view could
    /// not turn into a published entry, a ladder answer below an unlistable
    /// directory, or a probe the budget stopped. An **established absence** is
    /// not one of them: it is a resolved question.
    ///
    /// This is deliberately **not** part of [`is_complete`](Self::is_complete),
    /// for the same reason as
    /// [`sdk_ambient_incomplete`](Self::sdk_ambient_incomplete): that claim is
    /// about the project's check targets, and a dynamic import whose target is
    /// not statically known neither adds nor withdraws a target. It is the
    /// separate question
    /// [`dynamic_imports_complete`](Self::dynamic_imports_complete) answers,
    /// and a caller that decides something from a dynamic-import edge must ask
    /// it and fail closed.
    pub dynamic_imports_incomplete: bool,
}

impl InputCompleteness {
    /// Whether a whole-project answer may be trusted: every enumerated target
    /// is in the database, nothing was stopped by the budget, no needed path
    /// failed, and the watcher policy has not degraded
    /// ([`watcher_degraded`](Self::watcher_degraded)).
    ///
    /// An empty target set is **not** complete. A project whose source roots
    /// are unknown, missing or empty has an empty file table, and claiming a
    /// project-wide answer over it is exactly the failure this signal exists
    /// to prevent, so the answer fails closed.
    ///
    /// The SDK's ambient surface is a separate axis: see
    /// [`sdk_ambient_complete`](Self::sdk_ambient_complete).
    pub const fn is_complete(&self) -> bool {
        self.targets > 0
            && self.loaded == self.targets
            && !self.truncated
            && self.failures == 0
            && !self.watcher_degraded
    }

    /// Whether the load's ambient/prelude bootstrap published everything it
    /// should: no bound cut a plan, and the SDK's ambient declaration surface
    /// was completely observed.
    ///
    /// `true` for a project with no SDK. `false` means a name that resolves to
    /// no declaration may simply be *unknown*, so an answer that depends on the
    /// ambient surface must degrade or refuse rather than report absence.
    pub const fn sdk_ambient_complete(&self) -> bool {
        !self.sdk_ambient_incomplete
    }

    /// Whether the last load established a published target for every
    /// expression-position dynamic import it saw.
    ///
    /// `true` for a project that writes no dynamic import at all, and `true`
    /// after a load in which every `import('…')` either resolved to a published
    /// module or was **established** to name nothing (the ladder probed every
    /// candidate and found no file). `false` means a dynamic import's target is
    /// *unknown* — a non-literal argument, a resolution the ladder could not
    /// finish, or a probe the budget stopped — so a caller reading the
    /// dynamic-import edges must degrade or refuse rather than present an
    /// incomplete set as the whole answer. It is deliberately separate from
    /// [`is_complete`](Self::is_complete) (see
    /// [`dynamic_imports_incomplete`](Self::dynamic_imports_incomplete)).
    pub const fn dynamic_imports_complete(&self) -> bool {
        !self.dynamic_imports_incomplete
    }
}

/// The model version's projection of a [`LoadGeneration`]: the five states, one
/// for one. It lives beside the enum it projects so the version module stays a
/// leaf with no snapshot dependency.
fn load_state(generation: LoadGeneration) -> LoadState {
    match generation {
        LoadGeneration::NotAttempted => LoadState::NotAttempted,
        LoadGeneration::Building => LoadState::Building,
        LoadGeneration::Ready => LoadState::Ready,
        LoadGeneration::Failed => LoadState::Failed,
        LoadGeneration::Cancelled => LoadState::Cancelled,
    }
}

/// The model version's digest of a load's completeness.
///
/// Every count and flag participates, in a fixed order, so two loads that differ
/// in any of them cannot compare equal — the point of putting completeness into
/// the version at all. The digest is a change detector, not a claim about *which*
/// count moved; the counts themselves stay on
/// [`InputCompleteness`](crate::analysis::snapshot::InputCompleteness) for a
/// consumer that needs the reason.
fn input_digest(completeness: InputCompleteness) -> u64 {
    let mut digest = INPUT_DIGEST_SEED;
    for value in [
        completeness.targets as u64,
        completeness.loaded as u64,
        u64::from(completeness.truncated),
        completeness.failures as u64,
        u64::from(completeness.sdk_ambient_incomplete),
        u64::from(completeness.watcher_degraded),
        u64::from(completeness.dynamic_imports_incomplete),
    ] {
        digest = mix_input_digest(digest, value);
    }
    digest
}

/// The path/package entry inventory cell.
///
/// Unlike the catalog cell this one is **not** reset by a revision move: the
/// index is a function of the path inventory, the package entries and the
/// project/SDK/config identity ([`PathInventoryKey`]), never of source bodies,
/// so an ordinary edit reuses it and a new file, a package change or a reload
/// rebuilds it. The cell keeps at most one generation (the key it holds), so it
/// is bounded by construction.
#[derive(Debug, Default)]
pub struct ImportPathIndexCell {
    held: Mutex<Option<(PathInventoryKey, Arc<ImportPathIndex>)>>,
    builds: Arc<AtomicUsize>,
}

impl ImportPathIndexCell {
    /// An empty cell with a private build counter.
    pub fn new() -> ImportPathIndexCell {
        ImportPathIndexCell::default()
    }

    /// The index for `snapshot`, reused while its [`PathInventoryKey`] is
    /// unchanged and rebuilt when it moved.
    ///
    /// The build happens outside the lock: a concurrent ask that also missed
    /// simply builds the same index again and installs it, which is idempotent
    /// and keeps the state-owner thread off the worker's critical section.
    pub fn get_or_build(&self, snapshot: &AnalysisSnapshot) -> Arc<ImportPathIndex> {
        let key = PathInventoryKey::of(snapshot);
        if let Some((held_key, index)) = self.lock().as_ref()
            && held_key == &key
        {
            return index.clone();
        }
        let built = Arc::new(ImportPathIndex::build(snapshot));
        self.builds.fetch_add(1, Ordering::Relaxed);
        *self.lock() = Some((key, built.clone()));
        built
    }

    /// How many times the session built a path/package index: measurement
    /// state, never read by an answer.
    pub fn builds(&self) -> usize {
        self.builds.load(Ordering::Relaxed)
    }

    /// The held slot, recovering a poisoned lock rather than propagating a
    /// panic into an answer: the cell holds a value, never a multi-step
    /// invariant a panic could leave broken.
    fn lock(&self) -> std::sync::MutexGuard<'_, Option<(PathInventoryKey, Arc<ImportPathIndex>)>> {
        self.held
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// The configuration-language inputs one snapshot answers from.
///
/// The state owner builds this **once per project load**, not per query
/// (`AnalysisHost`): the schema registry from the discovered toolchain root
/// (only when one is known — otherwise the registry is
/// [`SchemaRegistry::empty`] and every role is honestly `NoSchema`, no schema
/// search ever runs) and the [`ConfigLayout`] from the project model. It is
/// immutable afterwards, so a config query reads published state only and
/// performs zero provider reads.
///
/// It is deliberately a separate value from [`SnapshotInputs`]: those are the
/// source-language database inputs the loader publishes, while this is the
/// derived configuration surface built from them and from load-time discovery.
#[derive(Debug, Clone)]
pub struct ConfigInputs {
    /// The schema registry every role is answered from. Built once per load;
    /// never searched at request time.
    pub registry: Arc<SchemaRegistry>,
    /// Which path plays which [`ConfigRole`](crate::config_lang::ConfigRole),
    /// from the project's root and module roots.
    pub layout: ConfigLayout,
    /// The published resource index. Built once per load **and** refreshed by
    /// each watcher batch from the newly published inputs; never rebuilt by a
    /// query.
    pub resources: Arc<ResourceIndex>,
    /// The frozen declared-dependency map the resource index was built from,
    /// published **together** with it: one rebuild replaces both,
    /// so a [`ResourceVisibility`](crate::resources::ResourceVisibility) a
    /// query constructs from them cannot merge scopes over an index that has
    /// not seen those dependency roots — or an index that has seen roots whose
    /// declarations are gone while the graph still claims they are visible.
    /// Like the index it is built at load time and refreshed from the inputs a
    /// watcher batch publishes, so a visibility query reads no file.
    pub dependencies: Arc<ResourceDependencies>,
    /// The frozen path-reference target universe: the project's files and
    /// directories, flattened from the published inputs. Like the resource
    /// index it is built at load time and refreshed from the inputs a watcher
    /// batch publishes, so a path query reads no file.
    pub paths: Arc<PathIndex>,
    /// The load's **dependency plan**: the per-module-config
    /// declared edges, the installed package entities, the per-module package
    /// indexes and each package's own context, all derived once from the
    /// published inputs and frozen here.
    ///
    /// It is one value because its parts describe one observation: the
    /// per-module indexes resolve what the declared edges name, and the
    /// package contexts are read from the manifests those same listings
    /// installed. A query that read half of it would be answering from two
    /// different loads.
    pub dependency_plan: Arc<crate::analysis::dependency_plan::DependencyPlan>,
    /// The frozen project-level **name** declarations — products, signing
    /// configurations, module targets, build options and build modes — read from
    /// the configuration texts a load published. Built at load time and
    /// refreshed with the same watcher batch as [`paths`](Self::paths), so a
    /// name query reads no file and an added, renamed or deleted declaration
    /// moves the answer at once.
    pub names: Arc<ProjectNameIndex>,
    /// The trusted SDK system-resource table the last load published, with the
    /// verified source text. The resource index carries the
    /// declarations; this record carries the file, relative path, SDK/API,
    /// digest and text a `sys_definition` target and a log line need. It is
    /// replaced only with the load that read it, never refreshed from a
    /// watcher batch — an SDK table is a load-time fact.
    pub sys_table: Arc<crate::resources::sys_table::SysTableLoad>,
    /// The SDK component, API level and vendor matrix rows the load resolved
    /// for the project, frozen with their citations. A query reads
    /// this value; it never reads the vendor installation.
    pub sdk_facts: Arc<FrozenSdkFacts>,
    /// A digest of [`sdk_facts`](Self::sdk_facts), folded into a configuration
    /// `resultId` so a changed matrix or API level invalidates a cached report.
    pub sdk_facts_digest: String,
    /// The supported `modelVersion` window the load read from the installed
    /// toolchain, with its citation. A query republishes it into its facts so
    /// an unsaved `modelVersion` edit is judged against the same window.
    pub model_version_window: Option<ModelVersionWindow>,
}

impl ConfigInputs {
    pub(super) fn shares_reference_inputs(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.registry, &other.registry)
            && self.layout == other.layout
            && Arc::ptr_eq(&self.resources, &other.resources)
            && self.dependencies == other.dependencies
            && self.dependency_plan == other.dependency_plan
            && Arc::ptr_eq(&self.paths, &other.paths)
            && Arc::ptr_eq(&self.names, &other.names)
            && Arc::ptr_eq(&self.sys_table, &other.sys_table)
            && Arc::ptr_eq(&self.sdk_facts, &other.sdk_facts)
            && self.sdk_facts_digest == other.sdk_facts_digest
            && self.model_version_window == other.model_version_window
    }
}

impl Default for ConfigInputs {
    fn default() -> ConfigInputs {
        ConfigInputs {
            registry: Arc::new(SchemaRegistry::empty()),
            layout: ConfigLayout::default(),
            resources: Arc::new(build_index(
                &ResourceInputs::default(),
                &ResourceLimits::default(),
            )),
            dependencies: Arc::new(ResourceDependencies::default()),
            dependency_plan: Arc::new(crate::analysis::dependency_plan::DependencyPlan::default()),
            paths: Arc::new(build_path_index(&PathInputs::default())),
            names: Arc::new(build_name_index(&NameInputs::default())),
            sys_table: Arc::new(crate::resources::sys_table::SysTableLoad::unpublished()),
            sdk_facts: Arc::new(FrozenSdkFacts::new()),
            sdk_facts_digest: String::new(),
            model_version_window: None,
        }
    }
}

/// One remembered specifier resolution: the importer and the spelling used
/// there. Both stay in the key because package visibility is caller-dependent.
pub(super) type SpecifierResolutionMap = HashMap<PathBuf, HashMap<String, Arc<[PathBuf]>>>;

/// One revision's remembered resolutions, tagged with the revision they answer.
type SpecifierResolutionEntries = (u64, SpecifierResolutionMap, usize);

type AmbientSites = Vec<(PathBuf, TextRange)>;
type AmbientSitesEntries = (u64, Arc<RwLock<HashMap<String, Arc<AmbientSites>>>>);

/// Most resolutions one revision retains.
///
/// A project's import edges sit far below this; the cap only bounds a workspace
/// whose file table is much larger than its real edge count, and dropping an
/// insert can only cost a recomputation.
const SPECIFIER_RESOLUTION_CAPACITY: usize = 65_536;

/// Most ambient names one revision retains after the SDK index has resolved
/// them. The value is a small pair of paths and ranges per name; clearing the
/// generation at this bound can only make a later lookup recompute.
const AMBIENT_SITES_CAPACITY: usize = 2_048;

/// The host-owned memory of one revision's specifier resolutions.
///
/// The module graph is rebuilt per request, so without this memory a repeated
/// module-path question re-probes every candidate directory. A resolution is a
/// pure function of the revision's frozen inputs and the caller's visibility, so
/// an answer may serve every later snapshot that captured the same revision; a
/// new revision replaces the map wholesale, which is the only invalidation
/// resolution needs. See [`QueryKind::SpecifierResolution`].
#[derive(Debug, Default)]
pub struct SpecifierResolutionCache {
    entries: Mutex<Option<SpecifierResolutionEntries>>,
    reference_candidates: Mutex<SpecifierCandidateGeneration>,
    ambient_sites: Mutex<Option<AmbientSitesEntries>>,
}

#[derive(Debug, Default)]
struct SpecifierCandidateGeneration {
    revision: u64,
    bytes: usize,
    paths_by_target: HashMap<PathBuf, Arc<[PathBuf]>>,
}

/// Bound the retained target keys and path lists, independently of project
/// size. Oversized answers still use the live scan.
const SPECIFIER_CANDIDATE_BYTES: usize = 128 * 1024;

impl SpecifierResolutionCache {
    pub(crate) fn new() -> SpecifierResolutionCache {
        SpecifierResolutionCache::default()
    }

    /// The answer `revision` already recorded for this importer and spelling.
    pub(crate) fn get(
        &self,
        revision: u64,
        from: &Path,
        specifier: &str,
    ) -> Option<Arc<[PathBuf]>> {
        let entries = self.entries.lock().ok()?;
        let (cached_revision, entries, _) = entries.as_ref()?;
        if *cached_revision != revision {
            return None;
        }
        entries.get(from)?.get(specifier).cloned()
    }

    /// Record one answer for `revision`, replacing another revision's entries.
    ///
    /// A poisoned lock drops the insert: the answer stays recomputable, so a
    /// poisoned cache can only cost a recomputation.
    pub(crate) fn insert(
        &self,
        revision: u64,
        from: &Path,
        specifier: &str,
        resolved: &Arc<[PathBuf]>,
    ) {
        let Ok(mut entries) = self.entries.lock() else {
            return;
        };
        // An older in-flight request cannot evict a newer revision's answers.
        if matches!(entries.as_ref(), Some((cached, ..)) if *cached > revision) {
            return;
        }
        let stale = !matches!(entries.as_ref(), Some((cached, ..)) if *cached == revision);
        if stale {
            *entries = Some((revision, HashMap::new(), 0));
        }
        if let Some((_, map, count)) = entries.as_mut()
            && *count < SPECIFIER_RESOLUTION_CAPACITY
        {
            let specifiers = map.entry(from.to_path_buf()).or_default();
            if !specifiers.contains_key(specifier) {
                specifiers.insert(specifier.to_owned(), Arc::clone(resolved));
                *count += 1;
            }
        }
    }

    pub(crate) fn ambient_sites(&self, revision: u64, name: &str) -> Option<Arc<AmbientSites>> {
        let entries = self.ambient_sites.lock().ok()?;
        let (cached_revision, entries) = entries.as_ref()?;
        if *cached_revision != revision {
            return None;
        }
        entries.read().ok()?.get(name).cloned()
    }

    pub(crate) fn insert_ambient_sites(
        &self,
        revision: u64,
        name: &str,
        sites: &Arc<AmbientSites>,
    ) {
        let Ok(mut generation) = self.ambient_sites.lock() else {
            return;
        };
        if matches!(generation.as_ref(), Some((cached_revision, _)) if *cached_revision > revision)
        {
            return;
        }
        let stale = !matches!(
            generation.as_ref(),
            Some((cached_revision, _)) if *cached_revision == revision
        );
        if stale {
            *generation = Some((revision, Arc::new(RwLock::new(HashMap::new()))));
        }
        let Some((_, entries)) = generation.as_ref() else {
            return;
        };
        let Ok(mut entries) = entries.write() else {
            return;
        };
        if entries.len() >= AMBIENT_SITES_CAPACITY && !entries.contains_key(name) {
            entries.clear();
        }
        entries.insert(name.to_owned(), Arc::clone(sites));
    }
}

/// An immutable view of the project + open documents + inputs at a revision.
/// All queries (`features`) take this by reference. Never mutated after
/// capture.
#[derive(Clone, Debug)]
pub struct AnalysisSnapshot {
    pub project: Arc<ProjectModel>,
    pub sdk: Arc<SdkModel>,
    /// The project compiler settings this snapshot's checks honor.
    ///
    /// Captured with the project model: a request holding this snapshot must
    /// answer with the setting that was effective when the snapshot was
    /// published, not whichever value a later `tsconfig.json` edit installed.
    compiler_settings: CompilerSettings,
    /// Global revision; bumped on every document/config/input change.
    pub revision: u64,
    /// The hosting session's identity (see `AnalysisHost`). Every snapshot of
    /// one host shares it; a snapshot built outside a host (a unit fixture)
    /// carries `0`.
    session: u64,
    /// How complete this snapshot's project input table is (see
    /// [`InputCompleteness`]).
    input_completeness: InputCompleteness,
    /// Which generation of the project input table this snapshot answers from
    /// ([`LoadGeneration`]). Captured with the snapshot like
    /// [`input_completeness`](Self::input_completeness): a later load cannot
    /// change what an existing snapshot reports.
    load_generation: LoadGeneration,
    /// Load-time canonical identity for every published file path.
    canonical_paths: Arc<BTreeMap<PathBuf, PathBuf>>,
    /// The load-time configuration surface (schema registry + role layout).
    config: Arc<ConfigInputs>,
    /// The **resolution** view of the installed packages: the
    /// per-module name -> directory set, derived from this snapshot's own
    /// frozen inputs and without package contexts.
    ///
    /// Resolution must answer from the files a load published even when the
    /// full dependency plan is one publication behind (a build in flight, an
    /// import surface that published after the plan). The derivation is a pure
    /// function of the frozen inputs, so it reads nothing.
    resolution_packages: Arc<crate::resolution::packages::PackageSet>,
    loader_io: Arc<dyn LoaderIo>,
    inputs: Arc<Inputs>,
    inputs_identity: [u8; 32],
    /// The reads this snapshot's queries performed through the provider.
    ///
    /// The memo is created per snapshot and never shared across snapshots, so
    /// *the same miss is read again by a new snapshot* — that is the whole of
    /// what a new snapshot observes. A path the frozen inputs answer (a
    /// published input, listing or absence, or a value derived from one) never
    /// reaches the provider, however new the snapshot is; such a path changes
    /// only through an explicit [`InputTransaction`](crate::base_db::InputTransaction).
    memo: Arc<SeamMemo>,
    /// What this snapshot's queries recomputed, and what a memo served
    /// instead (see [`crate::analysis::query`]).
    ///
    /// This is **measurement state, not an answer**: no production decision
    /// reads it, recording it never changes a result, and it is
    /// clone-shared with the rest of the snapshot. It is deliberately
    /// separate from [`provider_reads`](Self::provider_reads), which counts
    /// IO, not recomputation.
    query_counters: Arc<QueryCounters>,
    /// The cross-request parse cache this snapshot's parse entry point
    /// consults (see [`crate::analysis::query::ParseCache`]).
    ///
    /// It is **owned by the host and shared by every snapshot the host
    /// produces**, not created per snapshot: that is exactly what makes the
    /// second request over the same frozen inputs a hit. Like the counters it
    /// is measurement-adjacent state, never an answer: the cached value is the
    /// parse the same call would have computed, and eviction can only make the
    /// next request do that work again. Which of the cache's two segments
    /// holds an entry is a hit-rate decision ([`crate::analysis::query::CacheTier`]):
    /// an open document's parse is admitted protected, so a project-wide sweep
    /// cannot evict the file the user is looking at.
    parse_cache: Arc<ParseCache>,
    /// Specifier resolutions this revision already answered, keyed by the
    /// importer's path and the spelling used there.
    ///
    /// Resolution is a pure query over the frozen inputs and the caller's
    /// package visibility, and the module graph that consumes it is rebuilt per
    /// request. The host shares one cache across the snapshots of a revision, so
    /// a repeated module-path question becomes a lookup; the map is replaced
    /// wholesale when a new revision arrives, which is the only state the answer
    /// depends on.
    specifier_resolutions: Arc<SpecifierResolutionCache>,
    module_loads: Arc<ModuleLoadCache>,
    shared_inputs: Option<Arc<super::shared_inputs::SharedInputs>>,
    /// The project-wide built-in interface augmentation fact (
    /// built **once per snapshot** on first ask and shared by
    /// every file this snapshot checks.
    ///
    /// A `OnceLock` behind an `Arc` so a clone shares the computed fact and a
    /// snapshot that never reports a primitive/`object` member absence pays
    /// nothing. The fact is a pure function of this snapshot's frozen inputs
    /// (no provider read); see [`BuiltinAugmentations`].
    builtin_augmentations: Arc<OnceLock<Arc<crate::analysis::BuiltinAugmentations>>>,
    /// The project-owned cache of context-filtered applicability answers
    /// Every entry is keyed by the declaration identity,
    /// the `ApplicabilityContextId` and the protection fingerprint, so a
    /// context switch cannot hit another project's answer; the snapshot
    /// boundary makes the cache expire with the configuration generation.
    applicability: Arc<crate::analysis::sdk_surface::ApplicabilityCache>,
    /// The reverse heritage/implementation index of this revision.
    ///
    /// Built once on the first `textDocument/implementation` query from this
    /// snapshot's frozen inputs and shared by every request that reads the same
    /// snapshot. It is per-snapshot rather than revision-keyed on purpose: a
    /// newer revision has a newer snapshot, so the index cannot answer from
    /// text the request no longer describes.
    implementation_index: Arc<OnceLock<Arc<crate::analysis::navigation::ImplementationIndex>>>,
    /// The session's incremental-reparse counters, shared with the host
    /// ([`IncrementalCounters`]). Measurement only: they report how many
    /// reparses reused the previous tree and how many fell back, never what a
    /// parse returned.
    incremental_counters: Arc<IncrementalCounters>,
    /// The host-owned **live public-surface generation** every snapshot shares
    /// Unlike a revision-scoped cell it survives revision moves:
    /// an edit is classified against the semantic surface of the paths it
    /// reported, so a body/comment/whitespace edit assembles nothing and a
    /// surface edit reassembles only the modules that consumed the moved file.
    surface: Arc<LiveSurfaceCell>,
    /// The host-owned path/package entry inventory cell. Unlike
    /// the catalog cell it survives a revision move while its
    /// [`PathInventoryKey`] holds, so a body-only edit reuses one build.
    import_path_index: Arc<ImportPathIndexCell>,
    /// The host-owned member-spelling candidate index: one
    /// generation per snapshot view, maintained incrementally and shared with
    /// every snapshot the host produces. Candidates only — it never answers an
    /// identity or an occurrence.
    member_candidates: Arc<MemberCandidateCell>,
    /// The host-owned project-wide declaration index: one
    /// generation per snapshot revision and requested scope set, shared by the
    /// standalone `hapx code symbol` build and any service snapshot. See
    /// [`AnalysisSnapshot::symbol_index`].
    symbol_index: Arc<SymbolIndexCell>,
    /// The host-owned memo of per-file semantic summaries: the `ItemTree`/
    /// `DefMap` pair and the binder bundle each parse was lowered and bound
    /// into.
    ///
    /// It is **host-owned** and shared by every snapshot the host produces, so
    /// a second request — a **new snapshot** — over the same frozen inputs is a
    /// semantic hit rather than a rebuild. [`lowering_of`](Self::lowering_of)
    /// and [`semantic_summary_of`](Self::semantic_summary_of) are its readers.
    /// It carries its own byte budget and evicts; a snapshot that is handed a
    /// cache of its own (a fixture built through
    /// [`AnalysisSnapshot::new`]) still answers identically — it just cannot
    /// share entries with anyone.
    semantic: Arc<SemanticCache>,
    /// The host-owned cross-snapshot inference memo; see
    /// [`crate::analysis::inference_memo`] and
    /// [`inference_memo`](Self::inference_memo).
    inference: Arc<InferenceMemo>,
    /// The per-file JSDoc inline-link memo of this snapshot: each file's
    /// documentation links and what they resolved to (see
    /// [`crate::analysis::doc_links`]).
    ///
    /// Snapshot-owned (unlike the host-shared semantic cache) and for the
    /// same reason: its keys pin the parses it was computed from, and the
    /// resolution it caches is a function of the frozen inputs this very
    /// snapshot carries. A new snapshot — an edit, an overlay close, an SDK
    /// reload — therefore starts empty, which is what makes
    /// [`doc_links_of`](Self::doc_links_of) unable to answer a changed file
    /// from a stale range or declaration identity.
    doc_links: Arc<DocLinkMemo>,
    vfs: Arc<Vfs>,
    source_roots: Arc<SourceRootRegistry>,
    source_roots_identity: [u8; 32],
    documents: HashMap<FileId, Arc<Document>>,
    /// The open-document overlay indexed by the **path** its stored URI names,
    /// normalized with [`path_key`] exactly like the frozen inputs are.
    ///
    /// A document's URI is stored **verbatim**, because URI spelling is file
    /// identity in the VFS (a client may legitimately send a non-canonical but
    /// legal spelling such as `so%6Co.ets`, and `R1-DECLARATION-PATH-SPELLING-SCOPE`
    /// registers that two spellings are two identities). Re-encoding a path and
    /// looking the document up by that string — what a `path_to_uri` round trip
    /// does — therefore misses such a document entirely. This index decodes
    /// each stored URI once and keys it the way [`Inputs`] keys its paths, so
    /// the overlay layer can be found **by path** without depending on the
    /// spelling the client sent.
    ///
    /// Two spellings that decode to one path are two documents and one index
    /// entry: the most recently revised one wins (an `open` bumps the file
    /// revision), ties to the smaller [`FileId`], so the choice is
    /// deterministic.
    documents_by_path: Arc<HashMap<PathBuf, FileId>>,
    document_view_identity: [u8; 32],
    file_revisions: HashMap<FileId, u64>,
    /// The single byte edit each open document last applied, as the state owner
    /// recorded it ([`crate::text::ByteEdit`]).
    ///
    /// This is what the parse entry needs to reparse one item instead of the
    /// whole file: the previous parse of a document lives in [`parse_cache`]
    /// under the *old* revision's key, and the edit is the only statement of
    /// how that text became this one. A document with no entry (never edited,
    /// or last edited by a full replacement or a multi-change batch) simply has
    /// no provable predecessor, and [`parse_cached`](Self::parse_cached)
    /// parses the whole file.
    ///
    /// It is snapshot state, not an answer: nothing here changes what a parse
    /// returns, only how much work produced it.
    applied_edits: HashMap<FileId, ByteEdit>,
    /// The host's index of when each input last moved, when this snapshot came
    /// from a host. A fixture built through
    /// [`AnalysisSnapshot::new`] carries none, and every freshness question
    /// then answers [`DependencyVerdict::Unproven`] — the pre- global
    /// refusal — so a synthetic snapshot can never license an answer it cannot
    /// prove.
    dependency_epochs: Option<Arc<DependencyEpochs>>,
    /// The epoch this snapshot was captured at: the host's
    /// [`DependencyEpochs::now`] at the moment the frozen inputs were taken.
    /// `0` for a snapshot with no index, which no recorded move can precede.
    dependency_captured: Epoch,
    /// What this snapshot's queries actually read
    /// ([`DependencyLog`]): the read set the freshness question is asked
    /// about. Owned per snapshot — two requests never share one — and shared
    /// by the snapshot's clones.
    dependencies: Arc<DependencyLog>,
    /// This request's cooperative cancellation flag, when it is a pooled
    /// request. `None` is a snapshot nobody can cancel: an unwinding handler,
    /// a test, a synchronous capability. See [`Self::cancelled`].
    cancellation: Option<CancelToken>,
    /// The lifecycle account of this snapshot.
    ///
    /// One account per [`AnalysisSnapshot::new`], shared by every clone (the
    /// derived `Clone` copies this `Arc`), so a request that clones its
    /// snapshot to hand it to a worker does not fabricate a second instance.
    /// Measurement state only: it never participates in an answer.
    ///
    /// Never read: it is held for its `Drop`, which records the final release.
    #[expect(
        dead_code,
        reason = "the guard is never read; it is held for its Drop, which records the final release"
    )]
    lifecycle: Arc<LifecycleGuard>,
}

/// What the host's **semantic cache** holds and how much of it is **outside**
/// the parse cache.
///
/// The `cache_external_*` fields are the "something still holds it after the
/// cache evicted it" reading: a parse the semantic cache summarized but the
/// parse cache has since evicted is retained by the semantic cache alone, so
/// the object survives a cache clear and its live count falls when the last
/// holder drops. Read through
/// [`AnalysisSnapshot::lowering_stats`](crate::analysis::snapshot::AnalysisSnapshot::lowering_stats),
/// which is a reading of the host's shared cache rather than of one snapshot's
/// private memo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapshotPinStats {
    /// Resident semantic entries.
    pub entries: usize,
    /// Accounted bytes of every resident entry (pinned parse + lowering shell +
    /// binder bundle).
    pub resident_bytes: usize,
    /// Accounted bytes of the parses the entries pin.
    pub pinned_parse_bytes: usize,
    /// Entries whose pinned parse the cache does not hold.
    pub cache_external_pinned_entries: usize,
    /// Accounted bytes of those entries' pinned parses.
    pub cache_external_pinned_parse_bytes: usize,
    /// Strong-count total of the lowering handles the cache holds.
    pub lowering_references: usize,
    /// Entries the cache's budget has evicted (including superseded
    /// generations of a path).
    pub evictions: usize,
}

/// The open-document layer of the VFS as an [`InputView`].
///
/// Documents answer only their own text: a set of open buffers is not a
/// filesystem view, so every directory question falls through to the layers
/// behind it.
#[derive(Debug, Clone, Copy)]
pub struct OpenDocuments<'a> {
    snapshot: &'a AnalysisSnapshot,
}

impl InputView for OpenDocuments<'_> {
    fn dir(&self, _dir: &Path) -> Option<crate::base_db::DirListing> {
        None
    }

    fn text(&self, file: &Path) -> Option<Arc<str>> {
        self.snapshot
            .document_by_path(file)
            .map(|document| document.file_text().shared())
    }

    /// The overlay's own generation handle: an open document is a
    /// generation like any other, so a parse or a line index built over it
    /// shares the handle instead of materialising a second `Arc<str>`.
    fn file_text(&self, file: &Path) -> Option<FileText> {
        self.snapshot
            .document_by_path(file)
            .map(|document| document.file_text().clone())
    }

    fn holds_document(&self, file: &Path) -> bool {
        self.snapshot.document_by_path(file).is_some()
    }
}

/// The database inputs one snapshot captures: the file table, the identity
/// map, the source-root plan, and the provider a miss falls back to.
#[derive(Clone, Debug)]
pub struct SnapshotInputs {
    pub loader_io: Arc<dyn LoaderIo>,
    pub inputs: Arc<Inputs>,
    pub vfs: Arc<Vfs>,
    pub source_roots: Arc<SourceRootRegistry>,
    /// The host's cross-request parse cache; see [`ParseCache`]. A default
    /// `SnapshotInputs` gets a private cache so a standalone snapshot still
    /// answers identically — it just cannot share entries with anyone.
    pub parse_cache: Arc<ParseCache>,
    /// The host's cross-request specifier-resolution memory. A default
    /// `SnapshotInputs` gets a private cache, for the same reason as
    /// [`parse_cache`](Self::parse_cache).
    pub specifier_resolutions: Arc<SpecifierResolutionCache>,
    /// Host-owned full-module loads for this immutable analysis view. Request
    /// graphs share the parse/lowering/binder payloads; this cache shares the
    /// path/URI/document shell around them.
    pub module_loads: Arc<ModuleLoadCache>,
    pub shared_inputs: Option<Arc<super::shared_inputs::SharedInputs>>,
    /// The host's cross-request **semantic** cache: the per-file lowering and
    /// binder bundle reused across requests and snapshots. A
    /// default `SnapshotInputs` gets a private, default-budget cache, for the
    /// same reason as [`parse_cache`](Self::parse_cache).
    pub semantic: Arc<SemanticCache>,
    /// The host's cross-snapshot **inference memo**: one
    /// def's portable inference answer, reused while its text and every
    /// declaration surface it read stay put. A default `SnapshotInputs` gets a
    /// private, default-budget memo, for the same reason as
    /// [`parse_cache`](Self::parse_cache): a standalone snapshot still answers
    /// identically, it just cannot share entries with anyone.
    pub inference: Arc<InferenceMemo>,
    /// The host-owned live public-surface generation. A default
    /// `SnapshotInputs` gets a private cell, so a standalone snapshot still
    /// answers identically — it just cannot share the generation with a sibling
    /// snapshot.
    pub surface: Arc<LiveSurfaceCell>,
    /// The host-owned path/package entry inventory cell. A default
    /// `SnapshotInputs` gets a private cell, for the same reason.
    pub import_path_index: Arc<ImportPathIndexCell>,
    /// The host-owned **member-spelling candidate index**: the
    /// in-memory generation that narrows a type-body member's reverse query to
    /// the files that can spell it. A default `SnapshotInputs` gets a private
    /// cell, for the same reason as [`import_path_index`](Self::import_path_index):
    /// a standalone snapshot still answers identically, it just cannot share
    /// the generation with a sibling snapshot.
    pub member_candidates: Arc<MemberCandidateCell>,
    /// The host-owned project-wide declaration index. A default
    /// `SnapshotInputs` gets a private cell, for the same reason as
    /// [`import_path_index`](Self::import_path_index).
    pub symbol_index: Arc<SymbolIndexCell>,
    /// The load-time configuration surface; see [`ConfigInputs`].
    pub config: Arc<ConfigInputs>,
    /// The single-item incremental reparse counters every snapshot of the
    /// session shares (see [`IncrementalCounters`]).
    ///
    /// Host-owned and shared for the same reason [`parse_cache`](Self::parse_cache)
    /// is: a counter that only saw one snapshot's reparses would report a
    /// per-request number, and the number worth reading is the session's.
    pub incremental_counters: Arc<IncrementalCounters>,
    /// The single byte edit each open document last applied; see
    /// [`AnalysisSnapshot::applied_edits`].
    ///
    /// It belongs here, next to the documents it describes, because it is
    /// *revision state* rather than a session service: a snapshot built for a
    /// different revision has a different answer for "what was the last edit",
    /// so handing it over at construction is what keeps it from being read
    /// out of a live owner. A default `SnapshotInputs` gets an empty map, which
    /// is the safe direction — no recorded edit means no provable predecessor
    /// and therefore a whole-file parse.
    pub applied_edits: HashMap<FileId, ByteEdit>,
}

impl Default for SnapshotInputs {
    fn default() -> SnapshotInputs {
        SnapshotInputs {
            loader_io: Arc::new(crate::base_db::FsLoaderIo),
            inputs: Arc::new(Inputs::new()),
            vfs: Arc::new(Vfs::new()),
            source_roots: Arc::new(SourceRootRegistry::new()),
            parse_cache: Arc::new(ParseCache::default()),
            specifier_resolutions: Arc::new(SpecifierResolutionCache::new()),
            module_loads: Arc::new(ModuleLoadCache::new()),
            shared_inputs: None,
            semantic: Arc::new(SemanticCache::default()),
            inference: Arc::new(InferenceMemo::default()),
            surface: Arc::new(LiveSurfaceCell::new()),
            import_path_index: Arc::new(ImportPathIndexCell::new()),
            member_candidates: Arc::new(MemberCandidateCell::new()),
            symbol_index: Arc::new(SymbolIndexCell::new()),
            config: Arc::new(ConfigInputs::default()),
            incremental_counters: Arc::new(IncrementalCounters::new()),
            applied_edits: HashMap::new(),
        }
    }
}

/// The `(revision, session)` pair a snapshot is captured under.
///
/// The two travel together because an identity answer needs both: the revision
/// says which state of the session, and the session says which connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapshotIdentity {
    pub revision: u64,
    pub session: u64,
}

impl AnalysisSnapshot {
    /// The effective project compiler settings this snapshot was published
    /// with.
    pub fn compiler_settings(&self) -> &CompilerSettings {
        &self.compiler_settings
    }

    /// Attach compiler settings to a snapshot built outside a host.
    pub fn with_compiler_settings(mut self, settings: CompilerSettings) -> AnalysisSnapshot {
        self.compiler_settings = settings;
        self
    }

    /// Capture the state `inputs` describes at `identity`, together with the
    /// [`InputObservation`] the load that produced it reported.
    ///
    /// The completeness counts and the generation travel **together** because
    /// they are one observation: the counts describe the table the generation
    /// names, and a caller with only one of them cannot decide what a
    /// whole-project answer may claim.
    pub fn new(
        project: Arc<ProjectModel>,
        sdk: Arc<SdkModel>,
        inputs: SnapshotInputs,
        identity: SnapshotIdentity,
        observation: InputObservation,
        documents: HashMap<FileId, Arc<Document>>,
        file_revisions: HashMap<FileId, u64>,
    ) -> AnalysisSnapshot {
        let SnapshotInputs {
            loader_io,
            inputs,
            vfs,
            source_roots,
            parse_cache,
            specifier_resolutions,
            module_loads,
            shared_inputs,
            semantic,
            inference,
            surface,
            import_path_index,
            member_candidates,
            symbol_index,
            config,
            incremental_counters,
            applied_edits,
        } = inputs;
        let inputs_identity = inputs.semantic_identity();
        let documents_by_path = Arc::new(overlay_index(&documents, &file_revisions));
        let document_view_identity = overlay_view_identity(&documents_by_path, &documents, &inputs);
        // A snapshot built outside the host (a fixture, the server's test
        // harness) may arrive with an empty plan while its frozen inputs already
        // describe packages. Deriving the plan here keeps every snapshot
        // self-consistent: the derivation is a pure function of the very inputs
        // the snapshot is frozen against, and a host-built snapshot already
        // carries the plan its load published, so this is a no-op for every
        // production path.
        // The resolution view is always derived from this snapshot's own frozen
        // inputs: it is pure, reads nothing, and keeps resolution correct even
        // when the plan itself has not caught up with the last publication.
        // Rebuilt per snapshot **with** each installed package's own context
        // the resolver consumes a package's nested roots, and
        // the snapshot is the generation boundary a resolution answer belongs
        // to. Contexts are a pure function of the frozen listings, so this
        // adds no provider read; the plan's frozen copy may lag by one
        // publication and is not the resolver's index.
        let resolution_packages = Arc::new(crate::resolution::packages::PackageSet::of(
            &project,
            inputs.as_ref(),
        ));
        let source_roots_identity = source_roots.semantic_identity();
        let config = if config.dependency_plan.is_empty() && !project.modules.is_empty() {
            let plan =
                crate::analysis::dependency_plan::DependencyPlan::of(&project, inputs.as_ref());
            let dependencies = plan.resource_dependencies();
            Arc::new(ConfigInputs {
                registry: Arc::clone(&config.registry),
                layout: config.layout.clone(),
                resources: Arc::clone(&config.resources),
                dependencies: Arc::new(dependencies),
                dependency_plan: Arc::new(plan),
                paths: Arc::clone(&config.paths),
                names: Arc::clone(&config.names),
                sys_table: Arc::clone(&config.sys_table),
                sdk_facts: Arc::clone(&config.sdk_facts),
                sdk_facts_digest: config.sdk_facts_digest.clone(),
                model_version_window: config.model_version_window.clone(),
            })
        } else {
            config
        };
        AnalysisSnapshot {
            project,
            sdk,
            compiler_settings: CompilerSettings::default(),
            loader_io,
            inputs,
            inputs_identity,
            memo: Arc::new(SeamMemo::new()),
            query_counters: Arc::new(QueryCounters::new()),
            builtin_augmentations: Arc::new(OnceLock::new()),
            applicability: Arc::new(crate::analysis::sdk_surface::ApplicabilityCache::new(
                APPLICABILITY_CACHE_CAPACITY,
            )),
            implementation_index: Arc::new(OnceLock::new()),
            parse_cache,
            specifier_resolutions,
            module_loads,
            shared_inputs,
            surface,
            import_path_index,
            member_candidates,
            symbol_index,
            semantic,
            inference,
            doc_links: Arc::new(DocLinkMemo::new()),
            revision: identity.revision,
            session: identity.session,
            input_completeness: observation.completeness,
            load_generation: observation.generation,
            canonical_paths: Arc::new(BTreeMap::new()),
            config,
            resolution_packages,
            vfs,
            source_roots,
            source_roots_identity,
            documents,
            documents_by_path,
            document_view_identity,
            file_revisions,
            applied_edits,
            incremental_counters,
            dependency_epochs: None,
            dependency_captured: 0,
            dependencies: Arc::new(DependencyLog::new()),
            cancellation: None,
            lifecycle: LifecycleClass::AnalysisSnapshot.track(),
        }
    }

    /// The load-time configuration surface this snapshot answers config
    /// documents from ([`ConfigInputs`]): the schema registry, the role layout
    /// and the frozen dependency plan, all captured with the snapshot. Reading
    /// it performs no IO.
    pub fn config(&self) -> &Arc<ConfigInputs> {
        &self.config
    }

    /// The file-identity interner this snapshot's [`FileId`]s belong to.
    ///
    /// Crate-internal: a derived view reuses it so a `FileId` an earlier
    /// snapshot carries still names the same URI in the derived one.
    pub(crate) fn vfs(&self) -> &Arc<Vfs> {
        &self.vfs
    }

    /// The source-root plan this snapshot's parser inputs derive from.
    ///
    /// Crate-internal: a derived view shares it with the base so a file the
    /// base placed in a source root is parsed under the same configuration.
    pub(crate) fn source_roots(&self) -> &Arc<SourceRootRegistry> {
        &self.source_roots
    }

    /// The frozen **resolution** package set: the per-module
    /// name -> directory view resolution answers from, derived from this
    /// snapshot's frozen inputs. No query read happens here.
    pub fn resolution_packages(&self) -> &crate::resolution::packages::PackageSet {
        &self.resolution_packages
    }

    /// The specifier resolution this revision already computed for `from` +
    /// `specifier`, if a previous request asked.
    ///
    /// Both halves stay in the key: package visibility is caller-dependent.
    /// The empty answer is cached too — "this spelling resolves to nothing" is
    /// as stable as a resolved ladder, and re-probing it is what a whole-table
    /// scan pays most for.
    pub(crate) fn remembered_specifier_resolution(
        &self,
        from: &Path,
        specifier: &str,
    ) -> Option<Arc<[PathBuf]>> {
        self.specifier_resolutions
            .get(self.revision, from, specifier)
    }

    /// Record one resolution answer for later requests over this revision.
    ///
    /// A poisoned memo drops the entry instead of panicking: the answer is
    /// still recomputable from the same frozen inputs, so a poisoned lock can
    /// only cost a recomputation.
    pub(crate) fn remember_specifier_resolution(
        &self,
        from: &Path,
        specifier: &str,
        entries: &Arc<[PathBuf]>,
    ) {
        if !self.cancelled() {
            self.specifier_resolutions
                .insert(self.revision, from, specifier, entries);
        }
    }

    pub(crate) fn remembered_module_load(
        &self,
        path: &Path,
    ) -> Option<Option<Arc<crate::analysis::module_graph::LoadedModule>>> {
        self.module_loads.get(self.module_load_view_key(path), path)
    }

    pub(crate) fn module_load_cache_stats(
        &self,
    ) -> crate::analysis::module_graph::ModuleLoadCacheStats {
        self.module_loads.stats()
    }

    pub(crate) fn set_module_load_budget(&self, bytes: usize) {
        self.module_loads.set_budget_bytes(bytes);
    }

    pub(crate) fn remember_module_load(
        &self,
        path: &Path,
        module: Option<Arc<crate::analysis::module_graph::LoadedModule>>,
    ) {
        if !self.cancelled() {
            self.module_loads
                .insert(self.module_load_view_key(path), path.to_path_buf(), module);
        }
    }

    fn module_load_view_key(&self, path: &Path) -> ModuleLoadViewKey {
        let file_id = self.file_id_for_path(path);
        let document = file_id.and_then(|file_id| self.documents.get(&file_id));
        let input = self.inputs.file(path);
        let source_root = self.source_root_for_path(path);
        let parse_config = self
            .language_for_path(path)
            .map(|language| self.config_for(language, path));
        let identity = module_load_path_identity(
            path,
            file_id,
            file_id.and_then(|file_id| self.uri(file_id)),
            file_id.and_then(|file_id| self.file_revision(file_id)),
            document.map_or(input.map(|input| input.revision), |_| None),
            document.map(|document| document.file_text().content_digest()),
            if document.is_none() {
                input.map(|input| input.text.content_digest())
            } else {
                None
            },
            source_root,
            parse_config,
        );
        ModuleLoadViewKey::new(
            Arc::as_ptr(&self.project) as usize,
            Arc::as_ptr(&self.sdk) as usize,
            identity,
        )
    }

    pub(crate) fn remembered_ambient_sites(&self, name: &str) -> Option<Arc<AmbientSites>> {
        self.specifier_resolutions
            .ambient_sites(self.revision, name)
    }

    pub(crate) fn remember_ambient_sites(&self, name: &str, sites: &Arc<AmbientSites>) {
        if !self.cancelled() {
            self.specifier_resolutions
                .insert_ambient_sites(self.revision, name, sites);
        }
    }

    /// Reuse the path candidates of a complete module-specifier scan at this
    /// revision. The exact spans are still read from the current snapshot.
    pub(crate) fn specifier_reference_candidates(
        &self,
        target: &Path,
        scan: impl FnOnce() -> Vec<PathBuf>,
    ) -> Arc<[PathBuf]> {
        self.dependencies.note_whole_table();
        let cache = &self.specifier_resolutions.reference_candidates;
        if let Ok(generation) = cache.lock()
            && generation.revision == self.revision
            && let Some(paths) = generation.paths_by_target.get(target)
        {
            return Arc::clone(paths);
        }
        let paths: Arc<[PathBuf]> = scan().into();
        if self.cancelled() {
            return paths;
        }
        // Charge path storage, map/slice overhead, and one allocation margin
        // per path. Empty candidate sets still consume a key and map entry.
        let bytes = target
            .as_os_str()
            .len()
            .saturating_add(128)
            .saturating_add(paths.iter().fold(0usize, |bytes, path| {
                bytes
                    .saturating_add(path.as_os_str().len())
                    .saturating_add(64)
            }));
        if let Ok(mut generation) = cache.lock()
            && generation.revision <= self.revision
        {
            if generation.revision < self.revision {
                *generation = SpecifierCandidateGeneration {
                    revision: self.revision,
                    ..Default::default()
                };
            }
            if generation.bytes.saturating_add(bytes) <= SPECIFIER_CANDIDATE_BYTES
                && !generation.paths_by_target.contains_key(target)
            {
                generation
                    .paths_by_target
                    .insert(target.to_path_buf(), Arc::clone(&paths));
                generation.bytes += bytes;
            }
        }
        paths
    }

    /// The frozen dependency plan of this snapshot: the one
    /// per-module package index, the declared edges and the package contexts.
    ///
    /// A query reads this instead of scanning `oh_modules` again, so the answer
    /// is a function of the load the snapshot was captured from.
    pub fn dependency_plan(&self) -> &crate::analysis::dependency_plan::DependencyPlan {
        &self.config.dependency_plan
    }

    /// The dependency-merged resource visibility of a referencing document in
    /// `module`, answered from this snapshot's published index and published
    /// dependency map.
    ///
    /// Pure and IO-free (the merge walks frozen inputs only): this is the one
    /// entry protocol consumers — `$r` completion, definition, hover and
    /// diagnostics, and the config `$type:name` answers — use to scope a query
    /// to what the current module, its declared HSP/HAR/package dependencies
    /// and `AppScope` actually make visible. `module = None` is the
    /// no-module-context case and answers `AppScope` only. The merge, the
    /// priority order and the completeness rule live only in
    /// [`crate::resources::visibility`]; a consumer calls this and reads the
    /// result.
    pub fn resource_visibility(&self, module: Option<&str>) -> ResourceVisibility<'_> {
        ResourceVisibility::new(
            &self.config.resources,
            &self.config.dependencies,
            module,
            &ResourceLimits::default(),
        )
    }

    /// How complete this snapshot's project input database is. Captured with
    /// the snapshot; a later preload or reload never changes it.
    pub fn input_completeness(&self) -> InputCompleteness {
        self.input_completeness
    }

    /// [`InputCompleteness::is_complete`] for this snapshot: whether the file
    /// table is the whole project's check targets.
    pub fn project_inputs_complete(&self) -> bool {
        self.input_completeness.is_complete()
    }

    /// Which generation of the project input table this snapshot answers from,
    /// and whether the host is still building a newer one
    /// ([`LoadGeneration`]). Captured with the snapshot; a later load never
    /// changes it.
    #[must_use]
    pub fn load_generation(&self) -> LoadGeneration {
        self.load_generation
    }

    /// The generation identity of every semantic answer this snapshot can give:
    /// the four axes folded into one value
    /// ([`ModelVersion`](crate::analysis::version::ModelVersion)).
    ///
    /// This is the **only** computation point of a model version. The semantic
    /// facade carries the value, and any consumer that keys a cross-file result
    /// must put it in the key; a second construction site is a guard failure
    /// (`tests/architecture/version_owner.rs`), not a local optimization.
    ///
    /// The structural axis is read live from the host's dependency index rather
    /// than captured, exactly like
    /// [`structural_epoch`](Self::structural_epoch): a structural move after
    /// this snapshot was taken makes an older entry unreachable (a miss), which
    /// is the safe direction.
    #[must_use]
    /// The hosting session's identity: two snapshots share it only when one
    /// host (one LSP connection) produced both.
    pub fn session(&self) -> u64 {
        self.session
    }

    pub fn model_version(&self) -> ModelVersion {
        ModelVersion::new(
            self.revision,
            load_state(self.load_generation),
            self.structural_epoch(),
            input_digest(self.input_completeness),
        )
    }

    /// The module scope of `parsed`, read from the **host-owned** binder
    /// bundle the module graph's loads carry.
    ///
    /// This is the per-request facade's binder entrance: a request that loads
    /// a module and then asks for that file's scope gets the same
    /// [`Scope`](crate::analysis::scope::Scope) instead of binding the parse a
    /// second time. The bundle also builds the namespace/label/brace indexes a
    /// navigation load reads, which is why sharing it belongs to the facade
    /// slice rather than to a scope-only consumer.
    pub(crate) fn binder_scope_of(
        &self,
        parsed: &Arc<ParsedFile>,
    ) -> Arc<crate::analysis::scope::Scope> {
        self.binder_bundle_of(parsed).scope.clone()
    }

    /// The full host-owned binder bundle of `parsed`: the module scope and the
    /// namespace/label/brace indexes a module load carries.
    ///
    /// The facade reads the scope and the label index from this one value, so a
    /// label question and a scope question cannot bind the parse twice.
    pub(crate) fn binder_bundle_of(
        &self,
        parsed: &Arc<ParsedFile>,
    ) -> Arc<crate::analysis::semantic_cache::BinderBundle> {
        let summary = self.semantic_summary_of(parsed, |lowered| {
            crate::analysis::module_graph::build_binder_bundle(&parsed.output, lowered)
        });
        summary.value.binder().clone()
    }

    /// The semantic facade over this snapshot.
    ///
    /// A query session, not state: it borrows the snapshot, holds no cache of
    /// its own and is cheap enough to create per request (see
    /// [`crate::analysis::semantics`]).
    pub fn semantics(&self) -> crate::analysis::semantics::Semantics<'_, '_> {
        crate::analysis::semantics::Semantics::new(self)
    }

    /// Lower one parse into ArkUI HIR and record that real computation.
    ///
    /// The value is request-local: a diagnostic pipeline shares it across its
    /// ArkUI rules and drops it with the request. This exposes duplicate work
    /// without adding a project-sized cross-request cache.
    pub(crate) fn arkui_hir_of(
        &self,
        parsed: &Arc<crate::analysis::query::ParsedFile>,
        config: crate::syntax::ParseConfig,
    ) -> crate::analysis::arkui::ArkUiHir {
        self.arkui_hir_of_output(&parsed.output, config)
    }

    /// [`arkui_hir_of`](Self::arkui_hir_of) for a caller that already holds the
    /// parse output rather than the query cache handle.
    pub(crate) fn arkui_hir_of_output(
        &self,
        parsed: &crate::syntax::ParseOutput,
        config: crate::syntax::ParseConfig,
    ) -> crate::analysis::arkui::ArkUiHir {
        self.query_counters()
            .counted(crate::analysis::query::QueryKind::ArkUiHir, || {
                crate::analysis::arkui::ArkUiHir::lower(parsed, config)
            })
    }

    /// The same snapshot with `generation` stamped onto it.
    ///
    /// The generation is **derived** state ([`LoadGeneration::Building`] is
    /// read from the host's in-flight cursor, never stored), while everything
    /// else a snapshot carries is revision-keyed published state. A reader that
    /// wants the host's answer *now* — the pooled request path, which may hold a
    /// snapshot taken before a build started — therefore re-stamps the one
    /// derived field over a snapshot it already has, rather than asking for a
    /// whole new one.
    #[must_use]
    pub fn with_load_generation(mut self, generation: LoadGeneration) -> AnalysisSnapshot {
        self.load_generation = generation;
        self
    }

    /// The same snapshot, attached to the host's input-move index at the epoch
    /// it is attached at.
    ///
    /// The host calls this on every snapshot it hands out, so the read set a
    /// query records through the parse entries can be judged against the moves
    /// that happened after it. A snapshot that never receives an index answers
    /// every freshness question [`DependencyVerdict::Unproven`], which is the
    /// conservative answer: `ContentModified` exactly as before this index
    /// existed.
    #[must_use]
    pub fn with_dependency_epochs(mut self, epochs: Arc<DependencyEpochs>) -> AnalysisSnapshot {
        self.dependency_captured = epochs.now();
        self.dependency_epochs = Some(epochs);
        self
    }

    #[must_use]
    pub(crate) fn with_canonical_paths(
        mut self,
        paths: Arc<BTreeMap<PathBuf, PathBuf>>,
    ) -> AnalysisSnapshot {
        self.canonical_paths = paths;
        self
    }

    pub(crate) fn canonical_path(&self, path: &Path) -> PathBuf {
        self.canonical_paths
            .get(&path_key(path))
            .cloned()
            .unwrap_or_else(|| path_key(path))
    }

    /// The epoch this snapshot's frozen inputs were captured at, or `None` for
    /// a snapshot built without the host's input-move index (a synthetic
    /// fixture).
    ///
    /// The occurrence posting's reuse proof records this epoch when it observes
    /// a generation and asks [`moves_since`](Self::moves_since) for what moved
    /// afterwards. A snapshot with no index can prove nothing and must answer
    /// `None`.
    pub fn dependency_epoch(&self) -> Option<Epoch> {
        if self.dependency_epochs.is_some() {
            Some(self.dependency_captured)
        } else {
            None
        }
    }

    /// Every input move the host recorded after `epoch`, or `None` when the
    /// host's bounded log can no longer prove the list complete.
    ///
    /// This is the move side of the posting's reuse proof: the read side is the
    /// posting's own module dependency record. Reading it is a lock and a walk
    /// over the bounded log — not a scan of the file table.
    pub fn moves_since(
        &self,
        epoch: Epoch,
    ) -> Option<Vec<crate::analysis::dependencies::InputMove>> {
        self.dependency_epochs.as_ref()?.moves_since(epoch)
    }

    /// Whether this snapshot knows `path` as a project input or an open
    /// document. The posting's adjusted view uses it to decide which moved
    /// paths are still part of the table the live enumeration would read.
    pub fn knows_path(&self, path: &Path) -> bool {
        self.file_input(path).is_some() || self.document_by_path(path).is_some()
    }

    /// The same snapshot, stamped with the cancellation flag of the request it
    /// will answer.
    ///
    /// Stamping is what turns the parse entries into checkpoints: a query that
    /// reads a whole project asks [`cancelled`](Self::cancelled) before every
    /// file it loads, so a cancellation that arrives mid-scan is observed at
    /// the next file boundary instead of at the end of the computation. The
    /// partial result a stop produces is discarded by the pooled executor,
    /// which answers `RequestCanceled` from the same flag.
    #[must_use]
    pub fn with_cancellation(mut self, token: CancelToken) -> AnalysisSnapshot {
        self.cancellation = Some(token);
        self
    }

    /// Whether the request this snapshot answers has been cancelled.
    ///
    /// `false` for a snapshot nobody stamped: an unwinding handler, a test, a
    /// synchronous capability. Reading it is one relaxed atomic load, which is
    /// what makes it usable at every file boundary.
    pub fn cancelled(&self) -> bool {
        self.cancellation
            .as_ref()
            .is_some_and(CancelToken::is_cancelled)
    }

    /// Judge the read set this snapshot's queries recorded against the host's
    /// input-move index.
    ///
    /// See [`DependencyVerdict`] for the three answers and
    /// [`crate::analysis::dependencies`] for why the unprovable one is a
    /// refusal.
    pub fn dependencies_are_fresh(&self) -> DependencyVerdict {
        match &self.dependency_epochs {
            Some(epochs) => self.dependencies.verdict(epochs, self.dependency_captured),
            None => DependencyVerdict::Unproven,
        }
    }

    /// The distinct paths this snapshot's queries read, in path order.
    ///
    /// The freshness verdict and the dependency tests read this set, and the
    /// persistent index **consumes** it: `index::persistent::baseline_reads`
    /// gives every path here that no module consumed a `files` row, which is
    /// what lets the next rebuild distinguish "unchanged" from "never seen".
    /// Removing or narrowing this accessor re-introduces the permanent ambient
    /// fail-closed: a read-but-unconsumed SDK declaration would look new on
    /// every generation, and the targeted assembly would never run.
    pub fn recorded_dependency_paths(&self) -> Vec<PathBuf> {
        self.dependencies.paths()
    }

    /// How many read events this snapshot's queries recorded (repeats
    /// included). Measurement state; no answer reads it.
    pub fn recorded_dependency_events(&self) -> u64 {
        self.dependencies.events()
    }

    /// Record that one entry point is about to read `path`'s frozen input.
    ///
    /// Every recorded read is a promise the answer makes: the freshness
    /// question will be asked of exactly this path. Recording more than the
    /// computation actually consumed costs an unnecessary refusal; recording
    /// less would cost correctness, so the entry points that can read text,
    /// a parse config or a frozen input all record.
    fn note_read(&self, path: &Path) {
        self.dependencies.note_read(path);
    }

    /// Record a full-module load as a dependency of this request.
    ///
    /// The first load records the same path through `parse_id`; a host-cache
    /// hit bypasses that entry point and must make the same promise so a later
    /// edit to the reused module invalidates the answer that consumed it.
    pub(crate) fn note_module_load_dependency(&self, path: &Path) {
        self.note_read(path);
    }

    /// Whether a whole-project answer may be computed over this snapshot at all
    /// ([`LoadGeneration::serves_whole_project_answers`]).
    ///
    /// This is the gate a capability that needs the whole project reads **in
    /// addition to** [`project_inputs_complete`](Self::project_inputs_complete):
    /// the completeness counts say whether the table that was published is the
    /// whole project, and this says whether the host is in a state where such a
    /// table exists at all. A snapshot whose host never preloaded answers
    /// `true` — the pre- degraded-but-answered behavior — while one taken
    /// during a build, or after a load past the total budget or a cancellation,
    /// answers `false` and must be refused rather than answered partially.
    ///
    /// [`project_inputs_complete`]: Self::project_inputs_complete
    #[must_use]
    pub fn whole_project_answers_allowed(&self) -> bool {
        self.load_generation.serves_whole_project_answers()
    }

    /// Why a whole-project answer is not being computed over this snapshot, or
    /// `None` when it is ([`LoadGeneration::refusal`]).
    #[must_use]
    pub fn whole_project_refusal(&self) -> Option<&'static str> {
        self.load_generation.refusal()
    }

    /// [`InputCompleteness::sdk_ambient_complete`] for this snapshot: whether
    /// the SDK's ambient/prelude surface this snapshot answers from is the
    /// whole surface its model observed.
    ///
    /// Two independent observations must both hold: the last load's ambient
    /// bootstrap published everything it should (its report), **and** the SDK
    /// model this snapshot carries observed its own ambient declaration surface
    /// completely. A query that reads ambient declarations (navigation on an
    /// SDK global, a whole-project reference scan) must fail closed when this is
    /// `false`: an ambient name it cannot resolve may be missing a declaration
    /// rather than genuinely absent.
    pub fn sdk_ambient_complete(&self) -> bool {
        self.input_completeness.sdk_ambient_complete() && self.sdk.ambient_index().is_complete()
    }

    /// [`InputCompleteness::dynamic_imports_complete`] for this snapshot:
    /// whether the last load established a published target for every
    /// expression-position dynamic import it saw.
    ///
    /// A caller that reads the module graph's dynamic-import edges (issue
    /// must fail closed when this is `false`: an edge this snapshot
    /// cannot resolve may be a target the load never published rather than a
    /// genuinely absent module.
    pub fn dynamic_imports_complete(&self) -> bool {
        self.input_completeness.dynamic_imports_complete()
    }

    /// The provider a query falls back to when an input is missing. Query
    /// code should go through [`crate::base_db::LayeredView`] rather than call
    /// this directly.
    pub fn loader_io(&self) -> &Arc<dyn LoaderIo> {
        &self.loader_io
    }

    /// The frozen inputs a load published.
    pub fn inputs(&self) -> &Inputs {
        &self.inputs
    }

    /// The project-owned applicability answer cache.
    ///
    /// Entries are keyed by the declaration identity, the context id and the
    /// protection fingerprint; a new snapshot (a config reload, a product or
    /// device switch) starts empty, so no consumer can reproduce an answer
    /// computed for another context.
    pub fn applicability_cache(&self) -> &crate::analysis::sdk_surface::ApplicabilityCache {
        &self.applicability
    }

    /// The project-wide **built-in interface augmentation** fact (
    /// the member names the published project's global
    /// declarations merge into `String`/`Number`/`Boolean`/`BigInt`/`Symbol`/
    /// `Object`.
    ///
    /// Built **once per snapshot** (a `OnceLock`) and shared by every file this
    /// snapshot checks, so a batch check of `F` files reads the fact once
    /// instead of once per file. The build is a pure function of the frozen
    /// inputs: it walks the published project paths, skips anything the SDK
    /// owns, skips files whose already-loaded text carries no `interface`
    /// keyword, and parses the rest through the snapshot's shared parse entry
    /// (no provider read, no second parser). A file that cannot be read or
    /// parsed, a truncated project table, or [`MAX_AUGMENTATION_FILES`] marks
    /// the fact **incomplete**, and an incomplete fact fails every augmented
    /// name closed rather than claiming the pinned surface complete.
    ///
    /// [`MAX_AUGMENTATION_FILES`]: crate::analysis::MAX_AUGMENTATION_FILES
    /// The reverse heritage/implementation index for this snapshot.
    ///
    /// The index is built through the request's own module graph the first
    /// time it is asked for and cached on the snapshot, so later requests over
    /// the same frozen inputs reuse it. `graph` must be a graph over **this**
    /// snapshot; the per-snapshot cell is what keeps an older index from
    /// answering a newer revision.
    pub fn implementation_index(
        &self,
        semantics: &crate::analysis::semantics::Semantics<'_, '_>,
    ) -> Arc<crate::analysis::navigation::ImplementationIndex> {
        use crate::analysis::navigation::ImplementationIndex;
        if let Some(index) = self.implementation_index.get() {
            return Arc::clone(index);
        }
        // A cancelled build must never be cached: a later request over a
        // reused snapshot would then inherit the cancellation's empty index.
        if self.cancelled() {
            return Arc::new(ImplementationIndex::cancelled());
        }
        let built = Arc::new(ImplementationIndex::build(self, semantics.graph()));
        if built.is_cancelled() {
            return built;
        }
        let _ = self.implementation_index.set(Arc::clone(&built));
        self.implementation_index
            .get()
            .map(Arc::clone)
            .unwrap_or(built)
    }

    pub fn builtin_augmentations(&self) -> Arc<crate::analysis::BuiltinAugmentations> {
        Arc::clone(
            self.builtin_augmentations
                .get_or_init(|| Arc::new(self.build_builtin_augmentations())),
        )
    }

    /// [`builtin_augmentations`](Self::builtin_augmentations) as a borrowed
    /// fact, for a consumer that only asks when it needs it.
    pub fn builtin_augmentations_ref(&self) -> &crate::analysis::BuiltinAugmentations {
        self.builtin_augmentations
            .get_or_init(|| Arc::new(self.build_builtin_augmentations()))
    }

    /// [`builtin_augmentations`](Self::builtin_augmentations) without the
    /// `OnceLock` read: the one build.
    fn build_builtin_augmentations(&self) -> crate::analysis::BuiltinAugmentations {
        let mut fact = crate::analysis::BuiltinAugmentations::complete();
        // A truncated or incomplete project load cannot prove an unseen file
        // absent, and an unseen file may declare a global augmentation.
        if !self.project_inputs_complete() {
            fact.mark_incomplete();
        }
        let mut candidates = 0usize;
        for path in self.inputs.file_paths() {
            if self.sdk.owns_declaration_file(path) {
                continue;
            }
            if !crate::analysis::builtin_augmentations::is_fact_input(path) {
                continue;
            }
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                fact.mark_incomplete();
                continue;
            };
            let text = self.text_for_path(path);
            // The one predicate that decides what the fact reads, shared with
            // the watch round that has to prove the fact unchanged
            // ([`BuiltinAugmentations::moves_project_fact`]).
            if !crate::analysis::BuiltinAugmentations::moves_project_fact(path, text.as_deref()) {
                continue;
            }
            let Some(text) = text else {
                fact.mark_incomplete();
                continue;
            };
            let declaration_file = name.ends_with(".d.ets") || name.ends_with(".d.ts");
            let Some(file_id) = self.file_id_for_path(path) else {
                fact.mark_incomplete();
                continue;
            };
            let Some(parsed) = self.parse_id(file_id) else {
                fact.mark_incomplete();
                continue;
            };
            if !parsed.output.errors.is_empty() {
                // A recovery tree may have dropped the declaration this fact
                // needs to see, so no name is provably un-augmented.
                fact.mark_incomplete();
            }
            fact.absorb_module(&parsed.output.module, &text, declaration_file);
            candidates += 1;
            if candidates >= crate::analysis::MAX_AUGMENTATION_FILES {
                fact.mark_incomplete();
                break;
            }
        }
        fact
    }

    /// A provider-backed view over the snapshot's frozen inputs, sharing this
    /// snapshot's read memo: the same path is never read twice by one
    /// snapshot, and [`provider_reads`](Self::provider_reads) counts every read
    /// that did reach the provider.
    pub fn input_view(&self) -> crate::base_db::LayeredView<'_> {
        crate::base_db::LayeredView::with_seam(
            self.inputs(),
            SeamView::with_memo(self.loader_io.as_ref(), self.memo.clone()),
        )
    }

    /// How many reads this snapshot's queries performed through the provider.
    /// Zero means every answer came from frozen inputs.
    ///
    /// This counts **IO**, not recomputation, and is deliberately separate
    /// from the query counters ([`query_counters`](Self::query_counters)): a
    /// frozen snapshot can answer a second request with no provider read while
    /// every query in it still runs again.
    pub fn provider_reads(&self) -> usize {
        self.memo.misses()
    }

    /// What this snapshot's queries recomputed, and what a memo served
    /// instead. Advisory measurement state: never read by production
    /// decision logic, and recording it never changes an answer (see
    /// [`crate::analysis::query`]).
    pub fn query_counters(&self) -> &QueryCounters {
        &self.query_counters
    }

    /// [`QueryKind`]'s execution count: how often that computation actually
    /// ran for this snapshot.
    pub fn query_executions(&self, kind: QueryKind) -> usize {
        self.query_counters.executions(kind)
    }

    /// [`QueryKind`]'s hit count: how often that query was served without
    /// running its computation.
    pub fn query_hits(&self, kind: QueryKind) -> usize {
        self.query_counters.hits(kind)
    }

    /// [`query_executions`](Self::query_executions) and
    /// [`query_hits`](Self::query_hits) as one [`QueryStat`].
    pub fn query_stat(&self, kind: QueryKind) -> QueryStat {
        self.query_counters.snapshot_of(kind)
    }

    /// The open-document layer, for loaders that plan against editor state.
    pub fn open_documents(&self) -> OpenDocuments<'_> {
        OpenDocuments { snapshot: self }
    }

    pub fn document(&self, uri: &str) -> Option<&Arc<Document>> {
        let file_id = self.file_id(uri)?;
        self.document_by_id(file_id)
    }

    pub fn document_by_id(&self, file_id: FileId) -> Option<&Arc<Document>> {
        self.documents.get(&file_id)
    }

    /// The open document that belongs to `path`, whatever spelling its client
    /// URI used.
    ///
    /// The lookup is by **path**, through the overlay index (see
    /// [`documents_by_path`](Self::documents) and the field's documentation),
    /// normalized with [`path_key`] like the input table: a document opened as
    /// `file:///p/so%6Co.ets` is the overlay for `/p/solo.ets`. It is
    /// deliberately not a `path_to_uri` round trip, which would only find the
    /// canonical spelling and let a non-canonical overlay fall through to the
    /// published input or the provider ([`document`](Self::document) remains
    /// the exact-spelling lookup, because URI spelling is file identity in the
    /// VFS).
    pub fn document_by_path(&self, path: &Path) -> Option<&Arc<Document>> {
        let file_id = self.documents_by_path.get(&path_key(path))?;
        self.documents.get(file_id)
    }

    /// A document request reads its own open URI spelling when several client
    /// buffers alias one physical path. Path-only project queries retain the
    /// snapshot's deterministic default overlay.
    pub(crate) fn with_document_uri(mut self, uri: Option<&str>) -> Self {
        if let Some(uri) = uri
            && let Some(file_id) = self.file_id(uri)
            && self.documents.contains_key(&file_id)
            && let Some(path) = uri_to_path(uri)
            && self.documents_by_path.get(&path_key(&path)) != Some(&file_id)
        {
            Arc::make_mut(&mut self.documents_by_path).insert(path_key(&path), file_id);
            self.document_view_identity =
                overlay_view_identity(&self.documents_by_path, &self.documents, &self.inputs);
            self.surface = Arc::new(LiveSurfaceCell::new());
            self.specifier_resolutions = Arc::new(SpecifierResolutionCache::new());
        }
        self
    }

    pub(crate) fn member_candidate_overlay_identity(&self) -> [u8; 32] {
        self.document_view_identity
    }

    /// The document a request about `uri` reads when the client has **not**
    /// opened it: the text the frozen inputs published for the URI's path.
    ///
    /// This is the closed-file counterpart of [`document`](Self::document), and
    /// the two are deliberately distinct entries rather than one fallback:
    /// `document` answers only for a buffer the client has open (the overlay is
    /// authoritative for LSP-visible state), while this one reads the published
    /// input a load froze. Features whose protocol shape is inherently about an
    /// open buffer (`documentSymbol`, `foldingRange`, `documentHighlight`) keep
    /// calling `document`; the position-based features (`definition`, `hover`,
    /// `references`, `rename`) call this so a closed project file or a closed
    /// SDK declaration answers exactly as it does when open.
    ///
    /// It **never reaches the provider**: an unpublished path answers `None`
    /// (fail closed), so a closed-file query cannot turn into an unbudgeted
    /// filesystem read. The language comes from the one per-path derivation
    /// ([`language_for_path`](Self::language_for_path)) the parse itself uses,
    /// so the caret's UTF-16 coordinates are computed over the text the parse
    /// saw, whatever the client's URI spelling.
    pub fn input_document(&self, uri: &str) -> Option<Document> {
        let path = uri_to_path(uri)?;
        // The published generation itself, not a copy of its text: the
        // document reads the same bytes **and** the same line index the input
        // published, so a closed-file query pays no per-request text copy and
        // no per-request index build.
        let text = self.inputs.file_text(&path)?.clone();
        let language = self.language_for_path(&path).unwrap_or(LanguageKind::ArkTs);
        Some(Document::with_language(uri.to_string(), 0, text, language))
    }

    pub fn file_id(&self, uri: &str) -> Option<FileId> {
        self.vfs.file_id(uri)
    }

    /// The identity `path` resolves to, **preferring the open-document
    /// overlay** exactly as [`document_by_path`](Self::document_by_path) and
    /// [`text_for_path`](Self::text_for_path) do.
    ///
    /// URI spelling is file identity in the VFS, and a conforming client is
    /// free to spell a path with more percent-escapes than the crate's own
    /// encoder emits: RFC 3986 §3.3 allows `pct-encoded` anywhere in a `pchar`,
    /// so a client may escape the sub-delims the crate keeps literal
    /// (`! $ & ' ( ) * + , ; = : @`). That makes the client's URI and the
    /// crate's URI two strings, hence two [`FileId`]s, while both decode to one
    /// path. A canonical-only round trip here would answer the *disk* identity
    /// for an open buffer — the W8-F1 defect — and every consumer that resolves
    /// a path to an identity (`check::batch`'s target read, `check::schedule`'s
    /// planner gate, this snapshot's own `root_for`/`parse_key_for`) would read
    /// or key the wrong text. So the path-keyed overlay index is consulted
    /// first, and only a path with no overlay falls through to the canonical
    /// spelling.
    ///
    /// The two-spellings/two-identities model itself is
    /// `R1-DECLARATION-PATH-SPELLING-SCOPE`; this preference is what keeps the
    /// path-keyed lookups answering the document the user is editing until the
    /// registered `R2-INTERNAL-URI-IDENTITY` migration makes identity
    /// spelling-independent.
    pub fn file_id_for_path(&self, path: &Path) -> Option<FileId> {
        if let Some(file_id) = self.documents_by_path.get(&path_key(path)) {
            return Some(*file_id);
        }
        self.file_id(&path_to_uri(path))
    }

    pub fn uri(&self, file_id: FileId) -> Option<&str> {
        self.vfs.uri(file_id)
    }

    pub fn path(&self, file_id: FileId) -> Option<PathBuf> {
        uri_to_path(self.uri(file_id)?)
    }

    pub fn file_revision(&self, file_id: FileId) -> Option<u64> {
        self.file_revisions.get(&file_id).copied()
    }

    /// The host's revision of an **open** document at `path`.
    ///
    /// Unlike the client's `version` (which restarts at 1 when the client
    /// closes and reopens a buffer), this counter only moves forward on every
    /// open and edit, so it distinguishes two buffer lifetimes with the same
    /// client version.
    pub fn open_file_revision(&self, path: &Path) -> Option<u64> {
        let file_id = self.documents_by_path.get(&path_key(path))?;
        self.file_revision(*file_id)
    }

    /// The frozen input of a file, when a load published one.
    pub fn file_input(&self, path: &Path) -> Option<&crate::base_db::FileInput> {
        self.inputs.file(path)
    }

    /// The input revision of a file, when a load published one. Editing an
    /// unrelated file never moves it, which is what makes invalidation
    /// precise.
    pub fn input_revision(&self, path: &Path) -> Option<u64> {
        self.inputs.revision_of(path)
    }

    /// The text of a file: the open document wins, then the frozen input.
    /// `None` when neither knows the file (a query that needs it reads through
    /// the seam or answers "not loaded").
    ///
    /// The answer is the **shared allocation** behind the file's
    /// [`FileText`](crate::text::FileText) generation, cloned by refcount: an
    /// open document's text is no longer copied per call, which is what makes a
    /// per-request text read free.
    pub fn text(&self, file_id: FileId) -> Option<Arc<str>> {
        if let Some(document) = self.document_by_id(file_id) {
            return Some(document.file_text().shared());
        }
        let path = self.path(file_id)?;
        if self.cancelled() {
            return None;
        }
        self.note_read(&path);
        self.inputs.text(&path)
    }

    /// [`text`](Self::text) by path.
    pub fn text_for_path(&self, path: &Path) -> Option<Arc<str>> {
        self.frozen_file_text(path).map(FileText::shared)
    }

    pub(super) fn frozen_file_text(&self, path: &Path) -> Option<&FileText> {
        if self.cancelled() {
            return None;
        }
        self.note_read(path);
        if let Some(document) = self.document_by_path(path) {
            return Some(document.file_text());
        }
        self.inputs.file_text(path)
    }

    /// The language of a file, from the **one derivation** every entry point
    /// shares (see [`language_for_path`](Self::language_for_path)).
    ///
    /// It is deliberately not read off an open document. The overlay
    /// contributes to the derivation through the declaration the document's
    /// `didOpen` recorded, not by being consulted here, which is what makes the
    /// open document and the closed file at its path answer the same language —
    /// and therefore the same [`ParseConfig`].
    pub fn language(&self, file_id: FileId) -> Option<LanguageKind> {
        let path = self.path(file_id)?;
        self.language_for_path(&path)
    }

    /// The language a **path** is read as: the client's sticky declaration for
    /// exactly that path, else the language the published input records, else
    /// the path's extension ([`Inputs::language_of`]).
    ///
    /// This is the single derivation behind [`language`](Self::language),
    /// [`parse_config`](Self::parse_config),
    /// [`parse_config_for_uri`](Self::parse_config_for_uri) and
    /// [`parse_config_for_path`](Self::parse_config_for_path) — whichever entry
    /// point a caller uses, and whether or not the file is open, the answer for
    /// one path is one value. A path nobody declared keeps its extension
    /// derivation.
    ///
    /// [`Inputs::language_of`]: crate::base_db::Inputs::language_of
    pub fn language_for_path(&self, path: &Path) -> Option<LanguageKind> {
        self.inputs.language_of(path)
    }

    /// The parser inputs of a file: its language plus the configuration of the
    /// source root that owns it. This is the one derivation open and closed
    /// files share; the editor's language is part of it through the declaration
    /// its `didOpen` recorded, not through the open-document overlay.
    pub fn parse_config(&self, file_id: FileId) -> Option<ParseConfig> {
        let path = self.path(file_id)?;
        if self.cancelled() {
            return None;
        }
        self.note_read(&path);
        let language = self.language_for_path(&path)?;
        Some(self.config_for(language, &path))
    }

    pub fn parse_config_for_uri(&self, uri: &str) -> Option<ParseConfig> {
        self.file_id(uri)
            .and_then(|file_id| self.parse_config(file_id))
    }

    /// The parser inputs of a path that may not be interned (a closed file the
    /// loader has not read yet, a candidate from an import specifier) — the
    /// same derivation [`parse_config`](Self::parse_config) uses, so a path and
    /// its interned file cannot disagree.
    pub fn parse_config_for_path(&self, path: &Path) -> Option<ParseConfig> {
        if self.cancelled() {
            return None;
        }
        self.note_read(path);
        let language = self.language_for_path(path)?;
        Some(self.config_for(language, path))
    }

    /// All files the VFS knows about — published inputs plus open documents —
    /// sorted by path. This is the file table a reverse query can enumerate;
    /// files no load ever read and the editor never opened are not in it.
    pub fn known_paths(&self) -> Vec<PathBuf> {
        let mut paths: BTreeSet<PathBuf> = self.inputs.file_paths().cloned().collect();
        for document in self.documents.values() {
            if let Some(path) = uri_to_path(document.uri()) {
                paths.insert(path);
            }
        }
        paths.into_iter().collect()
    }

    pub(crate) fn member_candidate_table_paths(&self) -> impl Iterator<Item = PathBuf> + '_ {
        // SDK declarations are read-only external input: they cannot import or
        // re-export a project symbol, and their own uses are declarations of
        // other SDK identities. Indexing them would spend the generation's
        // budget on the largest declaration files (a single 930 KB `.d.ts`
        // multiplies into the extraction allowance) only to be unusable for
        // the project text the index exists for. The queries that answer an
        // SDK declaration's own occurrences fall back to the whole table
        // (`CrossFileScan::member_candidate_paths_for`), so no occurrence set
        // changes.
        let sdk = Arc::clone(&self.sdk);
        self.inputs
            .file_paths()
            .cloned()
            .chain(
                self.documents
                    .values()
                    .filter_map(|document| uri_to_path(document.uri()))
                    .filter(|path| self.inputs.file(path).is_none()),
            )
            .filter(move |path| !sdk.owns_declaration_path(path))
    }

    /// All open documents, sorted by URI for determinism.
    pub fn documents(&self) -> Vec<Arc<Document>> {
        let mut docs: Vec<_> = self.documents.values().cloned().collect();
        docs.sort_by(|a, b| a.uri().cmp(b.uri()));
        docs
    }

    pub fn document_count(&self) -> usize {
        self.documents.len()
    }

    pub fn is_open(&self, uri: &str) -> bool {
        self.file_id(uri)
            .is_some_and(|file_id| self.documents.contains_key(&file_id))
    }

    /// The source root that owns `path`, or `None` when no root covers it:
    /// an explicit assignment to an interned file wins, then the source-root
    /// plan's deepest containing root, then the root a load recorded on the
    /// input itself.
    pub fn source_root_for_path(&self, path: &Path) -> Option<crate::base_db::SourceRootId> {
        self.root_for(path)
    }

    /// The root that owns `path`: an explicit assignment to an interned file
    /// wins, then the source-root plan's deepest containing root, then the
    /// root a load recorded on the input itself. All three spellings reach the
    /// same config for the same file, which is what makes an open document and
    /// the closed file at its path parse identically.
    fn root_for(&self, path: &Path) -> Option<crate::base_db::SourceRootId> {
        self.file_id_for_path(path)
            .and_then(|file_id| self.source_roots.file_root(file_id))
            .or_else(|| self.source_roots.root_for_path(path))
            .or_else(|| self.inputs.file(path).and_then(|input| input.source_root))
    }

    fn config_for(&self, language: LanguageKind, path: &Path) -> ParseConfig {
        let root = self
            .root_for(path)
            .and_then(|root| self.source_roots.config(root));
        parse_config_for(language, root)
    }

    // ------------------------------------------------------- parse queries

    /// The host's cross-request parse cache, for measurement: `len`,
    /// `resident_bytes`, `evictions` and `holds_path` describe what is
    /// resident, never what an answer is.
    pub fn parse_cache(&self) -> &Arc<ParseCache> {
        &self.parse_cache
    }

    /// Accounted bytes of the parses the host's semantic cache pins **outside
    /// the parse cache**.
    ///
    /// A semantic entry holds the parse it was computed from by identity, so it
    /// keeps a whole CST alive even after the parse cache evicted its own entry.
    /// That is derived memory the parse cache's `resident_bytes` does not count,
    /// so the memory baseline reports both numbers side by side:
    /// `parse_cache().resident_bytes()` is what the parse cache retains, and
    /// this is what the semantic cache retains on top of it. The semantic
    /// cache's byte budget makes the sum a declared bound rather than "whatever
    /// the request walked".
    ///
    /// Measurement state only: no answer reads it.
    pub fn pinned_parse_bytes(&self) -> usize {
        self.semantic.pinned_parse_bytes()
    }

    /// Accounted bytes of the parses the semantic cache pins that the parse
    /// cache no longer holds.
    ///
    /// The **cache-external** half of [`pinned_parse_bytes`](Self::pinned_parse_bytes):
    /// a parse the parse cache still holds is already inside
    /// [`parse_cache`](Self::parse_cache)'s `resident_bytes`, so only the evicted
    /// ones are additional derived retention. This is the number the memory
    /// baseline reports as "pinned outside the cache"; the total above is the
    /// semantic cache's whole pin, which is a superset.
    ///
    /// Measurement state only: no answer reads it.
    pub fn cache_external_pinned_parse_bytes(&self) -> usize {
        self.semantic
            .cache_external_pinned_parse_bytes(&self.parse_cache)
    }

    /// One reading of the host's semantic cache for the lifecycle contract
    ///
    /// Every field is the cache's own already-kept state, except the
    /// `cache_external_*` pair and `lowering_references`, which walk the cache's
    /// entries (O(entries), no allocation) — which is why the metrics contract
    /// reads them only at the detailed level and deeper. The walk takes the
    /// semantic cache's lock; the identity check takes the parse cache's.
    /// Neither admits, evicts or changes an answer.
    ///
    /// The reading describes the **host's shared** cache, not one snapshot's
    /// private memo: since a snapshot does not own a lowering memo,
    /// so this is what every snapshot of this host reuses and replaces.
    pub fn lowering_stats(&self) -> SnapshotPinStats {
        let stats = self.semantic.stats();
        SnapshotPinStats {
            entries: stats.entries,
            resident_bytes: stats.resident_bytes,
            pinned_parse_bytes: stats.pinned_parse_bytes,
            cache_external_pinned_entries: self
                .semantic
                .cache_external_pinned_entries(&self.parse_cache),
            cache_external_pinned_parse_bytes: self
                .semantic
                .cache_external_pinned_parse_bytes(&self.parse_cache),
            lowering_references: self.semantic.reference_count(),
            evictions: stats.evictions,
        }
    }

    /// How this snapshot's published file table is backed, in bytes (issue
    /// owned heap text versus file-backed mapped generations.
    ///
    /// It is the **source backing** half of the steady-memory shape architecture
    /// §9.1 requires a report to state — `O(file table + source backing +
    /// configured caches)` — and it counts what the table holds *now*, so a
    /// mapped generation a load published and a later load replaced is not
    /// counted twice. The heap side is reported by
    /// [`parse_cache`](Self::parse_cache)'s `resident_bytes` plus
    /// [`pinned_parse_bytes`](Self::pinned_parse_bytes); the two must not be
    /// added into one number without saying so, because mapped bytes are not
    /// heap (see [`crate::text::backing`]).
    ///
    /// Measurement state only: no answer reads it.
    pub fn backing_bytes(&self) -> crate::base_db::BackingBytes {
        self.inputs.backing_bytes()
    }

    /// The import catalog of this snapshot, served from the host's **live
    /// public-surface generation**.
    ///
    /// The first ask builds it from source; later asks reuse the generation
    /// while the paths an edit reported do not move any module's published
    /// surface. The build reads the published inputs through the query-phase
    /// [`ModuleGraph`], so it performs no provider read; it retains paths,
    /// names, ranges, kinds and short signatures — never a CST, an `ItemTree`,
    /// a `LoadedModule` or a document.
    pub fn import_catalog(&self) -> Arc<ImportCatalog> {
        self.surface.catalog(self)
    }

    /// How many times this session built a catalog **from source**: measurement
    /// state for the "a body-only edit builds nothing" evidence, never read by an
    /// answer. It counts cold and structural/fallback rebuilds, not the targeted
    /// assemblies reported by [`surface_counters`](Self::surface_counters).
    pub fn import_catalog_builds(&self) -> usize {
        self.surface.counters().catalog_builds
    }

    /// The live public-surface counters: a plain, `Copy` reading of
    /// the session's catalog builds, module/SDK assemblies, rows visited,
    /// entries materialised, candidate queries, cache hits/misses and
    /// exact/fallback/targeted rebuilds.
    ///
    /// These are **request-level deterministic counts**, not sampler metrics:
    /// two runs over equal content in the same scenario report equal numbers.
    pub fn surface_counters(&self) -> SurfaceCounters {
        self.surface.counters()
    }

    /// The live surface cell itself, so a derived snapshot shares the same
    /// generation instead of starting one, and a fixture can install its oracle
    /// limits.
    pub(crate) fn surface_cell(&self) -> Arc<LiveSurfaceCell> {
        self.surface.clone()
    }

    /// Replace the live surface cell's budget/oracle entry on this snapshot's
    /// cell (the "optimization off" shape of the equivalence test).
    #[must_use]
    pub fn with_surface_limits(self, limits: SurfaceLimits) -> AnalysisSnapshot {
        self.surface.set_limits(limits);
        self
    }

    /// The path/package entry inventory of this snapshot: the
    /// module list a **path completion** reads, built without loading a single
    /// module and shared with every snapshot whose [`PathInventoryKey`] matches.
    ///
    /// A path completion must never build the export catalog: that build loads
    /// every module (ItemTree, DefMap, binder) and expands every export
    /// surface, none of which a specifier list reads. See
    /// [`ImportPathIndex`].
    pub fn import_path_index(&self) -> Arc<ImportPathIndex> {
        self.import_path_index.get_or_build(self)
    }

    /// How many times this session built a path/package index: measurement
    /// state for the "body-only edits reuse one index" evidence, never read by
    /// an answer.
    pub fn import_path_index_builds(&self) -> usize {
        self.import_path_index.builds()
    }

    /// The path/package index cell itself, so a derived snapshot (the
    /// published-inputs view) shares the same index instead of starting one.
    pub(crate) fn import_path_index_cell(&self) -> Arc<ImportPathIndexCell> {
        self.import_path_index.clone()
    }

    /// Test-only access to the frozen input table allocation, for ownership
    /// probes that verify a derived snapshot does not keep it alive.
    #[cfg(test)]
    pub(crate) fn inputs_arc(&self) -> &Arc<Inputs> {
        &self.inputs
    }

    #[cfg(test)]
    pub(crate) fn with_inputs_for_test(mut self, inputs: Arc<Inputs>) -> Self {
        self.inputs_identity = inputs.semantic_identity();
        self.inputs = inputs;
        self
    }

    /// The frozen input store's semantic content identity. A revision cursor
    /// that moved without changing a file, listing, absence or declaration
    /// does not move this value.
    pub(crate) fn inputs_identity(&self) -> [u8; 32] {
        self.inputs_identity
    }

    #[cfg(test)]
    pub(crate) fn with_config_for_test(mut self, config: Arc<ConfigInputs>) -> Self {
        self.config = config;
        self
    }

    /// The source-root plan's semantic identity. A language/API-level move
    /// changes it even when the published text table's content revision and a
    /// republished registry allocation stay equal.
    pub(crate) fn source_roots_identity(&self) -> [u8; 32] {
        self.source_roots_identity
    }

    /// The candidate files of a **member spelling** in this snapshot's file
    /// table, or `None` when the in-memory candidate index cannot
    /// prove the negative and the caller must take its exact full-table
    /// fallback.
    ///
    /// `Some(empty)` is a reliable negative ("no file of this table spells the
    /// name"), answered only from a whole generation; the member proof still
    /// runs over whatever this names, and an empty list therefore means no
    /// token can be an occurrence — not that references are unsupported.
    pub(crate) fn member_candidate_paths(&self, name: &str) -> Option<Vec<PathBuf>> {
        self.member_candidates.lookup(self, name)
    }

    /// The colon-brace candidates that spell `name`, answered from an already
    /// resident generation; `None` when answering would build one. A rename
    /// request uses this form so it never pays the shared first preparation,
    /// and falls back to its own lexical closure instead.
    pub(crate) fn colon_brace_candidate_paths_spelled_resident(
        &self,
        name: &str,
    ) -> Option<Vec<PathBuf>> {
        self.member_candidates
            .colon_brace_spelled_resident(self, name)
    }

    /// The table files whose text spells `name` as a whole identifier token,
    /// cached per revision. `None` when a table text is
    /// unpublished, so the absence is not proven.
    pub(crate) fn spelling_files(&self, name: &str) -> Option<Arc<[PathBuf]>> {
        self.member_candidates.spelling_files(self, name)
    }

    /// The files whose JSDoc links can target `name`, answered by the shared
    /// member-candidate generation. `None` means the documentation posting is
    /// incomplete or unavailable and the request must take its exact SDK scan.
    pub(crate) fn documentation_link_candidate_paths(&self, name: &str) -> Option<Vec<PathBuf>> {
        self.member_candidates
            .documentation_link_candidates(self, name)
    }

    /// The files whose lexed identifier tokens can spell an ambient name,
    /// including SDK declaration/use files outside the declaring group.
    /// `None` requires the historical exact SDK scan.
    pub(crate) fn ambient_spelling_candidates(&self, name: &str) -> Option<Vec<PathBuf>> {
        self.member_candidates
            .ambient_spelling_candidates(self, name)
    }

    /// Whether the candidate generation is administratively disabled (the
    /// exact-walk oracle). A disabled generation keeps the historical full
    /// occurrence set on every path; a merely unprepared one does not.
    pub(crate) fn member_candidate_generation_disabled(&self) -> bool {
        self.member_candidates.generation_disabled()
    }

    /// Record one file lexed by a query (`Navigation`'s token memo).
    pub(crate) fn record_member_query_lex(&self, bytes: usize) {
        self.member_candidates.record_query_lex(bytes);
    }

    /// Record one candidate file's text read by a member scan.
    pub(crate) fn record_member_query_text(&self, bytes: usize) {
        self.member_candidates.record_query_text(bytes);
    }

    /// Record one file whose import bindings `class_bindings` resolved.
    pub(crate) fn record_class_bindings(&self, resolves: usize) {
        self.member_candidates.record_class_bindings(resolves);
    }

    /// The cached exact reference set for SDK declaration identities in this
    /// snapshot's view.
    pub(crate) fn cached_member_references(
        &self,
        identities: &[(PathBuf, TextRange)],
    ) -> Option<Arc<[CachedMemberReference]>> {
        self.member_candidates
            .cached_member_references(self, identities)
    }

    /// The cached exact intrinsic-keyword occurrence set for this view.
    pub(crate) fn cached_intrinsic_references(
        &self,
        name: &str,
    ) -> Option<Arc<[CachedMemberReference]>> {
        self.member_candidates
            .cached_intrinsic_references(self, name)
    }

    /// Cache a complete SDK declaration reference set for this exact view.
    pub(crate) fn cache_member_references(
        &self,
        identities: &[(PathBuf, TextRange)],
        rows: Vec<CachedMemberReference>,
    ) {
        self.member_candidates
            .cache_member_references(self, identities, rows);
    }

    /// Cache a complete intrinsic-keyword occurrence set for this exact view.
    pub(crate) fn cache_intrinsic_references(&self, name: &str, rows: Vec<CachedMemberReference>) {
        self.member_candidates
            .cache_intrinsic_references(self, name, rows);
    }

    /// A plain reading of the session's member-candidate counters (issue
    /// Taken without the candidate generation's lock: every field is an
    /// atomic load, and the reading is a value the caller owns.
    ///
    /// Measurement state only: no production decision reads it, and recording
    /// never changes an answer.
    pub fn member_candidate_stats(&self) -> MemberCandidateStats {
        let mut stats = self.member_candidates.stats();
        let documentation = self.doc_links.stats();
        stats.jsdoc_type_query_files = documentation.query_files;
        stats.jsdoc_type_query_references = documentation.query_type_references;
        stats.jsdoc_type_query_identifiers = documentation.query_type_identifiers;
        stats.jsdoc_type_resolved_targets = documentation.resolved_type_identifiers;
        stats.jsdoc_type_unresolved_targets = documentation.unresolved_type_identifiers;
        stats.jsdoc_type_parse_cache_hits = documentation.cache_hits;
        stats.jsdoc_type_parse_cache_misses = documentation.cache_misses;
        stats.jsdoc_type_parse_cache_evictions = documentation.cache_evictions;
        stats.jsdoc_type_resident_bytes = stats
            .jsdoc_type_resident_bytes
            .saturating_add(documentation.resident_bytes);
        stats
    }

    /// The candidate-index cell itself, so a derived snapshot (the
    /// published-inputs view) shares the same generation instead of starting
    /// one.
    pub(crate) fn member_candidate_cell(&self) -> Arc<MemberCandidateCell> {
        self.member_candidates.clone()
    }

    /// Permanently disable the byte-writable admission owned by this project
    /// snapshot. A worker that retains this snapshot can still answer through
    /// exact fallbacks, but it can no longer grow either cache.
    pub(crate) fn retire_cache_admission(&self) {
        self.parse_cache.retire();
        self.member_candidates.retire();
    }

    /// The project-wide declaration index of this snapshot, built
    /// on first ask and reused while this snapshot's revision and `scopes`
    /// hold. The default limits apply; `hapx code symbol` passes its own
    /// deadline through [`symbol_index_with`](Self::symbol_index_with).
    ///
    /// The build walks every candidate file through the snapshot's parse entry
    /// and the binder scope it already owns; after a project preload it reads
    /// no provider text. An SDK-scope build additionally enumerates the SDK's
    /// own declaration surface, which may read declaration files the project
    /// load never published.
    pub fn symbol_index(&self, scopes: SymbolScopeSet) -> Arc<SymbolIndex> {
        self.symbol_index_with(scopes, SymbolIndexLimits::default(), None)
    }

    /// [`symbol_index`](Self::symbol_index) with an explicit work bound.
    ///
    /// A build stopped by cancellation or `deadline` is returned to the caller
    /// but not cached: the cell keeps its previous complete generation so a
    /// later ask cannot be answered by a partially walked corpus.
    pub fn symbol_index_with(
        &self,
        scopes: SymbolScopeSet,
        limits: SymbolIndexLimits,
        deadline: Option<std::time::Instant>,
    ) -> Arc<SymbolIndex> {
        self.symbol_index
            .get_or_build(self, scopes, limits, deadline)
    }

    /// The declaration scopes a `workspace/symbol` answer searches.
    ///
    /// A project with no installed SDK has no SDK declarations to miss: asking
    /// the index for that scope would turn "the SDK is absent" into a
    /// completeness gap and refuse every workspace symbol answer. An installed
    /// SDK is searched and its own unreadable roots remain gaps.
    fn symbol_catalog_scopes(&self) -> SymbolScopeSet {
        SymbolScopeSet {
            project: true,
            dependency: true,
            sdk: self.sdk.is_available(),
        }
    }

    /// The compact workspace-symbol catalog over every declaration scope
    /// built on first ask and reused while this snapshot's
    /// revision holds.
    ///
    /// It is projected from the same cached [`SymbolIndex`] and adds no second
    /// project walk. The default index limits apply, which is what the
    /// `workspace/symbol` answer is bounded by.
    ///
    /// This is the unbounded entry used by the CLI, tests and the shared-host
    /// service: it builds whatever this snapshot needs. The protocol server uses
    /// [`symbol_catalog_for_request`](Self::symbol_catalog_for_request), which
    /// answers from a prepared generation and never runs a cold whole-project
    /// build on a request worker.
    pub fn symbol_catalog(&self) -> Arc<SymbolCatalog> {
        self.symbol_index.catalog_or_build(
            self,
            self.symbol_catalog_scopes(),
            SymbolIndexLimits::default(),
            None,
        )
    }

    /// [`symbol_catalog`](Self::symbol_catalog) with an explicit scope set,
    /// work bound and deadline, mirroring [`symbol_index_with`](Self::symbol_index_with).
    pub fn symbol_catalog_with(
        &self,
        scopes: SymbolScopeSet,
        limits: SymbolIndexLimits,
        deadline: Option<std::time::Instant>,
    ) -> Arc<SymbolCatalog> {
        self.symbol_index
            .catalog_or_build(self, scopes, limits, deadline)
    }

    /// The catalog this snapshot's revision already has installed, without
    /// building anything.
    ///
    /// `None` means the generation has not been prepared (or is being prepared)
    /// — never that it is empty. A caller that may build uses
    /// [`symbol_catalog`](Self::symbol_catalog); a request uses
    /// [`symbol_catalog_for_request`](Self::symbol_catalog_for_request).
    pub fn symbol_catalog_if_ready(&self) -> Option<Arc<SymbolCatalog>> {
        self.symbol_index.catalog_if_ready(
            self.revision,
            self.symbol_catalog_scopes(),
            SymbolIndexLimits::default(),
        )
    }

    /// The catalog a `workspace/symbol` request may answer from (
    /// S8), waiting at most `wait` for a background preparation already in
    /// flight.
    ///
    /// It never starts a cold whole-project walk: the generation is either
    /// already prepared (by the state owner's background preparation), is being
    /// built by someone else, or moves after an edit — in which case the request
    /// projects the moved generation's delta from the previous generation's file
    /// rows itself. When none of those can answer, the caller gets an explicit
    /// [`CatalogUnready`] and must refuse rather than return a short or stale
    /// list.
    pub fn symbol_catalog_for_request(&self, wait: std::time::Duration) -> CatalogAccess {
        self.symbol_index.catalog_access(
            self,
            self.symbol_catalog_scopes(),
            SymbolIndexLimits::default(),
            wait,
        )
    }

    /// Begin the background preparation of this snapshot's catalog generation
    /// or `None` when it is already prepared or already being
    /// built.
    ///
    /// The caller queues [`CatalogPrewarmTicket::build`] on a background worker;
    /// `settled` receives the generation's revision when the ticket ends,
    /// however it ends, so the session can retire a finished or lost job.
    pub fn begin_symbol_catalog_prewarm(
        &self,
        settled: Arc<std::sync::atomic::AtomicU64>,
    ) -> Option<CatalogPrewarmTicket> {
        self.symbol_index.begin_catalog_prewarm(
            self,
            self.symbol_catalog_scopes(),
            SymbolIndexLimits::default(),
            settled,
        )
    }

    /// How many times this snapshot's cell projected a symbol catalog:
    /// measurement state for the bounded-cache tests, never read by an answer.
    pub fn symbol_catalog_builds(&self) -> usize {
        self.symbol_index.catalog_builds()
    }

    /// Deterministic build, hit, file-scan and accounted-byte counters for the
    /// workspace-symbol catalog cell. Timing is a separate measurement.
    pub fn symbol_catalog_counters(&self) -> CatalogCounters {
        self.symbol_index.catalog_counters()
    }

    /// The declaration-index cell itself, so a derived snapshot shares the same
    /// generation instead of starting one.
    pub(crate) fn symbol_index_cell(&self) -> Arc<SymbolIndexCell> {
        self.symbol_index.clone()
    }

    /// The same snapshot with a different **member-candidate budget** (issue
    ///
    /// This is the budget/oracle entry, not a production tuning knob: a zero
    /// budget disables the in-memory index, so a member reference query takes
    /// the historical exact full-table walk. Tests use it as the "index off"
    /// oracle and as the negative control that proves the N-growth assertion
    /// can fail.
    ///
    /// The budget lives on the **shared** cell, so the change is visible to
    /// every snapshot of the same host. An oracle that must not disable the
    /// path under test comes from its own host.
    #[must_use]
    pub fn with_member_candidate_limits(self, limits: MemberCandidateLimits) -> AnalysisSnapshot {
        self.member_candidates.set_max_bytes(limits.max_bytes);
        self
    }

    /// The **loading** parse entry, keyed by path: the entry a module load
    /// uses, and the one place [`QueryKind::Parse`] is recorded for a parse.
    ///
    /// It resolves the path's parser inputs ([`parse_config_for_path`]) and its
    /// text — the open document first, then the frozen inputs, then **the
    /// provider through this snapshot's read memo**: loading may read, and
    /// [`provider_reads`](Self::provider_reads) reports exactly that read. A
    /// `FileId`-keyed *query* must not read, and uses
    /// [`parse_id`](Self::parse_id) instead (roadmap `R1-NO-QUERY-IO`).
    ///
    /// With the resolved `(path, config, text)` it then:
    ///
    /// * a **hit**, when the host's [`ParseCache`] holds the same key over the
    ///   same text, records [`QueryCounters::record_hit`] and returns the parse
    ///   the cache already computed;
    /// * a **miss** records one execution and parses; the result is inserted
    ///   under the key and returned.
    ///
    /// `None` means the snapshot has no parser inputs for the path, or no text
    /// for it. Neither is a parse: nothing is recorded and nothing is cached,
    /// so a path the snapshot cannot answer for fabricates no execution and no
    /// hit. An absent file's repeat probe inside one snapshot is answered by
    /// the snapshot's read memo (which `provider_reads()` counts) and is
    /// deliberately **not** memoized in the cross-request cache: a new snapshot
    /// must be free to observe a file that has appeared, and a cross-snapshot
    /// "not there" would freeze the old state (see [`crate::analysis::query`]).
    ///
    /// A parse of a path with no published input (text from the provider) keys
    /// on `input_revision = None`, so a later snapshot that *publishes* the file
    /// gets a different key and re-parses it; the retained text is compared on
    /// every lookup, so the answer can never come from other text.
    ///
    /// A miss is admitted into the cache's **protected** segment when `path` is
    /// an open document and into the **probationary** one otherwise (see
    /// [`crate::analysis::query::CacheTier`]): the overlay is the client's own
    /// statement of the interactive working set, and a project-wide sweep —
    /// which reaches this entry for every one of its files — must not displace
    /// it.
    ///
    /// [`parse_config_for_path`]: Self::parse_config_for_path
    pub fn parse_file(&self, path: &Path) -> Option<Arc<ParsedFile>> {
        // The file boundary a cancellation is observed at: a
        // cancelled request stops here instead of reading one more file, and
        // records nothing — it reads nothing. A live request records the path
        // first, so the freshness question is asked of every file the answer
        // actually consumed. The partial result a stop produces is discarded by
        // the pooled executor, which answers `RequestCanceled` from the same
        // flag.
        if self.cancelled() {
            return None;
        }
        self.note_read(path);
        let config = self.parse_config_for_path(path)?;
        let text = self.parse_text_for_path(path)?;
        let tier = self.tier_for_path(path);
        Some(self.parse_cached(path, config, text, tier))
    }

    /// The **query** parse entry for a document URI: [`parse_id`](Self::parse_id)
    /// keyed by the identity `uri` resolves to, with the open-document overlay
    /// preferred exactly as every other path-keyed lookup does
    /// ([`file_id_for_path`](Self::file_id_for_path)).
    ///
    /// The URI-keyed twin of the loading entry
    /// ([`parse_file`](Self::parse_file)): a query feature that holds a client
    /// URI answers from published inputs only, and an unpublished path refuses
    /// here instead of reading through the provider (roadmap
    /// `R1-NO-QUERY-IO`). A URI whose path has no identity in this snapshot's
    /// table answers `None`, the same refusal a [`FileId`]-keyed query makes.
    pub fn parse_uri(&self, uri: &str) -> Option<Arc<ParsedFile>> {
        let file_id = self.file_id_for_path(&uri_to_path(uri)?)?;
        self.parse_id(file_id)
    }

    /// The **query** parse entry, keyed by [`FileId`]: the entry
    /// `analysis::check::diagnostics`, `analysis::arkui::arkui_hir_in_file`
    /// and the `analysis::infer` snapshot façade use.
    ///
    /// It resolves the file's parser inputs ([`parse_config`](Self::parse_config))
    /// and its text ([`text`](Self::text)) from **published inputs only** — the
    /// open document, else the frozen input a load published — and deliberately
    /// has **no provider fallback**: a `FileId`-keyed query must never read, so
    /// an unpublished file refuses here rather than reaching the loader seam
    /// (roadmap `R1-NO-QUERY-IO`, architecture §5.1: core queries have zero
    /// provider reads). [`parse_file`](Self::parse_file) is the loading entry
    /// that may read; the two share one key and one cache, so a file both a
    /// load and a query reach is parsed once.
    ///
    /// `None` for an id this snapshot's table does not hold, and for a file
    /// with no parse config or no published text. Neither is a parse: nothing
    /// is recorded and nothing is cached — a refusal fabricates no execution
    /// and no hit.
    ///
    /// Like [`parse_file`](Self::parse_file), a miss is admitted into the
    /// cache's protected segment when this `FileId` holds an open document and
    /// into the probationary one otherwise; the check half of a whole-project
    /// pass is therefore speculative unless the file is open, and its reuse is
    /// what promotes it.
    pub fn parse_id(&self, file_id: FileId) -> Option<Arc<ParsedFile>> {
        let path = self.path(file_id)?;
        if self.cancelled() {
            return None;
        }
        self.note_read(&path);
        let config = self.parse_config(file_id)?;
        let text = self.published_text_for_id(file_id, &path)?;
        // The tier follows the *text's* source, not the spelling of the ask: a
        // document held under this very `FileId` is the overlay's parse.
        let tier = if self.document_by_id(file_id).is_some() {
            CacheTier::Protected
        } else {
            CacheTier::Probationary
        };
        Some(self.parse_cached(&path, config, text, tier))
    }

    /// The text **generation** a query parse of `file_id` reads: the open
    /// overlay held under that identity, else the published input at `path`,
    /// and never the provider.
    ///
    /// [`text`](Self::text)'s zero-copy twin, and the same precedence rule: the
    /// handle handed to the parse is the overlay's or the input's own, so a
    /// query re-parses nothing it already holds.
    fn published_text_for_id(&self, file_id: FileId, path: &Path) -> Option<FileText> {
        if let Some(document) = self.document_by_id(file_id) {
            return Some(document.file_text().clone());
        }
        self.inputs.file_text(path).cloned()
    }

    /// The cache segment a parse of `path` belongs in: the **protected**
    /// (interactive) class when the path is an open document — the client's
    /// overlay is the client's own statement of the user's working set — and
    /// the **probationary** (speculative) class otherwise, which is every file
    /// a load, a planner or a checker sweeps through. See
    /// [`crate::analysis::query::CacheTier`] for why the two classes exist and
    /// what each one costs.
    fn tier_for_path(&self, path: &Path) -> CacheTier {
        if self.document_by_path(path).is_some() {
            CacheTier::Protected
        } else {
            CacheTier::Probationary
        }
    }

    /// The text a **loading** parse of `path` would run on: the open document
    /// first, then the frozen inputs, then the provider through this snapshot's
    /// read memo. Identical to the text a module load uses, so a parse served
    /// from the cache and a module lowered from it cannot disagree about the
    /// source. [`parse_id`](Self::parse_id) deliberately does not come through
    /// here: a query reads published inputs only.
    ///
    /// It returns the **generation** ([`FileText`]), not a fresh `Arc<str>`:
    /// the overlay's own handle and the input's own handle are handed on, so a
    /// load reproduces no file's text and shares one line index with the
    /// document or input it read.
    fn parse_text_for_path(&self, path: &Path) -> Option<FileText> {
        if let Some(document) = self.document_by_path(path) {
            return Some(document.file_text().clone());
        }
        if let Some(input) = self.inputs.file_text(path) {
            return Some(input.clone());
        }
        self.input_view().file_text(path)
    }

    /// Consult the cache for `(path, config, text)` and parse on a miss,
    /// recording exactly one hit or exactly one execution at this boundary.
    ///
    /// A miss admits through
    /// [`admit_or_resident`](crate::analysis::query::ParseCache::admit_or_resident),
    /// so a get-then-insert race between two first asks of one key leaves **one**
    /// allocation resident and this boundary hands that same `Arc<ParsedFile>`
    /// to every racer: the duplicate parse is real work (it is recorded as an
    /// execution), but it does not become a second generation for the readers
    /// above this cache to disagree about.
    ///
    /// `tier` is the segment a **miss** is admitted into; a hit is served by
    /// whichever segment holds the entry and promotes it out of the
    /// probationary one (see [`ParseCache::get`]). The tier is a hit-rate
    /// decision and never an answer: the same key and the same text produce
    /// the same entry in either segment.
    ///
    /// [`ParseCache::get`]: crate::analysis::query::ParseCache::get
    pub(crate) fn shared_inputs(&self) -> Option<&Arc<super::shared_inputs::SharedInputs>> {
        self.shared_inputs.as_ref()
    }

    fn parse_cached(
        &self,
        path: &Path,
        config: ParseConfig,
        text: FileText,
        tier: CacheTier,
    ) -> Arc<ParsedFile> {
        let key = self.parse_key_for(path, config);
        let counters = self.query_counters();
        if let Some(hit) = self.parse_cache.get(&key, &text) {
            counters.record_hit(QueryKind::Parse);
            return hit;
        }
        let build = || {
            counters.counted(QueryKind::Parse, || {
                self.incremental_output(path, config, &text)
                    .unwrap_or_else(|| parse_file_with_config(&text, config))
            })
        };
        let output = if key.file_revision.is_none()
            && let Some(shared) = &self.shared_inputs
        {
            shared.parse(config, &text, build)
        } else {
            Arc::new(build())
        };
        let file = Arc::new(ParsedFile::new(output, text, Arc::new(key.clone())));
        // A racing first ask may have admitted an equal entry while this one
        // parsed. The cache keeps the first allocation and hands it back, so
        // every racer lowers the parse the cache actually holds rather than the
        // one it happened to build; the duplicate parse this call
        // already recorded as an execution is dropped here.
        self.parse_cache.admit_or_resident(key, file, tier)
    }

    /// The parse of `text` an incremental reparse can produce, when this file's
    /// last edit is one a single top-level item absorbs safely.
    ///
    /// This is the **thin caller** the syntax layer's decision is written for:
    /// it supplies the previous parse, proves the edit relates it to this text,
    /// and records why it could not when there is none. It decides nothing
    /// about parsing — a hit or a fallback both return a
    /// [`ParseOutput`](crate::syntax::ParseOutput) of exactly `text`, which is
    /// the property `crate::syntax::incremental` proves for itself.
    ///
    /// `None` means "parse the whole file", and the reasons split into two
    /// kinds that a report must be able to tell apart:
    ///
    /// * **No decision at all**, counted as nothing: the document was never
    ///   edited through a single ranged change (it was opened, fully replaced,
    ///   or edited by a batch of several changes). Nothing here ever asked for
    ///   an incremental reparse, so a file this session only ever loaded would
    ///   otherwise report a refusal it never incurred.
    /// * **A refusal**, counted under [`FallbackReason`]: the edit *was*
    ///   recorded, and the two things this caller owns went wrong —
    ///   the parse cache holds no parse of this path under this config, so there
    ///   is nothing to splice into ([`FallbackReason::NoPredecessor`]), or that
    ///   parse is over some other text, so the edit does not describe the
    ///   difference between it and this one
    ///   ([`FallbackReason::PredecessorTextMismatch`]).
    ///
    /// Every reason the syntax layer itself can name is recorded there instead,
    /// by [`reparse_after_edit`](crate::syntax::incremental::reparse_after_edit).
    fn incremental_output(
        &self,
        path: &Path,
        config: ParseConfig,
        text: &str,
    ) -> Option<crate::syntax::ParseOutput> {
        let edit = self
            .file_id_for_path(path)
            .and_then(|file_id| self.applied_edits.get(&file_id))?;
        let previous = self.parse_cache.most_recent_for(path, config);
        let Some(previous) = previous else {
            self.incremental_counters
                .record_fallback(FallbackReason::NoPredecessor);
            return None;
        };
        if !is_predecessor_of(&previous.text, edit, text) {
            self.incremental_counters
                .record_fallback(FallbackReason::PredecessorTextMismatch);
            return None;
        }
        Some(
            crate::syntax::incremental::reparse_after_edit(
                &self.incremental_counters,
                &previous.output,
                &previous.text,
                edit,
                config,
            )
            .output,
        )
    }

    /// The session's incremental-reparse counters, shared with the host that
    /// owns them ([`crate::syntax::incremental::IncrementalCounters`]).
    pub fn incremental_reparse_stats(&self) -> ReparseStats {
        self.incremental_counters.stats()
    }

    /// The shared counter cell, for a derived snapshot that wants to keep
    /// reporting into the same session numbers.
    pub(crate) fn incremental_reparse_counters(&self) -> Arc<IncrementalCounters> {
        self.incremental_counters.clone()
    }

    /// The parse key of `path` under `config`: the **one** assembly of the
    /// conjunction [`ParseKey`] documents — path identity, the path's published
    /// input revision, its open-document file revision, its source root, and
    /// the full parser configuration.
    ///
    /// Both parse entries ([`parse_file`](Self::parse_file),
    /// [`parse_id`](Self::parse_id)) resolve their inputs and then come through
    /// [`parse_cached`](Self::parse_cached), which builds the key here: a
    /// second assembly would be a second opinion about what makes two parses
    /// the same, and the two entries deliberately share **one** key so that a
    /// file both a load and a query reach is parsed once. `config` is passed
    /// rather than derived here because the two entries reach it differently
    /// (path-keyed and `FileId`-keyed) while the key must not.
    fn parse_key_for(&self, path: &Path, config: ParseConfig) -> ParseKey {
        ParseKey {
            path: path.to_path_buf(),
            input_revision: self.input_revision(path),
            file_revision: self
                .file_id_for_path(path)
                .and_then(|file_id| self.file_revision(file_id)),
            source_root: self.source_root_for_path(path),
            config,
        }
    }

    /// The file's lowering — its `ItemTree` and the `DefMap` lowered from that
    /// tree — for the parse `parsed`, shared by every reader of it.
    ///
    /// This is the pair-only entry into the host's semantic cache. Since issue
    ///  the type pipeline (`analysis::ty::diagnostics` through the check
    /// pipeline, and `analysis::infer::expr_type_in_file`) asks one stage
    /// further, at [`body_map_of`](Self::body_map_of), which reaches this same
    /// entry and then the body stage; a load takes the same pair **and** the
    /// binder bundle through
    /// [`semantic_summary_of`](Self::semantic_summary_of), which reaches the
    /// same entry ([`SemanticCache`]); the module graph therefore no longer
    /// calls this method directly.
    ///
    /// Before `R2-QUERY-KEY-VALUE-UNIFIED` the body lowering lowered its own
    /// `ItemTree` and `DefMap` on every call, and those two calls were the
    /// duplicate.
    ///
    /// # One build per parse, and the identity that keeps it honest
    ///
    /// The cache keys an entry by the parse's **full input identity** (the
    /// `ParseKey`: path, published-input revision, open-document revision,
    /// source root and `ParseConfig`) and re-checks the `Arc<ParseOutput>` it
    /// was built from **by pointer** on every lookup. Two consequences:
    ///
    /// * the first ask of a key builds the pair **once**, whichever thread asks
    ///   first: the stage is a `OnceLock`, so a racer blocks on that cell and
    ///   receives the same `Arc` instead of lowering a second copy
    ///   (`tests/database/semantic_reuse.rs::concurrent_first_asks_build_one_summary`);
    /// * a re-parse of the same inputs — a new text, a moved config, a bumped
    ///   revision, or the parse cache having evicted and rebuilt the entry —
    ///   is a **different** key or a different allocation, so the old lowering
    ///   can never answer for the new generation. A missed revision bump
    ///   therefore cannot serve a stale lower here; the worst it can do is
    ///   re-lower.
    ///
    /// # The counters
    ///
    /// One [`QueryKind::ItemTree`] and one [`QueryKind::DefMap`] execution on
    /// the first ask for a parse, one hit of each on every later ask served from
    /// the cache: the two kinds are computed together and answered together, so
    /// their counters move in lockstep, which is exactly what "one shared
    /// lowering" means. The recording happens here, at the boundary that owns
    /// the key. A **private** build — one a request that was already cancelled
    /// ran outside the cache — is an execution, never a hit.
    pub fn lowering_of(&self, parsed: &Arc<ParsedFile>) -> Arc<LoweredFile> {
        let counters = self.query_counters();
        let provided = self
            .semantic
            .lowering(parsed, self.cancellation.as_ref(), || {
                Arc::new(LoweredFile::lower_counted(&parsed.output, counters))
            });
        if matches!(
            provided.source,
            ProvidedFrom::Resident | ProvidedFrom::Joined
        ) {
            // A resident entry or another thread's build answered: one hit of
            // both kinds, because the pair is computed and answered together.
            counters.record_hit(QueryKind::ItemTree);
            counters.record_hit(QueryKind::DefMap);
        }
        // `Built` and `Private` both ran the builder, and `lower_counted`
        // recorded the two executions itself; adding a hit here would claim a
        // saving that did not happen. In particular a **cancelled** request's
        // private build is an execution, never a hit — see
        // [`ProvidedFrom`](crate::analysis::semantic_cache::ProvidedFrom).
        provided.value
    }

    /// The file's lowered bodies (its `BodyMap`) for the parse `parsed`, shared
    /// by every reader of it.
    ///
    /// This is the type pipeline's body entry: the check pipeline's type stage
    /// and the inference façade ask here, so one request that checks a file and
    /// then answers a hover over it lowers that file's bodies **once**, and a
    /// later snapshot of unchanged inputs is a hit rather than a rebuild.
    ///
    /// # Key and identity
    ///
    /// The body map is the third stage of the same
    /// [`SemanticCache`] entry the lowering and the binder use: keyed by the
    /// parse's full input identity ([`ParseKey`]) and re-checked against the
    /// `Arc<ParseOutput>` it was built from **by pointer**. A body edit, a
    /// config move, a source-root rebind or a re-parse after a parse-cache
    /// eviction is therefore a miss that rebuilds that one file's map, and an
    /// unrelated file's map stays the allocation it already was. Because the
    /// body map is derived from the parse alone, reusing it across snapshots
    /// cannot serve a stale position: every range it holds is a range of the
    /// parse it was lowered from.
    ///
    /// # Counters
    ///
    /// One [`QueryKind::Body`] execution when this call built the map (in the
    /// cache or privately for an already-cancelled request) and one hit when a
    /// resident entry or another thread's build answered. The lowering half is
    /// counted exactly as [`lowering_of`](Self::lowering_of) counts it, because
    /// the body stage asks through the same lowering stage.
    pub fn body_map_of(&self, parsed: &Arc<ParsedFile>) -> Arc<BodyMap> {
        let counters = self.query_counters();
        let lookup = self.semantic.body(
            parsed,
            self.cancellation.as_ref(),
            || Arc::new(LoweredFile::lower_counted(&parsed.output, counters)),
            |lowered, reuse| build_body_map(&parsed.output, &parsed.text, lowered, counters, reuse),
        );
        if matches!(
            lookup.lowered,
            ProvidedFrom::Resident | ProvidedFrom::Joined
        ) {
            // Same rule as `lowering_of`: only a resident entry or another
            // thread's build is a hit; `lower_counted` recorded the executions
            // for the built/private paths itself.
            counters.record_hit(QueryKind::ItemTree);
            counters.record_hit(QueryKind::DefMap);
        }
        if matches!(
            lookup.body_source,
            ProvidedFrom::Resident | ProvidedFrom::Joined
        ) {
            counters.record_hit(QueryKind::Body);
        }
        // `Built` and `Private` ran the builder, and `lower_counted_from`
        // recorded the execution itself; adding one here would count it twice.
        lookup.body
    }

    /// The file's type-stage diagnostics, over its shared body map and the same
    /// host-owned cache entry, plus the shared body map the
    /// answer was built over.
    ///
    /// The second return value is the **same** `Arc<BodyMap>` the type stage
    /// used, including on a cached answer: a later stage that needs the map
    ///  must not ask
    /// [`body_map_of`](Self::body_map_of) again, because that would record a
    /// second body query for one check. The counters therefore move exactly as
    /// they did before that reader existed.
    pub fn type_stage_diagnostics_and_body(
        &self,
        parsed: &Arc<ParsedFile>,
        build_diagnostics: impl FnOnce(
            &Arc<BodyMap>,
            &crate::analysis::query::QueryCounters,
        ) -> (Vec<Diagnostic>, bool),
    ) -> (Arc<[Diagnostic]>, Arc<BodyMap>) {
        let counters = self.query_counters();
        let lookup = self.semantic.type_diagnostics(
            parsed,
            self.cancellation.as_ref(),
            || Arc::new(LoweredFile::lower_counted(&parsed.output, counters)),
            |lowered, reuse| build_body_map(&parsed.output, &parsed.text, lowered, counters, reuse),
            |body| build_diagnostics(body, counters),
        );
        if matches!(
            lookup.lowered,
            ProvidedFrom::Resident | ProvidedFrom::Joined
        ) {
            counters.record_hit(QueryKind::ItemTree);
            counters.record_hit(QueryKind::DefMap);
        }
        if matches!(
            lookup.body_source,
            ProvidedFrom::Resident | ProvidedFrom::Joined
        ) {
            counters.record_hit(QueryKind::Body);
        }
        (lookup.diagnostics, lookup.body)
    }

    /// The file's semantic summary — its lowering **and** the binder bundle a
    /// module load carries — for the parse `parsed`, shared by every reader of
    /// it.
    ///
    /// This is the module graph's entrance. `build_binder` runs only on a miss,
    /// outside any lock, and only once per parse even when several requests race
    /// the first ask ([`SemanticCache`]'s single flight). The lowering half is
    /// the very value [`lowering_of`](Self::lowering_of) hands the type
    /// pipeline, so a load followed by a check of one file still lowers it once.
    ///
    /// # Counters
    ///
    /// The two halves are counted separately and honestly: `ItemTree`/`DefMap`
    /// as in [`lowering_of`](Self::lowering_of), and
    /// [`QueryKind::SemanticSummary`] as one execution when this call built the
    /// bundle and one hit when a resident entry (or another thread's build)
    /// served it. That split is the issue's criterion 1 — a parse hit must not
    /// silently count as a semantic hit.
    pub fn semantic_summary_of(
        &self,
        parsed: &Arc<ParsedFile>,
        build_binder: impl FnOnce(&Arc<LoweredFile>) -> BinderBundle,
    ) -> Provided<Arc<SemanticSummary>> {
        let counters = self.query_counters();
        let lookup = self.semantic.summary(
            parsed,
            self.cancellation.as_ref(),
            || Arc::new(LoweredFile::lower_counted(&parsed.output, counters)),
            build_binder,
        );
        if matches!(
            lookup.lowered,
            ProvidedFrom::Resident | ProvidedFrom::Joined
        ) {
            // Same rule as [`lowering_of`](Self::lowering_of): only a resident
            // entry or another thread's build is a hit. A `Private` lowering was
            // built here (for a request that was already cancelled) and its two
            // executions are already recorded by `lower_counted`.
            counters.record_hit(QueryKind::ItemTree);
            counters.record_hit(QueryKind::DefMap);
        }
        match lookup.binder {
            // A resident entry or another thread's build answered; the binder
            // was not built here.
            ProvidedFrom::Resident | ProvidedFrom::Joined => {
                counters.record_hit(QueryKind::SemanticSummary);
            }
            // `Built` and `Private` both built the binder for real — the private
            // one outside the cache, for a request that was already cancelled —
            // so both are executions. Counting the private build as a hit would
            // both contradict `ProvidedFrom::Private` and break
            // `executions + hits == asks` for the cancelled path.
            ProvidedFrom::Built | ProvidedFrom::Private => {
                counters.record_execution(QueryKind::SemanticSummary);
            }
        }
        Provided {
            value: lookup.summary,
            source: lookup.binder,
        }
    }

    /// The host's cross-request semantic cache, for measurement: the counters
    /// and byte totals in its [`stats`](SemanticCache::stats) describe what was
    /// reused and what is retained, never what an answer is.
    pub fn semantic_cache(&self) -> &Arc<SemanticCache> {
        &self.semantic
    }

    /// The host-owned cross-snapshot inference memo.
    ///
    /// One per host, consulted only by
    /// [`crate::analysis::infer::expr_type_in_file`]: a hit hands out the
    /// portable answer a cold rebuild would produce, imported into this
    /// request's own interner.
    pub fn inference_memo(&self) -> &Arc<InferenceMemo> {
        &self.inference
    }

    /// The structural epoch this snapshot's queries may rely on: the host's
    /// record of an SDK, project or configuration surface replacement
    /// (`0` for a snapshot built without a dependency index).
    ///
    /// Read live rather than captured, which is the conservative direction: a
    /// structural move made after this snapshot was taken makes an inference
    /// memo entry unreachable (a miss and a recompute), and can never make a
    /// stale one answer.
    pub fn structural_epoch(&self) -> u64 {
        self.dependency_epochs
            .as_ref()
            .map_or(0, |epochs| epochs.structural_epoch())
    }

    /// One file's JSDoc inline-link index: every `{@link …}` tag of its
    /// documentation comments, with what it resolved to (, see
    /// [`crate::analysis::doc_links`]).
    ///
    /// This is the doc-link query's **one** entry point, and its only reader is
    /// the feature layer: semantic tokens, definition and hover all ask here, so
    /// one file's links are scanned and resolved once per snapshot rather than
    /// once per consumer.
    ///
    /// # The key, and why it cannot go stale
    ///
    /// The memo is keyed by the file's path and the **parse itself, by pointer
    /// identity** ([`crate::analysis::doc_links`]'s key), the same rule
    /// [`lowering_of`](Self::lowering_of) uses. A re-parse of the file — an
    /// edit, an SDK declaration reloaded, a closed overlay, a bumped revision —
    /// is a different key, so a span or a declaration identity computed from the
    /// old text can never answer for the new one. Nothing reads
    /// [`revision`](Self::revision) here: the parse identity is what makes the
    /// answer honest, and a missed revision bump can at worst re-parse.
    ///
    /// The *resolution* half is keyed by the parse too, which is sound because
    /// the memo is snapshot-owned: the module graph, the SDK model and the
    /// published inputs it resolved against are frozen for this snapshot's whole
    /// life, so two snapshots never share an entry.
    ///
    /// # Cost
    ///
    /// Reads go through the query parse entry ([`parse_id`](Self::parse_id)) and
    /// [`ModuleGraph::load`], neither of which has a provider fallback, so an
    /// ask adds no IO: `provider_reads()` does not move for a published file.
    /// `None` — with nothing cached, like every other refusal — when the
    /// snapshot holds no published text for `path`.
    pub fn doc_links_of(&self, path: &Path) -> Option<Arc<DocLinkIndex>> {
        let parsed = self
            .file_id_for_path(path)
            .and_then(|file_id| self.parse_id(file_id))?;
        if let Some(cached) = self.doc_links.get(path, &parsed.output) {
            return Some(cached);
        }
        let index = crate::analysis::doc_links::build(self, path, &parsed);
        self.doc_links.insert(path, &parsed.output, index.clone());
        Some(index)
    }

    /// This file's documentation occurrences that can name one declaration.
    ///
    /// The references owner asks about one declaration per request, so it reads
    /// this bounded projection instead of [`Self::doc_links_of`]'s full index;
    /// the projection resolves only tags whose spelling can name `target` and
    /// is memoized per (file, parse, name, target) in the same documentation
    /// memo. The target is part of the key because it proves which import
    /// aliases belong to the projection. A missing parse answers `None`,
    /// exactly as the full index does.
    pub(crate) fn documentation_occurrences_of(
        &self,
        path: &Path,
        name: &str,
        target: Option<(&Path, TextRange)>,
    ) -> Option<Arc<crate::analysis::doc_links::NamedDocOccurrences>> {
        let parsed = self
            .file_id_for_path(path)
            .and_then(|file_id| self.parse_id(file_id))?;
        if let Some(cached) = self.doc_links.get_named(path, &parsed.output, name, target) {
            return Some(cached);
        }
        let occurrences = Arc::new(crate::analysis::doc_links::build_named(
            self, path, &parsed, name, target,
        ));
        self.doc_links
            .insert_named(path, &parsed.output, name, target, occurrences.clone());
        Some(occurrences)
    }
}

/// Whether applying `edit` to `previous_text` yields exactly `text`.
///
/// This is the caller's **proof obligation** toward
/// [`crate::syntax::incremental`]: the previous parse in the cache is keyed by
/// path, and an edit recorded for this document was applied to *some* version of
/// it, so without this check the incremental path could splice a parse of a text
/// the edit has no relation to. Three byte-wise comparisons answer it without
/// building a string.
///
/// The range is checked against `previous_text` **before** any arithmetic. An
/// edit recorded against a later text can name bytes this text does not have —
/// two ranged changes with no parse between them are enough, because deleting a
/// large insertion records a range that runs past the end of the earlier text —
/// and a check that computed `len + inserted - removed` first would underflow on
/// it. An edit that is not a range of `previous_text` on character boundaries
/// describes no transformation of it, so the answer is `false` and the caller
/// parses the whole file.
fn is_predecessor_of(previous_text: &str, edit: &ByteEdit, text: &str) -> bool {
    let start = usize::from(edit.range.start());
    let end = usize::from(edit.range.end());
    if start > end || end > previous_text.len() {
        return false;
    }
    if !previous_text.is_char_boundary(start) || !previous_text.is_char_boundary(end) {
        return false;
    }
    let new_end = start + edit.inserted.len();
    let Some(previous_len) = previous_text
        .len()
        .checked_add(edit.inserted.len())
        .and_then(|grown| grown.checked_sub(end - start))
    else {
        return false;
    };
    previous_len == text.len()
        && previous_text.get(..start) == text.get(..start)
        && previous_text.get(end..) == text.get(new_end..)
}

fn overlay_view_identity(
    index: &HashMap<PathBuf, FileId>,
    documents: &HashMap<FileId, Arc<Document>>,
    inputs: &Inputs,
) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut entries: Vec<_> = index.iter().collect();
    entries.sort_by_key(|(path, _)| *path);
    let mut hash = Sha256::new();
    hash.update(b"arkts-overlay-view-v2");
    for (path, file_id) in entries {
        let Some(document) = documents.get(file_id) else {
            continue;
        };
        if inputs
            .file(path)
            .is_some_and(|input| input.text.text() == document.file_text().text())
        {
            continue;
        }
        let encoded_path = path.as_os_str().as_encoded_bytes();
        hash.update((encoded_path.len() as u64).to_le_bytes());
        hash.update(encoded_path);
        hash.update(file_id.raw().to_le_bytes());
        hash.update(document.file_text().content_digest());
    }
    hash.finalize().into()
}

#[expect(
    clippy::too_many_arguments,
    reason = "the key names each independent parser and overlay input explicitly"
)]
fn module_load_path_identity(
    path: &Path,
    file_id: Option<FileId>,
    uri: Option<&str>,
    file_revision: Option<u64>,
    input_revision: Option<u64>,
    document_digest: Option<[u8; 32]>,
    input_digest: Option<[u8; 32]>,
    source_root: Option<crate::base_db::SourceRootId>,
    parse_config: Option<ParseConfig>,
) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update(b"arkts-module-load-path-v1");
    let encoded_path = path.as_os_str().as_encoded_bytes();
    hash.update((encoded_path.len() as u64).to_le_bytes());
    hash.update(encoded_path);
    hash.update([u8::from(file_id.is_some())]);
    if let Some(file_id) = file_id {
        hash.update(file_id.raw().to_le_bytes());
    }
    hash.update([u8::from(uri.is_some())]);
    if let Some(uri) = uri {
        let uri = uri.as_bytes();
        hash.update((uri.len() as u64).to_le_bytes());
        hash.update(uri);
    }
    hash.update([u8::from(file_revision.is_some())]);
    hash.update(file_revision.unwrap_or(0).to_le_bytes());
    hash.update([u8::from(input_revision.is_some())]);
    hash.update(input_revision.unwrap_or(0).to_le_bytes());
    hash.update([u8::from(document_digest.is_some())]);
    if let Some(digest) = document_digest {
        hash.update(digest);
    }
    hash.update([u8::from(input_digest.is_some())]);
    if let Some(digest) = input_digest {
        hash.update(digest);
    }
    hash.update([u8::from(source_root.is_some())]);
    if let Some(source_root) = source_root {
        hash.update(source_root.raw().to_le_bytes());
    }
    hash.update([u8::from(parse_config.is_some())]);
    if let Some(parse_config) = parse_config {
        hash.update(match parse_config.language_mode {
            crate::syntax::LanguageMode::ArkTs => [0],
            crate::syntax::LanguageMode::TypeScript => [1],
            crate::syntax::LanguageMode::JavaScript => [2],
        });
        hash.update([u8::from(parse_config.api_level.is_some())]);
        hash.update(parse_config.api_level.unwrap_or(0).to_le_bytes());
        hash.update(parse_config.features.bits().to_le_bytes());
    }
    hash.finalize().into()
}

/// The path-keyed overlay index: every open document whose stored URI names a
/// path, keyed by [`path_key`] of that path (see
/// [`AnalysisSnapshot::document_by_path`]).
/// Deterministic under two spellings of one path: entries are ranked by file
/// revision (oldest first) and, within a revision, by descending [`FileId`],
/// then inserted in that order — so the last write, the highest revision and
/// among equals the smallest `FileId`, is the one a path lookup finds.
fn overlay_index(
    documents: &HashMap<FileId, Arc<Document>>,
    file_revisions: &HashMap<FileId, u64>,
) -> HashMap<PathBuf, FileId> {
    let mut ranked: Vec<(u64, FileId, PathBuf)> = documents
        .iter()
        .filter_map(|(file_id, document)| {
            let path = uri_to_path(document.uri())?;
            let revision = file_revisions.get(file_id).copied().unwrap_or(0);
            Some((revision, *file_id, path_key(&path)))
        })
        .collect();
    ranked.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| right.1.cmp(&left.1)));
    ranked
        .into_iter()
        .map(|(_, file_id, path)| (path, file_id))
        .collect()
}

/// Build one file's body map for the host cache, offering the previous
/// generation's per-owner reuse source when the cache retained one (
/// slice 1).
///
/// The builder decides reuse; this adapter only pairs the two texts the proof
/// reads (the predecessor's and this generation's) with the cache's values, so
/// the body stage's public entry points keep their shape.
fn build_body_map(
    parsed: &crate::syntax::ParseOutput,
    text: &FileText,
    lowered: &Arc<LoweredFile>,
    counters: &QueryCounters,
    reuse: Option<&crate::analysis::semantic_cache::ReuseSource>,
) -> (Arc<BodyMap>, OwnerHirReport) {
    let Some(reuse) = reuse else {
        return (
            Arc::new(BodyMap::lower_counted_from(parsed, lowered, counters)),
            OwnerHirReport::default(),
        );
    };
    let (body, report) = BodyMap::lower_counted_reusing(
        parsed,
        lowered,
        counters,
        Some(BodyReuse {
            previous: reuse.body(),
            previous_text: reuse.text(),
            current_text: text.text(),
        }),
    );
    (Arc::new(body), report)
}
