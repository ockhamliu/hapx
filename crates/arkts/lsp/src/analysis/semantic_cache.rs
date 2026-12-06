//! Host-owned semantic summaries reused across requests.
//!
//! A host already shares **parses** across requests ([`ParseCache`]); the
//! semantic work did not. A request's derived data for one file — the
//! `ItemTree`/`DefMap` pair ([`LoweredFile`]) and the binder half of a
//! [`LoadedModule`] (module scope, class-expression bodies, the
//! namespace/label/brace indexes) — lived in snapshot-owned memos, and
//! `AnalysisHost::snapshot` builds a snapshot per request, so every request
//! re-lowered and re-bound every file it read even on a parse-cache hit.
//!
//! This module owns that memo. It is **host-owned** (one per [`AnalysisHost`],
//! handed to every snapshot through [`SnapshotInputs`]), **immutable** (a
//! summary is never mutated after publication) and **byte-budgeted**.
//!
//! # Key and staleness
//!
//! The key is the [`ParseKey`] the parse was filed under: path, published-input
//! revision, open-document revision, source root and the whole
//! [`ParseConfig`](crate::syntax::ParseConfig). A new snapshot reuses the parse
//! cache's `Arc<ParsedFile>` for the same key, while an edit, a config move, a
//! source-root rebind or an SDK/project reload is a different key.
//!
//! The key is the **address, never the proof**: every entry also holds the
//! `Arc<ParseOutput>` its summary was computed from and compares that by
//! identity. A parse-cache eviction that re-parses the same inputs therefore
//! misses here and is re-summarized, keeping the discipline [`LoweredFile`]
//! documents ("a rebuilt upstream is a different key").
//!
//! That identity check is also the issue's **source-map rule**: every range a
//! summary holds is a range of the parse it was computed from, so a position can
//! never be served for text it does not describe.
//!
//! # Invalidation granularity
//!
//! Invalidation is per file and per generation: a body edit in one file mints a
//! new generation, so exactly that file's summary — and its body map (issue
//! — is rebuilt while every other file, SDK declarations included, keeps
//! its slot. The module never reuses a value across generations, the direction
//! staleness would come from: a body-derived public surface (an unannotated
//! function's inferred return type) is rebuilt with the whole summary, and no
//! "public surface" entry is reused or planned.
//!
//! The **body map** follows the same rule. Within a rebuild, slice 1
//! lets *bodies* be reused: the slot retains at most one **predecessor body map
//! per path** and offers it as a [`ReuseSource`]; the builder clones an owner's
//! HIR only when the two generations' text at that owner's span is
//! byte-identical, rebasing every range by that span's delta. The module body
//! and the module-arena tables are rebuilt every generation. The predecessor is
//! charged to the same budget, superseded by the next publish, evicted before
//! any per-parse entry, never read by a cancelled ask, and never served as an
//! answer by itself.
//!
//! The **type-stage result** is stored only when the stage
//! proved its answer is a function of this parse alone: a stage that asked the
//! imported-qualified-member resolver or the project augmentation fact is
//! `Uncacheable` and recomputes every ask. An `InferenceResult` holds `TyId`s
//! meaningful only in the interner that produced them, so the cache stores the
//! stage's diagnostics, never a type result, and never claims a hit for a
//! computation it suppressed.
//!
//! # Single-flight and cancellation
//!
//! One key's build runs **once**: the slot's stages are [`OnceLock`]s, so the
//! first thread runs the builder and the others block on the same cell and
//! receive the same `Arc`. No lock is held while a builder runs — the state lock
//! covers map bookkeeping, byte accounting and eviction — and a panicking
//! builder leaves the cell uninitialized, so the next ask retries.
//!
//! Cancellation is cooperative ([`crate::cancel`]): a request already cancelled
//! when it reaches this cache does not join or seed the shared build, computes
//! the value privately and records it as [`ProvidedFrom::Private`]; a request
//! cancelled *while waiting* finishes the wait (the value is shared, correct and
//! paid for) and observes the cancellation at its next checkpoint.
//!
//! # Reservation ownership
//!
//! A slot is created only by a **live** ask, which owns the reservation until
//! its stage publishes (or joins) the value. Ownership is never inferred from an
//! empty [`OnceLock`] — an empty cell may be owned by the thread inside its
//! builder, and conflating the two is. A **cancelled** ask takes no
//! reservation and so has nothing to publish, charge, evict, supersede or
//! withdraw; it may still read an already-published value for the same parse,
//! which costs no work and keeps the answer identical. An already-cancelled
//! first miss therefore leaves no empty reservation behind. The detail is in
//! `SemanticCache::private_lowering`/`private_summary`, pinned by
//! `analysis::semantic_cache::tests::audit_cancelled_consumer_preserves_an_inflight_shared_build`
//! and `analysis::semantic_cache::tests::a_cancelled_summary_preserves_an_inflight_binder_build`.
//!
//! # Budget and eviction
//!
//! Entries are charged the parses they pin, the lowering's shell, the binder
//! bundle's walk and the body map's arenas (`BodyMap::accounted_bytes`), plus a
//! documented allocator margin. Over budget the least recently used entry is
//! dropped, and a **newer generation of the same path supersedes the older one
//! immediately**. A budget of zero retains nothing: "cache off" and "cache on"
//! differ in bytes, not in answers, because a miss runs exactly the computation
//! a caller would have run.
//!
//! [`AnalysisHost`]: crate::analysis::host::AnalysisHost
//! [`AnalysisSnapshot`]: crate::analysis::snapshot::AnalysisSnapshot
//! [`SnapshotInputs`]: crate::analysis::snapshot::SnapshotInputs
//! [`LoadedModule`]: crate::analysis::module_graph::LoadedModule

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use crate::analysis::body::{BodyMap, OwnerHirReport};
use crate::analysis::brace_context::BraceContextIndex;
use crate::analysis::diagnostics::Diagnostic;
use crate::analysis::labels::LabelIndex;
use crate::analysis::namespace::NamespaceIndex;
use crate::analysis::query::{
    ACCOUNTING_MARGIN_DIVISOR, LoweredFile, ParseCache, ParseKey, ParsedFile, allocation,
    output_bytes,
};
use crate::analysis::scope::Scope;
use crate::analysis::symbol::Symbol;
use crate::base_db::path_key;
use crate::cancel::CancelToken;
use crate::syntax::ParseOutput;
use crate::syntax::ast::DynamicImport;
use crate::text::FileText;

/// Where a value came from, for the counters at the boundary that owns the key.
///
/// It is deliberately not a boolean: "the resident entry answered", "this call
/// built it" and "this call waited for another thread's build" are three facts,
/// and the query counters distinguish a hit ([`Resident`](Self::Resident),
/// [`Joined`](Self::Joined)) from an execution ([`Built`](Self::Built)).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProvidedFrom {
    /// A resident entry answered; nothing ran.
    Resident,
    /// This call ran the builder and published the value.
    Built,
    /// This call waited for another thread's builder and received its value.
    Joined,
    /// The request was already cancelled, so it built the value **outside** the
    /// cache: correct, uncounted as a hit, and not published.
    Private,
}

/// A value and how this call obtained it.
#[derive(Debug)]
pub struct Provided<T> {
    /// The value.
    pub value: T,
    /// How it was obtained.
    pub source: ProvidedFrom,
}

/// The previous generation of one path's body map, offered to a body build as
/// its per-owner reuse source.
///
/// This is **not** a per-parse value: the body map it carries belongs to an
/// earlier generation of the same file, and the text beside it is that
/// generation's. The builder may only clone a body when the two texts are
/// byte-identical at the body's span (see
/// [`crate::analysis::body::BodyReuse`]); the cache never serves this value as
/// an answer by itself, which is what keeps the per-parse identity rule intact.
///
/// It is retained by the cache under an explicit byte budget (its own
/// `reuse_bytes` share) and superseded for a path as soon as a newer body
/// publishes, so repeated edits do not accumulate predecessor maps.
#[derive(Debug)]
pub struct ReuseSource {
    body: Arc<BodyMap>,
    text: FileText,
}

impl ReuseSource {
    /// The previous generation's body map.
    pub fn body(&self) -> &BodyMap {
        &self.body
    }

    /// The text the previous map was lowered from.
    pub fn text(&self) -> &str {
        self.text.text()
    }
}

/// The answer to a summary lookup: both stages, each with its own disposition.
///
/// The two dispositions are reported separately because the two stages are
/// separate queries: one file's lowering can be resident while its binder
/// bundle has never been asked for, and the query counters must say which half
/// this call paid for.
#[derive(Debug)]
pub struct SemanticLookup {
    /// The summary.
    pub summary: Arc<SemanticSummary>,
    /// How the lowering stage was served.
    pub lowered: ProvidedFrom,
    /// How the binder stage was served.
    pub binder: ProvidedFrom,
}

/// The answer to a body-map lookup: the body stage and the lowering stage it
/// was computed from, each with its own disposition.
///
/// The lowering disposition is reported beside the body's because the body
/// stage **depends** on it: a body hit can only be served from a resident slot,
/// and a caller that also records `ItemTree`/`DefMap` hits needs to know whether
/// the lowering was resident or joined (a hit) or built/private (an execution).
#[derive(Debug)]
pub struct BodyLookup {
    /// The file's lowered bodies.
    pub body: Arc<BodyMap>,
    /// How the lowering stage was served.
    pub lowered: ProvidedFrom,
    /// How the body stage was served.
    pub body_source: ProvidedFrom,
}

/// The answer to a type-stage lookup: the body map it was computed over and the
/// diagnostics the stage produced.
///
/// The type-stage cache is deliberately **not** an inference-result cache. It
/// stores only results the stage itself proved to be file-local: if the stage
/// asked the imported-qualified-member resolver or the project augmentation
/// source, the entry is marked uncacheable and every ask recomputes. That is
/// the "true semantic dependency" proof this stage can make without a shared
/// type interner: a cached answer never depended on another file, the SDK or a
/// project-wide fact.
#[derive(Debug)]
pub struct TypeDiagnosticsLookup {
    /// The file's lowered bodies.
    pub body: Arc<BodyMap>,
    /// The type stage's diagnostics.
    pub diagnostics: Arc<[Diagnostic]>,
    /// How the lowering stage was served.
    pub lowered: ProvidedFrom,
    /// How the body stage was served.
    pub body_source: ProvidedFrom,
}

/// The binder half of one file's semantic summary: what a load needs beside the
/// lowering, all of it derived from the parse alone.
///
/// Every field is shared by `Arc`, so a lookup that hits copies nothing: the
/// `Vec`/tree payloads (`Scope`'s symbols and nested scopes, the three indexes,
/// the class-expression bodies, the dynamic-import record) are one allocation
/// each, held by the cache entry and by every [`LoadedModule`](crate::analysis::module_graph::LoadedModule) that
/// reads it.
#[derive(Debug)]
pub struct BinderBundle {
    /// The module scope tree (`scope::bind_module` + `def_map::link_scopes`).
    pub scope: Arc<Scope>,
    /// The class-expression bodies beside the scope tree.
    pub expression_bodies: Arc<[Symbol]>,
    /// Which declaration space every identifier occurrence occupies.
    pub namespaces: Arc<NamespaceIndex>,
    /// The file's labelled statements and their targets.
    pub labels: Arc<LabelIndex>,
    /// The statement-vs-expression verdict per brace group.
    pub braces: Arc<BraceContextIndex>,
    /// The expression-position dynamic imports the parse recorded.
    pub dynamic_imports: Arc<[DynamicImport]>,
    /// All identifier spellings, a conservative superset of declaration names.
    /// Cached with the parse so proving global absence never re-lexes a project.
    pub identifier_names: Arc<[String]>,
    /// Scripts and explicit global/UMD augmentations can contribute globals.
    pub may_contribute_globals: bool,
}

/// One file's immutable semantic summary: the shared lowering and the binder
/// half, computed once per parse and reused by every later request.
#[derive(Debug)]
pub struct SemanticSummary {
    lowered: Arc<LoweredFile>,
    binder: Arc<BinderBundle>,
}

impl SemanticSummary {
    /// Combine a lowering with the binder bundle built from the same parse.
    pub fn new(lowered: Arc<LoweredFile>, binder: Arc<BinderBundle>) -> SemanticSummary {
        SemanticSummary { lowered, binder }
    }

    /// The `ItemTree`/`DefMap` pair, shared with every reader of the parse.
    pub fn lowered(&self) -> &Arc<LoweredFile> {
        &self.lowered
    }

    /// The binder bundle, shared with every load of the parse.
    pub fn binder(&self) -> &Arc<BinderBundle> {
        &self.binder
    }
}

/// One lock-held reading of a [`SemanticCache`].
///
/// Every field is state the cache already keeps, so reading it is O(1) except
/// the two O(entries) totals noted below, and it allocates nothing.
///
/// # Two counter families, and why they are not summed
///
/// The `lowering_*`, `binder_*` and `private_builds` fields are the cache's
/// **own disposition counters**. For one stage an ask is exactly one of them: a
/// resident entry answered it ([`lowering_hits`](Self::lowering_hits) /
/// [`binder_hits`](Self::binder_hits)), this call ran the builder and published
/// the value ([`lowering_builds`](Self::lowering_builds) /
/// [`binder_builds`](Self::binder_builds)), or this call entered an unbuilt slot
/// and waited for the thread already building it
/// ([`lowering_joined`](Self::lowering_joined)). Those three are mutually
/// exclusive and account once for every ask; a one-key race has exactly one
/// `*_builds` increment, and every other asker is either a resident hit or a
/// joined flight — never both, and never a second build.
/// [`private_builds`](Self::private_builds) is the fourth column and is the one
/// field shared by all four stages: a cancelled `body` ask can build a lowering
/// **and** a body map outside the cache, and a cancelled `summary` ask builds a
/// lowering **and** a binder, so it can move more than once for one ask.
///
/// The query counters ([`QueryKind::ItemTree`], [`QueryKind::DefMap`],
/// [`QueryKind::Body`], [`QueryKind::SemanticSummary`]) are a **different** classification of the
/// same asks: an ask is one *execution* when its computation ran here and one
/// *hit* when the answer was already available without re-running it. A
/// [`Joined`](ProvidedFrom::Joined) ask waited for a build that had already
/// started, so it did not re-run the computation and the query boundary records
/// a hit for it — the same ask the cache records here as *joined*, not as
/// resident. The families therefore overlap on exactly that case and must not be
/// added to each other: "resident hit or joined flight, exactly one per racer"
/// is a statement about this cache's columns, while "one execution and `asks - 1`
/// hits" is the query columns' form of the same fact. Both are pinned by
/// `tests/database/semantic_reuse.rs::concurrent_first_asks_build_one_summary`
///
/// The query counters ([`QueryKind::ItemTree`], [`QueryKind::DefMap`],
/// [`QueryKind::Body`], [`QueryKind::SemanticSummary`]) are a **different** classification of the
/// same asks: an ask is one *execution* when its computation ran here and one
/// *hit* when the answer was already available without re-running it. A
/// [`Joined`](ProvidedFrom::Joined) ask waited for a build that had already
/// started, so it did not re-run the computation and the query boundary records
/// a hit for it — the same ask the cache records here as *joined*, not as
/// resident. The families therefore overlap on exactly that case and must not be
/// added to each other: "resident hit or joined flight, exactly one per racer"
/// is a statement about the cache's columns, while "one execution and `asks - 1`
/// hits" is the query columns' form of the same fact. This is the definition
/// `tests/database/semantic_reuse.rs::concurrent_first_asks_build_one_summary`
/// pins.
///
/// [`QueryKind::ItemTree`]: crate::analysis::query::QueryKind::ItemTree
/// [`QueryKind::Body`]: crate::analysis::query::QueryKind::Body
/// [`QueryKind::DefMap`]: crate::analysis::query::QueryKind::DefMap
/// [`QueryKind::SemanticSummary`]: crate::analysis::query::QueryKind::SemanticSummary
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SemanticCacheStats {
    /// The configured byte budget.
    pub budget_bytes: usize,
    /// Resident entries.
    pub entries: usize,
    /// Accounted bytes of every resident entry.
    pub resident_bytes: usize,
    /// Accounted bytes of the parses the entries pin, whether or not the parse
    /// cache still holds them.
    pub pinned_parse_bytes: usize,
    /// Lowering asks a resident entry answered before the flight was entered.
    pub lowering_hits: usize,
    /// Lowering asks that ran the builder here and published its value.
    pub lowering_builds: usize,
    /// Lowering asks that entered an unbuilt slot and waited for the thread
    /// already building it; each received that one build's `Arc`.
    pub lowering_joined: usize,
    /// Binder asks a resident entry answered.
    pub binder_hits: usize,
    /// Binder bundles this cache built.
    pub binder_builds: usize,
    /// Body-map asks a resident entry answered.
    pub body_hits: usize,
    /// Body maps this cache built.
    pub body_builds: usize,
    /// Body-map asks that entered an unbuilt slot and waited for the thread
    /// already building it.
    pub body_joined: usize,
    /// Accounted bytes of the resident body maps.
    pub body_bytes: usize,
    /// Type-stage asks a resident cacheable result answered.
    pub type_diagnostics_hits: usize,
    /// Type-stage computations this cache ran (cacheable and uncacheable).
    pub type_diagnostics_builds: usize,
    /// Type-stage computations that proved to need an external input and were
    /// therefore not stored (every later ask recomputes).
    pub type_diagnostics_uncacheable: usize,
    /// Accounted bytes of the resident type-stage diagnostics.
    pub diagnostics_bytes: usize,
    /// Values built outside the cache because the request was already cancelled.
    pub private_builds: usize,
    /// Entries dropped by the budget or superseded by a newer generation.
    pub evictions: usize,
    /// Lowerings that superseded an older generation of the same path.
    pub superseded: usize,
    /// Body builds that were offered a previous generation's body map as a
    /// per-owner reuse source.
    pub owner_hir_reuse_attempts: usize,
    /// Top-level/class-member HIR fragments served from the reuse source.
    pub owner_hir_hits: usize,
    /// Owners lowered again because their source text changed.
    pub owner_hir_misses: usize,
    /// Reuse sources that could not be proven equivalent and fell closed to a
    /// whole-file rebuild.
    pub owner_hir_fallbacks: usize,
    /// Accounted bytes of the retained predecessor body maps and their text.
    pub owner_hir_reuse_bytes: usize,
    /// Retained predecessor maps (at most one per path).
    pub owner_hir_reuse_entries: usize,
    /// Predecessor entries dropped by the budget.
    pub owner_hir_reuse_evictions: usize,
    /// Predecessor entries superseded by a newer body of the same path.
    pub owner_hir_reuse_superseded: usize,
}

/// The host-owned memo of per-file semantic summaries and body
/// maps.
///
/// See the [module documentation](self) for the key, the identity proof, the
/// four stages (lowering, binder, bodies, type-stage diagnostics), single-flight,
/// cancellation and the byte budget.
#[derive(Debug)]
pub struct SemanticCache {
    budget_bytes: usize,
    state: Mutex<CacheState>,
    counters: Counters,
}

#[derive(Debug, Default)]
struct Counters {
    lowering_hits: AtomicUsize,
    lowering_builds: AtomicUsize,
    lowering_joined: AtomicUsize,
    binder_hits: AtomicUsize,
    binder_builds: AtomicUsize,
    body_hits: AtomicUsize,
    body_builds: AtomicUsize,
    body_joined: AtomicUsize,
    type_diagnostics_hits: AtomicUsize,
    type_diagnostics_builds: AtomicUsize,
    type_diagnostics_uncacheable: AtomicUsize,
    private_builds: AtomicUsize,
    evictions: AtomicUsize,
    superseded: AtomicUsize,
    owner_hir_reuse_attempts: AtomicUsize,
    owner_hir_hits: AtomicUsize,
    owner_hir_misses: AtomicUsize,
    owner_hir_fallbacks: AtomicUsize,
    owner_hir_reuse_evictions: AtomicUsize,
    owner_hir_reuse_superseded: AtomicUsize,
}

#[derive(Debug, Default)]
struct CacheState {
    entries: HashMap<Arc<ParseKey>, Entry>,
    /// The newest key filed for each normalized path: at most one generation of
    /// a path is retained, so an edit cannot accumulate pinned parses.
    newest: HashMap<PathBuf, Arc<ParseKey>>,
    /// At most one **predecessor** body map per path, for per-owner HIR reuse
    /// It is retained independently of the per-parse
    /// entries and charged into `bytes`; the budget evicts it first.
    reuse: HashMap<PathBuf, ReuseEntry>,
    bytes: usize,
    /// The predecessor maps' share of `bytes`.
    reuse_bytes: usize,
    /// The pinned-parse share of `bytes`, maintained as slots come and go so
    /// reading it is O(1) rather than a walk.
    pinned_bytes: usize,
    /// The resident body maps' share of `bytes`.
    body_bytes: usize,
    /// The resident type-stage diagnostics' share of `bytes`.
    diagnostics_bytes: usize,
    clock: u64,
}

/// One retained predecessor generation for per-owner HIR reuse.
///
/// The entry shares its `Arc<BodyMap>` with the per-parse slot that published
/// it. The arenas are therefore charged **once**: by the slot while it is
/// resident, and by this entry only after the slot is removed (superseded,
/// replaced or evicted). [`ReuseEntry::body_charged`] records which side owns
/// the charge, and every removal path hands it over instead of double-counting
/// the same allocation.
#[derive(Debug)]
struct ReuseEntry {
    body: Arc<BodyMap>,
    text: FileText,
    /// Accounted bytes currently charged by this entry: the text, plus the
    /// body's arenas only while [`Self::body_charged`].
    bytes: usize,
    /// Accounted bytes of the text generation alone.
    text_bytes: usize,
    /// Accounted bytes of the body map alone (already inclusive of its own
    /// allocator margin).
    body_bytes: usize,
    /// Whether the body's arenas are charged here rather than by the resident
    /// slot that also holds `body`.
    body_charged: bool,
    used: u64,
}

#[derive(Debug)]
struct Entry {
    slot: Arc<Slot>,
    bytes: usize,
    /// The body-map share of `bytes`, kept so removal refunds it exactly.
    body_bytes: usize,
    /// The type-stage diagnostics' share of `bytes`.
    diagnostics_bytes: usize,
    used: u64,
}

/// One file's type-stage result, or the proof that it may not be cached.
#[derive(Debug)]
enum CachedDiagnostics {
    /// The stage made no external read, so this answer is a function of the
    /// parse alone and can be served for every later ask of the same parse.
    Ready {
        diagnostics: Arc<[Diagnostic]>,
        bytes: usize,
    },
    /// The stage asked the imported-qualified-member resolver or the project
    /// augmentation source. The answer depends on inputs this per-parse slot
    /// does not key, so it is never served as a hit.
    Uncacheable,
}

/// The shared, fill-once cell of one generation.
#[derive(Debug)]
struct Slot {
    /// The parse this summary is computed from, held by identity: the proof the
    /// key alone is not.
    parse: Arc<ParseOutput>,
    /// The text generation this parse was produced from, held so a body this
    /// slot publishes can seed the per-owner reuse store with the text its
    /// ranges describe. It is the same shared generation the
    /// [`ParsedFile`] carries, not a copy.
    text: FileText,
    /// Accounted bytes of the parse this slot pins.
    pinned_parse_bytes: usize,
    lowered: OnceLock<Arc<LoweredFile>>,
    binder: OnceLock<Arc<BinderBundle>>,
    body: OnceLock<Arc<BodyMap>>,
    navigation_tokens: OnceLock<Arc<[crate::syntax::Token]>>,
    surface_tokens: OnceLock<Arc<[crate::syntax::Token]>>,
    /// The type-stage result. `Uncacheable` is a decision, not a value: the
    /// stage read an external input, so no later ask may reuse a previous
    /// answer and the diagnostics are recomputed.
    type_diagnostics: OnceLock<CachedDiagnostics>,
    /// Serializes type-stage builds for this slot. A cacheable result is built
    /// once even when several requests race the first ask; an uncacheable file
    /// still recomputes per ask, but its builds do not overlap.
    type_diagnostics_build: Mutex<()>,
    summary: OnceLock<Arc<SemanticSummary>>,
}

impl Slot {
    fn new(file: &Arc<ParsedFile>, pinned_parse_bytes: usize) -> Slot {
        Slot {
            parse: file.output.clone(),
            text: file.text.clone(),
            pinned_parse_bytes,
            lowered: OnceLock::new(),
            binder: OnceLock::new(),
            body: OnceLock::new(),
            navigation_tokens: OnceLock::new(),
            surface_tokens: OnceLock::new(),
            type_diagnostics: OnceLock::new(),
            type_diagnostics_build: Mutex::new(()),
            summary: OnceLock::new(),
        }
    }

    /// Accounted bytes of this slot's cached type-stage diagnostics, `0` when
    /// none are resident or the stage is uncacheable.
    fn diagnostics_bytes(&self) -> usize {
        match self.type_diagnostics.get() {
            Some(CachedDiagnostics::Ready { bytes, .. }) => *bytes,
            Some(CachedDiagnostics::Uncacheable) | None => 0,
        }
    }

    fn summary(&self) -> Option<Arc<SemanticSummary>> {
        let (lowered, binder) = (self.lowered.get()?, self.binder.get()?);
        Some(
            self.summary
                .get_or_init(|| Arc::new(SemanticSummary::new(lowered.clone(), binder.clone())))
                .clone(),
        )
    }
}

impl Default for SemanticCache {
    fn default() -> SemanticCache {
        SemanticCache::new(crate::analysis::query::DEFAULT_PARSE_CACHE_BYTES)
    }
}

impl SemanticCache {
    /// A cache bounded to `budget_bytes` accounted bytes. A budget of `0`
    /// retains nothing: every value is built per ask, and every answer is the
    /// same one a resident cache would have served.
    pub fn new(budget_bytes: usize) -> SemanticCache {
        SemanticCache {
            budget_bytes,
            state: Mutex::new(CacheState::default()),
            counters: Counters::default(),
        }
    }

    /// The configured byte budget.
    pub const fn budget_bytes(&self) -> usize {
        self.budget_bytes
    }

    /// How many entries are resident.
    pub fn len(&self) -> usize {
        self.lock().entries.len()
    }

    /// Whether no entry is resident.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Accounted bytes of every resident entry.
    pub fn resident_bytes(&self) -> usize {
        self.lock().bytes
    }

    /// Accounted bytes of the parses this cache pins.
    ///
    /// A pinned parse is retained by this cache whether or not the parse cache
    /// still holds it, which is why the memory baseline reports this beside the
    /// parse cache's own accounted bytes.
    pub fn pinned_parse_bytes(&self) -> usize {
        self.lock().pinned_bytes
    }

    /// Accounted bytes of the parses this cache pins that `cache` does **not**
    /// hold: the retention that is genuinely additional to the parse cache's
    /// accounting.
    pub fn cache_external_pinned_parse_bytes(&self, cache: &ParseCache) -> usize {
        self.lock()
            .entries
            .values()
            .filter(|entry| !cache.holds_parse(&entry.slot.parse))
            .map(|entry| entry.slot.pinned_parse_bytes)
            .sum()
    }

    /// How many resident entries pin a parse `cache` does not hold.
    pub fn cache_external_pinned_entries(&self, cache: &ParseCache) -> usize {
        self.lock()
            .entries
            .values()
            .filter(|entry| !cache.holds_parse(&entry.slot.parse))
            .count()
    }

    /// The strong-count total of the lowering handles this cache holds: a
    /// reference count, therefore a lower bound on the process's handles to
    /// these lowerings. O(entries), no allocation, under the cache's own lock.
    pub fn reference_count(&self) -> usize {
        self.lock()
            .entries
            .values()
            .map(|entry| entry.slot.lowered.get().map_or(0, Arc::strong_count))
            .sum()
    }

    /// Drop every resident entry. The values already handed out stay valid.
    pub fn clear(&self) {
        let mut state = self.lock();
        state.entries.clear();
        state.newest.clear();
        state.reuse.clear();
        state.bytes = 0;
        state.reuse_bytes = 0;
        state.pinned_bytes = 0;
        state.body_bytes = 0;
        state.diagnostics_bytes = 0;
    }

    /// Byte estimate for token slices held by resident slots, excluding the
    /// margin already included in the enclosing cache charge.
    pub(crate) fn resident_surface_token_bytes(&self) -> usize {
        self.lock()
            .entries
            .values()
            .map(|entry| surface_token_bytes(&entry.slot))
            .sum()
    }

    /// One lock-held reading of everything this cache accounts.
    pub fn stats(&self) -> SemanticCacheStats {
        let state = self.lock();
        SemanticCacheStats {
            budget_bytes: self.budget_bytes,
            entries: state.entries.len(),
            resident_bytes: state.bytes,
            pinned_parse_bytes: state.pinned_bytes,
            lowering_hits: self.counters.lowering_hits.load(Ordering::Relaxed),
            lowering_builds: self.counters.lowering_builds.load(Ordering::Relaxed),
            lowering_joined: self.counters.lowering_joined.load(Ordering::Relaxed),
            binder_hits: self.counters.binder_hits.load(Ordering::Relaxed),
            binder_builds: self.counters.binder_builds.load(Ordering::Relaxed),
            body_hits: self.counters.body_hits.load(Ordering::Relaxed),
            body_builds: self.counters.body_builds.load(Ordering::Relaxed),
            body_joined: self.counters.body_joined.load(Ordering::Relaxed),
            body_bytes: state.body_bytes,
            type_diagnostics_hits: self.counters.type_diagnostics_hits.load(Ordering::Relaxed),
            type_diagnostics_builds: self
                .counters
                .type_diagnostics_builds
                .load(Ordering::Relaxed),
            type_diagnostics_uncacheable: self
                .counters
                .type_diagnostics_uncacheable
                .load(Ordering::Relaxed),
            diagnostics_bytes: state.diagnostics_bytes,
            private_builds: self.counters.private_builds.load(Ordering::Relaxed),
            evictions: self.counters.evictions.load(Ordering::Relaxed),
            superseded: self.counters.superseded.load(Ordering::Relaxed),
            owner_hir_reuse_attempts: self
                .counters
                .owner_hir_reuse_attempts
                .load(Ordering::Relaxed),
            owner_hir_hits: self.counters.owner_hir_hits.load(Ordering::Relaxed),
            owner_hir_misses: self.counters.owner_hir_misses.load(Ordering::Relaxed),
            owner_hir_fallbacks: self.counters.owner_hir_fallbacks.load(Ordering::Relaxed),
            owner_hir_reuse_bytes: state.reuse_bytes,
            owner_hir_reuse_entries: state.reuse.len(),
            owner_hir_reuse_evictions: self
                .counters
                .owner_hir_reuse_evictions
                .load(Ordering::Relaxed),
            owner_hir_reuse_superseded: self
                .counters
                .owner_hir_reuse_superseded
                .load(Ordering::Relaxed),
        }
    }

    /// The lowering of `file`, built by `build` on a miss.
    ///
    /// The returned disposition is this cache's column for the ask and is
    /// exactly one of the four [`ProvidedFrom`] cases: `Resident` (the entry was
    /// already lowered), `Built` (this call ran the builder and published it),
    /// `Joined` (this call entered the unbuilt slot and waited for the thread
    /// already building it) or `Private` (an already-cancelled request built
    /// outside the cache). The column is not the query counter's verdict: the
    /// query boundary records `Built` and `Private` as executions (the builder
    /// ran) and `Resident` and `Joined` as hits (it did not), so a `Joined` ask
    /// is one `lowering_joined` here **and** one `ItemTree`/`DefMap` hit there.
    /// See [`SemanticCacheStats`] for why the two families are not summed.
    pub fn lowering(
        &self,
        file: &Arc<ParsedFile>,
        cancel: Option<&CancelToken>,
        build: impl FnOnce() -> Arc<LoweredFile>,
    ) -> Provided<Arc<LoweredFile>> {
        self.lowering_with_slot(file, cancel, build).0
    }

    /// [`lowering`](Self::lowering), also returning the slot the value belongs
    /// to.
    ///
    /// The slot is `Some` exactly when the value is shared: the caller then
    /// holds a reservation that a published lowering fills, and
    /// [`summary`](Self::summary) reuses that reservation for the binder stage
    /// instead of filing a second one. It is `None` exactly when the value is
    /// private — an already-cancelled ask never reserves, so there is no shared
    /// cell for its value (and nothing for a later cancellation to withdraw).
    fn lowering_with_slot(
        &self,
        file: &Arc<ParsedFile>,
        cancel: Option<&CancelToken>,
        build: impl FnOnce() -> Arc<LoweredFile>,
    ) -> (Provided<Arc<LoweredFile>>, Option<Arc<Slot>>) {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return self.private_lowering(file, build);
        }
        let slot = self.slot_for(file);
        if let Some(lowered) = slot.lowered.get() {
            self.counters.lowering_hits.fetch_add(1, Ordering::Relaxed);
            return (
                Provided {
                    value: lowered.clone(),
                    source: ProvidedFrom::Resident,
                },
                Some(slot),
            );
        }
        let mut built = false;
        let lowered = slot
            .lowered
            .get_or_init(|| {
                built = true;
                build()
            })
            .clone();
        if built {
            self.counters
                .lowering_builds
                .fetch_add(1, Ordering::Relaxed);
        } else {
            self.counters
                .lowering_joined
                .fetch_add(1, Ordering::Relaxed);
        }
        (
            Provided {
                value: lowered,
                source: if built {
                    ProvidedFrom::Built
                } else {
                    ProvidedFrom::Joined
                },
            },
            Some(slot),
        )
    }

    /// The lowering for a request whose token is already cancelled: read a
    /// published value if one matches this parse, otherwise build outside the
    /// cache.
    ///
    /// The read is the whole of a cancelled ask's cache access. It takes no
    /// reservation, so it cannot evict, supersede, charge, publish, join or
    /// withdraw anything: the slot a live thread is filling is not this ask's to
    /// touch. That is the ownership rule the previous `withdraw` inferred from
    /// `lowered.get().is_none()` — which is "not built yet", not "unowned".
    fn private_lowering(
        &self,
        file: &Arc<ParsedFile>,
        build: impl FnOnce() -> Arc<LoweredFile>,
    ) -> (Provided<Arc<LoweredFile>>, Option<Arc<Slot>>) {
        if let Some(slot) = self.resident_slot(file)
            && let Some(lowered) = slot.lowered.get()
        {
            self.counters.lowering_hits.fetch_add(1, Ordering::Relaxed);
            return (
                Provided {
                    value: lowered.clone(),
                    source: ProvidedFrom::Resident,
                },
                Some(slot),
            );
        }
        self.counters.private_builds.fetch_add(1, Ordering::Relaxed);
        (
            Provided {
                value: build(),
                source: ProvidedFrom::Private,
            },
            None,
        )
    }

    /// The lowering **and** the binder bundle of `file`, each built by its own
    /// builder on a miss.
    ///
    /// Two builders because the two halves are separately useful: the type
    /// pipeline asks only for the lowering ([`lowering`](Self::lowering)) and
    /// must not pay for a binder it never reads, while a module load needs both.
    /// Each stage is single-flighted independently.
    pub fn summary(
        &self,
        file: &Arc<ParsedFile>,
        cancel: Option<&CancelToken>,
        build_lowering: impl FnOnce() -> Arc<LoweredFile>,
        build_binder: impl FnOnce(&Arc<LoweredFile>) -> BinderBundle,
    ) -> SemanticLookup {
        let (lowered, slot) = self.lowering_with_slot(file, cancel, build_lowering);
        let Some(slot) = slot else {
            // The lowering was private: the ask was already cancelled. The
            // binder is private too, unless another thread has published a
            // bundle for this parse by now — then this read-only peek may reuse
            // it, exactly as the private lowering may reuse a published one.
            return self.private_summary(file, lowered, build_binder);
        };
        if let Some(summary) = slot.summary() {
            self.counters.binder_hits.fetch_add(1, Ordering::Relaxed);
            return SemanticLookup {
                summary,
                lowered: lowered.source,
                binder: ProvidedFrom::Resident,
            };
        }
        if cancel.is_some_and(CancelToken::is_cancelled) {
            // Cancelled between the two stages: build the binder privately and
            // publish nothing. There is no reservation to withdraw — the
            // lowering stage's slot is already filled (this ask filled it, or
            // found it resident) — and the slot belongs to the cache, not to
            // this cancelled ask.
            self.counters.private_builds.fetch_add(1, Ordering::Relaxed);
            let binder = Arc::new(build_binder(&lowered.value));
            return SemanticLookup {
                summary: Arc::new(SemanticSummary::new(lowered.value, binder)),
                lowered: lowered.source,
                binder: ProvidedFrom::Private,
            };
        }
        let mut built = false;
        let binder = slot
            .binder
            .get_or_init(|| {
                built = true;
                Arc::new(build_binder(&lowered.value))
            })
            .clone();
        // A bundle changes what the entry holds, so its charge is republished
        // (and the budget re-enforced) before the summary is handed out.
        self.republish(file, &slot);
        if built {
            self.counters.binder_builds.fetch_add(1, Ordering::Relaxed);
        } else {
            self.counters.binder_hits.fetch_add(1, Ordering::Relaxed);
        }
        let summary = slot
            .summary
            .get_or_init(|| Arc::new(SemanticSummary::new(lowered.value.clone(), binder.clone())))
            .clone();
        SemanticLookup {
            summary,
            lowered: lowered.source,
            binder: if built {
                ProvidedFrom::Built
            } else {
                ProvidedFrom::Joined
            },
        }
    }

    /// The summary for a request whose token is already cancelled: the binder
    /// is built outside the cache, and a bundle another thread has already
    /// published for this parse may answer instead (a read-only peek, the same
    /// rule as [`private_lowering`](Self::private_lowering)).
    ///
    /// No reservation is taken, so this path cannot remove, replace, charge or
    /// evict any slot — including a binder another request is building.
    fn private_summary(
        &self,
        file: &Arc<ParsedFile>,
        lowered: Provided<Arc<LoweredFile>>,
        build_binder: impl FnOnce(&Arc<LoweredFile>) -> BinderBundle,
    ) -> SemanticLookup {
        if let Some(summary) = self.resident_slot(file).and_then(|slot| slot.summary()) {
            self.counters.binder_hits.fetch_add(1, Ordering::Relaxed);
            return SemanticLookup {
                summary,
                lowered: lowered.source,
                binder: ProvidedFrom::Resident,
            };
        }
        self.counters.private_builds.fetch_add(1, Ordering::Relaxed);
        let binder = Arc::new(build_binder(&lowered.value));
        SemanticLookup {
            summary: Arc::new(SemanticSummary::new(lowered.value, binder)),
            lowered: lowered.source,
            binder: ProvidedFrom::Private,
        }
    }

    /// Full lexical tokens for navigation, shared while this parse remains
    /// resident and charged to the same budget as its semantic summary.
    ///
    /// These remain distinct from [`surface_tokens`](Self::surface_tokens):
    /// the declaration surface splits compound `>` tokens, while navigation's
    /// grammar and matching rules require the lexer's original token stream.
    pub(crate) fn navigation_tokens(
        &self,
        file: &Arc<ParsedFile>,
        cancelled: bool,
        build: impl FnOnce() -> Arc<[crate::syntax::Token]>,
    ) -> Arc<[crate::syntax::Token]> {
        if cancelled {
            return self
                .resident_slot(file)
                .and_then(|slot| slot.navigation_tokens.get().cloned())
                .unwrap_or_else(build);
        }
        let slot = self.slot_for(file);
        let mut built = false;
        let tokens = Arc::clone(slot.navigation_tokens.get_or_init(|| {
            built = true;
            build()
        }));
        if built {
            self.republish(file, &slot);
        }
        #[cfg(debug_assertions)]
        super::member_candidates::record_request_navigation_tokens(built);
        tokens
    }

    /// Split type tokens for the declaration surface, shared while this parse
    /// remains resident and charged to the same budget as its semantic summary.
    pub(crate) fn surface_tokens(
        &self,
        file: &Arc<ParsedFile>,
        cancelled: bool,
        build: impl FnOnce() -> Arc<[crate::syntax::Token]>,
    ) -> Arc<[crate::syntax::Token]> {
        if cancelled {
            return self
                .resident_slot(file)
                .and_then(|slot| slot.surface_tokens.get().cloned())
                .unwrap_or_else(build);
        }
        let slot = self.slot_for(file);
        let mut built = false;
        let tokens = Arc::clone(slot.surface_tokens.get_or_init(|| {
            built = true;
            build()
        }));
        if built {
            self.republish(file, &slot);
        }
        #[cfg(debug_assertions)]
        super::member_candidates::record_request_surface_tokens(built);
        tokens
    }

    /// The lowered body map of `file`, built by `build_body` on a miss over the
    /// lowering stage the cache already owns.
    ///
    /// The body map is the third stage of the same per-parse entry: it shares
    /// the key, the identity proof, the single flight, the cancellation rule
    /// and the byte budget with the lowering and the binder, so a new snapshot
    /// of unchanged inputs is a body hit and a body edit is one rebuilt map —
    /// never a second cache with its own invalidation rules.
    ///
    /// Since slice 1 the builder is also handed the **previous
    /// generation** of the same path's body map ([`ReuseSource`]) when one is
    /// retained: the builder may then clone the unchanged per-owner HIR from
    /// that map, rebasing it to this generation's ranges. The reuse source is
    /// never handed out as an answer, and a cancelled ask never sees it (a
    /// private build is a cold build).
    ///
    /// The dispositions are the same four as [`lowering`](Self::lowering):
    /// `Resident` and `Joined` did not run the builder, `Built` and `Private`
    /// did. A caller maps the first two to a query hit and the last two to an
    /// execution at its own boundary.
    pub fn body(
        &self,
        file: &Arc<ParsedFile>,
        cancel: Option<&CancelToken>,
        build_lowering: impl FnOnce() -> Arc<LoweredFile>,
        build_body: impl FnOnce(
            &Arc<LoweredFile>,
            Option<&ReuseSource>,
        ) -> (Arc<BodyMap>, OwnerHirReport),
    ) -> BodyLookup {
        self.body_with_slot(file, cancel, build_lowering, build_body)
            .0
    }

    /// [`body`](Self::body), also returning the slot the map belongs to.
    ///
    /// The slot is `Some` exactly when the body map is shared: a cached or
    /// joined value, or one this call built and published. It is `None` when
    /// the request was already cancelled and the map was built outside the
    /// cache; a later type-stage result must not be filed in a slot the
    /// cancelled request does not own.
    fn body_with_slot(
        &self,
        file: &Arc<ParsedFile>,
        cancel: Option<&CancelToken>,
        build_lowering: impl FnOnce() -> Arc<LoweredFile>,
        build_body: impl FnOnce(
            &Arc<LoweredFile>,
            Option<&ReuseSource>,
        ) -> (Arc<BodyMap>, OwnerHirReport),
    ) -> (BodyLookup, Option<Arc<Slot>>) {
        let (lowered, slot) = self.lowering_with_slot(file, cancel, build_lowering);
        let Some(slot) = slot else {
            return (self.private_body(file, lowered, build_body), None);
        };
        if let Some(body) = slot.body.get() {
            self.counters.body_hits.fetch_add(1, Ordering::Relaxed);
            return (
                BodyLookup {
                    body: body.clone(),
                    lowered: lowered.source,
                    body_source: ProvidedFrom::Resident,
                },
                Some(slot),
            );
        }
        if cancel.is_some_and(CancelToken::is_cancelled) {
            self.counters.private_builds.fetch_add(1, Ordering::Relaxed);
            return (
                BodyLookup {
                    body: build_body(&lowered.value, None).0,
                    lowered: lowered.source,
                    body_source: ProvidedFrom::Private,
                },
                None,
            );
        }
        // Only a build that actually runs (not a joined flight) may use a reuse
        // source and seed the next one; a joined ask receives the builder's map
        // and must not double-account or re-seed.
        let reuse = self.reuse_source(file);
        let mut owner_report = OwnerHirReport::default();
        let mut built = false;
        let body = slot
            .body
            .get_or_init(|| {
                built = true;
                let (body, report) = build_body(&lowered.value, reuse.as_ref().map(Arc::as_ref));
                owner_report = report;
                body
            })
            .clone();
        // A body map changes what the entry holds, so its charge is republished
        // (and the budget re-enforced) before the value is handed out.
        self.republish(file, &slot);
        if built {
            self.counters.body_builds.fetch_add(1, Ordering::Relaxed);
            self.note_owner_hir(owner_report);
            self.publish_reuse(file, &slot, &body);
        } else {
            self.counters.body_joined.fetch_add(1, Ordering::Relaxed);
        }
        (
            BodyLookup {
                body,
                lowered: lowered.source,
                body_source: if built {
                    ProvidedFrom::Built
                } else {
                    ProvidedFrom::Joined
                },
            },
            Some(slot),
        )
    }

    /// The type-stage diagnostics of `file`, over its shared body map.
    ///
    /// # What may be cached
    ///
    /// `build_diagnostics` returns `(diagnostics, cacheable)`. It must pass
    /// `false` when the stage asked the imported-qualified-member resolver or
    /// the project augmentation source: those answers depend on inputs this
    /// per-parse slot does not key, so an entry for them would be stale after an
    /// unrelated file, SDK or project change. With `true` the stage proved its
    /// answer is a function of this parse alone, and the entry is stored in the
    /// same slot, budget and eviction path as the lowering, binder and body.
    ///
    /// A cacheable hit is a type-stage hit, not an `Inference` hit: the stage
    /// (and the per-def inference it subsumes) did not run, so inventing an
    /// `Inference` hit would claim a query nobody asked. `SemanticCacheStats`
    /// reports the stage's own hits/builds/uncacheable dispositions and the
    /// retained bytes.
    pub fn type_diagnostics(
        &self,
        file: &Arc<ParsedFile>,
        cancel: Option<&CancelToken>,
        build_lowering: impl FnOnce() -> Arc<LoweredFile>,
        build_body: impl FnOnce(
            &Arc<LoweredFile>,
            Option<&ReuseSource>,
        ) -> (Arc<BodyMap>, OwnerHirReport),
        build_diagnostics: impl FnOnce(&Arc<BodyMap>) -> (Vec<Diagnostic>, bool),
    ) -> TypeDiagnosticsLookup {
        let (body, slot) = self.body_with_slot(file, cancel, build_lowering, build_body);
        let Some(slot) = slot else {
            self.counters
                .type_diagnostics_builds
                .fetch_add(1, Ordering::Relaxed);
            let (diagnostics, _) = build_diagnostics(&body.body);
            return TypeDiagnosticsLookup {
                body: body.body,
                diagnostics: diagnostics.into(),
                lowered: body.lowered,
                body_source: body.body_source,
            };
        };
        // One type-stage build per file at a time. A cacheable answer is
        // therefore built once for racing first asks; an uncacheable file still
        // recomputes per ask, but the builds do not overlap.
        let _build = slot
            .type_diagnostics_build
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match slot.type_diagnostics.get() {
            Some(CachedDiagnostics::Ready { diagnostics, .. }) => {
                self.counters
                    .type_diagnostics_hits
                    .fetch_add(1, Ordering::Relaxed);
                return TypeDiagnosticsLookup {
                    body: body.body,
                    diagnostics: diagnostics.clone(),
                    lowered: body.lowered,
                    body_source: body.body_source,
                };
            }
            Some(CachedDiagnostics::Uncacheable) => {
                self.counters
                    .type_diagnostics_builds
                    .fetch_add(1, Ordering::Relaxed);
                self.counters
                    .type_diagnostics_uncacheable
                    .fetch_add(1, Ordering::Relaxed);
                let (diagnostics, _) = build_diagnostics(&body.body);
                return TypeDiagnosticsLookup {
                    body: body.body,
                    diagnostics: diagnostics.into(),
                    lowered: body.lowered,
                    body_source: body.body_source,
                };
            }
            None => {}
        }
        if cancel.is_some_and(CancelToken::is_cancelled) {
            // The request is already cancelled: compute outside the cache and
            // publish nothing. The body itself was built privately above too.
            self.counters
                .type_diagnostics_builds
                .fetch_add(1, Ordering::Relaxed);
            let (diagnostics, _) = build_diagnostics(&body.body);
            return TypeDiagnosticsLookup {
                body: body.body,
                diagnostics: diagnostics.into(),
                lowered: body.lowered,
                body_source: body.body_source,
            };
        }
        let (diagnostics, cacheable) = build_diagnostics(&body.body);
        self.counters
            .type_diagnostics_builds
            .fetch_add(1, Ordering::Relaxed);
        let diagnostics: Arc<[Diagnostic]> = diagnostics.into();
        if cacheable {
            let entry = CachedDiagnostics::Ready {
                bytes: diagnostics_bytes(&diagnostics),
                diagnostics: diagnostics.clone(),
            };
            // A racing build may have published first. Its value answers the
            // same parse with the same dispositions, so either is correct; the
            // slot keeps the first and the charge is published once.
            if slot.type_diagnostics.set(entry).is_ok() {
                self.republish(file, &slot);
            }
        } else {
            self.counters
                .type_diagnostics_uncacheable
                .fetch_add(1, Ordering::Relaxed);
            let _ = slot.type_diagnostics.set(CachedDiagnostics::Uncacheable);
        }
        TypeDiagnosticsLookup {
            body: body.body,
            diagnostics,
            lowered: body.lowered,
            body_source: body.body_source,
        }
    }

    /// The body map for a request whose token is already cancelled: a map
    /// another thread has already published for this parse may answer instead
    /// (a read-only peek, the same rule as [`private_lowering`](Self::private_lowering));
    /// otherwise the map is built outside the cache.
    fn private_body(
        &self,
        file: &Arc<ParsedFile>,
        lowered: Provided<Arc<LoweredFile>>,
        build_body: impl FnOnce(
            &Arc<LoweredFile>,
            Option<&ReuseSource>,
        ) -> (Arc<BodyMap>, OwnerHirReport),
    ) -> BodyLookup {
        if let Some(body) = self
            .resident_slot(file)
            .and_then(|slot| slot.body.get().cloned())
        {
            self.counters.body_hits.fetch_add(1, Ordering::Relaxed);
            return BodyLookup {
                body,
                lowered: lowered.source,
                body_source: ProvidedFrom::Resident,
            };
        }
        self.counters.private_builds.fetch_add(1, Ordering::Relaxed);
        BodyLookup {
            // A cancelled request takes no reuse source: a private build is a
            // cold build, so cancellation cannot change an answer or seed the
            // predecessor store.
            body: build_body(&lowered.value, None).0,
            lowered: lowered.source,
            body_source: ProvidedFrom::Private,
        }
    }

    /// Seed an entry without running a builder, for the tests and the memory
    /// baseline: the value is charged and evictable exactly like a built one.
    pub fn insert(
        &self,
        file: &Arc<ParsedFile>,
        lowered: Arc<LoweredFile>,
        binder: Option<Arc<BinderBundle>>,
    ) {
        let slot = self.slot_for(file);
        let _ = slot.lowered.set(lowered);
        if let Some(binder) = binder {
            let _ = slot.binder.set(binder);
        }
        self.republish(file, &slot);
    }

    /// The resident slot for `file` when it matches **this parse allocation**,
    /// read without creating, charging, ticking or evicting anything.
    ///
    /// This is a cancelled ask's whole view of the cache. It may use a value
    /// already published for the same parse, but it is not a participant: it
    /// takes no reservation and changes no state, so it cannot remove, replace
    /// or evict another consumer's slot.
    fn resident_slot(&self, file: &Arc<ParsedFile>) -> Option<Arc<Slot>> {
        let state = self.lock();
        let entry = state.entries.get(&file.key)?;
        Arc::ptr_eq(&entry.slot.parse, &file.output).then(|| entry.slot.clone())
    }

    /// The slot for `file`, creating and filing one on a miss.
    ///
    /// **Only a live ask may call this.** The call becomes the reservation's
    /// owner; a cancelled ask never takes one (see
    /// [`private_lowering`](Self::private_lowering)), which is why this cache
    /// needs no withdrawal path for a cancelled ask.
    ///
    /// The accounting walk runs **outside** the state lock (the cheap map
    /// probe decides whether it is needed at all), and the insert is
    /// double-checked under the lock so a racing thread's slot wins.
    fn slot_for(&self, file: &Arc<ParsedFile>) -> Arc<Slot> {
        if self.budget_bytes == 0 {
            return Arc::new(Slot::new(file, 0));
        }
        let key = &file.key;
        {
            let mut state = self.lock();
            state.clock += 1;
            let used = state.clock;
            if let Some(entry) = state.entries.get_mut(key)
                && Arc::ptr_eq(&entry.slot.parse, &file.output)
            {
                entry.used = used;
                return entry.slot.clone();
            }
            // A key that names a **different** allocation is a re-parse of the
            // same inputs (the parse cache evicted the entry). The old slot is
            // replaced: it can no longer answer for this generation.
            if let Some(previous) = state.entries.remove(key) {
                state.bytes -= previous.bytes;
                state.pinned_bytes -= previous.slot.pinned_parse_bytes;
                state.body_bytes -= previous.body_bytes;
                state.diagnostics_bytes -= previous.diagnostics_bytes;
                let path = path_key(&key.path);
                self.handoff_body_charge(&mut state, &path, &previous);
            }
        }
        let pinned = pinned_parse_bytes(&file.output);
        let candidate = Arc::new(Slot::new(file, pinned));
        let mut state = self.lock();
        state.clock += 1;
        let used = state.clock;
        if let Some(entry) = state.entries.get_mut(key)
            && Arc::ptr_eq(&entry.slot.parse, &file.output)
        {
            entry.used = used;
            return entry.slot.clone();
        }
        // Whoever won the race between the two locked sections may have filed a
        // slot for this key — necessarily for a **different** allocation, since
        // an equal one returned above. Replacing it must refund its charge
        // exactly as the first section does, or the entry's bytes would be
        // counted twice for as long as it lives. (This is the interleaving the
        // key's identity re-check exists for; `tests/database/semantic_reuse.rs` races
        // two allocations of one key to pin it.)
        if let Some(previous) = state.entries.remove(key) {
            state.bytes -= previous.bytes;
            state.pinned_bytes -= previous.slot.pinned_parse_bytes;
            state.body_bytes -= previous.body_bytes;
            state.diagnostics_bytes -= previous.diagnostics_bytes;
            let path = path_key(&key.path);
            self.handoff_body_charge(&mut state, &path, &previous);
        }
        let bytes = slot_bytes(&candidate, 0, 0);
        state.pinned_bytes += candidate.pinned_parse_bytes;
        state.entries.insert(
            key.clone(),
            Entry {
                slot: candidate.clone(),
                bytes,
                body_bytes: 0,
                diagnostics_bytes: 0,
                used,
            },
        );
        state.bytes += bytes;
        self.supersede(&mut state, key);
        self.enforce(&mut state);
        candidate
    }

    /// Charge what `slot` currently holds and re-enforce the budget.
    ///
    /// It walks the bundle whenever one is present, so it is O(bundle) per call
    /// rather than once per entry — the walk is what makes the charge follow
    /// what the entry actually holds. It runs on a lookup that published a
    /// binder (once per parse) and on the tests' seeding path.
    /// [`stats`](Self::stats) and the byte totals it reports are O(1); this walk
    /// is not on any read path.
    fn republish(&self, file: &Arc<ParsedFile>, slot: &Arc<Slot>) {
        if self.budget_bytes == 0 {
            return;
        }
        let body_bytes = slot.body.get().map_or(0, |body| body.accounted_bytes());
        let diagnostics_bytes = slot.diagnostics_bytes();
        let bytes = slot_bytes(slot, body_bytes, diagnostics_bytes);
        self.publish_charge(file, slot, bytes, body_bytes, diagnostics_bytes);
    }

    fn publish_charge(
        &self,
        file: &Arc<ParsedFile>,
        slot: &Arc<Slot>,
        bytes: usize,
        body_bytes: usize,
        diagnostics_bytes: usize,
    ) {
        let mut state = self.lock();
        state.clock += 1;
        let used = state.clock;
        let (previous, previous_body, previous_diagnostics) = match state.entries.get(&file.key) {
            Some(entry) if Arc::ptr_eq(&entry.slot, slot) => {
                (entry.bytes, entry.body_bytes, entry.diagnostics_bytes)
            }
            _ => return,
        };
        // Slot stages are filled once. A slower accounting walk can acquire
        // the lock after a newer walk, so an observed charge cannot shrink.
        let bytes = bytes.max(previous);
        let body_bytes = body_bytes.max(previous_body);
        let diagnostics_bytes = diagnostics_bytes.max(previous_diagnostics);
        state.bytes = state.bytes - previous + bytes;
        state.body_bytes = state.body_bytes - previous_body + body_bytes;
        state.diagnostics_bytes =
            state.diagnostics_bytes - previous_diagnostics + diagnostics_bytes;
        if let Some(entry) = state.entries.get_mut(&file.key) {
            entry.bytes = bytes;
            entry.body_bytes = body_bytes;
            entry.diagnostics_bytes = diagnostics_bytes;
            entry.used = used;
        }
        self.enforce(&mut state);
    }

    /// Drop every other generation of `key`'s path: an edit supersedes the
    /// generation it replaced instead of accumulating one pinned parse each.
    fn supersede(&self, state: &mut CacheState, key: &Arc<ParseKey>) {
        let path = path_key(&key.path);
        let previous = state.newest.insert(path.clone(), key.clone());
        if let Some(previous) = previous
            && !Arc::ptr_eq(&previous, key)
            && previous.as_ref() != key.as_ref()
            && let Some(entry) = state.entries.remove(&previous)
        {
            state.bytes -= entry.bytes;
            state.pinned_bytes -= entry.slot.pinned_parse_bytes;
            state.body_bytes -= entry.body_bytes;
            state.diagnostics_bytes -= entry.diagnostics_bytes;
            self.handoff_body_charge(state, &path, &entry);
            self.counters.superseded.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// The retained predecessor body map for `file`'s path, when one is still
    /// resident and the budget keeps it.
    ///
    /// This is read **only by a live body-build miss**, never by a resident or
    /// cancelled ask: a cancelled request takes no reuse source, so its private
    /// build is a cold build. Reading it ticks the entry's LRU use.
    fn reuse_source(&self, file: &Arc<ParsedFile>) -> Option<Arc<ReuseSource>> {
        let path = path_key(&file.key.path);
        let mut state = self.lock();
        state.clock += 1;
        let used = state.clock;
        let entry = state.reuse.get_mut(&path)?;
        entry.used = used;
        Some(Arc::new(ReuseSource {
            body: entry.body.clone(),
            text: entry.text.clone(),
        }))
    }

    /// Record one incremental body build's per-owner report.
    ///
    /// A report is only carried by a build this call ran; joined and resident
    /// asks did not attempt reuse, and a private build never sees a source.
    fn note_owner_hir(&self, report: OwnerHirReport) {
        if !report.considered {
            return;
        }
        self.counters
            .owner_hir_reuse_attempts
            .fetch_add(1, Ordering::Relaxed);
        if report.fallback {
            self.counters
                .owner_hir_fallbacks
                .fetch_add(1, Ordering::Relaxed);
        }
        self.counters
            .owner_hir_hits
            .fetch_add(report.reused, Ordering::Relaxed);
        self.counters
            .owner_hir_misses
            .fetch_add(report.rebuilt, Ordering::Relaxed);
    }

    /// Retain `body` as the next generation's per-owner reuse source.
    ///
    /// Only the live builder calls this, only for a generation whose parse is
    /// recovery-free, and only while that generation is still the resident
    /// entry: a generation the budget already evicted is not a predecessor the
    /// next edit may build on. At most one predecessor per path is retained —
    /// publishing a newer one refunds and supersedes the old — so repeated
    /// edits cannot accumulate body maps.
    fn publish_reuse(&self, file: &Arc<ParsedFile>, slot: &Arc<Slot>, body: &Arc<BodyMap>) {
        if !file.output.errors.is_empty() {
            return;
        }
        let mut state = self.lock();
        // The entry must still be the resident generation and must hold exactly
        // this body; a budget eviction in `republish` is the fail-closed case.
        let resident = state.entries.get(&file.key).is_some_and(|entry| {
            Arc::ptr_eq(&entry.slot, slot)
                && entry
                    .slot
                    .body
                    .get()
                    .is_some_and(|resident| Arc::ptr_eq(resident, body))
        });
        if !resident {
            return;
        }
        state.clock += 1;
        let used = state.clock;
        let path = path_key(&file.key.path);
        let text_bytes = slot.text.len();
        let body_bytes = body.accounted_bytes();
        // The resident slot charges the body's arenas, so the predecessor
        // charges the text only until that slot goes away (see
        // `handoff_body_charge`).
        let bytes = reuse_entry_bytes(text_bytes, body_bytes, false);
        if let Some(previous) = state.reuse.insert(
            path,
            ReuseEntry {
                body: body.clone(),
                text: slot.text.clone(),
                bytes,
                text_bytes,
                body_bytes,
                body_charged: false,
                used,
            },
        ) {
            state.bytes -= previous.bytes;
            state.reuse_bytes -= previous.bytes;
            self.counters
                .owner_hir_reuse_superseded
                .fetch_add(1, Ordering::Relaxed);
        }
        state.bytes += bytes;
        state.reuse_bytes += bytes;
        self.enforce(&mut state);
    }

    /// Hand a removed per-parse slot's body charge to the retained predecessor
    /// when the two hold the **same** `Arc<BodyMap>`.
    ///
    /// The predecessor no longer shares the arenas with a resident slot, so it
    /// must charge them; the slot that held them is already refunded by the
    /// caller. Without this handoff the body would be charged twice while both
    /// exist, or not at all after the slot is gone.
    fn handoff_body_charge(&self, state: &mut CacheState, path: &PathBuf, entry: &Entry) {
        let Some(body) = entry.slot.body.get() else {
            return;
        };
        let Some(reuse) = state.reuse.get_mut(path) else {
            return;
        };
        if reuse.body_charged || !Arc::ptr_eq(&reuse.body, body) {
            return;
        }
        let bytes = reuse_entry_bytes(reuse.text_bytes, reuse.body_bytes, true);
        state.bytes += bytes - reuse.bytes;
        state.reuse_bytes += bytes - reuse.bytes;
        reuse.bytes = bytes;
        reuse.body_charged = true;
    }

    /// Evict least-recently-used entries until the byte budget holds. Use ticks
    /// are unique under the lock, so the victim is unique.
    ///
    /// The predecessor reuse entries are pure optimization, so they are evicted
    /// before any per-parse entry: losing one costs a cold rebuild, losing a
    /// slot costs a rebuild plus a re-parse pin.
    fn enforce(&self, state: &mut CacheState) {
        let mut evicted = 0;
        let mut reuse_evicted = 0;
        while state.bytes > self.budget_bytes {
            let reuse_victim = state
                .reuse
                .iter()
                .min_by_key(|(_, entry)| entry.used)
                .map(|(path, _)| path.clone());
            if let Some(path) = reuse_victim {
                if let Some(entry) = state.reuse.remove(&path) {
                    state.bytes -= entry.bytes;
                    state.reuse_bytes -= entry.bytes;
                    reuse_evicted += 1;
                }
                continue;
            }
            let Some(victim) = state
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.used)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            if let Some(entry) = state.entries.remove(&victim) {
                state.bytes -= entry.bytes;
                state.pinned_bytes -= entry.slot.pinned_parse_bytes;
                state.body_bytes -= entry.body_bytes;
                state.diagnostics_bytes -= entry.diagnostics_bytes;
                let path = path_key(&victim.path);
                self.handoff_body_charge(state, &path, &entry);
                evicted += 1;
                // The newest index must not keep naming a key the map dropped:
                // otherwise a later re-insert of the same generation would
                // report a supersession that did not happen.
                if state.newest.get(&path) == Some(&victim) {
                    state.newest.remove(&path);
                }
            }
        }
        if evicted > 0 {
            self.counters
                .evictions
                .fetch_add(evicted, Ordering::Relaxed);
        }
        if reuse_evicted > 0 {
            self.counters
                .owner_hir_reuse_evictions
                .fetch_add(reuse_evicted, Ordering::Relaxed);
        }
    }

    /// Lock the state, recovering from a poisoned lock: the state is a plain
    /// memo of pure computations, so a panic in another thread cannot make it
    /// inconsistent, and refusing every later query because of one would turn a
    /// cache into an outage.
    fn lock(&self) -> std::sync::MutexGuard<'_, CacheState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Accounted bytes of one retained predecessor body map: the text generation
/// its ranges describe, plus the map's own arenas only when this entry (not a
/// resident slot) owns that charge.
///
/// The text is charged here even though the parse cache may pin the same
/// generation: this store can outlive the parse cache entry (that is what lets
/// it answer across a generation), so its retention must be visible in
/// `resident_bytes`. The body's arenas are shared with the publishing slot and
/// are charged by exactly one of the two (see [`ReuseEntry::body_charged`]).
fn reuse_entry_bytes(text_bytes: usize, body_bytes: usize, body_charged: bool) -> usize {
    let bytes = text_bytes + if body_charged { body_bytes } else { 0 };
    bytes + bytes / ACCOUNTING_MARGIN_DIVISOR
}

/// What one entry holds, in accounted bytes: the parse it pins, the lowering's
/// shell, and — once they exist — the binder bundle's own walk and the body
/// map's arenas, each with the documented allocator margin.
fn slot_bytes(slot: &Slot, body_bytes: usize, diagnostics_bytes: usize) -> usize {
    let mut walked =
        slot.pinned_parse_bytes + lowering_shell_bytes() + body_bytes + diagnostics_bytes;
    if let Some(binder) = slot.binder.get() {
        walked += binder_bytes(binder);
    }
    walked += surface_token_bytes(slot) + navigation_token_bytes(slot);
    walked + walked / ACCOUNTING_MARGIN_DIVISOR
}

fn surface_token_bytes(slot: &Slot) -> usize {
    slot.surface_tokens.get().map_or(0, |tokens| {
        std::mem::size_of_val(tokens.as_ref()) + 2 * std::mem::size_of::<usize>()
    })
}

fn navigation_token_bytes(slot: &Slot) -> usize {
    slot.navigation_tokens.get().map_or(0, |tokens| {
        std::mem::size_of_val(tokens.as_ref()) + 2 * std::mem::size_of::<usize>()
    })
}

/// Accounted bytes of the parse one slot pins: the key it is filed under, the
/// `Arc` header, and the parse cache's own walk over the tree and the outline.
fn pinned_parse_bytes(parse: &ParseOutput) -> usize {
    std::mem::size_of::<ParseKey>() + 2 * std::mem::size_of::<usize>() + output_bytes(parse)
}

/// The structural shell of a [`LoweredFile`]: the two `Arc`ed values, their
/// `Arc` headers and the slot itself.
///
/// The pair's own `String`s are deliberately not walked here. They are bounded
/// by the parse the entry pins — the walk covers that parse exactly — and the
/// entry only exists while the parse is pinned, so charging the shell keeps the
/// budget a bound on the pinned CST, which dominates and is what the memory
/// baseline reports beside the cache's own accounting.
fn lowering_shell_bytes() -> usize {
    std::mem::size_of::<LoweredFile>()
        + 2 * allocation(0)
        + std::mem::size_of::<crate::analysis::item_tree::ItemTree>()
        + std::mem::size_of::<crate::analysis::def_map::DefMap>()
        + std::mem::size_of::<Slot>()
}

/// Accounted bytes of one cacheable type-stage result: the diagnostic records
/// and the messages they own, plus the documented allocator margin.
fn diagnostics_bytes(diagnostics: &[Diagnostic]) -> usize {
    let mut bytes = allocation(std::mem::size_of_val(diagnostics));
    for diagnostic in diagnostics {
        bytes += allocation(diagnostic.message.capacity());
    }
    bytes + bytes / ACCOUNTING_MARGIN_DIVISOR
}

/// Accounted bytes of one binder bundle, walked on explicit stacks: `Scope` and
/// `Symbol` are both recursive, and this crate's fixtures nest them deeply.
fn binder_bytes(bundle: &BinderBundle) -> usize {
    let mut bytes = std::mem::size_of::<BinderBundle>()
        + allocation(std::mem::size_of_val(&*bundle.expression_bodies))
        + allocation(std::mem::size_of_val(&*bundle.dynamic_imports))
        + allocation(std::mem::size_of_val(&*bundle.identifier_names))
        + bundle
            .identifier_names
            .iter()
            .map(|name| allocation(name.capacity()))
            .sum::<usize>()
        + bundle.namespaces.accounted_bytes()
        + bundle.labels.accounted_bytes()
        + bundle.braces.accounted_bytes();
    for import in bundle.dynamic_imports.iter() {
        if let Some(specifier) = &import.specifier {
            bytes += allocation(specifier.text.capacity());
        }
    }
    let mut scopes: Vec<&Scope> = vec![&bundle.scope];
    let mut symbols: Vec<&Symbol> = Vec::new();
    while let Some(scope) = scopes.pop() {
        bytes += std::mem::size_of::<Scope>()
            + allocation(scope.symbols.capacity() * std::mem::size_of::<Symbol>())
            + allocation(
                scope.errors.capacity()
                    * std::mem::size_of::<crate::analysis::diagnostics::Diagnostic>(),
            )
            + allocation(scope.child_scopes.capacity() * std::mem::size_of::<Scope>());
        for error in &scope.errors {
            bytes += allocation(error.message.capacity());
        }
        symbols.extend(scope.symbols.iter());
        scopes.extend(scope.child_scopes.iter());
    }
    while let Some(symbol) = symbols.pop() {
        bytes += std::mem::size_of::<Symbol>()
            + allocation(symbol.name.capacity())
            + allocation(symbol.children.capacity() * std::mem::size_of::<Symbol>())
            + allocation(symbol.decorators.capacity() * std::mem::size_of::<String>());
        for decorator in &symbol.decorators {
            bytes += allocation(decorator.capacity());
        }
        symbols.extend(symbol.children.iter());
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::{ParseConfig, parse_with_config};
    use std::sync::Barrier;

    fn parsed(text: &str, key: ParseKey) -> Arc<ParsedFile> {
        let output = Arc::new(parse_with_config(text, key.config));
        Arc::new(ParsedFile::new(
            output,
            crate::text::FileText::from(text),
            Arc::new(key),
        ))
    }

    fn key(path: &str) -> ParseKey {
        ParseKey {
            path: PathBuf::from(path),
            input_revision: Some(1),
            file_revision: None,
            source_root: None,
            config: ParseConfig::arkts(),
        }
    }

    #[test]
    fn surface_tokens_share_one_parse_and_follow_the_semantic_budget() {
        let cache = SemanticCache::new(usize::MAX);
        let file = parsed("export const a = 1;", key("/semantic/a.ets"));
        let before = cache.slot_for(&file);
        let before_bytes = cache.resident_bytes();
        let build = || crate::syntax::lex(&file.text).tokens.into();
        let first = cache.surface_tokens(&file, false, build);
        let second = cache.surface_tokens(&file, false, || panic!("resident token hit"));
        assert!(Arc::ptr_eq(&first, &second));
        assert!(cache.resident_bytes() >= before_bytes + std::mem::size_of_val(first.as_ref()));
        assert_eq!(
            cache.resident_surface_token_bytes(),
            std::mem::size_of_val(first.as_ref()) + 2 * std::mem::size_of::<usize>()
        );
        assert!(before.surface_tokens.get().is_some());

        let replacement = parsed("export const different = 2;", key("/semantic/a.ets"));
        let rebuilt = cache.surface_tokens(&replacement, false, || {
            crate::syntax::lex(&replacement.text).tokens.into()
        });
        assert!(!Arc::ptr_eq(&first, &rebuilt));

        let zero = SemanticCache::new(0);
        let private = zero.surface_tokens(&file, false, build);
        assert_eq!(first.as_ref(), private.as_ref());
        assert_eq!(zero.resident_bytes(), 0);
        assert_eq!(zero.resident_surface_token_bytes(), 0);
        cache.clear();
        assert_eq!(cache.resident_surface_token_bytes(), 0);
    }

    #[test]
    fn navigation_tokens_share_one_parse_and_are_charged_beside_surface_tokens() {
        let cache = SemanticCache::new(usize::MAX);
        let file = parsed("export const a = Big<Small>;", key("/semantic/nav.ets"));
        let slot = cache.slot_for(&file);
        let before_bytes = cache.resident_bytes();
        let build = || crate::syntax::lex(&file.text).tokens.into();
        let first = cache.navigation_tokens(&file, false, build);
        let second =
            cache.navigation_tokens(&file, false, || panic!("resident navigation token hit"));
        assert!(Arc::ptr_eq(&first, &second));
        let navigation_bytes =
            std::mem::size_of_val(first.as_ref()) + 2 * std::mem::size_of::<usize>();
        assert!(cache.resident_bytes() >= before_bytes + navigation_bytes);
        assert!(slot.navigation_tokens.get().is_some());

        let surface = cache.surface_tokens(&file, false, || {
            crate::syntax::lex(&file.text).tokens.into()
        });
        let surface_bytes =
            std::mem::size_of_val(surface.as_ref()) + 2 * std::mem::size_of::<usize>();
        assert!(
            cache.resident_bytes() >= before_bytes + navigation_bytes + surface_bytes,
            "both token variants are charged to the same parse slot"
        );

        let zero = SemanticCache::new(0);
        let private = zero.navigation_tokens(&file, false, build);
        assert_eq!(first.as_ref(), private.as_ref());
        assert_eq!(zero.resident_bytes(), 0);
        assert!(zero.resident_slot(&file).is_none());
    }

    #[test]
    fn stale_publication_cannot_refund_resident_surface_tokens() {
        let cache = SemanticCache::new(usize::MAX);
        let file = parsed("export const a = 1;", key("/semantic/a.ets"));
        let slot = cache.slot_for(&file);
        let stale_bytes = slot_bytes(&slot, 0, 0);
        cache.surface_tokens(&file, false, || {
            crate::syntax::lex(&file.text).tokens.into()
        });
        let charged_bytes = cache.resident_bytes();
        assert!(charged_bytes > stale_bytes);

        cache.publish_charge(&file, &slot, stale_bytes, 0, 0);
        assert_eq!(cache.resident_bytes(), charged_bytes);
    }

    #[test]
    fn a_second_ask_is_a_hit_and_builds_nothing() {
        let cache = SemanticCache::new(usize::MAX);
        let file = parsed("export const a = 1;\n", key("/semantic/a.ets"));

        let first = cache.lowering(&file, None, || Arc::new(LoweredFile::lower(&file.output)));
        assert_eq!(first.source, ProvidedFrom::Built);
        let second = cache.lowering(&file, None, || panic!("a resident entry must answer"));
        assert_eq!(second.source, ProvidedFrom::Resident);
        assert!(Arc::ptr_eq(&first.value, &second.value));
        assert_eq!(cache.stats().lowering_builds, 1);
        assert_eq!(cache.stats().lowering_hits, 1);
        assert!(cache.pinned_parse_bytes() > 0);
    }

    #[test]
    fn a_zero_budget_retains_nothing_and_still_answers() {
        let cache = SemanticCache::new(0);
        let file = parsed("export const a = 1;\n", key("/semantic/b.ets"));
        let value = cache.lowering(&file, None, || Arc::new(LoweredFile::lower(&file.output)));
        assert_eq!(value.value.tree().items.len(), 1);
        assert!(cache.is_empty());
        assert_eq!(cache.resident_bytes(), 0);
        assert_eq!(cache.pinned_parse_bytes(), 0);
        assert_eq!(cache.stats().lowering_builds, 1);
    }

    #[test]
    fn an_already_cancelled_request_builds_privately_and_seeds_nothing() {
        let cache = SemanticCache::new(usize::MAX);
        let file = parsed("export const a = 1;\n", key("/semantic/c.ets"));
        let cancel = CancelToken::new();
        cancel.cancel();

        let provided = cache.lowering(&file, Some(&cancel), || {
            Arc::new(LoweredFile::lower(&file.output))
        });
        assert_eq!(provided.source, ProvidedFrom::Private);
        assert!(cache.is_empty(), "a cancelled request seeds no entry");
        assert_eq!(cache.stats().private_builds, 1);
        assert_eq!(cache.stats().lowering_builds, 0);
    }

    #[test]
    fn a_newer_generation_of_one_path_supersedes_the_older_one() {
        let cache = SemanticCache::new(usize::MAX);
        let first = parsed("export const a = 1;\n", key("/semantic/d.ets"));
        cache.lowering(&first, None, || Arc::new(LoweredFile::lower(&first.output)));

        let mut next_key = key("/semantic/d.ets");
        next_key.file_revision = Some(2);
        let second = parsed("export const a = 2;\n", next_key);
        cache.lowering(&second, None, || {
            Arc::new(LoweredFile::lower(&second.output))
        });

        assert_eq!(cache.len(), 1, "one path, one generation retained");
        assert_eq!(cache.stats().superseded, 1);
    }

    /// Two allocations for **one key** — a caller that produced the second one
    /// outside this cache, e.g. a re-parse after the parse cache evicted the
    /// first, or a test that races two allocations directly — race into the
    /// cache: one entry survives and it is charged once.
    ///
    /// The parse boundary no longer produces this shape itself (it keeps one
    /// allocation per key, ), but the identity re-check and the refund
    /// stay: any second allocation of a live key must replace the entry's value
    /// without charging both. Without the refund the surviving entry's bytes are
    /// charged twice for the rest of the cache's life, which inflates every
    /// retained-byte reading
    /// (`resident_bytes`, `pinned_parse_bytes`, `AnalysisSnapshot::lowering_stats`)
    /// and makes `enforce` evict live entries early.
    #[test]
    fn two_allocations_for_one_key_are_charged_once() {
        let source = "export const a = 1;\n";
        for round in 0..40usize {
            let cache = Arc::new(SemanticCache::new(usize::MAX));
            let first = parsed(source, key("/semantic/race.ets"));
            let second = parsed(source, key("/semantic/race.ets"));
            assert!(!Arc::ptr_eq(&first.output, &second.output));

            // One entry's charge, measured on a cache that holds exactly one of
            // the two allocations.
            let probe = SemanticCache::new(usize::MAX);
            probe.lowering(&first, None, || Arc::new(LoweredFile::lower(&first.output)));
            let one = (probe.resident_bytes(), probe.pinned_parse_bytes());

            let barrier = Arc::new(Barrier::new(2));
            let handles: Vec<_> = [first, second]
                .into_iter()
                .map(|file| {
                    let cache = Arc::clone(&cache);
                    let barrier = Arc::clone(&barrier);
                    std::thread::spawn(move || {
                        barrier.wait();
                        cache.lowering(&file, None, || Arc::new(LoweredFile::lower(&file.output)));
                    })
                })
                .collect();
            for handle in handles {
                handle.join().expect("no thread panics");
            }

            let stats = cache.stats();
            assert_eq!(
                stats.lowering_builds, 2,
                "round {round}: both allocations were lowered, so one replaced the other"
            );
            assert_eq!(cache.len(), 1, "round {round}: one key, one entry");
            assert_eq!(
                (stats.resident_bytes, stats.pinned_parse_bytes),
                one,
                "round {round}: the replaced entry was refunded, so the survivor is charged once"
            );
        }
    }

    #[test]
    fn zero_budget_never_admits_a_semantic_entry() {
        let cache = SemanticCache::new(0);
        let file = parsed("export const a = 1;\n", key("/semantic/e.ets"));
        cache.lowering(&file, None, || Arc::new(LoweredFile::lower(&file.output)));
        let stats = cache.stats();
        assert_eq!(stats.lowering_builds, 1);
        assert_eq!(stats.entries, 0);
        assert_eq!(stats.resident_bytes, 0);
        assert_eq!(stats.evictions, 0);
    }

    /// A joined ask is exactly **one** disposition: the entry was not resident
    /// when the ask arrived, the builder ran once, and the joiner is
    /// [`lowering_joined`](SemanticCacheStats::lowering_joined) — never also a
    /// resident hit, and never a second build.
    ///
    /// The join is made deterministic rather than a scheduling accident: the
    /// builder holds the slot's `OnceLock` open on a channel, so the second ask
    /// cannot be served by a published value — it either blocks on that cell and
    /// joins, or it would have to run the builder (which panics here, so a
    /// parallel build can never pass unnoticed).
    #[test]
    fn a_joined_ask_is_one_disposition_and_never_also_a_resident_hit() {
        let cache = Arc::new(SemanticCache::new(usize::MAX));
        let file = parsed("export const a = 1;\n", key("/semantic/join.ets"));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();

        let builder = {
            let cache = Arc::clone(&cache);
            let file = Arc::clone(&file);
            std::thread::spawn(move || {
                cache.lowering(&file, None, || {
                    entered_tx.send(()).expect("the test is waiting");
                    release_rx.recv().expect("the test releases the builder");
                    Arc::new(LoweredFile::lower(&file.output))
                })
            })
        };
        entered_rx.recv().expect("the builder is inside the slot");
        let joiner = {
            let cache = Arc::clone(&cache);
            let file = Arc::clone(&file);
            std::thread::spawn(move || {
                cache.lowering(&file, None, || panic!("a joiner must not build"))
            })
        };
        // The builder is still unpublished, so the second ask cannot be served
        // by a value: this wait only decides whether it is reported as the
        // joined flight under test, and the assertion below would fail loudly if
        // it had somehow built in parallel.
        std::thread::sleep(std::time::Duration::from_millis(200));
        release_tx.send(()).expect("the builder is waiting");
        let built = builder.join().expect("no thread panics");
        let joined = joiner.join().expect("no thread panics");

        assert_eq!(built.source, ProvidedFrom::Built);
        assert_eq!(joined.source, ProvidedFrom::Joined);
        assert!(
            Arc::ptr_eq(&built.value, &joined.value),
            "the joiner receives the one build's value"
        );
        let stats = cache.stats();
        assert_eq!(stats.lowering_builds, 1, "one build for two asks");
        assert_eq!(stats.lowering_joined, 1, "the joiner is a joined flight");
        assert_eq!(
            stats.lowering_hits, 0,
            "and the same ask is not also a resident hit"
        );
        assert_eq!(stats.private_builds, 0);
        assert_eq!(
            stats.lowering_builds + stats.lowering_hits + stats.lowering_joined,
            2,
            "two asks, two dispositions, each counted once"
        );

        // Only the *third* ask finds the entry published, and that one is the
        // resident hit the joiner was not.
        let resident = cache.lowering(&file, None, || panic!("the entry is resident"));
        assert_eq!(resident.source, ProvidedFrom::Resident);
        assert_eq!(cache.stats().lowering_hits, 1);
    }

    /// The probe, with the channel order the issue fixes.
    ///
    /// A is inside the slot's `OnceLock` builder and has not published, so
    /// `lowered.get()` is still `None`. B arrives with a token that was already
    /// cancelled and builds its value privately. That reservation is A's, not
    /// B's: B must not drop it. C then has to receive A's published value
    /// instead of building a second time.
    #[test]
    fn audit_cancelled_consumer_preserves_an_inflight_shared_build() {
        let cache = Arc::new(SemanticCache::new(usize::MAX));
        let file = parsed(
            "export const a = 1;\n",
            key("/semantic/cancel/inflight.ets"),
        );
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();

        let builder = {
            let cache = Arc::clone(&cache);
            let file = Arc::clone(&file);
            std::thread::spawn(move || {
                cache.lowering(&file, None, || {
                    entered_tx.send(()).expect("the test is waiting");
                    release_rx.recv().expect("the test releases the builder");
                    Arc::new(LoweredFile::lower(&file.output))
                })
            })
        };
        entered_rx.recv().expect("A is inside the slot's builder");
        assert_eq!(cache.len(), 1, "A's reservation is resident before B asks");

        let cancel = CancelToken::new();
        cancel.cancel();
        let cancelled = cache.lowering(&file, Some(&cancel), || {
            Arc::new(LoweredFile::lower(&file.output))
        });
        assert_eq!(cancelled.source, ProvidedFrom::Private);
        assert_eq!(
            cache.len(),
            1,
            "a cancelled consumer removed another request's active shared slot"
        );

        release_tx.send(()).expect("the builder is waiting");
        let built = builder.join().expect("no thread panics");
        assert_eq!(built.source, ProvidedFrom::Built);
        assert_eq!(
            built.value, cancelled.value,
            "B's private answer is the same answer A publishes"
        );

        let after = cache.lowering(&file, None, || panic!("the entry is resident"));
        assert_eq!(
            after.source,
            ProvidedFrom::Resident,
            "C must reuse A's build, not start a second one"
        );
        assert!(Arc::ptr_eq(&built.value, &after.value));
        let stats = cache.stats();
        assert_eq!(stats.lowering_builds, 1, "one shared build for A and C");
        assert_eq!(stats.lowering_joined, 0, "B did not join the shared build");
        assert_eq!(stats.private_builds, 1, "B's value was built privately");
    }

    /// The same competition one stage later: A has published the lowering and
    /// is inside the **binder** builder; a pre-cancelled B asks for the full
    /// summary. B may build its binder privately, but it may not drop A's slot
    /// (or the lowering/binder A owns), and C must hit A's published bundle.
    #[test]
    fn a_cancelled_summary_preserves_an_inflight_binder_build() {
        let cache = Arc::new(SemanticCache::new(usize::MAX));
        let file = parsed("export const a = 1;\n", key("/semantic/cancel/binder.ets"));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();

        let builder = {
            let cache = Arc::clone(&cache);
            let file = Arc::clone(&file);
            std::thread::spawn(move || {
                cache.summary(
                    &file,
                    None,
                    || Arc::new(LoweredFile::lower(&file.output)),
                    |_lowered| {
                        entered_tx.send(()).expect("the test is waiting");
                        release_rx.recv().expect("the test releases the builder");
                        empty_bundle()
                    },
                )
            })
        };
        entered_rx.recv().expect("A is inside the binder builder");
        assert_eq!(cache.len(), 1);

        let cancel = CancelToken::new();
        cancel.cancel();
        let cancelled = cache.summary(
            &file,
            Some(&cancel),
            || panic!("the lowering is resident, so it must not be built"),
            |_lowered| empty_bundle(),
        );
        assert_eq!(cancelled.lowered, ProvidedFrom::Resident);
        assert_eq!(cancelled.binder, ProvidedFrom::Private);
        assert_eq!(
            cache.len(),
            1,
            "a cancelled consumer removed the binder's shared slot"
        );
        assert_eq!(cache.stats().binder_builds, 0);

        release_tx.send(()).expect("the builder is waiting");
        let built = builder.join().expect("no thread panics");
        assert_eq!(built.lowered, ProvidedFrom::Built);
        assert_eq!(built.binder, ProvidedFrom::Built);

        let after = cache.summary(
            &file,
            None,
            || panic!("both stages are resident"),
            |_| panic!("the binder is resident"),
        );
        assert_eq!(after.lowered, ProvidedFrom::Resident);
        assert_eq!(after.binder, ProvidedFrom::Resident);
        assert!(
            Arc::ptr_eq(&built.summary, &after.summary),
            "C receives A's published bundle"
        );
        assert_eq!(cache.stats().binder_builds, 1, "one shared binder build");
    }

    /// A cancelled ask is not a participant: it may read a published value but
    /// it must not reserve. A reservation would charge the budget and can evict
    /// a resident entry for a **different** key before the reservation is
    /// withdrawn.
    #[test]
    fn a_cancelled_ask_does_not_evict_a_resident_entry() {
        let small = parsed("export const a = 1;\n", key("/semantic/cancel/small.ets"));
        let text: String = (0..256)
            .map(|index| format!("export const a{index} = {index};\n"))
            .collect();
        let large = parsed(&text, key("/semantic/cancel/large.ets"));

        let bytes = |file: &Arc<ParsedFile>| {
            let probe = SemanticCache::new(usize::MAX);
            probe.lowering(file, None, || Arc::new(LoweredFile::lower(&file.output)));
            probe.resident_bytes()
        };
        let small_bytes = bytes(&small);
        let large_bytes = bytes(&large);
        assert!(
            large_bytes > small_bytes,
            "the probe needs the cancelled ask's slot to exceed the budget"
        );

        let cache = SemanticCache::new(small_bytes);
        cache.lowering(&small, None, || Arc::new(LoweredFile::lower(&small.output)));
        assert_eq!(cache.len(), 1);

        let cancel = CancelToken::new();
        cancel.cancel();
        let provided = cache.lowering(&large, Some(&cancel), || {
            Arc::new(LoweredFile::lower(&large.output))
        });
        assert_eq!(provided.source, ProvidedFrom::Private);
        assert_eq!(
            cache.len(),
            1,
            "a cancelled ask for another key evicted the resident entry"
        );
        assert_eq!(cache.stats().evictions, 0);
        let hit = cache.lowering(&small, None, || panic!("the entry is resident"));
        assert_eq!(hit.source, ProvidedFrom::Resident);
    }

    /// The same non-participation applied to a **newer generation** of one
    /// path: a cancelled ask has nothing to publish, so it must not supersede
    /// the generation that is already resident.
    #[test]
    fn a_cancelled_generation_does_not_supersede_a_resident_generation() {
        let cache = SemanticCache::new(usize::MAX);
        let resident = parsed("export const a = 1;\n", key("/semantic/cancel/gen.ets"));
        cache.lowering(&resident, None, || {
            Arc::new(LoweredFile::lower(&resident.output))
        });
        assert_eq!(cache.len(), 1);

        let mut next_key = key("/semantic/cancel/gen.ets");
        next_key.file_revision = Some(2);
        let next = parsed("export const a = 2;\n", next_key);
        let cancel = CancelToken::new();
        cancel.cancel();
        let provided = cache.lowering(&next, Some(&cancel), || {
            Arc::new(LoweredFile::lower(&next.output))
        });
        assert_eq!(provided.source, ProvidedFrom::Private);
        assert_eq!(
            cache.len(),
            1,
            "a cancelled generation superseded the resident one"
        );
        assert_eq!(cache.stats().superseded, 0);
        let hit = cache.lowering(&resident, None, || panic!("the entry is resident"));
        assert_eq!(hit.source, ProvidedFrom::Resident);
    }

    /// A zero budget retains nothing; a cancelled ask must not even charge the
    /// transient reservation the old path charged (which evicted on insert).
    #[test]
    fn a_cancelled_ask_leaves_a_zero_budget_cache_untouched() {
        let cache = SemanticCache::new(0);
        let file = parsed("export const a = 1;\n", key("/semantic/cancel/zero.ets"));
        let cancel = CancelToken::new();
        cancel.cancel();
        let provided = cache.lowering(&file, Some(&cancel), || {
            Arc::new(LoweredFile::lower(&file.output))
        });
        assert_eq!(provided.source, ProvidedFrom::Private);
        assert!(cache.is_empty());
        assert_eq!(cache.resident_bytes(), 0);
        assert_eq!(cache.pinned_parse_bytes(), 0);
        let stats = cache.stats();
        assert_eq!(stats.evictions, 0, "a cancelled ask evicted a slot");
        assert_eq!(stats.lowering_builds, 0);
        assert_eq!(stats.private_builds, 1);
    }

    /// The read side is unchanged: a cancelled ask that finds the value already
    /// resident is still a resident hit, and the hit is not re-counted as a
    /// private build.
    #[test]
    fn a_cancelled_ask_still_uses_a_resident_entry() {
        let cache = SemanticCache::new(usize::MAX);
        let file = parsed("export const a = 1;\n", key("/semantic/cancel/hit.ets"));
        let built = Arc::new(LoweredFile::lower(&file.output));
        // Seed both stages without running a builder, so the only counters this
        // test reads are the cancelled asks' own.
        cache.insert(&file, built.clone(), Some(Arc::new(empty_bundle())));

        let cancel = CancelToken::new();
        cancel.cancel();
        let hit = cache.lowering(&file, Some(&cancel), || {
            panic!("a resident entry must answer")
        });
        assert_eq!(hit.source, ProvidedFrom::Resident);
        assert!(Arc::ptr_eq(&built, &hit.value));

        let summary_hit = cache.summary(
            &file,
            Some(&cancel),
            || panic!("both stages are resident"),
            |_| panic!("both stages are resident"),
        );
        assert_eq!(summary_hit.lowered, ProvidedFrom::Resident);
        assert_eq!(summary_hit.binder, ProvidedFrom::Resident);
        assert!(Arc::ptr_eq(summary_hit.summary.lowered(), &built));

        let stats = cache.stats();
        assert_eq!(
            stats.lowering_hits, 2,
            "the lowering ask and the summary's lowering stage"
        );
        assert_eq!(stats.binder_hits, 1);
        assert_eq!(stats.private_builds, 0, "a hit is not a private build");
        assert_eq!(stats.lowering_builds + stats.binder_builds, 0);
    }

    /// A pre-cancelled summary on a cold key publishes nothing: both stages are
    /// private, the cache stays empty and uncharged, and the next live ask
    /// builds both exactly once.
    #[test]
    fn a_cancelled_summary_seeds_nothing() {
        let cache = SemanticCache::new(usize::MAX);
        let file = parsed("export const a = 1;\n", key("/semantic/cancel/seed.ets"));
        let cancel = CancelToken::new();
        cancel.cancel();
        let lookup = cache.summary(
            &file,
            Some(&cancel),
            || Arc::new(LoweredFile::lower(&file.output)),
            |_| empty_bundle(),
        );
        assert_eq!(lookup.lowered, ProvidedFrom::Private);
        assert_eq!(lookup.binder, ProvidedFrom::Private);
        assert!(cache.is_empty(), "a cancelled summary seeds no entry");
        assert_eq!(cache.resident_bytes(), 0);
        assert_eq!(cache.pinned_parse_bytes(), 0);
        let stats = cache.stats();
        assert_eq!(stats.private_builds, 2, "one private build per stage");
        assert_eq!(stats.lowering_builds + stats.binder_builds, 0);
        assert_eq!(stats.lowering_hits + stats.binder_hits, 0);

        let live = cache.summary(
            &file,
            None,
            || Arc::new(LoweredFile::lower(&file.output)),
            |_| empty_bundle(),
        );
        assert_eq!(live.lowered, ProvidedFrom::Built);
        assert_eq!(live.binder, ProvidedFrom::Built);
        assert_eq!(cache.len(), 1);
    }

    /// A **panicking** builder leaves the stage's cell uninitialized: the ask
    /// unwinds, nothing is published, and the next ask retries on the same
    /// cache instead of hanging or being answered by a half-built slot. No
    /// lock is held across a builder, so a panic cannot poison the cache.
    #[test]
    fn a_panicking_builder_leaves_the_slot_retryable() {
        let cache = Arc::new(SemanticCache::new(usize::MAX));
        let file = parsed("export const a = 1;\n", key("/semantic/cancel/panic.ets"));
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            cache.lowering(&file, None, || panic!("the builder unwinds"));
        }));
        assert!(panicked.is_err(), "the builder's panic reaches the caller");
        assert_eq!(cache.len(), 1, "the slot is filed but uninitialized");
        assert_eq!(cache.stats().lowering_builds, 0);

        let retried = cache.lowering(&file, None, || Arc::new(LoweredFile::lower(&file.output)));
        assert_eq!(retried.source, ProvidedFrom::Built);
        let hit = cache.lowering(&file, None, || panic!("the entry is resident"));
        assert_eq!(hit.source, ProvidedFrom::Resident);
        assert!(Arc::ptr_eq(&retried.value, &hit.value));
        assert_eq!(cache.stats().lowering_builds, 1);
    }

    /// The suite's minimal binder: this module's binder stage only stores it,
    /// so an empty but structurally valid bundle is enough to drive the stage.
    fn empty_bundle() -> BinderBundle {
        BinderBundle {
            scope: Arc::new(Scope {
                kind: crate::analysis::scope::ScopeKind::Module,
                range: crate::text::TextRange::default(),
                body_range: None,
                signature: None,
                symbols: Vec::new(),
                errors: Vec::new(),
                child_scopes: Vec::new(),
                owner: None,
            }),
            may_contribute_globals: false,
            identifier_names: Arc::from(Vec::new()),
            expression_bodies: Arc::from(Vec::new()),
            namespaces: Arc::new(NamespaceIndex::default()),
            labels: Arc::new(LabelIndex::default()),
            braces: Arc::new(BraceContextIndex::default()),
            dynamic_imports: Arc::from(Vec::new()),
        }
    }
}
