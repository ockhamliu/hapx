//! The shared project base view and its registry.
//!
//! A [`ProjectBase`] is everything about one project that does not depend on an
//! editor connection: the canonical identity, the scoped toolchain
//! configuration, the discovered project model, the SDK model and the frozen
//! disk-only snapshot a load published. A host loads it once per
//! [`ProjectContextIdentity`] and hands the same [`Arc`] to every connection
//! whose workspace resolves that project, so an overlapping workspace root or a
//! second client does not load or parse the project again.
//!
//! The base is **immutable**. A watcher batch or a `didSave` reloads the
//! affected project and publishes a new base with a new generation; the old
//! [`Arc`] — and every snapshot derived from it — stays valid and frozen. That
//! is what makes an in-flight query answer from the generation it started on
//! instead of seeing a half-published table.
//!
//! The registry never shares connection state: open documents, their versions
//! and the query snapshots derived from them live in
//! [`ClientSession`](super::ClientSession). A base carries no document.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::Arc,
};

use crate::{
    analysis::{
        dependency_plan::DependencyPlan,
        host::{AnalysisHost, GenerationPublishError, WatchedChange},
        inference_memo::InferenceMemo,
        loader::ProjectLoad,
        member_candidates::MemberCandidateStats,
        query::ParseCacheStats,
        semantic_cache::{SemanticCache, SemanticCacheStats},
        shared_inputs::{SharedInputStats, SharedInputs},
        shared_models::{SharedSdkModels, SharedSdkStats},
    },
    base_db::{FsLoaderIo, Inputs, LayeredView, LoaderIo},
    config::ServerConfig,
    config_lang::SchemaMirror,
    project::{compiler_settings::CompilerSettings, model::ProjectModel, scope::ProjectScope},
    resolution::sdk::SdkModel,
};

use super::{
    budget::{BudgetRefusal, HostBudget, LoadGate},
    identity::{ProjectContextIdentity, ProjectProbeKey},
};

/// The disk payload one process-level shared-input cache may retain.
///
/// One cache serves every base of the host, exactly as the native workspace
/// host shares one cache across its project slots. It bounds
/// reclaimable cache ownership, not process RSS.
/// What a host lets its base registry retain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BaseBudget {
    /// Bases that may be resident at once.
    pub max_bases: usize,
    /// Base input text the registry may hold, summed over resident bases.
    pub max_input_bytes: u64,
}

impl BaseBudget {
    /// A budget with both limits. Zero bases is refused: a host that can hold
    /// no base would answer every connection as if the project did not exist.
    pub fn new(max_bases: usize, max_input_bytes: u64) -> Option<BaseBudget> {
        (max_bases > 0).then_some(BaseBudget {
            max_bases,
            max_input_bytes,
        })
    }
}

impl Default for BaseBudget {
    fn default() -> BaseBudget {
        BaseBudget {
            max_bases: 32,
            max_input_bytes: 512 * 1024 * 1024,
        }
    }
}

/// Which budget refused a base.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BaseBudgetKind {
    /// The registry already holds the maximum number of bases.
    Bases,
    /// The project's base input text would cross the byte budget.
    InputBytes,
}

impl BaseBudgetKind {
    pub fn as_str(self) -> &'static str {
        match self {
            BaseBudgetKind::Bases => "base-count",
            BaseBudgetKind::InputBytes => "base-input-bytes",
        }
    }
}

/// Why a base could not be provided for a connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BaseError {
    /// The connection resolved no project, so it has no project base. A
    /// detached connection stays degraded instead of borrowing another
    /// project's base.
    Detached,
    /// The project could not be discovered (a broken or unreadable manifest).
    Discovery(String),
    /// The per-project toolchain configuration could not be resolved.
    Configuration(String),
    /// A base budget refused the project.
    Budget {
        kind: BaseBudgetKind,
        limit: u64,
        observed: u64,
    },
    /// A host-wide budget refused the load or lease.
    HostBudget(BudgetRefusal),
    /// Retired-generation admission refused the project preload.
    Generation(GenerationPublishError),
}

impl BaseError {
    /// One line the protocol adapter may show the client.
    pub fn message(&self) -> String {
        match self {
            BaseError::Detached => {
                "this connection has no project root; it serves a detached file view".to_string()
            }
            BaseError::Discovery(reason) => {
                format!("the project could not be discovered: {reason}")
            }
            BaseError::Configuration(reason) => {
                format!("the project environment could not be resolved: {reason}")
            }
            BaseError::Budget {
                kind,
                limit,
                observed,
            } => format!(
                "the shared host refused this project base: {} limit {} ({observed} observed); \
                 close other projects or raise the limit",
                kind.as_str(),
                limit
            ),
            BaseError::HostBudget(refusal) => refusal.message(),
            BaseError::Generation(error) => format!("the project base was not published: {error}"),
        }
    }
}

/// One reusable, immutable project base view.
///
/// Nothing here is per connection: a base is loaded from disk with no open
/// document, and every connection derives its own query snapshot from it.
#[derive(Debug)]
pub struct ProjectBase {
    identity: ProjectContextIdentity,
    generation: u64,
    config: Arc<ServerConfig>,
    project: Arc<ProjectModel>,
    sdk: Arc<SdkModel>,
    snapshot: Arc<crate::analysis::snapshot::AnalysisSnapshot>,
    load: ProjectLoad,
}

impl ProjectBase {
    pub fn identity(&self) -> &ProjectContextIdentity {
        &self.identity
    }

    /// The host generation this base was published at.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The scoped configuration the base was loaded with.
    pub fn config(&self) -> &Arc<ServerConfig> {
        &self.config
    }

    pub fn project(&self) -> &Arc<ProjectModel> {
        &self.project
    }

    pub fn sdk(&self) -> &Arc<SdkModel> {
        &self.sdk
    }

    /// The disk-only frozen snapshot. It holds no open document, so a
    /// connection derives its query view from it instead of reading it.
    pub fn snapshot(&self) -> &Arc<crate::analysis::snapshot::AnalysisSnapshot> {
        &self.snapshot
    }

    /// What the load enumerated and read.
    pub fn load(&self) -> &ProjectLoad {
        &self.load
    }

    /// The base's input text payload in bytes.
    pub fn input_bytes(&self) -> u64 {
        self.snapshot.inputs().stats().text_bytes as u64
    }

    pub fn root(&self) -> &Path {
        self.identity.root()
    }

    /// Whether this base serves `path` (the path is the base's root or below
    /// it, by canonical identity).
    pub fn owns(&self, path: &Path) -> bool {
        crate::project::scope::canonical_identity(path).starts_with(self.root())
    }

    /// The base's public status record.
    pub fn status(&self) -> BaseStatus {
        BaseStatus {
            identity: self.identity.clone(),
            generation: self.generation,
            revision: self.snapshot.revision,
            targets: self.load.targets.len(),
            input_files: self.snapshot.inputs().stats().files,
            input_bytes: self.input_bytes(),
            documents: self.snapshot.document_count(),
            member_candidates: self.snapshot.member_candidate_stats(),
            compiler_settings: self.snapshot.compiler_settings().clone(),
        }
    }

    /// Permanently close this base's writable cache admission. Snapshot Arcs
    /// may continue serving frozen answers through exact fallbacks.
    fn retire_cache_admission(&self) {
        self.snapshot.retire_cache_admission();
    }
}

impl Drop for ProjectBase {
    fn drop(&mut self) {
        self.retire_cache_admission();
    }
}

/// What one base published.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseStatus {
    pub identity: ProjectContextIdentity,
    pub generation: u64,
    /// The base snapshot's revision (the load it published).
    pub revision: u64,
    /// Check targets the load enumerated.
    pub targets: usize,
    /// Published file inputs.
    pub input_files: usize,
    /// Their text payload.
    pub input_bytes: u64,
    /// Open documents. Always zero for a base: overlays are per connection.
    pub documents: usize,
    /// The base's resident member-candidate generation and spelling cache.
    pub member_candidates: MemberCandidateStats,
    /// The effective project compiler settings the base's checks use.
    pub compiler_settings: CompilerSettings,
}

/// The shared host's byte-budgeted analysis cache readings. Parse ownership is
/// divided across bases while semantic and inference caches are shared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostAnalysisCacheStats {
    pub parse: ParseCacheStats,
    pub semantic: SemanticCacheStats,
    pub inference: crate::analysis::inference_memo::InferenceMemoStats,
    pub module_loads: crate::analysis::module_graph::ModuleLoadCacheStats,
}

/// How an observation changed one base.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BaseChange {
    /// The same project and configuration reloaded: new generation, same
    /// identity.
    Reloaded,
    /// The project's manifests resolved to a different identity (a product,
    /// target or dependency configuration changed): a new base replaced the
    /// old one.
    Replaced,
    /// The project can no longer be discovered: the base was withdrawn. A
    /// connection that still holds the old [`Arc`] keeps its frozen snapshot.
    Withdrawn,
}

/// What one base observation did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseObservation {
    pub change: BaseChange,
    pub previous: ProjectContextIdentity,
    /// The base that now serves the root, when one does.
    pub current: Option<ProjectContextIdentity>,
    pub generation: Option<u64>,
    /// Why a reload or rediscovery failed (`Withdrawn` included).
    pub error: Option<String>,
}

/// The base one request resolved, plus the replacement it published.
#[derive(Debug, Clone)]
pub struct BaseAttachment {
    pub base: Arc<ProjectBase>,
    /// Set when a probe hit was stale and the registry replaced that identity.
    pub replaced: Option<BaseReplacement>,
}

/// One identity replacement a revalidation published.
///
/// Every connection still holding `previous` must move to `current`; the host
/// reconciles them after [`BaseStore::base_for`] returns. The overlay is not
/// part of the move — a connection's documents stay with the connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseReplacement {
    pub previous: ProjectContextIdentity,
    pub current: ProjectContextIdentity,
    pub generation: u64,
}

/// What one watcher batch did across the registry.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ObservationReport {
    /// The host generation after the batch (`0` never happens: a host's first
    /// base is generation 1).
    pub generation: u64,
    pub changes: Vec<BaseObservation>,
}

impl ObservationReport {
    pub fn changed(&self) -> bool {
        !self.changes.is_empty()
    }
}

/// The host's identity-keyed base registry.
#[derive(Debug)]
pub struct BaseStore {
    budget: BaseBudget,
    cache_bytes: usize,
    load_gate: LoadGate,
    loader_io: Arc<dyn LoaderIo>,
    /// The host's one disk-input cache, shared by every base.
    ///
    /// It is created with the registry and never replaced by a load, so the
    /// cache byte budget is a host-wide bound rather than a per-base one. A
    /// watcher batch, a `didSave` or a revalidation invalidates the paths it
    /// observed before any reload reads them again.
    shared_inputs: Arc<SharedInputs>,
    /// The process-owned SDK model holder over the same cache.
    shared_sdk: SharedSdkModels,
    /// Config-keyed derived analysis retention shared by every base.
    semantic_cache: Arc<SemanticCache>,
    inference_memo: Arc<InferenceMemo>,
    /// The member-candidate partition, rebalanced across live bases.
    member_candidate_bytes: usize,
    /// The full-module shell partition, rebalanced across live bases.
    module_load_bytes: usize,
    memory_budget: crate::memory_budget::LspMemoryBudget,
    generation: u64,
    bases: BTreeMap<ProjectContextIdentity, Arc<ProjectBase>>,
    by_probe: BTreeMap<ProjectProbeKey, ProjectContextIdentity>,
    loads: u64,
    reloads: u64,
    revalidations: u64,
    stale_revalidations: u64,
}

impl BaseStore {
    /// A registry reading the real filesystem.
    pub fn new(budget: BaseBudget) -> BaseStore {
        BaseStore::with_loader(budget, Arc::new(FsLoaderIo))
    }

    /// A registry reading through `loader_io`.
    ///
    /// The provider is the seam every base reads through; a test injects a
    /// recording provider to measure sharing, and a host embedding the library
    /// injects the same provider its other sessions use.
    pub fn with_loader(budget: BaseBudget, loader_io: Arc<dyn LoaderIo>) -> BaseStore {
        BaseStore::with_host_budget_and_memory(
            budget,
            crate::memory_budget::LspMemoryBudget::default().shared_inputs_bytes(),
            crate::memory_budget::DEFAULT_LSP_MEMORY_BYTES,
            HostBudget::default().max_concurrent_loads,
            loader_io,
        )
    }

    /// A registry with the host's cache-byte and load-concurrency limits.
    pub fn with_host_budget(
        budget: BaseBudget,
        cache_bytes: usize,
        max_concurrent_loads: usize,
        loader_io: Arc<dyn LoaderIo>,
    ) -> BaseStore {
        BaseStore::with_host_budget_and_memory(
            budget,
            cache_bytes,
            crate::memory_budget::DEFAULT_LSP_MEMORY_BYTES,
            max_concurrent_loads,
            loader_io,
        )
    }

    /// A registry with the host's cache, memory and load-concurrency limits.
    pub fn with_host_budget_and_memory(
        budget: BaseBudget,
        cache_bytes: usize,
        accounted_cache_bytes: usize,
        max_concurrent_loads: usize,
        loader_io: Arc<dyn LoaderIo>,
    ) -> BaseStore {
        let memory = crate::memory_budget::LspMemoryBudget::balanced(accounted_cache_bytes);
        let shared_inputs = Arc::new(SharedInputs::observed(Arc::clone(&loader_io), cache_bytes));
        let shared_sdk = SharedSdkModels::new(Arc::clone(&shared_inputs));
        BaseStore {
            budget,
            cache_bytes,
            load_gate: LoadGate::new(max_concurrent_loads),
            loader_io,
            shared_inputs,
            shared_sdk,
            semantic_cache: Arc::new(SemanticCache::new(memory.semantic_cache_bytes())),
            inference_memo: Arc::new(InferenceMemo::new(memory.inference_memo_bytes())),
            member_candidate_bytes: memory.member_candidates_bytes(),
            module_load_bytes: memory.module_loads_bytes(),
            memory_budget: memory,
            generation: 0,
            bases: BTreeMap::new(),
            by_probe: BTreeMap::new(),
            loads: 0,
            reloads: 0,
            revalidations: 0,
            stale_revalidations: 0,
        }
    }

    /// The host's one disk-input cache.
    pub fn shared_inputs(&self) -> &Arc<SharedInputs> {
        &self.shared_inputs
    }

    /// The host's disk-input cache counters.
    pub fn shared_input_stats(&self) -> SharedInputStats {
        self.shared_inputs.stats()
    }

    /// The process-owned SDK model holder counters.
    pub fn shared_sdk_stats(&self) -> SharedSdkStats {
        self.shared_sdk.stats()
    }

    /// The process-wide parse, semantic and inference cache counters.
    pub fn analysis_cache_stats(&self) -> HostAnalysisCacheStats {
        let mut parse = ParseCacheStats {
            entries: 0,
            accounted_bytes: 0,
            budget_bytes: 0,
            hits: 0,
            evictions: 0,
        };
        for base in self.bases.values() {
            let current = base.snapshot.parse_cache().stats();
            parse.entries = parse.entries.saturating_add(current.entries);
            parse.accounted_bytes = parse
                .accounted_bytes
                .saturating_add(current.accounted_bytes);
            parse.budget_bytes = parse.budget_bytes.saturating_add(current.budget_bytes);
            parse.hits = parse.hits.saturating_add(current.hits);
            parse.evictions = parse.evictions.saturating_add(current.evictions);
        }
        let mut module_loads = crate::analysis::module_graph::ModuleLoadCacheStats::default();
        for base in self.bases.values() {
            let current = base.snapshot.module_load_cache_stats();
            module_loads.entries = module_loads.entries.saturating_add(current.entries);
            module_loads.views = module_loads.views.saturating_add(current.views);
            module_loads.resident_bytes = module_loads
                .resident_bytes
                .saturating_add(current.resident_bytes);
            module_loads.budget_bytes = module_loads
                .budget_bytes
                .saturating_add(current.budget_bytes);
            module_loads.hits = module_loads.hits.saturating_add(current.hits);
            module_loads.misses = module_loads.misses.saturating_add(current.misses);
            module_loads.evictions = module_loads.evictions.saturating_add(current.evictions);
            module_loads.rejected_admissions = module_loads
                .rejected_admissions
                .saturating_add(current.rejected_admissions);
        }
        HostAnalysisCacheStats {
            parse,
            semantic: self.semantic_cache.stats(),
            inference: self.inference_memo.stats(),
            module_loads,
        }
    }

    /// The process-wide accounted-cache partitions.
    pub fn memory_budget(&self) -> crate::memory_budget::LspMemoryBudget {
        self.memory_budget
    }

    /// How many probe-hit revalidations ran (measurement only).
    pub fn revalidations(&self) -> u64 {
        self.revalidations
    }

    /// How many revalidations found the SDK or dependency generation stale.
    pub fn stale_revalidations(&self) -> u64 {
        self.stale_revalidations
    }

    /// The budget this registry runs under.
    pub fn budget(&self) -> BaseBudget {
        self.budget
    }

    /// The cache-byte budget of the host's one shared-input cache.
    pub fn cache_bytes(&self) -> usize {
        self.cache_bytes
    }

    /// Project loads currently holding a concurrency permit.
    pub fn active_loads(&self) -> usize {
        self.load_gate.active()
    }

    /// Loads refused because the concurrency budget was exhausted.
    pub fn load_refusals(&self) -> u64 {
        self.load_gate.refusals()
    }

    /// Release every resident base and the cache ownership the registry holds.
    ///
    /// In-flight snapshots and leases keep the immutable objects they already
    /// pin; this only drops the registry's handles, so a host shutdown never
    /// invalidates an answer a worker is still computing.
    pub fn release_all(&mut self) {
        for base in self.bases.values() {
            base.retire_cache_admission();
        }
        self.bases.clear();
        self.by_probe.clear();
        self.shared_inputs.clear();
        self.clear_derived_caches_when_idle();
    }

    /// How many bases are resident.
    pub fn resident(&self) -> usize {
        self.bases.len()
    }

    /// How many full base loads ran (measurement only; a cache hit adds none).
    pub fn loads(&self) -> u64 {
        self.loads
    }

    /// How many observation reloads ran (measurement only).
    pub fn reloads(&self) -> u64 {
        self.reloads
    }

    /// The current host generation. Every published base advances it.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The base serving `identity`, when resident.
    pub fn get(&self, identity: &ProjectContextIdentity) -> Option<Arc<ProjectBase>> {
        self.bases.get(identity).cloned()
    }

    /// The base serving `root`, when one is resident.
    pub fn base_for_root(&self, root: &Path) -> Option<Arc<ProjectBase>> {
        self.bases
            .values()
            .find(|base| base.root() == root)
            .cloned()
    }

    /// Every resident base, in identity order.
    pub fn bases(&self) -> impl Iterator<Item = &Arc<ProjectBase>> {
        self.bases.values()
    }

    /// The base for `scope` under `config`, loading it when no connection has
    /// asked for it yet.
    ///
    /// The pre-load probe key (canonical root, selected SDK/DevEco paths and
    /// manifest digest) selects a candidate base without a project load. A
    /// candidate is then **revalidated** against the two loaded identity axes
    /// the key cannot state — the SDK model's [`identity`](SdkModel::identity)
    /// and the dependency plan's generation — because both can move under the
    /// same paths without a manifest change. A stale candidate is retired and
    /// the project is loaded again, so a second connection never receives an
    /// identity the disk has already left behind.
    ///
    /// A revalidation reads the SDK tree and the dependency manifests through
    /// the provider; it does not load or parse project sources. It therefore
    /// costs IO, but returns the **resident** base (one load, one input table)
    /// when nothing moved.
    pub fn base_for(
        &mut self,
        config: &ServerConfig,
        scope: &ProjectScope,
    ) -> Result<BaseAttachment, BaseError> {
        let ProjectScope::Attached { root, .. } = scope else {
            return Err(BaseError::Detached);
        };
        // One canonical spelling for every load of this project. A workspace
        // root a client spelled through a symlink must resolve the same base,
        // and a reload must not move the dependency-plan generation just
        // because it walked to the project by a different spelling.
        let root = crate::project::scope::canonical_identity(root);
        // A probe hit charges no load permit: it builds no base. Every actual
        // build (`load`, including a reload) takes exactly one permit there,
        // so `max_concurrent_loads = 1` still admits a first load.
        let scoped = config
            .for_project(&root)
            .map_err(BaseError::Configuration)?;
        let project = ProjectModel::discover_with_error(&root)
            .map_err(|error| BaseError::Discovery(format!("{error:#}")))?;
        let probe = ProjectProbeKey::of(&scoped, &project);
        let mut stale_previous = None;
        if let Some(identity) = self.by_probe.get(&probe).cloned()
            && let Some(base) = self.bases.get(&identity).cloned()
        {
            self.revalidations += 1;
            if self.identity_is_current(&scoped, &project, &base) {
                return Ok(BaseAttachment {
                    base,
                    replaced: None,
                });
            }
            self.stale_revalidations += 1;
            // The SDK tree or the dependency configuration moved under the
            // same project and configuration: the old identity is no longer
            // the disk's. Drop it and start a fresh observation so the reload
            // cannot answer from the cache it was built on.
            if let Some(stale) = self.bases.remove(&identity) {
                stale.retire_cache_admission();
            }
            self.by_probe.retain(|_, candidate| *candidate != identity);
            self.shared_inputs.clear();
            self.generation += 1;
            stale_previous = Some(identity);
        }
        if self.bases.len() >= self.budget.max_bases {
            return Err(BaseError::Budget {
                kind: BaseBudgetKind::Bases,
                limit: self.budget.max_bases as u64,
                observed: self.bases.len() as u64,
            });
        }
        let base = match self.load(scoped, project) {
            Ok(base) => base,
            Err(error) => {
                self.clear_derived_caches_when_idle();
                return Err(error);
            }
        };
        if base.input_bytes() > self.budget.max_input_bytes {
            base.retire_cache_admission();
            return Err(BaseError::Budget {
                kind: BaseBudgetKind::InputBytes,
                limit: self.budget.max_input_bytes,
                observed: base.input_bytes(),
            });
        }
        self.loads += 1;
        self.generation += 1;
        let mut base = base;
        base.generation = self.generation;
        let base = Arc::new(base);
        self.bases.insert(base.identity.clone(), Arc::clone(&base));
        self.by_probe.insert(probe, base.identity.clone());
        self.rebalance_member_candidate_budgets();
        let replaced = stale_previous.map(|previous| BaseReplacement {
            previous,
            current: base.identity.clone(),
            generation: base.generation,
        });
        Ok(BaseAttachment { base, replaced })
    }

    /// Reload every base whose root contains one of `changes`, publishing a new
    /// generation for each.
    ///
    /// A `didSave` and a `workspace/didChangeWatchedFiles` batch meet here, so a
    /// connection's save becomes one shared disk observation rather than one
    /// per connection. Reloading never touches a connection's overlay: the
    /// saved text is the base's new disk fact, and a connection that still has
    /// the file open keeps its own text on top.
    pub fn observe_changes(&mut self, changes: &[WatchedChange]) -> ObservationReport {
        // Invalidate before any reload reads: the shared cache is one
        // observation for the whole host, so a path a connection reported must
        // be re-read for every base that reloads after this batch.
        for change in changes {
            self.shared_inputs.invalidate(&change.path);
        }
        let affected: Vec<ProjectContextIdentity> = self
            .bases
            .values()
            .filter(|base| changes.iter().any(|change| base.owns(&change.path)))
            .map(|base| base.identity.clone())
            .collect();
        let mut report = ObservationReport {
            generation: self.generation,
            changes: Vec::new(),
        };
        for identity in affected {
            report.changes.push(self.reload_root(&identity));
        }
        report.generation = self.generation;
        report
    }

    /// Drop bases no connection pins.
    ///
    /// `in_use` is the identities a session still derives views from. A base
    /// whose only owner is this registry is removed; a base a session still
    /// holds (an [`Arc`] it kept) is retained even when `in_use` no longer names
    /// it, because dropping the registry's handle is enough — the session's own
    /// snapshot is already frozen and needs no registry entry.
    pub fn retain(
        &mut self,
        in_use: &BTreeSet<ProjectContextIdentity>,
    ) -> Vec<ProjectContextIdentity> {
        let dropped: Vec<ProjectContextIdentity> = self
            .bases
            .iter()
            .filter(|(identity, base)| !in_use.contains(identity) && Arc::strong_count(base) == 1)
            .map(|(identity, _)| identity.clone())
            .collect();
        for identity in &dropped {
            if let Some(base) = self.bases.remove(identity) {
                base.retire_cache_admission();
            }
        }
        let live: BTreeSet<ProjectContextIdentity> = self.bases.keys().cloned().collect();
        self.by_probe.retain(|_, identity| live.contains(identity));
        self.rebalance_member_candidate_budgets();
        self.clear_derived_caches_when_idle();
        dropped
    }

    /// The status records of every resident base.
    pub fn status(&self) -> Vec<BaseStatus> {
        self.bases.values().map(|base| base.status()).collect()
    }

    fn reload_root(&mut self, identity: &ProjectContextIdentity) -> BaseObservation {
        let Some(previous_base) = self.bases.get(identity).cloned() else {
            return BaseObservation {
                change: BaseChange::Withdrawn,
                previous: identity.clone(),
                current: None,
                generation: None,
                error: Some("the base was already withdrawn".to_string()),
            };
        };
        previous_base.retire_cache_admission();
        let root = previous_base.root().to_path_buf();
        let scoped = Arc::clone(&previous_base.config);
        let loaded = ProjectModel::discover_with_error(&root)
            .map_err(|error| format!("{error:#}"))
            .and_then(|project| {
                self.load((*scoped).clone(), project)
                    .map_err(|error| error.message())
            });
        self.reloads += 1;
        match loaded {
            Ok(base) => {
                if base.input_bytes() > self.budget.max_input_bytes {
                    base.retire_cache_admission();
                    self.bases.remove(identity);
                    self.by_probe.retain(|_, candidate| candidate != identity);
                    self.rebalance_member_candidate_budgets();
                    self.clear_derived_caches_when_idle();
                    return BaseObservation {
                        change: BaseChange::Withdrawn,
                        previous: identity.clone(),
                        current: None,
                        generation: Some(self.generation),
                        error: Some(
                            BaseError::Budget {
                                kind: BaseBudgetKind::InputBytes,
                                limit: self.budget.max_input_bytes,
                                observed: base.input_bytes(),
                            }
                            .message(),
                        ),
                    };
                }
                self.generation += 1;
                let mut base = base;
                base.generation = self.generation;
                let base = Arc::new(base);
                let probe = base.identity.probe();
                if base.identity != *identity {
                    self.bases.remove(identity);
                    self.by_probe.retain(|_, candidate| candidate != identity);
                }
                self.bases.insert(base.identity.clone(), Arc::clone(&base));
                self.by_probe.insert(probe, base.identity.clone());
                self.rebalance_member_candidate_budgets();
                BaseObservation {
                    change: if base.identity == *identity {
                        BaseChange::Reloaded
                    } else {
                        BaseChange::Replaced
                    },
                    previous: identity.clone(),
                    current: Some(base.identity.clone()),
                    generation: Some(self.generation),
                    error: None,
                }
            }
            Err(reason) => {
                self.bases.remove(identity);
                self.by_probe.retain(|_, candidate| candidate != identity);
                self.rebalance_member_candidate_budgets();
                self.clear_derived_caches_when_idle();
                BaseObservation {
                    change: BaseChange::Withdrawn,
                    previous: identity.clone(),
                    current: None,
                    generation: Some(self.generation),
                    error: Some(reason),
                }
            }
        }
    }

    /// Validate the loaded identity axes a probe hit cannot state.
    fn identity_is_current(
        &self,
        config: &ServerConfig,
        project: &ProjectModel,
        base: &ProjectBase,
    ) -> bool {
        // A fresh scan rather than the shared SDK holder: the holder is keyed
        // by the observation generation, and the point of this check is to see
        // a change no watcher reported.
        let sdk = SdkModel::load(self.loader_io.as_ref(), config.sdk_root.clone());
        if sdk.identity() != base.sdk.identity() {
            return false;
        }
        let inputs = Inputs::new();
        let view = LayeredView::new(&inputs, self.loader_io.as_ref());
        let plan = DependencyPlan::of(project, &view);
        plan.generation() == base.snapshot.dependency_plan().generation()
    }

    fn rebalance_member_candidate_budgets(&self) {
        let member_bytes = self
            .member_candidate_bytes
            .checked_div(self.bases.len().max(1))
            .unwrap_or(0);
        let parse_bytes = self
            .memory_budget
            .parse_cache_bytes()
            .checked_div(self.bases.len().max(1))
            .unwrap_or(0);
        let module_load_bytes = self
            .module_load_bytes
            .checked_div(self.bases.len().max(1))
            .unwrap_or(0);
        for base in self.bases.values() {
            base.snapshot
                .member_candidate_cell()
                .set_max_bytes(member_bytes);
            base.snapshot.parse_cache().set_budget_bytes(parse_bytes);
            base.snapshot.set_module_load_budget(module_load_bytes);
        }
    }

    fn clear_derived_caches_when_idle(&self) {
        if self.bases.is_empty() {
            self.semantic_cache.clear();
            self.inference_memo.clear();
        }
    }

    fn load(&self, config: ServerConfig, project: ProjectModel) -> Result<ProjectBase, BaseError> {
        // Every base build — a first load, a probe-miss load or a watcher
        // reload — holds one host-wide load permit, so the concurrency budget
        // covers reloads as well as initial attachment.
        let _load = self
            .load_gate
            .begin(&config.project_root)
            .map_err(BaseError::HostBudget)?;
        let shared = Arc::clone(&self.shared_inputs);
        let project = Arc::new(project);
        let isolation = crate::base_db::path_key(&config.sdk_root)
            .starts_with(crate::base_db::path_key(&config.project_root))
            .then(|| crate::base_db::path_key(&config.project_root));
        let sdk = self
            .shared_sdk
            .load(shared.as_ref(), &config.sdk_root, isolation.as_deref());
        let mut host =
            AnalysisHost::with_loader_io(Arc::clone(&project), Arc::clone(&sdk), shared.clone())
                .with_compiler_settings(CompilerSettings::load(&config.project_root))
                .with_load_budget(config.load_budget())
                .with_step_budget(config.step_budget())
                .with_deveco_root(config.deveco_root().map(Path::to_path_buf))
                .with_schema_mirror(SchemaMirror::new(
                    config.cache_root.join("schema-definitions"),
                ))
                .with_shared_inputs(shared)
                .with_parse_cache_budget(
                    self.memory_budget
                        .parse_cache_bytes()
                        .checked_div(self.bases.len().saturating_add(1).max(1))
                        .unwrap_or(0),
                )
                .with_semantic_and_inference_caches(
                    self.semantic_cache.clone(),
                    self.inference_memo.clone(),
                )
                .with_member_candidate_budget(
                    self.member_candidate_bytes
                        .checked_div(self.bases.len().saturating_add(1).max(1))
                        .unwrap_or(0),
                )
                .with_module_load_budget(
                    self.module_load_bytes
                        .checked_div(self.bases.len().saturating_add(1).max(1))
                        .unwrap_or(0),
                );
        let load = host.try_preload_project().map_err(BaseError::Generation)?;
        let snapshot = Arc::new(host.snapshot());
        let identity =
            ProjectContextIdentity::of(&config, &project, &sdk, snapshot.dependency_plan());
        Ok(ProjectBase {
            identity,
            generation: 0,
            config: Arc::new(config),
            project,
            sdk,
            snapshot,
            load,
        })
    }
}
