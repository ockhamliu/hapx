//! The versioned, structured memory-statistics contract.
//!
//! Everything a consumer may rely on is here: the [`RuntimeStats`] envelope,
//! the [`Metric`] envelope each field uses, and the [`Level`] a snapshot was
//! taken at. The payload is JSON, [`SCHEMA_VERSION`] names the document shape,
//! and [`RuntimeStats::to_json`] is the one production serializer.
//!
//! # One envelope per field, never a bare number
//!
//! A metric is not a number. The same field can be *measured*, *estimated*, or
//! *not obtainable at all* — a platform whose `/proc` is absent, a level that
//! did not read it, or a quantity the owning module does not define. A bare
//! `0` cannot say any of that, and a consumer that reads one cannot tell "the
//! process holds no parse cache bytes" from "nobody looked". So every field is
//! a [`Metric`]: an `availability` discriminator, `value` **or** `reason`, and
//! the five facts that make the number usable —
//!
//! * [`Metric::unit`] — `count` or `bytes`;
//! * [`Metric::quantity`] — `measured` (an observed value: a length, a
//!   counter, an OS/allocator reading) or `estimated` (a structural walk with a
//!   documented margin, such as the parse cache's accounted bytes);
//! * [`Metric::source`] — the exact field, method or system call it came from;
//! * [`Metric::scope`] — the population it describes, so "process RSS" and
//!   "resident parse entries" are never added together by mistake;
//! * [`Metric::cost`] — what reading it costs, so a consumer can bound how
//!   often it may look.
//!
//! # Levels are read costs, not verbosity
//!
//! [`Level::Off`] reads nothing. [`Level::Basic`] reads only what an owner
//! already accounts for in O(1) (plus one RSS system call), [`Level::Detailed`]
//! adds fields whose read is O(entries) under an owner's existing lock or one
//! allocator call, and [`Level::Deep`] adds the explicit whole-collection reads
//! that only an on-demand snapshot performs. A field a level did not read is
//! reported `unavailable` with the level named in the reason — never omitted,
//! so the document shape is identical at every level.
//!
//! # Consistency
//!
//! A snapshot is a sequence of independent atomic reads, **not** one
//! transaction: the parse cache is read under its own lock, the request counters
//! are read as separate atomics, and the RSS reading happens at its own instant.
//! [`Consistency::atomicity`] says exactly that, [`Consistency::producers`] names
//! each producer and the revision it was read at, and nothing here claims the
//! fields describe one instant. A producer that is itself revision-keyed (the
//! host's inputs) carries that revision in [`RuntimeStats::revision`].

use std::borrow::Cow;

use serde::{Deserialize, Serialize};

use crate::text::OwnedReason;

/// The document shape of [`RuntimeStats`].
///
/// A consumer switches on this before it reads fields: a field may be added
/// within a version (consumers must ignore unknown fields), and any change that
/// moves, retypes or re-scopes an existing field is a new version.
pub const SCHEMA_VERSION: u32 = 1;

/// How much a memory-statistics snapshot reads.
///
/// Ordered by read cost, `Off < Basic < Detailed < Deep`. The level is chosen at
/// session start (`hapx serve lsp --experimental --memory-stats=<level>`) and is
/// carried in every document; [`Level::Deep`] is never a session default and is
/// only produced by an explicit one-shot request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    /// Nothing is collected. No worker, timer, queue or sink exists.
    Off,
    /// Owner-accounted O(1) reads plus one RSS system call.
    Basic,
    /// [`Level::Basic`] plus O(entries) segment reads and the allocator's own
    /// statistics.
    Detailed,
    /// [`Level::Detailed`] plus the explicit whole-collection reads an on-demand
    /// snapshot performs. Never periodic.
    Deep,
}

impl Level {
    /// The command-line spelling, as `--memory-stats=<name>` accepts it.
    pub const NAMES: &'static [&'static str] = &["off", "basic", "detailed"];

    /// Parse the command-line spelling. `deep` is deliberately **not**
    /// accepted here: it is an on-demand request level, not a session mode.
    pub fn parse_session(value: &str) -> Result<Level, String> {
        match value {
            "off" => Ok(Level::Off),
            "basic" => Ok(Level::Basic),
            "detailed" => Ok(Level::Detailed),
            other => Err(format!(
                "unknown memory-stats level {other:?}; expected one of {} (deep snapshots are requested explicitly, not enabled at startup)",
                Level::NAMES.join(", ")
            )),
        }
    }

    /// Parse the spelling an explicit `arkts/runtimeStats` request may name.
    ///
    /// Unlike [`parse_session`](Self::parse_session), this accepts `deep`: the
    /// deep level is exactly what an on-demand request is for, and it is still
    /// never a session mode.
    pub fn parse_request(value: &str) -> Result<Level, String> {
        if value == "deep" {
            return Ok(Level::Deep);
        }
        Level::parse_session(value)
    }

    /// The stable spelling used in documents and diagnostics.
    pub const fn name(self) -> &'static str {
        match self {
            Level::Off => "off",
            Level::Basic => "basic",
            Level::Detailed => "detailed",
            Level::Deep => "deep",
        }
    }

    /// Whether this level reads anything at all.
    pub const fn is_enabled(self) -> bool {
        !matches!(self, Level::Off)
    }
}

/// The unit of a [`Metric`] value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Unit {
    /// A number of objects (files, entries, requests).
    Count,
    /// A number of bytes.
    Bytes,
}

/// Whether a value was observed or derived by a documented estimate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Quantity {
    /// Read from an owner's own state, a counter, or an OS/allocator API.
    Measured,
    /// Produced by a structural walk with a recorded margin (see the parse
    /// cache's accounting), never by an allocator.
    Estimated,
}

/// What reading a metric costs, in the coarsest honest terms.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cost {
    /// A field read or an atomic load: constant time.
    Constant,
    /// A read that visits every entry of one owned collection, under that
    /// collection's existing lock, with no allocation.
    Entries,
    /// One system call (`proc_pidinfo`, a `/proc` read).
    Syscall,
    /// One allocator call (`malloc_zone_statistics`, `mallinfo2`).
    Allocator,
    /// A read that walks the whole collection (only [`Level::Deep`] does this).
    Collection,
}

/// Whether a metric has a value or a reason it does not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Availability {
    /// [`Metric::value`] is `Some`, [`Metric::reason`] is `None`.
    Measured,
    /// [`Metric::value`] is `None`, [`Metric::reason`] is `Some`.
    Unavailable,
}

/// One field of the contract: a value **or** a reason, plus how to read it.
///
/// Construct one through [`Metric::measured`] or [`Metric::unavailable`]; the
/// constructors keep the `availability`/`value`/`reason` triple consistent, and
/// [`Metric::is_consistent`] restates that invariant for tests and consumers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Metric {
    /// `measured` or `unavailable`.
    pub availability: Availability,
    /// The value, present exactly when `availability == measured`.
    pub value: Option<u64>,
    /// Why there is no value, present exactly when `availability ==
    /// unavailable`. Never a stand-in for a zero.
    pub reason: Option<String>,
    /// The unit of [`Metric::value`].
    pub unit: Unit,
    /// Measured or estimated.
    pub quantity: Quantity,
    /// The owning field, method or system call the value came from.
    ///
    /// A [`Cow`] rather than a `String` because every production source is a
    /// `&'static str`: a measured metric must not allocate to describe itself,
    /// which is what keeps a snapshot's cost in the reads rather than in the
    /// reporting. A deserialized metric owns its strings, as it must.
    pub source: Cow<'static, str>,
    /// The population the value describes.
    pub scope: Cow<'static, str>,
    /// What reading it costs.
    pub cost: Cost,
}

impl Metric {
    /// A value read from `source`, describing `scope`.
    ///
    /// A `usize` wider than `u64` (a 128-bit platform) saturates rather than
    /// wrapping; no supported target reaches that, and a wrap would be a lie.
    pub fn measured(
        value: usize,
        unit: Unit,
        quantity: Quantity,
        source: &'static str,
        scope: &'static str,
        cost: Cost,
    ) -> Metric {
        Metric {
            availability: Availability::Measured,
            value: Some(u64::try_from(value).unwrap_or(u64::MAX)),
            reason: None,
            unit,
            quantity,
            source: Cow::Borrowed(source),
            scope: Cow::Borrowed(scope),
            cost,
        }
    }

    /// A value that could not be read, with `reason` saying why.
    ///
    /// `unit`, `source`, `scope` and `cost` still describe the field: the
    /// reason is about availability, not about the field's meaning.
    pub fn unavailable(
        reason: impl Into<String>,
        unit: Unit,
        source: &'static str,
        scope: &'static str,
        cost: Cost,
    ) -> Metric {
        Metric {
            availability: Availability::Unavailable,
            value: None,
            reason: Some(reason.into()),
            unit,
            quantity: Quantity::Measured,
            source: Cow::Borrowed(source),
            scope: Cow::Borrowed(scope),
            cost,
        }
    }

    /// Whether the `availability`/`value`/`reason` triple is self-consistent.
    pub fn is_consistent(&self) -> bool {
        match self.availability {
            Availability::Measured => self.value.is_some() && self.reason.is_none(),
            Availability::Unavailable => self.value.is_none() && self.reason.is_some(),
        }
    }

    /// The value, when there is one.
    pub fn value(&self) -> Option<u64> {
        self.value
    }
}

/// The reason a level-gated field was not read.
pub(crate) fn not_read_at_level(level: Level, needed: Level) -> String {
    format!(
        "not read at memory-stats level `{}`; a snapshot at `{}` or deeper performs that read",
        level.name(),
        needed.name()
    )
}

/// How the fields of one snapshot relate in time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Consistency {
    /// Always `per_producer_atomic_sequence`: each producer's read is atomic on
    /// its own, the sequence is not one transaction.
    pub atomicity: String,
    /// A sentence a consumer can quote instead of inferring a guarantee.
    pub note: String,
    /// The producers read, each with the revision its read was keyed to.
    pub producers: Vec<ProducerRead>,
}

/// One producer's participation in a snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProducerRead {
    /// The module and accessor, e.g. `analysis::query::ParseCache::stats`.
    pub producer: String,
    /// The revision the read was keyed to, when the producer is revisioned.
    pub revision: u64,
}

/// VFS and input-identity metrics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VfsMetrics {
    /// Distinct URIs the VFS interner has ever allocated.
    pub known_files: Metric,
    /// Bytes of the interned URI strings (deep only: it walks the interner).
    pub uri_bytes: Metric,
    /// Documents the client currently has open on this host.
    pub open_documents: Metric,
    /// Bytes of text held for the open documents.
    pub open_document_text_bytes: Metric,
    /// Published file inputs in the input database.
    pub published_files: Metric,
    /// Bytes of text held for every published file input.
    pub published_file_text_bytes: Metric,
    /// Published directory listings.
    pub published_dirs: Metric,
    /// Paths probed and recorded absent as files.
    pub absent_file_probes: Metric,
    /// Paths probed and recorded absent as directories.
    pub absent_dir_probes: Metric,
}

/// The cross-request parse cache's metrics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParseCacheMetrics {
    /// Resident entries.
    pub entries: Metric,
    /// Accounted bytes of the resident entries (the owner's structural
    /// estimate, not an allocator reading).
    pub accounted_bytes: Metric,
    /// The configured byte budget (capacity, kept separate from usage).
    pub budget_bytes: Metric,
    /// How many entries the budget holds. Never defined: the budget is counted
    /// in bytes and an entry's size depends on the parse, so this is
    /// `unavailable` at every level rather than a fabricated ratio.
    pub capacity_entries: Metric,
    /// Lookups answered from a resident entry.
    pub hits: Metric,
    /// Entries dropped to stay inside the budget.
    pub evictions: Metric,
    /// Resident entries in the interactive segment (detailed and deeper).
    pub protected_entries: Metric,
    /// Accounted bytes of the interactive segment (detailed and deeper).
    pub protected_bytes: Metric,
    /// Resident entries in the speculative segment (detailed and deeper).
    pub probationary_entries: Metric,
}

/// The host-owned **semantic** cache's metrics: the per-file
/// derived summaries, body maps and dependency-proven type-stage results reused
/// across requests and snapshots.
///
/// Byte usage is reported as structural estimates. The token-slice breakdown
/// walks resident entries and is available at the deep level.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemanticCacheMetrics {
    /// Resident summaries.
    pub entries: Metric,
    /// Accounted bytes of the resident summaries (pinned parses + lowering
    /// shells + binder bundles), the owner's estimate.
    pub accounted_bytes: Metric,
    /// The configured byte budget (capacity, kept separate from usage).
    pub budget_bytes: Metric,
    /// Accounted bytes of the parses the entries pin, whether or not the parse
    /// cache still holds them.
    pub pinned_parse_bytes: Metric,
    /// Token slice and shared allocation header bytes within the cache charge.
    #[serde(default = "unreported_surface_token_bytes")]
    pub surface_token_bytes: Metric,
    /// Lowering lookups a resident entry answered.
    pub lowering_hits: Metric,
    /// Lowerings this cache built.
    pub lowering_builds: Metric,
    /// Lowering lookups that waited for another thread's build and received it.
    pub lowering_joined: Metric,
    /// Binder-bundle lookups a resident entry answered.
    pub binder_hits: Metric,
    /// Binder bundles this cache built.
    pub binder_builds: Metric,
    /// Body-map lookups a resident entry answered.
    pub body_hits: Metric,
    /// Body maps this cache built.
    pub body_builds: Metric,
    /// Body-map lookups that waited for another thread's build.
    pub body_joined: Metric,
    /// Accounted bytes of the resident body maps.
    pub body_bytes: Metric,
    /// Type-stage lookups a resident cacheable result answered.
    pub type_diagnostics_hits: Metric,
    /// Type-stage computations the cache ran.
    pub type_diagnostics_builds: Metric,
    /// Type-stage computations that proved to need an external input and were
    /// therefore not stored.
    pub type_diagnostics_uncacheable: Metric,
    /// Accounted bytes of the resident type-stage diagnostics.
    pub diagnostics_bytes: Metric,
    /// Values built outside the cache because the request was already
    /// cancelled.
    pub private_builds: Metric,
    /// Entries dropped by the budget.
    pub evictions: Metric,
    /// Lowerings that superseded an older generation of the same path.
    pub superseded: Metric,
    /// Body builds offered a previous generation's body map as a per-owner HIR
    /// reuse source.
    pub owner_hir_reuse_attempts: Metric,
    /// Owners served from the reuse source.
    pub owner_hir_hits: Metric,
    /// Owners lowered again because their source text changed.
    pub owner_hir_misses: Metric,
    /// Reuse attempts that fell closed to a whole-file rebuild.
    pub owner_hir_fallbacks: Metric,
    /// Accounted bytes of the retained predecessor body maps and their text.
    pub owner_hir_reuse_bytes: Metric,
    /// Retained predecessor maps (at most one per path).
    pub owner_hir_reuse_entries: Metric,
    /// Predecessor entries dropped by the budget.
    pub owner_hir_reuse_evictions: Metric,
    /// Predecessor entries superseded by a newer body of the same path.
    pub owner_hir_reuse_superseded: Metric,
}

fn unreported_surface_token_bytes() -> Metric {
    Metric::unavailable(
        "this document predates the SDK surface token metric",
        Unit::Bytes,
        "analysis::semantic_cache::SemanticCache::resident_surface_token_bytes",
        SEMANTIC_CACHE_SCOPE,
        Cost::Entries,
    )
}

impl Default for SemanticCacheMetrics {
    /// Every field unavailable: the reading a document written before this
    /// section existed deserializes into (`#[serde(default)]` on
    /// [`RuntimeStats::semantic_cache`]). It is never produced by
    /// [`assemble`](crate::metrics::collect::assemble), which states its own
    /// reason per level.
    fn default() -> SemanticCacheMetrics {
        let unavailable = |unit: Unit| {
            Metric::unavailable(
                "this document predates the semantic-cache section",
                unit,
                "analysis::semantic_cache::SemanticCache::stats",
                SEMANTIC_CACHE_SCOPE,
                Cost::Constant,
            )
        };
        SemanticCacheMetrics {
            entries: unavailable(Unit::Count),
            accounted_bytes: unavailable(Unit::Bytes),
            budget_bytes: unavailable(Unit::Bytes),
            pinned_parse_bytes: unavailable(Unit::Bytes),
            surface_token_bytes: unreported_surface_token_bytes(),
            lowering_hits: unavailable(Unit::Count),
            lowering_builds: unavailable(Unit::Count),
            lowering_joined: unavailable(Unit::Count),
            binder_hits: unavailable(Unit::Count),
            binder_builds: unavailable(Unit::Count),
            body_hits: unavailable(Unit::Count),
            body_builds: unavailable(Unit::Count),
            body_joined: unavailable(Unit::Count),
            body_bytes: unavailable(Unit::Bytes),
            type_diagnostics_hits: unavailable(Unit::Count),
            type_diagnostics_builds: unavailable(Unit::Count),
            type_diagnostics_uncacheable: unavailable(Unit::Count),
            diagnostics_bytes: unavailable(Unit::Bytes),
            private_builds: unavailable(Unit::Count),
            evictions: unavailable(Unit::Count),
            superseded: unavailable(Unit::Count),
            owner_hir_reuse_attempts: unavailable(Unit::Count),
            owner_hir_hits: unavailable(Unit::Count),
            owner_hir_misses: unavailable(Unit::Count),
            owner_hir_fallbacks: unavailable(Unit::Count),
            owner_hir_reuse_bytes: unavailable(Unit::Bytes),
            owner_hir_reuse_entries: unavailable(Unit::Count),
            owner_hir_reuse_evictions: unavailable(Unit::Count),
            owner_hir_reuse_superseded: unavailable(Unit::Count),
        }
    }
}

/// The scope every [`SemanticCacheMetrics`] field describes.
pub const SEMANTIC_CACHE_SCOPE: &str =
    "analysis:semantic_cache (host-owned, cross-request derived summaries)";

/// The analysis layer's derived-cache metrics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnalysisMetrics {
    /// Times this host built a workspace index.
    pub workspace_index_builds: Metric,
    /// Times this host built the published-inputs view.
    pub published_inputs_builds: Metric,
    /// Times this **session** built an export catalog: the work a
    /// path completion must not do, counted across revisions so an edit between
    /// two builds cannot hide one.
    pub export_catalog_builds: Metric,
    /// Times this **session** built a path/package entry index:
    /// the work a path completion does instead of the catalog.
    pub path_index_builds: Metric,
    /// Incremental reparses that reused a subtree.
    pub reparse_hits: Metric,
    /// Incremental reparses that fell back to a whole-file parse.
    pub reparse_fallbacks: Metric,
    /// Per-reason fallback counts (detailed and deeper).
    pub reparse_by_reason: Vec<ReparseReasonMetric>,
    /// The cached workspace index of the current revision, when one is held.
    pub workspace_index: WorkspaceIndexMetrics,
}

/// One incremental-reparse fallback reason's count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReparseReasonMetric {
    /// The `FallbackReason::name()` spelling.
    pub reason: String,
    /// How many fallbacks named it.
    pub count: Metric,
}

/// The cached workspace index's own accounting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceIndexMetrics {
    /// Indexed files.
    pub files: Metric,
    /// Resolved import edges.
    pub edges: Metric,
    /// Distinct resolved targets.
    pub targets: Metric,
    /// Table files the build skipped.
    pub skipped: Metric,
    /// The index's own retained-byte estimate.
    pub retained_bytes: Metric,
    /// The most modules one build held at once (detailed and deeper).
    pub peak_modules: Metric,
    /// Whether the build's coverage was complete (detailed and deeper).
    pub complete: Metric,
}

/// The request pool's metrics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestMetrics {
    /// Worker threads in the pool.
    pub workers: Metric,
    /// Jobs accepted and not yet settled (queued plus running).
    pub pending: Metric,
    /// Jobs a worker has taken and not yet settled.
    pub running: Metric,
    /// Jobs accepted and not yet taken by a worker (`pending - running`).
    pub queued: Metric,
}

/// One method's production terminal counts.
///
/// This is the release-build counterpart of the debug trace's outcome report:
/// every answered request lands in exactly one class, and only `complete` and
/// `partial` are successes. `unanswered` is the in-flight gauge at the snapshot,
/// not an incrementing total.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestOutcomeReading {
    /// The request method (or `other`/`unattributed` when bounded/unknown).
    pub method: String,
    /// `interactive`, `background` or `unknown` for a request the handler table
    /// did not classify.
    pub class: String,
    /// A successful complete answer.
    pub complete: u64,
    /// A successful answer the protocol marks incomplete.
    pub partial: u64,
    /// The client's cancellation was answered.
    pub cancelled: u64,
    /// The server cancelled the work.
    pub server_cancelled: u64,
    /// The answer was refused as stale (`ContentModified`).
    pub stale: u64,
    /// Any other JSON-RPC error.
    pub errors: u64,
    /// Requests with no terminal response at the snapshot: a **gauge**, not a
    /// cumulative total (two snapshots with the same outstanding requests report
    /// the same number).
    pub unanswered: u64,
}

impl RequestOutcomeReading {
    /// Requests that may enter a successful latency sample.
    pub fn successes(&self) -> u64 {
        self.complete + self.partial
    }
}

/// One object class's lifecycle account.
///
/// Three different quantities live here side by side and are never added
/// together, because a report that conflated them would be wrong in a way a
/// consumer cannot detect:
///
/// * [`logical_entries`](Self::logical_entries) is the length of the **owner's
///   collection** (`ParseCache::entries`, the semantic cache's entries). Two
///   keys that name one object are two logical entries and one instance.
/// * [`instances_live`](Self::instances_live) is the count of **underlying
///   objects** the class census has alive now: an `Arc` shared by a cache entry
///   and a semantic-cache entry is one instance. `created`, `dropped` and
///   `peak` are its lifecycle.
/// * [`references`](Self::references) is the **sum of strong counts** the
///   enumerated owners hold, read only on an explicit deep request. It counts
///   handles, not instances, so it is not comparable to `instances_live`: two
///   enumerated owners that share one instance make it 2 where `instances_live`
///   is 1, while an owner the enumeration cannot see — a request's stack, or a
///   snapshot still pinning a parse the cache has evicted — holds handles it
///   never counts. The figure is a lower bound on the process's references to
///   the class, never a claim about every handle.
///
/// [`coverage`](Self::coverage) says which of the two accountings the class
/// has: `per_instance_census` means every construction and final release is
/// recorded; `reachable_structural_estimate` means the class has no
/// per-instance account and only the population reachable from an enumerated
/// owner collection is counted, on a deep request. A field the host cannot
/// enumerate is `unavailable` with the reason, never a zero.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectLifecycle {
    /// The class's stable `module::Type` spelling.
    pub class: String,
    /// The population the reading describes.
    pub scope: String,
    /// `per_instance_census` or `reachable_structural_estimate`.
    pub coverage: String,
    /// Entries the class's primary owner collection holds.
    pub logical_entries: Metric,
    /// Underlying instances constructed (census), or unavailable with a reason.
    pub instances_created: Metric,
    /// Underlying instances whose last owner was released (census), or
    /// unavailable with a reason.
    pub instances_dropped: Metric,
    /// Underlying instances alive now.
    pub instances_live: Metric,
    /// The highest `live` ever observed (census), or unavailable with a reason.
    pub instances_peak: Metric,
    /// The sum of strong `Arc` counts the enumerated owners hold (deep only).
    pub references: Metric,
    /// Instances/entries a cache holds, when the class has a cache owner.
    pub held_by_cache: Metric,
    /// Instances/entries a snapshot holds **outside** every cache, when the
    /// class has a snapshot owner.
    pub held_by_snapshot: Metric,
    /// Bytes: the owner's structural estimate, or unavailable with a reason.
    pub accounted_bytes: Metric,
}

/// The object-lifecycle section: one account per inventoried class.
///
/// The class list is a contract: every class in
/// [`LifecycleClass::ALL`](crate::metrics::LifecycleClass::ALL) is present at
/// every level, with its fields `unavailable` at the levels that did not read
/// them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LifecycleMetrics {
    /// One entry per inventoried class, in `LifecycleClass::ALL` order.
    pub classes: Vec<ObjectLifecycle>,
}

/// Process-scope metrics.
///
/// Scope is the **hapx process**, not the language server's objects: it
/// includes startup discovery, toolchain reads and every other hapx
/// subsystem. Business-object counts are the sections above, never these.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessMetrics {
    /// The process id.
    pub pid: Metric,
    /// Resident set size, from an OS API (never a `ps`/`vm_stat` subprocess).
    pub rss_bytes: Metric,
    /// The allocator's own in-use bytes, when the platform's allocator exposes
    /// them (detailed and deeper).
    pub heap_in_use_bytes: Metric,
    /// Counted live bytes: the sum of the sizes of the allocations live through
    /// the counting global allocator the binary registered (, detailed
    /// and deeper).
    ///
    /// A third heap quantity, never a substitute for either of the other two: it
    /// omits allocator headers, size-class rounding and mapped pages, so it is
    /// usually smaller than both. `unavailable` — with the reason — when the
    /// process registered no counting allocator, never a fabricated zero.
    #[serde(default = "older_document_counted_live")]
    pub heap_tracked_live_bytes: Metric,
    /// The counted live total's **process-lifetime** high-water mark (issue
    /// detailed and deeper).
    ///
    /// Process-global by construction: concurrent work raises it as much as the
    /// request that happened to be running, so this is never one request's peak —
    /// the scope string says so, and isolating a request needs a measurement
    /// window rather than this counter.
    #[serde(default = "older_document_counted_peak")]
    pub heap_tracked_peak_bytes: Metric,
}

/// The counted-live envelope a document written before the field existed reads
/// back with: `unavailable` with a reason, never a zero.
fn older_document_counted_live() -> Metric {
    Metric::unavailable(
        "this document was written before the counted-heap fields existed; read a session to \
         measure them",
        Unit::Bytes,
        crate::metrics::alloc::TRACKED_LIVE_SOURCE,
        crate::metrics::alloc::TRACKED_LIVE_SCOPE,
        Cost::Constant,
    )
}

/// The counted-peak envelope a document written before the field existed reads
/// back with: `unavailable` with a reason, never a zero.
fn older_document_counted_peak() -> Metric {
    Metric::unavailable(
        "this document was written before the counted-heap fields existed; read a session to \
         measure them",
        Unit::Bytes,
        crate::metrics::alloc::TRACKED_PEAK_SOURCE,
        crate::metrics::alloc::TRACKED_PEAK_SCOPE,
        Cost::Constant,
    )
}

/// The source-text backing section.
///
/// It states the selected [`BackingPolicy`] mode, the file table's owned/mapped
/// split, and every refusal the mapped decorator recorded, by reason. The
/// owned/mapped file and byte fields are an O(files) walk of the published
/// generation handles, so they are gated at [`Level::Detailed`]; the mode, the
/// byte limit and the ledger counters are O(1) and read at [`Level::Basic`].
///
/// [`BackingPolicy`]: crate::text::BackingPolicy
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackingMetrics {
    /// The selected policy's stable spelling: `owned`,
    /// `immutable-generations` or `trusted-files`. `unavailable` at
    /// [`Level::Off`], and for a document written before this section existed.
    ///
    /// A label, not a [`Metric`]: the mode is a value from a closed vocabulary,
    /// not a quantity.
    pub mode: String,
    /// The selected policy's byte ceiling for one mapped file.
    pub mapping_limit_bytes: Metric,
    /// Published file inputs whose generation owns its bytes in the heap.
    pub owned_files: Metric,
    /// Heap bytes those owned generations hold.
    pub owned_bytes: Metric,
    /// Published file inputs whose generation is a read-only mapping.
    pub mapped_files: Metric,
    /// Virtual length of those mappings.
    pub mapped_bytes: Metric,
    /// Generations a read reused after re-checking them against their file.
    pub reused_generations: Metric,
    /// Mappings found changed on disk and replaced by an owned read.
    pub stale_generations: Metric,
    /// Refusals by [`OwnedReason`](crate::text::OwnedReason), every reason
    /// present even when its count is zero.
    pub refusals: Vec<BackingReasonMetric>,
}

impl Default for BackingMetrics {
    fn default() -> BackingMetrics {
        let unavailable = |unit: Unit| {
            Metric::unavailable(
                "this document predates the backing section",
                unit,
                "analysis::host::AnalysisHost::loader_io",
                BACKING_SCOPE,
                Cost::Constant,
            )
        };
        BackingMetrics {
            mode: "unavailable".to_owned(),
            mapping_limit_bytes: unavailable(Unit::Bytes),
            owned_files: unavailable(Unit::Count),
            owned_bytes: unavailable(Unit::Bytes),
            mapped_files: unavailable(Unit::Count),
            mapped_bytes: unavailable(Unit::Bytes),
            reused_generations: unavailable(Unit::Count),
            stale_generations: unavailable(Unit::Count),
            // Every reason is present even for a document written before the
            // section: an empty array would make "every reason present" false
            // only for the oldest documents, the one case a consumer cannot
            // see coming.
            refusals: OwnedReason::ALL
                .into_iter()
                .map(|reason| BackingReasonMetric {
                    reason: reason.as_str().to_owned(),
                    count: unavailable(Unit::Count),
                })
                .collect(),
        }
    }
}

/// One [`OwnedReason`](crate::text::OwnedReason)'s refusal count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackingReasonMetric {
    /// The reason's stable spelling.
    pub reason: String,
    /// How many reads it refused.
    pub count: Metric,
}

/// The scope every [`BackingMetrics`] file/byte field describes.
pub const BACKING_SCOPE: &str =
    "base_db:published_file_inputs (one generation handle per published file)";

/// The persistent public-surface index section.
///
/// `enabled` is the session switch; `available` says whether a generation is
/// held now. The counts and shapes are the generation's own `IndexStats`, and
/// `mapped_bytes`/`resident_bytes` are its mapped shard length and its
/// prefix-index estimate. A disabled session reports `enabled = 0` and every
/// other field unavailable with the reason, so a consumer never has to guess
/// whether zero means "off" or "empty".
///
/// The **struct-level** `serde(default)` is load-bearing for additivity: a
/// document written before a field existed still carries the `index` section,
/// so the field-level `default` on [`RuntimeStats::index`] never runs for it.
/// Without this attribute an older document fails to deserialize instead of
/// reading the new field `unavailable`. Every additive field added here keeps
/// that true; the regression test that removes a field from a serialized
/// document lives in `metrics::collect`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct IndexMetrics {
    /// Whether the session switch is on.
    pub enabled: Metric,
    /// Whether a validated generation is held now.
    pub available: Metric,
    /// Observations that loaded a validated generation from the store.
    pub warm_hits: Metric,
    /// Observations that rebuilt from source because no usable generation
    /// existed.
    pub rebuilds: Metric,
    /// Observations that incrementally updated a held generation.
    pub updates: Metric,
    /// Load refusals (missing, corrupt, stale, unreadable), each followed by a
    /// rebuild.
    pub unusable: Metric,
    /// Rebuilds whose publication was refused.
    pub publish_failures: Metric,
    /// Indexed files.
    pub files: Metric,
    /// Indexed modules.
    pub modules: Metric,
    /// Published declarations.
    pub declarations: Metric,
    /// Published public members.
    pub members: Metric,
    /// Heritage relations.
    pub heritage_edges: Metric,
    /// Shard buckets.
    pub shards: Metric,
    /// Bytes of shard files the generation records.
    pub shard_bytes: Metric,
    /// Bytes the generation maps back from its store.
    pub mapped_bytes: Metric,
    /// The resident prefix/owner index's own byte estimate.
    pub resident_bytes: Metric,
    /// SDK declaration inputs the held generation read and the parse cache
    /// still holds.
    ///
    /// The attribution the section lacked: the index's generation names every
    /// input its assembly read, and the SDK-owned declaration files among them
    /// are the declaration surface the index caused the session to parse. This
    /// is the count of those still resident in the parse cache, so a project
    /// with no SDK declarations reports 0 and a session with the index off
    /// reports a measured 0.
    pub sdk_declaration_inputs: Metric,
    /// Accounted parse-cache bytes those declaration inputs occupy (issue
    /// An **estimate** in the parse cache's own structural accounting
    /// (the per-entry estimate `parse_cache.accounted_bytes` is built from),
    /// and a resident figure: an evicted entry is not charged.
    pub index_parse_bytes: Metric,
}

impl Default for IndexMetrics {
    fn default() -> IndexMetrics {
        let unavailable = |unit: Unit| {
            Metric::unavailable(
                "this document predates the persistent-index section",
                unit,
                "index::persistent_host::PersistentIndex::stats",
                INDEX_SCOPE,
                Cost::Constant,
            )
        };
        IndexMetrics {
            enabled: unavailable(Unit::Count),
            available: unavailable(Unit::Count),
            warm_hits: unavailable(Unit::Count),
            rebuilds: unavailable(Unit::Count),
            updates: unavailable(Unit::Count),
            unusable: unavailable(Unit::Count),
            publish_failures: unavailable(Unit::Count),
            files: unavailable(Unit::Count),
            modules: unavailable(Unit::Count),
            declarations: unavailable(Unit::Count),
            members: unavailable(Unit::Count),
            heritage_edges: unavailable(Unit::Count),
            shards: unavailable(Unit::Count),
            shard_bytes: unavailable(Unit::Bytes),
            mapped_bytes: unavailable(Unit::Bytes),
            resident_bytes: unavailable(Unit::Bytes),
            sdk_declaration_inputs: unavailable(Unit::Count),
            index_parse_bytes: unavailable(Unit::Bytes),
        }
    }
}

/// The scope every [`IndexMetrics`] field describes.
pub const INDEX_SCOPE: &str =
    "index:persistent_surface (one validated generation below the session cache root)";

/// The scope every [`DiagnosticsMetrics`] field describes.
pub const DIAGNOSTICS_SCOPE: &str =
    "features:workspace_plan (the last workspace/diagnostic pull this session computed)";

/// The workspace-pull scope one session computed, as the statistics document
/// reports it.
///
/// The numbers are the plan's own, copied from
/// [`WorkspaceCompleteness`](crate::features::WorkspaceCompleteness): the
/// project's enumerated check targets, the targets the bounded plan kept, the
/// targets that actually produced a report, and whether the plan bound cut the
/// list. The metrics contract defines the reading rather than the feature layer
/// so this document carries no protocol or feature types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkspaceDiagnosticReading {
    /// Check targets the last project load enumerated.
    pub enumerated: usize,
    /// Targets the bounded plan kept; never more than `MAX_WORKSPACE_TARGETS`.
    pub planned: usize,
    /// Targets whose report was produced.
    pub checked: usize,
    /// The plan's target bound cut the enumeration, or the plan's own list of
    /// targets exceeded it after the open buffers were added.
    pub truncated: bool,
}

/// The workspace diagnostics' target-bound visibility.
///
/// One reading per session: the **last** workspace/diagnostic pull the session
/// computed, not a running total. Before the first pull every field is
/// `unavailable` with that reason, so "no pull has run" is never published as
/// "0 of 0 checked". `truncated = 1` means the plan bound cut the target list
/// and the excess targets were not checked by any workspace pull; the
/// `enumerated`/`planned` pair carries the two numbers the session's warning
/// line quotes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticsMetrics {
    /// Check targets the last project load enumerated.
    pub enumerated: Metric,
    /// Targets the bounded plan kept.
    pub planned: Metric,
    /// Targets whose report was produced.
    pub checked: Metric,
    /// `1` when the target list was cut by the plan bound.
    pub truncated: Metric,
}

impl Default for DiagnosticsMetrics {
    fn default() -> DiagnosticsMetrics {
        let unavailable = |unit: Unit| {
            Metric::unavailable(
                "this document predates the workspace-diagnostics section",
                unit,
                "features::diagnostics::workspace_report",
                DIAGNOSTICS_SCOPE,
                Cost::Constant,
            )
        };
        DiagnosticsMetrics {
            enumerated: unavailable(Unit::Count),
            planned: unavailable(Unit::Count),
            checked: unavailable(Unit::Count),
            truncated: unavailable(Unit::Count),
        }
    }
}

/// One memory-statistics snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeStats {
    /// [`SCHEMA_VERSION`].
    pub schema_version: u32,
    /// The level this snapshot was read at.
    pub level: Level,
    /// Milliseconds since the Unix epoch, taken when the collection began.
    pub timestamp_ms: u64,
    /// The host's published-inputs revision at collection time.
    pub revision: u64,
    /// How the fields relate in time.
    pub consistency: Consistency,
    /// VFS and input-identity metrics.
    pub vfs: VfsMetrics,
    /// Parse cache metrics.
    pub parse_cache: ParseCacheMetrics,
    /// Semantic-cache metrics. Additive within [`SCHEMA_VERSION`]:
    /// a document written before the section existed reads back with every field
    /// unavailable.
    #[serde(default)]
    pub semantic_cache: SemanticCacheMetrics,
    /// Source-text backing metrics. Additive within
    /// [`SCHEMA_VERSION`]; a document written before the section existed reads
    /// back as unavailable.
    #[serde(default)]
    pub backing: BackingMetrics,
    /// Persistent public-surface index metrics. Additive
    /// within [`SCHEMA_VERSION`]; a document written before the section existed
    /// reads back as unavailable.
    #[serde(default)]
    pub index: IndexMetrics,
    /// Workspace-diagnostics target-bound metrics. Additive
    /// within [`SCHEMA_VERSION`]; a document written before the section existed
    /// reads back as unavailable.
    #[serde(default)]
    pub diagnostics: DiagnosticsMetrics,
    /// Production per-method terminal counts. Additive within
    /// [`SCHEMA_VERSION`]; an empty list means the session did not attach a
    /// meter.
    #[serde(default)]
    pub request_outcomes: Vec<RequestOutcomeReading>,
    /// Analysis-cache metrics.
    pub analysis: AnalysisMetrics,
    /// Object-lifecycle metrics: one account per inventoried
    /// class. Additive within [`SCHEMA_VERSION`]; a document written before the
    /// section existed reads back with an empty class list.
    #[serde(default)]
    pub lifecycle: LifecycleMetrics,
    /// Request-pool metrics.
    pub requests: RequestMetrics,
    /// Process-scope metrics.
    pub process: ProcessMetrics,
}

impl RuntimeStats {
    /// Serialize this snapshot as one JSON document.
    ///
    /// The failure is reported rather than swallowed: a snapshot that cannot be
    /// written is a diagnosis, and the sampling worker records it without ever
    /// touching the session's answers.
    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }

    /// Parse a snapshot document. Used by tests and by consumers that read a
    /// recorded stream; production only ever writes.
    pub fn from_json(document: &str) -> Result<RuntimeStats, serde_json::Error> {
        serde_json::from_str(document)
    }

    /// Whether every field's availability envelope is self-consistent.
    pub fn is_consistent(&self) -> bool {
        let mut metrics: Vec<&Metric> = vec![
            &self.vfs.known_files,
            &self.vfs.uri_bytes,
            &self.vfs.open_documents,
            &self.vfs.open_document_text_bytes,
            &self.vfs.published_files,
            &self.vfs.published_file_text_bytes,
            &self.vfs.published_dirs,
            &self.vfs.absent_file_probes,
            &self.vfs.absent_dir_probes,
            &self.parse_cache.entries,
            &self.parse_cache.accounted_bytes,
            &self.parse_cache.budget_bytes,
            &self.parse_cache.capacity_entries,
            &self.parse_cache.hits,
            &self.parse_cache.evictions,
            &self.parse_cache.protected_entries,
            &self.parse_cache.protected_bytes,
            &self.parse_cache.probationary_entries,
            &self.analysis.workspace_index_builds,
            &self.analysis.published_inputs_builds,
            &self.analysis.export_catalog_builds,
            &self.analysis.path_index_builds,
            &self.analysis.reparse_hits,
            &self.analysis.reparse_fallbacks,
            &self.analysis.workspace_index.files,
            &self.analysis.workspace_index.edges,
            &self.analysis.workspace_index.targets,
            &self.analysis.workspace_index.skipped,
            &self.analysis.workspace_index.retained_bytes,
            &self.analysis.workspace_index.peak_modules,
            &self.analysis.workspace_index.complete,
            &self.requests.workers,
            &self.requests.pending,
            &self.requests.running,
            &self.requests.queued,
            &self.process.pid,
            &self.process.rss_bytes,
            &self.process.heap_in_use_bytes,
            &self.backing.mapping_limit_bytes,
            &self.backing.owned_files,
            &self.backing.owned_bytes,
            &self.backing.mapped_files,
            &self.backing.mapped_bytes,
            &self.backing.reused_generations,
            &self.backing.stale_generations,
            &self.index.enabled,
            &self.index.available,
            &self.index.warm_hits,
            &self.index.rebuilds,
            &self.index.updates,
            &self.index.unusable,
            &self.index.publish_failures,
            &self.index.files,
            &self.index.modules,
            &self.index.declarations,
            &self.index.members,
            &self.index.heritage_edges,
            &self.index.shards,
            &self.index.shard_bytes,
            &self.index.mapped_bytes,
            &self.index.resident_bytes,
            &self.index.sdk_declaration_inputs,
            &self.index.index_parse_bytes,
            &self.diagnostics.enumerated,
            &self.diagnostics.planned,
            &self.diagnostics.checked,
            &self.diagnostics.truncated,
        ];
        metrics.extend(self.backing.refusals.iter().map(|entry| &entry.count));
        metrics.extend(
            self.analysis
                .reparse_by_reason
                .iter()
                .map(|entry| &entry.count),
        );
        for class in &self.lifecycle.classes {
            metrics.extend([
                &class.logical_entries,
                &class.instances_created,
                &class.instances_dropped,
                &class.instances_live,
                &class.instances_peak,
                &class.references,
                &class.held_by_cache,
                &class.held_by_snapshot,
                &class.accounted_bytes,
            ]);
        }
        metrics.iter().all(|metric| metric.is_consistent())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn level_parses_the_session_spellings_and_refuses_deep() {
        assert_eq!(Level::parse_session("off"), Ok(Level::Off));
        assert_eq!(Level::parse_session("basic"), Ok(Level::Basic));
        assert_eq!(Level::parse_session("detailed"), Ok(Level::Detailed));
        let refused = Level::parse_session("deep").expect_err("deep is not a session level");
        assert!(refused.contains("unknown memory-stats level"), "{refused}");
        assert!(refused.contains("deep snapshots are requested explicitly"));
        assert!(refused.contains("off, basic, detailed"));
        assert!(!Level::Off.is_enabled());
        assert!(Level::Basic.is_enabled());
        assert!(Level::Basic < Level::Detailed && Level::Detailed < Level::Deep);
        // The explicit request may name `deep`; the session mode may not.
        assert_eq!(Level::parse_request("deep"), Ok(Level::Deep));
        assert_eq!(Level::parse_request("basic"), Ok(Level::Basic));
        assert_eq!(Level::parse_request("off"), Ok(Level::Off));
        assert!(Level::parse_request("shallow").is_err());
    }

    #[test]
    fn metric_constructors_encode_availability_without_a_zero_stand_in() {
        let measured = Metric::measured(
            7,
            Unit::Bytes,
            Quantity::Measured,
            "Example::len",
            "example",
            Cost::Constant,
        );
        assert!(measured.is_consistent());
        assert_eq!(measured.value(), Some(7));
        assert_eq!(measured.availability, Availability::Measured);
        assert_eq!(measured.reason, None);
        assert_eq!(measured.unit, Unit::Bytes);

        let missing = Metric::unavailable(
            "no /proc on this platform",
            Unit::Bytes,
            "proc",
            "process",
            Cost::Syscall,
        );
        assert!(missing.is_consistent());
        assert_eq!(missing.value(), None);
        assert_eq!(missing.availability, Availability::Unavailable);
        assert!(missing.reason.as_deref().unwrap().contains("/proc"));

        let mut broken = measured.clone();
        broken.value = None;
        assert!(!broken.is_consistent());
        let mut broken = missing.clone();
        broken.value = Some(0);
        assert!(!broken.is_consistent());
    }

    #[test]
    fn a_metric_serializes_both_shapes_and_never_a_bare_zero() {
        let measured = Metric::measured(
            0,
            Unit::Count,
            Quantity::Measured,
            "Example::count",
            "example",
            Cost::Constant,
        );
        let json = serde_json::to_value(&measured).expect("metric serializes");
        assert_eq!(json["availability"], "measured");
        assert_eq!(json["value"], 0);
        assert_eq!(json["reason"], serde_json::Value::Null);
        assert_eq!(json["unit"], "count");
        assert_eq!(json["quantity"], "measured");
        assert_eq!(json["cost"], "constant");

        let missing = Metric::unavailable(
            "boom",
            Unit::Count,
            "Example::count",
            "example",
            Cost::Constant,
        );
        let json = serde_json::to_value(&missing).expect("metric serializes");
        assert_eq!(json["availability"], "unavailable");
        assert_eq!(json["value"], serde_json::Value::Null);
        assert_eq!(json["reason"], "boom");
        let round_tripped: Metric = serde_json::from_value(json).expect("metric deserializes");
        assert_eq!(round_tripped, missing);
    }

    #[test]
    fn level_gating_reasons_name_both_levels() {
        let reason = not_read_at_level(Level::Basic, Level::Deep);
        assert!(reason.contains("`basic`"), "{reason}");
        assert!(reason.contains("`deep`"), "{reason}");
    }
}
