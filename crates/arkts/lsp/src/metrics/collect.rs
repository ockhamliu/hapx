//! Assembly of a [`RuntimeStats`] document from the owning modules' readings.
//!
//! Two entry points, and the difference between them is the contract:
//!
//! * [`read`] collects from a live [`AnalysisHost`] and the process, reading
//!   **only** what the requested level is defined to read. It runs on the state
//!   owner thread, performs no query, fills no cache, does no IO beyond the
//!   level's own system calls, and cannot change an answer.
//! * [`assemble`] turns an already-collected [`Gauges`] value into the document.
//!   It is pure, so every level's shape, every unavailable path and every
//!   boundary is testable without a host, a process or a clock.
//!
//! The level gate is applied in both, and consistently: [`read`] does not
//! perform a read a level does not want, and [`assemble`] reports the fields
//! that read did not fill as `unavailable` with the level named in the reason.
//! A document therefore has the **same fields at every level**; none is ever
//! omitted, and none is ever faked with a zero.
//!
//! # What is read at each level
//!
//! | level | reads |
//! | --- | --- |
//! | `off` | nothing; every field is `unavailable` |
//! | `basic` | owner-accounted O(1) reads, one O(open documents) text-byte sum, and one RSS system call |
//! | `detailed` | `basic` plus the parse cache's O(entries) segment split, the per-reason reparse split, and one allocator call |
//! | `deep` | `detailed` plus the VFS interner's O(known files) URI-byte sum and the producer list |
//!
//! No level reads the whole project, builds a workspace index, asks the provider
//! for anything, or admits an entry to any cache.

use crate::analysis::host::{AnalysisHost, HostMetricsStats};
use crate::analysis::query::{
    ParseCacheCstStats, ParseCacheReferenceStats, ParseCacheSegmentStats, ParseCacheStats,
};
use crate::analysis::semantic_cache::SemanticCacheStats;
use crate::analysis::snapshot::SnapshotPinStats;
use crate::base_db::{BackingBytes, InputsStats};
use crate::index::persistent_host::PersistentIndexStats;
use crate::metrics::alloc;
use crate::metrics::contract::{
    AnalysisMetrics, BACKING_SCOPE, BackingMetrics, BackingReasonMetric, Consistency, Cost,
    DIAGNOSTICS_SCOPE, DiagnosticsMetrics, INDEX_SCOPE, IndexMetrics, Level, LifecycleMetrics,
    Metric, ObjectLifecycle, ParseCacheMetrics, ProcessMetrics, ProducerRead, Quantity,
    ReparseReasonMetric, RequestMetrics, RequestOutcomeReading, RuntimeStats, SCHEMA_VERSION,
    SEMANTIC_CACHE_SCOPE, SemanticCacheMetrics, Unit, VfsMetrics, WorkspaceDiagnosticReading,
    WorkspaceIndexMetrics, not_read_at_level,
};
use crate::metrics::lifecycle::{LifecycleClass, LifecycleCoverage, LifecycleReading};
use crate::metrics::proc::{self, ProcessReader};
use crate::syntax::incremental::FallbackReason;
use crate::text::{BackingPolicy, DEFAULT_MAPPING_LIMIT_BYTES, LedgerCounts, OwnedReason};

/// The request pool's gauges, as the contract consumes them.
///
/// The server converts its own `PoolStats` into this value at the call site, so
/// the metrics module depends on no server type and the queue arithmetic lives
/// in exactly one place. [`queued`](Self::queued) is the saturating difference;
/// the pool's ordering invariant makes an underflow unreachable, and a
/// measurement must never turn a hypothetical ordering defect into a panic on
/// the state-owner thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestGauges {
    /// Worker threads.
    pub workers: usize,
    /// Jobs accepted and not yet settled: queued plus running.
    pub pending: usize,
    /// Jobs a worker has taken and not yet settled.
    pub running: usize,
}

impl RequestGauges {
    /// The gauges for `workers`, `pending` and `running`.
    pub const fn new(workers: usize, pending: usize, running: usize) -> Self {
        Self {
            workers,
            pending,
            running,
        }
    }

    /// Jobs accepted and not yet taken by a worker.
    pub fn queued(&self) -> usize {
        self.pending.saturating_sub(self.running)
    }
}

/// The source-text backing readings a collection gathered.
///
/// `policy` and `counts` are the mapped decorator's O(1) reporting; `table` is
/// the published file table's own O(files) walk, so it is filled only at
/// [`Level::Detailed`] and deeper. A session with the default `owned` policy has
/// no decorator, so `policy`/`counts` are `None` and the document says so rather
/// than reporting a zero it did not read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BackingGauges {
    /// The policy the session's loader was constructed with, when it maps.
    pub policy: Option<BackingPolicy>,
    /// The decorator's own counters, when it is installed.
    pub counts: Option<LedgerCounts>,
    /// Every refusal reason, including the zeroes, in stable report order.
    pub refusals: Vec<(OwnedReason, usize)>,
    /// The published file table's owned/mapped split, at [`Level::Detailed`]
    /// and deeper.
    pub table: Option<BackingBytes>,
}

impl BackingGauges {
    /// Read the loader's O(1) backing report, when it has one.
    pub fn from_loader(loader: &dyn crate::base_db::LoaderIo) -> BackingGauges {
        let policy = loader.backing_policy().cloned();
        let counts = loader.backing_ledger().map(|ledger| ledger.counts());
        let refusals = match &counts {
            Some(counts) => OwnedReason::ALL
                .into_iter()
                .map(|reason| (reason, counts.refusals.get(&reason).copied().unwrap_or(0)))
                .collect(),
            None => Vec::new(),
        };
        BackingGauges {
            policy,
            counts,
            refusals,
            table: None,
        }
    }
}

/// A process-scope reading, with each system call's outcome kept separate.
///
/// A failed reading stays a `Result` all the way into the document: it becomes
/// an `unavailable` metric carrying the reason, and never a zero.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessReading {
    /// The process id.
    pub pid: u32,
    /// Resident set size, or the reason it could not be read.
    pub rss: Result<u64, String>,
    /// The allocator's in-use bytes, or the reason they could not be read.
    pub heap_in_use: Result<u64, String>,
    /// Counted live bytes, or the reason they could not be read.
    ///
    /// Read from the production accounting module rather than through the
    /// [`ProcessReader`](crate::metrics::proc::ProcessReader) seam: no platform
    /// call is involved, and reading the account directly is what makes "this
    /// process registered no counting allocator" structurally true instead of
    /// something an installed reader could claim.
    pub heap_tracked_live: Result<u64, String>,
    /// The counted live total's process-lifetime high-water mark, or the reason
    /// it could not be read.
    pub heap_tracked_peak: Result<u64, String>,
}

/// One lifecycle field's reading, before level gating is turned into a reason.
///
/// The three variants are exactly the three ways a field can have no value, and
/// keeping them apart is what stops the document from reporting "the level did
/// not read this" as "the owner holds nothing" (or the reverse):
///
/// * [`Value`](Self::Value) was read;
/// * [`Gated`](Self::Gated) was **not** read because its cost gate is `needed`;
/// * [`Absent`](Self::Absent) was reached and has no value, and `reason` says
///   why (the class has no such owner, or the owner holds nothing right now).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FieldGauge {
    /// The value, read at the level the collection ran at.
    Value(usize),
    /// Not read: this field's cost gate is `needed` or deeper.
    Gated(Level),
    /// Read, but there is no value; the reason names the cause.
    Absent(String),
}

/// One lifecycle class's readings, before [`assemble`] gates them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassGauges {
    /// The class these readings describe.
    pub class: LifecycleClass,
    /// The class's census account.
    pub reading: LifecycleReading,
    /// Entries the class's primary owner collection holds.
    pub logical_entries: FieldGauge,
    /// Instances the class's cache owner holds.
    pub held_by_cache: FieldGauge,
    /// Instances/entries a snapshot holds outside every cache.
    pub held_by_snapshot: FieldGauge,
    /// The owner's structural byte estimate.
    pub accounted_bytes: FieldGauge,
    /// The strong-count total of the enumerated owners' handles.
    pub references: FieldGauge,
    /// The reachable population, for a class with no per-instance account.
    pub reachable_live: FieldGauge,
}

impl ClassGauges {
    /// A class whose every reading was gated at `gate`.
    fn gated(class: LifecycleClass, gate: Level) -> ClassGauges {
        ClassGauges {
            class,
            reading: LifecycleReading::default(),
            logical_entries: FieldGauge::Gated(gate),
            held_by_cache: FieldGauge::Gated(gate),
            held_by_snapshot: FieldGauge::Gated(gate),
            accounted_bytes: FieldGauge::Gated(gate),
            references: FieldGauge::Gated(gate),
            reachable_live: FieldGauge::Gated(gate),
        }
    }
}

/// Everything one snapshot has already read, before level gating.
///
/// The optional fields are the reads a level may skip. They are `Option` rather
/// than a sentinel so a level that did not read one is never confused with a
/// producer that holds nothing.
#[derive(Debug, Clone, PartialEq)]
pub struct Gauges {
    /// Milliseconds since the Unix epoch, when collection began.
    pub timestamp_ms: u64,
    /// The host's published-inputs revision at collection time.
    pub revision: u64,
    /// Distinct URIs in the VFS interner.
    pub vfs_known_files: usize,
    /// Bytes of the interned URI strings, read only at [`Level::Deep`].
    pub vfs_uri_bytes: Option<usize>,
    /// The input store's O(1) reading.
    pub inputs: InputsStats,
    /// The parse cache's O(1) reading.
    pub parse_cache: ParseCacheStats,
    /// The parse cache's segment split, read at [`Level::Detailed`] and deeper.
    pub parse_cache_segments: Option<ParseCacheSegmentStats>,
    /// The host's semantic cache's O(1) reading.
    pub semantic: SemanticCacheStats,
    /// Estimated resident SDK token-slice bytes, read only at deep level.
    pub surface_token_bytes: Option<usize>,
    /// The host's O(1) reading.
    pub host: HostMetricsStats,
    /// The request pool's gauges.
    pub pool: RequestGauges,
    /// The process-scope reading.
    pub process: ProcessReading,
    /// The per-class lifecycle readings. Empty at
    /// [`Level::Off`], where nothing is read; [`assemble`] then reports every
    /// class from [`LifecycleClass::ALL`] with the off reason.
    pub lifecycle: Vec<ClassGauges>,
    /// The parse cache's strong-count totals, read only at [`Level::Deep`].
    pub parse_cache_refs: Option<ParseCacheReferenceStats>,
    /// The parse cache's deduplicated CST reading, read only at
    /// [`Level::Deep`].
    pub parse_cache_cst: Option<ParseCacheCstStats>,
    /// The host's published snapshot reading, read at [`Level::Detailed`] and
    /// deeper.
    pub snapshot: Option<SnapshotPinStats>,
    /// The source-text backing readings.
    pub backing: BackingGauges,
    /// The persistent surface index's readings, when the session enabled it
    /// `None` is the default and means the mechanism was
    /// never constructed.
    pub index: Option<PersistentIndexStats>,
    /// The last workspace/diagnostic pull's scope. `None` means
    /// this session computed no pull yet, which [`diagnostics_metrics`] reports
    /// as unavailable rather than as "0 of 0 checked".
    pub diagnostics: Option<WorkspaceDiagnosticReading>,
}

impl Gauges {
    /// A reading in which nothing was collected.
    ///
    /// Two uses. The production one is the `off` document: [`assemble`] ignores
    /// every gauge at [`Level::Off`], so only the timestamp and revision
    /// survive and the document still identifies the revision it declined to
    /// describe. The other is a caller (or a test) that wants to state a
    /// handful of fields and leave the rest to the level's usual
    /// unavailable/none reading — every zero this carries is then either
    /// replaced by the caller or gated by [`assemble`]'s level table, so an
    /// unset field is never silently published as a measured zero at a level
    /// that did not read it.
    pub fn unread(timestamp_ms: u64, revision: u64) -> Gauges {
        Gauges {
            timestamp_ms,
            revision,
            vfs_known_files: 0,
            vfs_uri_bytes: None,
            inputs: InputsStats {
                files: 0,
                dirs: 0,
                absent_files: 0,
                absent_dirs: 0,
                text_bytes: 0,
            },
            parse_cache: ParseCacheStats {
                entries: 0,
                accounted_bytes: 0,
                budget_bytes: 0,
                hits: 0,
                evictions: 0,
            },
            parse_cache_segments: None,
            surface_token_bytes: None,
            semantic: SemanticCacheStats {
                budget_bytes: 0,
                entries: 0,
                resident_bytes: 0,
                pinned_parse_bytes: 0,
                lowering_hits: 0,
                lowering_builds: 0,
                lowering_joined: 0,
                binder_hits: 0,
                binder_builds: 0,
                body_hits: 0,
                body_builds: 0,
                body_joined: 0,
                body_bytes: 0,
                type_diagnostics_hits: 0,
                type_diagnostics_builds: 0,
                type_diagnostics_uncacheable: 0,
                diagnostics_bytes: 0,
                private_builds: 0,
                evictions: 0,
                superseded: 0,
                owner_hir_reuse_attempts: 0,
                owner_hir_hits: 0,
                owner_hir_misses: 0,
                owner_hir_fallbacks: 0,
                owner_hir_reuse_bytes: 0,
                owner_hir_reuse_entries: 0,
                owner_hir_reuse_evictions: 0,
                owner_hir_reuse_superseded: 0,
            },
            host: HostMetricsStats {
                revision,
                open_documents: 0,
                open_document_text_bytes: 0,
                workspace_index_builds: 0,
                published_inputs_builds: 0,
                export_catalog_builds: 0,
                path_index_builds: 0,
                workspace_index: None,
                reparse: crate::syntax::incremental::ReparseStats {
                    hits: 0,
                    fallbacks: 0,
                    by_reason: [0; FallbackReason::COUNT],
                },
            },
            pool: RequestGauges::new(0, 0, 0),
            process: ProcessReading {
                pid: 0,
                rss: Err(off_reason()),
                heap_in_use: Err(off_reason()),
                heap_tracked_live: Err(off_reason()),
                heap_tracked_peak: Err(off_reason()),
            },
            lifecycle: Vec::new(),
            parse_cache_refs: None,
            parse_cache_cst: None,
            snapshot: None,
            backing: BackingGauges::default(),
            index: None,
            diagnostics: None,
        }
    }
}

/// The reason every field carries at [`Level::Off`].
pub fn off_reason() -> String {
    "memory statistics are off; this snapshot read nothing".to_owned()
}

/// One counted-heap reading, gated at [`Level::Detailed`] with the other heap
/// fields.
///
/// `read` is the production accounting module's own accessor, which answers
/// `None` when this process registered no counting allocator. That becomes
/// `unavailable` with the module's reason — never a zero, which would claim a
/// measurement nobody took.
fn tracked_reading(level: Level, read: impl FnOnce() -> Option<u64>) -> Result<u64, String> {
    if level < Level::Detailed {
        return Err(not_read_at_level(level, Level::Detailed));
    }
    read().ok_or_else(|| alloc::NOT_REGISTERED_REASON.to_owned())
}

/// Collect a snapshot from a live host and this process.
///
/// This is the production entry point for both the periodic sampler and the
/// explicit one-shot request. `level` may be [`Level::Off`], in which case
/// nothing is read at all — the process reader included — and the returned
/// document says so on every field; a caller never needs a second code path to
/// express "the sampler is off".
///
/// `reader` supplies the process-scope readings, and is only called for the
/// fields the level reads: a `basic` snapshot takes one RSS reading and no
/// allocator call.
pub fn read(
    level: Level,
    host: &AnalysisHost,
    pool: RequestGauges,
    reader: &dyn ProcessReader,
    timestamp_ms: u64,
) -> RuntimeStats {
    read_with_index(level, host, pool, reader, timestamp_ms, None)
}

/// The readings only the **session** can supply, kept apart from the host so
/// the metrics module depends on no server type.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionReadings {
    /// The session's persistent-index reading. `None`
    /// means the switch is off and no index object exists.
    pub index: Option<PersistentIndexStats>,
    /// The session's production terminal counts. `None` means no
    /// meter was attached; an empty list is a measured empty snapshot.
    pub outcomes: Option<Vec<RequestOutcomeReading>>,
    /// The last workspace/diagnostic pull's scope. `None` means
    /// this session has computed no pull yet.
    pub diagnostics: Option<WorkspaceDiagnosticReading>,
}

/// [`read`] with the session's persistent-index reading.
///
/// `index` is the host layer's own `Option<PersistentIndexStats>`: `None` means
/// the switch is off and no index object exists. The extra argument is separate
/// from the host because the index is a **host/session** concern, not a
/// snapshot one, and keeping [`read`]'s shape intact means every existing
/// embedder and test keeps its call site.
pub fn read_with_index(
    level: Level,
    host: &AnalysisHost,
    pool: RequestGauges,
    reader: &dyn ProcessReader,
    timestamp_ms: u64,
    index: Option<PersistentIndexStats>,
) -> RuntimeStats {
    read_with_session(
        level,
        host,
        pool,
        reader,
        timestamp_ms,
        SessionReadings {
            index,
            outcomes: None,
            diagnostics: None,
        },
    )
}

/// [`read_with_index`] with every session-owned reading.
///
/// The session supplies what the host cannot: the index's copied stats and the
/// last workspace pull's scope. Both are O(1) copies read on the state-owner
/// thread; neither performs a query, so collecting a document cannot change any
/// answer.
pub fn read_with_session(
    level: Level,
    host: &AnalysisHost,
    pool: RequestGauges,
    reader: &dyn ProcessReader,
    timestamp_ms: u64,
    readings: SessionReadings,
) -> RuntimeStats {
    let SessionReadings {
        index,
        outcomes,
        diagnostics,
    } = readings;
    if level == Level::Off {
        return assemble(Level::Off, Gauges::unread(timestamp_ms, host.revision()));
    }
    let host_stats = host.metrics_stats();
    let snapshot = if level >= Level::Detailed {
        host.snapshot_pin_stats()
    } else {
        None
    };
    let cache_stats = host.parse_cache().stats();
    let semantic_stats = host.semantic_cache().stats();
    let parse_cache_refs = (level >= Level::Deep).then(|| host.parse_cache().reference_stats());
    let parse_cache_cst = (level >= Level::Deep).then(|| host.parse_cache().cst_stats());
    let mut backing = if level >= Level::Basic {
        BackingGauges::from_loader(host.loader_io().as_ref())
    } else {
        BackingGauges::default()
    };
    if level >= Level::Detailed {
        backing.table = Some(host.inputs().backing_bytes());
    }
    let gauges = Gauges {
        timestamp_ms,
        revision: host_stats.revision,
        vfs_known_files: host.vfs().len(),
        vfs_uri_bytes: (level >= Level::Deep).then(|| host.vfs().uri_bytes()),
        inputs: host.inputs().stats(),
        parse_cache: cache_stats,
        parse_cache_segments: (level >= Level::Detailed)
            .then(|| host.parse_cache().segment_stats()),
        semantic: semantic_stats,
        surface_token_bytes: (level >= Level::Deep)
            .then(|| host.semantic_cache().resident_surface_token_bytes()),
        host: host_stats,
        pool,
        process: ProcessReading {
            pid: reader.pid(),
            rss: reader.rss_bytes(),
            heap_in_use: if level >= Level::Detailed {
                reader.heap_in_use_bytes()
            } else {
                Err(not_read_at_level(level, Level::Detailed))
            },
            heap_tracked_live: tracked_reading(level, || alloc::PROCESS.live_bytes()),
            heap_tracked_peak: tracked_reading(level, || alloc::PROCESS.peak_bytes()),
        },
        lifecycle: lifecycle_gauges(
            level,
            LifecycleOwnerReadings {
                cache_entries: cache_stats.entries,
                cache_accounted_bytes: cache_stats.accounted_bytes,
                parse_cache_refs,
                parse_cache_cst,
                snapshot,
                sdk_models_held: 1,
            },
        ),
        parse_cache_refs,
        parse_cache_cst,
        snapshot,
        backing,
        index,
        diagnostics,
    };
    let mut document = assemble(level, gauges);
    document.request_outcomes = outcomes.unwrap_or_default();
    document
}

/// The owner readings the lifecycle table distributes over the classes.
///
/// A value rather than a host, so the level table is testable without building
/// a host, a cache or a snapshot — and so [`read`] reads each owner exactly
/// once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LifecycleOwnerReadings {
    /// Resident entries in the parse cache.
    pub cache_entries: usize,
    /// The parse cache's accounted bytes.
    pub cache_accounted_bytes: usize,
    /// The parse cache's strong-count totals, at [`Level::Deep`] only.
    pub parse_cache_refs: Option<ParseCacheReferenceStats>,
    /// The parse cache's deduplicated CST reading, at [`Level::Deep`] only.
    pub parse_cache_cst: Option<ParseCacheCstStats>,
    /// The host's published snapshot reading, at [`Level::Detailed`] and deeper.
    pub snapshot: Option<SnapshotPinStats>,
    /// SDK models the host holds (one per host session).
    pub sdk_models_held: usize,
}

/// Collect every lifecycle class's owner readings for `level`.
///
/// The level gate is applied here, before each read: a field whose cost gate is
/// deeper than `level` is reported [`FieldGauge::Gated`] and its owner accessor
/// is never called.
fn lifecycle_gauges(level: Level, readings: LifecycleOwnerReadings) -> Vec<ClassGauges> {
    let LifecycleOwnerReadings {
        cache_entries,
        cache_accounted_bytes: cache_bytes,
        parse_cache_refs,
        parse_cache_cst,
        snapshot,
        sdk_models_held,
    } = readings;
    let snapshot_entries = snapshot.map(|stats| stats.entries);
    let snapshot_external = snapshot.map(|stats| stats.cache_external_pinned_entries);
    let snapshot_shell_bytes = snapshot.map(|stats| {
        stats
            .resident_bytes
            .saturating_sub(stats.pinned_parse_bytes)
    });
    LifecycleClass::ALL
        .iter()
        .map(|class| {
            let class = *class;
            let gate = match class {
                LifecycleClass::GreenNode => Level::Deep,
                _ => Level::Basic,
            };
            if level < gate {
                return ClassGauges::gated(class, gate);
            }
            let reading = class.reading();
            let logical_entries = match class {
                LifecycleClass::ParseOutput | LifecycleClass::ParsedFile => {
                    FieldGauge::Value(cache_entries)
                }
                LifecycleClass::SdkModel => FieldGauge::Value(sdk_models_held),
                LifecycleClass::LoweredFile => {
                    if level < Level::Detailed {
                        FieldGauge::Gated(Level::Detailed)
                    } else {
                        match snapshot_entries {
                            Some(entries) => FieldGauge::Value(entries),
                            None => FieldGauge::Absent(no_published_snapshot().to_owned()),
                        }
                    }
                }
                LifecycleClass::AnalysisSnapshot => {
                    FieldGauge::Absent(snapshot_is_handed_out().to_owned())
                }
                LifecycleClass::TypeInterner => {
                    FieldGauge::Absent(interner_is_stack_owned().to_owned())
                }
                LifecycleClass::GreenNode => match parse_cache_cst {
                    Some(stats) => FieldGauge::Value(stats.nodes_visited),
                    None => FieldGauge::Gated(Level::Deep),
                },
            };
            let held_by_cache = match class {
                LifecycleClass::ParseOutput | LifecycleClass::ParsedFile => {
                    FieldGauge::Value(cache_entries)
                }
                LifecycleClass::GreenNode => match parse_cache_cst {
                    Some(stats) => FieldGauge::Value(stats.distinct_nodes),
                    None => FieldGauge::Gated(Level::Deep),
                },
                // The class has no cache owner at all: zero is the reading.
                LifecycleClass::AnalysisSnapshot
                | LifecycleClass::LoweredFile
                | LifecycleClass::TypeInterner
                | LifecycleClass::SdkModel => FieldGauge::Value(0),
            };
            // The held reading is O(entries) on the host's semantic cache
            // which
            // is why it is gated at detailed.
            let held_by_snapshot = if level < Level::Detailed {
                FieldGauge::Gated(Level::Detailed)
            } else {
                match class {
                    LifecycleClass::ParseOutput => match snapshot_external {
                        Some(external) => FieldGauge::Value(external),
                        None => FieldGauge::Absent(no_published_snapshot().to_owned()),
                    },
                    LifecycleClass::LoweredFile => match snapshot_entries {
                        Some(entries) => FieldGauge::Value(entries),
                        None => FieldGauge::Absent(no_published_snapshot().to_owned()),
                    },
                    LifecycleClass::AnalysisSnapshot => {
                        FieldGauge::Value(usize::from(snapshot.is_some()))
                    }
                    LifecycleClass::ParsedFile => {
                        FieldGauge::Absent(pinned_is_the_parse().to_owned())
                    }
                    LifecycleClass::SdkModel => {
                        FieldGauge::Absent(sdk_owner_not_enumerable().to_owned())
                    }
                    LifecycleClass::TypeInterner | LifecycleClass::GreenNode => {
                        FieldGauge::Value(0)
                    }
                }
            };
            let accounted_bytes = match class {
                LifecycleClass::ParseOutput | LifecycleClass::ParsedFile => {
                    FieldGauge::Value(cache_bytes)
                }
                LifecycleClass::LoweredFile => {
                    if level < Level::Detailed {
                        FieldGauge::Gated(Level::Detailed)
                    } else {
                        match snapshot_shell_bytes {
                            Some(bytes) => FieldGauge::Value(bytes),
                            None => FieldGauge::Absent(no_published_snapshot().to_owned()),
                        }
                    }
                }
                LifecycleClass::GreenNode => match parse_cache_cst {
                    Some(stats) => FieldGauge::Value(stats.estimated_bytes),
                    None => FieldGauge::Gated(Level::Deep),
                },
                LifecycleClass::AnalysisSnapshot => {
                    FieldGauge::Absent(snapshot_has_no_bytes().to_owned())
                }
                LifecycleClass::TypeInterner => {
                    FieldGauge::Absent(interner_has_no_bytes().to_owned())
                }
                LifecycleClass::SdkModel => FieldGauge::Absent(sdk_model_has_no_bytes().to_owned()),
            };
            let references = if level < Level::Deep {
                FieldGauge::Gated(Level::Deep)
            } else {
                match class {
                    LifecycleClass::ParseOutput => match parse_cache_refs {
                        Some(refs) => FieldGauge::Value(refs.parse_output_refs),
                        None => FieldGauge::Gated(Level::Deep),
                    },
                    LifecycleClass::ParsedFile => match parse_cache_refs {
                        Some(refs) => FieldGauge::Value(refs.parsed_file_refs),
                        None => FieldGauge::Gated(Level::Deep),
                    },
                    LifecycleClass::LoweredFile => match snapshot {
                        Some(stats) => FieldGauge::Value(stats.lowering_references),
                        None => FieldGauge::Absent(no_published_snapshot().to_owned()),
                    },
                    LifecycleClass::GreenNode => match parse_cache_cst {
                        Some(stats) => FieldGauge::Value(stats.node_handles),
                        None => FieldGauge::Gated(Level::Deep),
                    },
                    LifecycleClass::AnalysisSnapshot => {
                        FieldGauge::Absent(snapshot_refs_not_enumerable().to_owned())
                    }
                    LifecycleClass::TypeInterner => {
                        FieldGauge::Absent(interner_refs_not_enumerable().to_owned())
                    }
                    LifecycleClass::SdkModel => {
                        FieldGauge::Absent(sdk_owner_not_enumerable().to_owned())
                    }
                }
            };
            let reachable_live = match class {
                LifecycleClass::GreenNode => match parse_cache_cst {
                    Some(stats) => FieldGauge::Value(stats.distinct_nodes),
                    None => FieldGauge::Gated(Level::Deep),
                },
                _ => FieldGauge::Value(as_usize(reading.live)),
            };
            ClassGauges {
                class,
                reading,
                logical_entries,
                held_by_cache,
                held_by_snapshot,
                accounted_bytes,
                references,
                reachable_live,
            }
        })
        .collect()
}

/// Turn already-collected gauges into a [`RuntimeStats`] document.
///
/// Pure: no clock, no IO, no host. The level decides which fields are reported
/// as read; a field the level did not reach is `unavailable`. At [`Level::Off`]
/// nothing is reported as read, whatever the gauges hold.
pub fn assemble(level: Level, gauges: Gauges) -> RuntimeStats {
    RuntimeStats {
        schema_version: SCHEMA_VERSION,
        level,
        timestamp_ms: gauges.timestamp_ms,
        revision: gauges.revision,
        consistency: Consistency {
            atomicity: "per_producer_atomic_sequence".to_owned(),
            note: "Each producer's read is atomic on its own; the fields are not one transaction \
                   and were not sampled at one instant. Compare fields for trends, not for exact \
                   arithmetic across sections."
                .to_owned(),
            producers: producer_list(level, &gauges),
        },
        vfs: vfs_metrics(level, &gauges),
        parse_cache: parse_cache_metrics(level, &gauges),
        semantic_cache: semantic_cache_metrics(level, &gauges),
        backing: backing_metrics(level, &gauges),
        index: index_metrics(level, &gauges),
        diagnostics: diagnostics_metrics(level, &gauges),
        request_outcomes: Vec::new(),
        analysis: analysis_metrics(level, &gauges),
        lifecycle: lifecycle_metrics(level, &gauges),
        requests: request_metrics(level, &gauges),
        process: process_metrics(level, &gauges),
    }
}

fn producer_list(level: Level, gauges: &Gauges) -> Vec<ProducerRead> {
    let mut producers = Vec::new();
    if level < Level::Basic {
        return producers;
    }
    let revision = gauges.host.revision;
    for producer in [
        "analysis::host::AnalysisHost::metrics_stats",
        "analysis::semantic_cache::SemanticCache::stats",
        "analysis::query::ParseCache::stats",
        "base_db::inputs::Inputs::stats",
        "base_db::Vfs::len",
        "server::pool::TaskPool::stats",
        "metrics::proc::rss_bytes",
    ] {
        producers.push(ProducerRead {
            producer: producer.to_owned(),
            revision,
        });
    }
    if level >= Level::Detailed {
        for producer in [
            "analysis::query::ParseCache::segment_stats",
            "metrics::proc::heap_in_use_bytes",
        ] {
            producers.push(ProducerRead {
                producer: producer.to_owned(),
                revision,
            });
        }
    }
    if gauges.backing.counts.is_some() {
        producers.push(ProducerRead {
            producer: "text::backing::BackingLedger::counts".to_owned(),
            revision,
        });
    }
    if gauges.backing.table.is_some() {
        producers.push(ProducerRead {
            producer: "base_db::Inputs::backing_bytes".to_owned(),
            revision,
        });
    }
    if gauges.index.is_some() {
        producers.push(ProducerRead {
            producer: "index::persistent_host::PersistentIndex::stats".to_owned(),
            revision,
        });
    }
    if gauges.diagnostics.is_some() {
        producers.push(ProducerRead {
            producer: "features::diagnostics::workspace_plan".to_owned(),
            revision,
        });
    }
    if level >= Level::Deep {
        producers.push(ProducerRead {
            producer: "base_db::Vfs::uri_bytes".to_owned(),
            revision,
        });
    }
    producers
}

/// A counter's `u64` as a `usize`, saturating on a 128-bit-wide `usize` platform
/// that no supported target reaches.
fn as_usize(value: u64) -> usize {
    usize::try_from(value).unwrap_or(usize::MAX)
}

/// A `usize` count as a metric.
fn count(value: usize, source: &'static str, scope: &'static str, cost: Cost) -> Metric {
    Metric::measured(value, Unit::Count, Quantity::Measured, source, scope, cost)
}

/// A `usize` byte figure as a measured metric.
fn measured_bytes(value: usize, source: &'static str, scope: &'static str, cost: Cost) -> Metric {
    Metric::measured(value, Unit::Bytes, Quantity::Measured, source, scope, cost)
}

/// A field the level did not read, with the level named in the reason.
fn gated(
    level: Level,
    needed: Level,
    unit: Unit,
    source: &'static str,
    scope: &'static str,
    cost: Cost,
) -> Metric {
    Metric::unavailable(not_read_at_level(level, needed), unit, source, scope, cost)
}

/// The reason a producer that holds nothing at this revision has no value.
fn not_held(what: &str) -> String {
    format!("{what} is not held for the current revision; a snapshot never builds or loads one")
}

fn vfs_metrics(level: Level, gauges: &Gauges) -> VfsMetrics {
    const SCOPE_INTERNER: &str = "vfs:uri_interner (identity entries, never removed)";
    const SCOPE_OPEN: &str = "analysis:open_documents (client-held buffers)";
    const SCOPE_INPUTS: &str = "base_db:published_file_inputs (per slot; slots sharing one Arc<str> are charged once each)";
    const SCOPE_DIRS: &str = "base_db:published_dir_listings";
    const SCOPE_ABSENT: &str = "base_db:absent_path_records (negative probes)";
    if level < Level::Basic {
        let reason = off_reason();
        let unavailable = |source: &'static str, scope: &'static str, unit: Unit, cost: Cost| {
            Metric::unavailable(reason.clone(), unit, source, scope, cost)
        };
        return VfsMetrics {
            known_files: unavailable(
                "base_db::Vfs::len",
                SCOPE_INTERNER,
                Unit::Count,
                Cost::Constant,
            ),
            uri_bytes: unavailable(
                "base_db::Vfs::uri_bytes",
                SCOPE_INTERNER,
                Unit::Bytes,
                Cost::Collection,
            ),
            open_documents: unavailable(
                "analysis::host::AnalysisHost::metrics_stats",
                SCOPE_OPEN,
                Unit::Count,
                Cost::Constant,
            ),
            open_document_text_bytes: unavailable(
                "analysis::host::AnalysisHost::metrics_stats",
                SCOPE_OPEN,
                Unit::Bytes,
                Cost::Entries,
            ),
            published_files: unavailable(
                "base_db::inputs::Inputs::stats",
                SCOPE_INPUTS,
                Unit::Count,
                Cost::Constant,
            ),
            published_file_text_bytes: unavailable(
                "base_db::inputs::Inputs::stats (maintained scalar)",
                SCOPE_INPUTS,
                Unit::Bytes,
                Cost::Constant,
            ),
            published_dirs: unavailable(
                "base_db::inputs::Inputs::stats",
                SCOPE_DIRS,
                Unit::Count,
                Cost::Constant,
            ),
            absent_file_probes: unavailable(
                "base_db::inputs::Inputs::stats",
                SCOPE_ABSENT,
                Unit::Count,
                Cost::Constant,
            ),
            absent_dir_probes: unavailable(
                "base_db::inputs::Inputs::stats",
                SCOPE_ABSENT,
                Unit::Count,
                Cost::Constant,
            ),
        };
    }
    VfsMetrics {
        known_files: count(
            gauges.vfs_known_files,
            "base_db::Vfs::len",
            SCOPE_INTERNER,
            Cost::Constant,
        ),
        uri_bytes: match gauges.vfs_uri_bytes {
            Some(bytes) => measured_bytes(
                bytes,
                "base_db::Vfs::uri_bytes",
                SCOPE_INTERNER,
                Cost::Collection,
            ),
            None => gated(
                level,
                Level::Deep,
                Unit::Bytes,
                "base_db::Vfs::uri_bytes",
                SCOPE_INTERNER,
                Cost::Collection,
            ),
        },
        open_documents: count(
            gauges.host.open_documents,
            "analysis::host::AnalysisHost::metrics_stats",
            SCOPE_OPEN,
            Cost::Constant,
        ),
        open_document_text_bytes: measured_bytes(
            gauges.host.open_document_text_bytes,
            "analysis::host::AnalysisHost::metrics_stats (sums Document::text lengths)",
            SCOPE_OPEN,
            Cost::Entries,
        ),
        published_files: count(
            gauges.inputs.files,
            "base_db::inputs::Inputs::stats",
            SCOPE_INPUTS,
            Cost::Constant,
        ),
        published_file_text_bytes: measured_bytes(
            gauges.inputs.text_bytes,
            "base_db::inputs::Inputs::stats (maintained scalar)",
            SCOPE_INPUTS,
            Cost::Constant,
        ),
        published_dirs: count(
            gauges.inputs.dirs,
            "base_db::inputs::Inputs::stats",
            SCOPE_DIRS,
            Cost::Constant,
        ),
        absent_file_probes: count(
            gauges.inputs.absent_files,
            "base_db::inputs::Inputs::stats",
            SCOPE_ABSENT,
            Cost::Constant,
        ),
        absent_dir_probes: count(
            gauges.inputs.absent_dirs,
            "base_db::inputs::Inputs::stats",
            SCOPE_ABSENT,
            Cost::Constant,
        ),
    }
}

/// The semantic cache's section: every field is an O(1) read of state the cache
/// already keeps, so the whole section is available from [`Level::Basic`] up.
fn semantic_cache_metrics(level: Level, gauges: &Gauges) -> SemanticCacheMetrics {
    const SOURCE: &str = "analysis::semantic_cache::SemanticCache::stats";
    let stats = gauges.semantic;
    let count = |value: usize| {
        Metric::measured(
            value,
            Unit::Count,
            Quantity::Measured,
            SOURCE,
            SEMANTIC_CACHE_SCOPE,
            Cost::Constant,
        )
    };
    let bytes = |value: usize| {
        Metric::measured(
            value,
            Unit::Bytes,
            Quantity::Estimated,
            SOURCE,
            SEMANTIC_CACHE_SCOPE,
            Cost::Constant,
        )
    };
    const TOKEN_SOURCE: &str =
        "analysis::semantic_cache::SemanticCache::resident_surface_token_bytes";
    let surface_token_bytes = match gauges.surface_token_bytes.filter(|_| level >= Level::Deep) {
        Some(bytes) => Metric::measured(
            bytes,
            Unit::Bytes,
            Quantity::Estimated,
            TOKEN_SOURCE,
            SEMANTIC_CACHE_SCOPE,
            Cost::Entries,
        ),
        None => gated(
            level,
            Level::Deep,
            Unit::Bytes,
            TOKEN_SOURCE,
            SEMANTIC_CACHE_SCOPE,
            Cost::Entries,
        ),
    };
    if level < Level::Basic {
        let reason = off_reason();
        let unavailable = |unit: Unit| {
            Metric::unavailable(
                reason.clone(),
                unit,
                SOURCE,
                SEMANTIC_CACHE_SCOPE,
                Cost::Constant,
            )
        };
        return SemanticCacheMetrics {
            entries: unavailable(Unit::Count),
            accounted_bytes: unavailable(Unit::Bytes),
            budget_bytes: unavailable(Unit::Bytes),
            pinned_parse_bytes: unavailable(Unit::Bytes),
            surface_token_bytes,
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
        };
    }
    SemanticCacheMetrics {
        entries: count(stats.entries),
        accounted_bytes: bytes(stats.resident_bytes),
        budget_bytes: bytes(stats.budget_bytes),
        pinned_parse_bytes: bytes(stats.pinned_parse_bytes),
        surface_token_bytes,
        lowering_hits: count(stats.lowering_hits),
        lowering_builds: count(stats.lowering_builds),
        lowering_joined: count(stats.lowering_joined),
        binder_hits: count(stats.binder_hits),
        binder_builds: count(stats.binder_builds),
        body_hits: count(stats.body_hits),
        body_builds: count(stats.body_builds),
        body_joined: count(stats.body_joined),
        body_bytes: bytes(stats.body_bytes),
        type_diagnostics_hits: count(stats.type_diagnostics_hits),
        type_diagnostics_builds: count(stats.type_diagnostics_builds),
        type_diagnostics_uncacheable: count(stats.type_diagnostics_uncacheable),
        diagnostics_bytes: bytes(stats.diagnostics_bytes),
        private_builds: count(stats.private_builds),
        evictions: count(stats.evictions),
        superseded: count(stats.superseded),
        owner_hir_reuse_attempts: count(stats.owner_hir_reuse_attempts),
        owner_hir_hits: count(stats.owner_hir_hits),
        owner_hir_misses: count(stats.owner_hir_misses),
        owner_hir_fallbacks: count(stats.owner_hir_fallbacks),
        owner_hir_reuse_bytes: bytes(stats.owner_hir_reuse_bytes),
        owner_hir_reuse_entries: count(stats.owner_hir_reuse_entries),
        owner_hir_reuse_evictions: count(stats.owner_hir_reuse_evictions),
        owner_hir_reuse_superseded: count(stats.owner_hir_reuse_superseded),
    }
}

fn parse_cache_metrics(level: Level, gauges: &Gauges) -> ParseCacheMetrics {
    const SCOPE: &str = "analysis:parse_cache (host-owned, cross-request memo)";
    const SCOPE_PROTECTED: &str = "analysis:parse_cache protected segment";
    const SCOPE_PROBATIONARY: &str = "analysis:parse_cache probationary segment";
    if level < Level::Basic {
        let reason = off_reason();
        let unavailable = |source: &'static str, scope: &'static str, unit: Unit, cost: Cost| {
            Metric::unavailable(reason.clone(), unit, source, scope, cost)
        };
        return ParseCacheMetrics {
            entries: unavailable(
                "analysis::query::ParseCache::stats",
                SCOPE,
                Unit::Count,
                Cost::Constant,
            ),
            accounted_bytes: unavailable(
                "analysis::query::ParseCache::stats",
                SCOPE,
                Unit::Bytes,
                Cost::Constant,
            ),
            budget_bytes: unavailable(
                "analysis::query::ParseCache::budget_bytes",
                SCOPE,
                Unit::Bytes,
                Cost::Constant,
            ),
            capacity_entries: unavailable(
                "analysis::query::ParseCache::budget_bytes",
                SCOPE,
                Unit::Count,
                Cost::Constant,
            ),
            hits: unavailable(
                "analysis::query::ParseCache::hits",
                SCOPE,
                Unit::Count,
                Cost::Constant,
            ),
            evictions: unavailable(
                "analysis::query::ParseCache::evictions",
                SCOPE,
                Unit::Count,
                Cost::Constant,
            ),
            protected_entries: unavailable(
                "analysis::query::ParseCache::segment_stats",
                SCOPE_PROTECTED,
                Unit::Count,
                Cost::Entries,
            ),
            protected_bytes: unavailable(
                "analysis::query::ParseCache::segment_stats",
                SCOPE_PROTECTED,
                Unit::Bytes,
                Cost::Entries,
            ),
            probationary_entries: unavailable(
                "analysis::query::ParseCache::segment_stats",
                SCOPE_PROBATIONARY,
                Unit::Count,
                Cost::Entries,
            ),
        };
    }
    let segments = gauges.parse_cache_segments;
    let segment =
        |value: Option<usize>, unit: Unit, source: &'static str, scope: &'static str| match value {
            Some(value) => Metric::measured(
                value,
                unit,
                Quantity::Measured,
                source,
                scope,
                Cost::Entries,
            ),
            None => gated(level, Level::Detailed, unit, source, scope, Cost::Entries),
        };
    ParseCacheMetrics {
        entries: count(
            gauges.parse_cache.entries,
            "analysis::query::ParseCache::stats",
            SCOPE,
            Cost::Constant,
        ),
        accounted_bytes: Metric::measured(
            gauges.parse_cache.accounted_bytes,
            Unit::Bytes,
            Quantity::Estimated,
            "analysis::query::ParseCache::stats (accounted_bytes_of + 25% margin)",
            SCOPE,
            Cost::Constant,
        ),
        budget_bytes: measured_bytes(
            gauges.parse_cache.budget_bytes,
            "analysis::query::ParseCache::budget_bytes",
            SCOPE,
            Cost::Constant,
        ),
        // Never defined: the budget is a byte budget and an entry's accounted
        // size depends on the parse, so any entry-count capacity would be a
        // fabricated ratio. Unavailable at every level, deep included.
        capacity_entries: Metric::unavailable(
            "the parse cache's capacity is a byte budget; an entry-count capacity is undefined \
             because an entry's accounted size depends on the parse",
            Unit::Count,
            "analysis::query::ParseCache::budget_bytes",
            SCOPE,
            Cost::Constant,
        ),
        hits: count(
            gauges.parse_cache.hits,
            "analysis::query::ParseCache::hits",
            SCOPE,
            Cost::Constant,
        ),
        evictions: count(
            gauges.parse_cache.evictions,
            "analysis::query::ParseCache::evictions",
            SCOPE,
            Cost::Constant,
        ),
        protected_entries: segment(
            segments.map(|segments| segments.protected_entries),
            Unit::Count,
            "analysis::query::ParseCache::segment_stats",
            SCOPE_PROTECTED,
        ),
        protected_bytes: segment(
            segments.map(|segments| segments.protected_bytes),
            Unit::Bytes,
            "analysis::query::ParseCache::segment_stats",
            SCOPE_PROTECTED,
        ),
        probationary_entries: segment(
            segments.map(|segments| segments.probationary_entries),
            Unit::Count,
            "analysis::query::ParseCache::segment_stats",
            SCOPE_PROBATIONARY,
        ),
    }
}

/// The source-text backing section.
///
/// The file table's owned/mapped split is an O(files) walk, so it is gated at
/// [`Level::Detailed`]. The mode, the byte limit and the decorator's ledger are
/// O(1) and read at [`Level::Basic`]. A session with no decorator installed
/// reports `mode = "owned"` and every refusal reason **unavailable**: it did not
/// map, so it did not record a refusal count, and a zero would claim a
/// measurement nobody took.
fn backing_metrics(level: Level, gauges: &Gauges) -> BackingMetrics {
    const SOURCE_MODE: &str = "AnalysisHost::loader_io().backing_policy";
    const SOURCE_TABLE: &str = "base_db::Inputs::backing_bytes";
    const SOURCE_LEDGER: &str = "text::backing::BackingLedger::counts";
    let refused_reason = || {
        "no mapped backing decorator is installed; every published file is owned by construction"
            .to_owned()
    };
    if level < Level::Basic {
        let reason = off_reason();
        let unavailable = |unit: Unit, source: &'static str, cost: Cost| {
            Metric::unavailable(reason.clone(), unit, source, BACKING_SCOPE, cost)
        };
        return BackingMetrics {
            mode: "unavailable".to_owned(),
            mapping_limit_bytes: unavailable(Unit::Bytes, SOURCE_MODE, Cost::Constant),
            owned_files: unavailable(Unit::Count, SOURCE_TABLE, Cost::Entries),
            owned_bytes: unavailable(Unit::Bytes, SOURCE_TABLE, Cost::Entries),
            mapped_files: unavailable(Unit::Count, SOURCE_TABLE, Cost::Entries),
            mapped_bytes: unavailable(Unit::Bytes, SOURCE_TABLE, Cost::Entries),
            reused_generations: unavailable(Unit::Count, SOURCE_LEDGER, Cost::Constant),
            stale_generations: unavailable(Unit::Count, SOURCE_LEDGER, Cost::Constant),
            refusals: OwnedReason::ALL
                .into_iter()
                .map(|reason| BackingReasonMetric {
                    reason: reason.as_str().to_owned(),
                    count: Metric::unavailable(
                        off_reason(),
                        Unit::Count,
                        SOURCE_LEDGER,
                        BACKING_SCOPE,
                        Cost::Constant,
                    ),
                })
                .collect(),
        };
    }
    let mode = gauges
        .backing
        .policy
        .as_ref()
        .map(|policy| policy.mode().name())
        .unwrap_or("owned");
    let limit = gauges
        .backing
        .policy
        .as_ref()
        .map(|policy| policy.limit())
        .unwrap_or(DEFAULT_MAPPING_LIMIT_BYTES);
    let table_fields = |unit: Unit, what: &str| -> Metric {
        match &gauges.backing.table {
            Some(table) => match (unit, what) {
                (Unit::Count, "owned_files") => count(
                    table.owned_files,
                    SOURCE_TABLE,
                    BACKING_SCOPE,
                    Cost::Entries,
                ),
                (Unit::Bytes, "owned_bytes") => measured_bytes(
                    usize::try_from(table.owned_bytes).unwrap_or(usize::MAX),
                    SOURCE_TABLE,
                    BACKING_SCOPE,
                    Cost::Entries,
                ),
                (Unit::Count, "mapped_files") => count(
                    table.mapped_files,
                    SOURCE_TABLE,
                    BACKING_SCOPE,
                    Cost::Entries,
                ),
                (Unit::Bytes, "mapped_bytes") => measured_bytes(
                    usize::try_from(table.mapped_bytes).unwrap_or(usize::MAX),
                    SOURCE_TABLE,
                    BACKING_SCOPE,
                    Cost::Entries,
                ),
                _ => gated(
                    level,
                    Level::Detailed,
                    unit,
                    SOURCE_TABLE,
                    BACKING_SCOPE,
                    Cost::Entries,
                ),
            },
            None => gated(
                level,
                Level::Detailed,
                unit,
                SOURCE_TABLE,
                BACKING_SCOPE,
                Cost::Entries,
            ),
        }
    };
    let ledger_field = |field: fn(&LedgerCounts) -> usize, unit: Unit| -> Metric {
        match &gauges.backing.counts {
            Some(counts) => count(field(counts), SOURCE_LEDGER, BACKING_SCOPE, Cost::Constant),
            None => Metric::unavailable(
                refused_reason(),
                unit,
                SOURCE_LEDGER,
                BACKING_SCOPE,
                Cost::Constant,
            ),
        }
    };
    let refusals = if gauges.backing.counts.is_some() {
        gauges
            .backing
            .refusals
            .iter()
            .map(|(reason, value)| BackingReasonMetric {
                reason: reason.as_str().to_owned(),
                count: count(*value, SOURCE_LEDGER, BACKING_SCOPE, Cost::Constant),
            })
            .collect()
    } else {
        OwnedReason::ALL
            .into_iter()
            .map(|reason| BackingReasonMetric {
                reason: reason.as_str().to_owned(),
                count: Metric::unavailable(
                    refused_reason(),
                    Unit::Count,
                    SOURCE_LEDGER,
                    BACKING_SCOPE,
                    Cost::Constant,
                ),
            })
            .collect()
    };
    BackingMetrics {
        mode: mode.to_owned(),
        mapping_limit_bytes: measured_bytes(
            usize::try_from(limit).unwrap_or(usize::MAX),
            SOURCE_MODE,
            BACKING_SCOPE,
            Cost::Constant,
        ),
        owned_files: table_fields(Unit::Count, "owned_files"),
        owned_bytes: table_fields(Unit::Bytes, "owned_bytes"),
        mapped_files: table_fields(Unit::Count, "mapped_files"),
        mapped_bytes: table_fields(Unit::Bytes, "mapped_bytes"),
        reused_generations: ledger_field(|counts| counts.reused_generations, Unit::Count),
        stale_generations: ledger_field(|counts| counts.stale_generations, Unit::Count),
        refusals,
    }
}

/// The persistent-index section.
///
/// The whole section is an O(1) read of the wrapper's copied stats: no store
/// access, no generation walk, no query. A session with the switch off reports
/// `enabled = 0` and the counters as measured zero (no mechanism ran, which is
/// a fact) while every shape field is unavailable with the reason.
fn index_metrics(level: Level, gauges: &Gauges) -> IndexMetrics {
    const SOURCE: &str = "index::persistent_host::PersistentIndex::stats";
    let unavailable = |reason: String, unit: Unit| {
        Metric::unavailable(reason, unit, SOURCE, INDEX_SCOPE, Cost::Constant)
    };
    if level < Level::Basic {
        let reason = off_reason();
        return IndexMetrics {
            enabled: unavailable(reason.clone(), Unit::Count),
            available: unavailable(reason.clone(), Unit::Count),
            warm_hits: unavailable(reason.clone(), Unit::Count),
            rebuilds: unavailable(reason.clone(), Unit::Count),
            updates: unavailable(reason.clone(), Unit::Count),
            unusable: unavailable(reason.clone(), Unit::Count),
            publish_failures: unavailable(reason.clone(), Unit::Count),
            files: unavailable(reason.clone(), Unit::Count),
            modules: unavailable(reason.clone(), Unit::Count),
            declarations: unavailable(reason.clone(), Unit::Count),
            members: unavailable(reason.clone(), Unit::Count),
            heritage_edges: unavailable(reason.clone(), Unit::Count),
            shards: unavailable(reason.clone(), Unit::Count),
            shard_bytes: unavailable(reason.clone(), Unit::Bytes),
            mapped_bytes: unavailable(reason.clone(), Unit::Bytes),
            resident_bytes: unavailable(reason.clone(), Unit::Bytes),
            sdk_declaration_inputs: unavailable(reason.clone(), Unit::Count),
            index_parse_bytes: unavailable(reason, Unit::Bytes),
        };
    }
    let Some(stats) = &gauges.index else {
        let reason =
            "the persistent index switch is off; this session constructed no index mechanism";
        return IndexMetrics {
            enabled: count(0, SOURCE, INDEX_SCOPE, Cost::Constant),
            available: count(0, SOURCE, INDEX_SCOPE, Cost::Constant),
            warm_hits: count(0, SOURCE, INDEX_SCOPE, Cost::Constant),
            rebuilds: count(0, SOURCE, INDEX_SCOPE, Cost::Constant),
            updates: count(0, SOURCE, INDEX_SCOPE, Cost::Constant),
            unusable: count(0, SOURCE, INDEX_SCOPE, Cost::Constant),
            publish_failures: count(0, SOURCE, INDEX_SCOPE, Cost::Constant),
            files: unavailable(reason.to_owned(), Unit::Count),
            modules: unavailable(reason.to_owned(), Unit::Count),
            declarations: unavailable(reason.to_owned(), Unit::Count),
            members: unavailable(reason.to_owned(), Unit::Count),
            heritage_edges: unavailable(reason.to_owned(), Unit::Count),
            shards: unavailable(reason.to_owned(), Unit::Count),
            shard_bytes: unavailable(reason.to_owned(), Unit::Bytes),
            mapped_bytes: unavailable(reason.to_owned(), Unit::Bytes),
            resident_bytes: unavailable(reason.to_owned(), Unit::Bytes),
            // Attribution fields: no mechanism was constructed, so no
            // observation ran and nothing was parsed or charged — zero is a
            // measurement, not a stand-in.
            sdk_declaration_inputs: count(0, SOURCE, INDEX_SCOPE, Cost::Constant),
            index_parse_bytes: Metric::measured(
                0,
                Unit::Bytes,
                Quantity::Estimated,
                SOURCE,
                INDEX_SCOPE,
                Cost::Constant,
            ),
        };
    };
    let held = |value: usize, unit: Unit| {
        if stats.available {
            count(value, SOURCE, INDEX_SCOPE, Cost::Constant)
        } else {
            unavailable(
                stats
                    .last_failure
                    .clone()
                    .unwrap_or_else(|| "no index generation is held".to_owned()),
                unit,
            )
        }
    };
    let held_bytes = |value: u64| {
        if stats.available {
            measured_bytes(
                usize::try_from(value).unwrap_or(usize::MAX),
                SOURCE,
                INDEX_SCOPE,
                Cost::Constant,
            )
        } else {
            unavailable(
                stats
                    .last_failure
                    .clone()
                    .unwrap_or_else(|| "no index generation is held".to_owned()),
                Unit::Bytes,
            )
        }
    };
    IndexMetrics {
        enabled: count(1, SOURCE, INDEX_SCOPE, Cost::Constant),
        available: count(
            usize::from(stats.available),
            SOURCE,
            INDEX_SCOPE,
            Cost::Constant,
        ),
        warm_hits: count(stats.warm_hits, SOURCE, INDEX_SCOPE, Cost::Constant),
        rebuilds: count(stats.rebuilds, SOURCE, INDEX_SCOPE, Cost::Constant),
        updates: count(stats.updates, SOURCE, INDEX_SCOPE, Cost::Constant),
        unusable: count(stats.unusable, SOURCE, INDEX_SCOPE, Cost::Constant),
        publish_failures: count(stats.publish_failures, SOURCE, INDEX_SCOPE, Cost::Constant),
        files: held(stats.files, Unit::Count),
        modules: held(stats.modules, Unit::Count),
        declarations: held(stats.declarations, Unit::Count),
        members: held(stats.members, Unit::Count),
        heritage_edges: held(stats.heritage_edges, Unit::Count),
        shards: held(stats.shards, Unit::Count),
        shard_bytes: held_bytes(stats.shard_bytes),
        mapped_bytes: held_bytes(stats.mapped_bytes),
        resident_bytes: held_bytes(u64::try_from(stats.resident_bytes).unwrap_or(u64::MAX)),
        sdk_declaration_inputs: count(
            stats.sdk_declaration_inputs,
            SOURCE,
            INDEX_SCOPE,
            Cost::Constant,
        ),
        index_parse_bytes: Metric::measured(
            stats.index_parse_bytes,
            Unit::Bytes,
            Quantity::Estimated,
            "analysis::query::ParseCache::accounted_bytes_of (per declaration entry)",
            INDEX_SCOPE,
            Cost::Constant,
        ),
    }
}

/// The workspace-diagnostics target-bound section.
///
/// The reading is the last pull's scope, copied under the publication lock the
/// pull already takes. Before the first pull every field is unavailable with
/// that reason: a session that never ran a workspace pull did not measure "0 of
/// 0 targets", it measured nothing, and the difference is the whole point of
/// the section.
fn diagnostics_metrics(level: Level, gauges: &Gauges) -> DiagnosticsMetrics {
    const SOURCE: &str = "features::diagnostics::workspace_report";
    if level < Level::Basic {
        let reason = off_reason();
        let unavailable = |unit: Unit| {
            Metric::unavailable(
                reason.clone(),
                unit,
                SOURCE,
                DIAGNOSTICS_SCOPE,
                Cost::Constant,
            )
        };
        return DiagnosticsMetrics {
            enumerated: unavailable(Unit::Count),
            planned: unavailable(Unit::Count),
            checked: unavailable(Unit::Count),
            truncated: unavailable(Unit::Count),
        };
    }
    let Some(reading) = gauges.diagnostics else {
        let reason = "this session has computed no workspace/diagnostic pull yet";
        let unavailable = |unit: Unit| {
            Metric::unavailable(
                reason.to_owned(),
                unit,
                SOURCE,
                DIAGNOSTICS_SCOPE,
                Cost::Constant,
            )
        };
        return DiagnosticsMetrics {
            enumerated: unavailable(Unit::Count),
            planned: unavailable(Unit::Count),
            checked: unavailable(Unit::Count),
            truncated: unavailable(Unit::Count),
        };
    };
    DiagnosticsMetrics {
        enumerated: count(
            reading.enumerated,
            SOURCE,
            DIAGNOSTICS_SCOPE,
            Cost::Constant,
        ),
        planned: count(reading.planned, SOURCE, DIAGNOSTICS_SCOPE, Cost::Constant),
        checked: count(reading.checked, SOURCE, DIAGNOSTICS_SCOPE, Cost::Constant),
        truncated: count(
            usize::from(reading.truncated),
            SOURCE,
            DIAGNOSTICS_SCOPE,
            Cost::Constant,
        ),
    }
}

fn analysis_metrics(level: Level, gauges: &Gauges) -> AnalysisMetrics {
    const SCOPE_BUILDS: &str = "analysis:derived-view builds (session totals)";
    const SCOPE_REPARSE: &str = "syntax:incremental_reparse decisions (session totals)";
    const SCOPE_INDEX: &str = "analysis:workspace_index current revision";
    const SCOPE_INDEX_BYTES: &str =
        "analysis:workspace_index retained bytes (owner's estimate, not an allocator reading)";
    const SOURCE_INDEX: &str = "analysis::workspace_index::WorkspaceIndex::stats";
    let index = gauges.host.workspace_index;
    let index_metric = |value: Option<usize>,
                        unit: Unit,
                        source: &'static str,
                        scope: &'static str,
                        cost: Cost| match value {
        Some(value) => Metric::measured(value, unit, Quantity::Measured, source, scope, cost),
        None => Metric::unavailable(not_held("the workspace index"), unit, source, scope, cost),
    };
    if level < Level::Basic {
        let reason = off_reason();
        let unavailable = |source: &'static str, scope: &'static str, unit: Unit, cost: Cost| {
            Metric::unavailable(reason.clone(), unit, source, scope, cost)
        };
        return AnalysisMetrics {
            workspace_index_builds: unavailable(
                "analysis::host::AnalysisHost::workspace_index_builds",
                SCOPE_BUILDS,
                Unit::Count,
                Cost::Constant,
            ),
            published_inputs_builds: unavailable(
                "analysis::host::AnalysisHost::published_inputs_builds",
                SCOPE_BUILDS,
                Unit::Count,
                Cost::Constant,
            ),
            export_catalog_builds: unavailable(
                "analysis::host::AnalysisHost::export_catalog_builds",
                SCOPE_BUILDS,
                Unit::Count,
                Cost::Constant,
            ),
            path_index_builds: unavailable(
                "analysis::host::AnalysisHost::path_index_builds",
                SCOPE_BUILDS,
                Unit::Count,
                Cost::Constant,
            ),
            reparse_hits: unavailable(
                "analysis::host::AnalysisHost::incremental_reparse_stats",
                SCOPE_REPARSE,
                Unit::Count,
                Cost::Constant,
            ),
            reparse_fallbacks: unavailable(
                "analysis::host::AnalysisHost::incremental_reparse_stats",
                SCOPE_REPARSE,
                Unit::Count,
                Cost::Constant,
            ),
            reparse_by_reason: Vec::new(),
            workspace_index: WorkspaceIndexMetrics {
                files: unavailable(SOURCE_INDEX, SCOPE_INDEX, Unit::Count, Cost::Entries),
                edges: unavailable(SOURCE_INDEX, SCOPE_INDEX, Unit::Count, Cost::Entries),
                targets: unavailable(SOURCE_INDEX, SCOPE_INDEX, Unit::Count, Cost::Entries),
                skipped: unavailable(SOURCE_INDEX, SCOPE_INDEX, Unit::Count, Cost::Entries),
                retained_bytes: unavailable(
                    SOURCE_INDEX,
                    SCOPE_INDEX_BYTES,
                    Unit::Bytes,
                    Cost::Entries,
                ),
                peak_modules: unavailable(SOURCE_INDEX, SCOPE_INDEX, Unit::Count, Cost::Entries),
                complete: unavailable(SOURCE_INDEX, SCOPE_INDEX, Unit::Count, Cost::Entries),
            },
        };
    }
    AnalysisMetrics {
        workspace_index_builds: count(
            gauges.host.workspace_index_builds,
            "analysis::host::AnalysisHost::workspace_index_builds",
            SCOPE_BUILDS,
            Cost::Constant,
        ),
        published_inputs_builds: count(
            gauges.host.published_inputs_builds,
            "analysis::host::AnalysisHost::published_inputs_builds",
            SCOPE_BUILDS,
            Cost::Constant,
        ),
        export_catalog_builds: count(
            gauges.host.export_catalog_builds,
            "analysis::host::AnalysisHost::export_catalog_builds",
            SCOPE_BUILDS,
            Cost::Constant,
        ),
        path_index_builds: count(
            gauges.host.path_index_builds,
            "analysis::host::AnalysisHost::path_index_builds",
            SCOPE_BUILDS,
            Cost::Constant,
        ),
        reparse_hits: count(
            gauges.host.reparse.hits,
            "analysis::host::AnalysisHost::incremental_reparse_stats",
            SCOPE_REPARSE,
            Cost::Constant,
        ),
        reparse_fallbacks: count(
            gauges.host.reparse.fallbacks,
            "analysis::host::AnalysisHost::incremental_reparse_stats",
            SCOPE_REPARSE,
            Cost::Constant,
        ),
        reparse_by_reason: reparse_reasons(level, gauges),
        workspace_index: WorkspaceIndexMetrics {
            files: index_metric(
                index.map(|stats| stats.files),
                Unit::Count,
                SOURCE_INDEX,
                SCOPE_INDEX,
                Cost::Entries,
            ),
            edges: index_metric(
                index.map(|stats| stats.edges),
                Unit::Count,
                SOURCE_INDEX,
                SCOPE_INDEX,
                Cost::Entries,
            ),
            targets: index_metric(
                index.map(|stats| stats.targets),
                Unit::Count,
                SOURCE_INDEX,
                SCOPE_INDEX,
                Cost::Entries,
            ),
            skipped: index_metric(
                index.map(|stats| stats.skipped),
                Unit::Count,
                SOURCE_INDEX,
                SCOPE_INDEX,
                Cost::Entries,
            ),
            retained_bytes: index_metric(
                index.map(|stats| stats.retained_bytes),
                Unit::Bytes,
                SOURCE_INDEX,
                SCOPE_INDEX_BYTES,
                Cost::Entries,
            ),
            peak_modules: index_metric(
                index.map(|stats| stats.peak_modules),
                Unit::Count,
                SOURCE_INDEX,
                SCOPE_INDEX,
                Cost::Entries,
            ),
            // A verdict, not a quantity: 1 means complete. Reported as a count
            // so the envelope stays uniform, with the scope naming the meaning.
            complete: index_metric(
                index.map(|stats| usize::from(stats.complete)),
                Unit::Count,
                SOURCE_INDEX,
                "analysis:workspace_index coverage verdict (1 = complete)",
                Cost::Entries,
            ),
        },
    }
}

fn reparse_reasons(level: Level, gauges: &Gauges) -> Vec<ReparseReasonMetric> {
    if level < Level::Detailed {
        return Vec::new();
    }
    let scope = "syntax:incremental_reparse fallback reasons (session totals)";
    let source = "analysis::host::AnalysisHost::incremental_reparse_stats";
    FallbackReason::ALL
        .iter()
        .map(|reason| ReparseReasonMetric {
            reason: reason.name().to_owned(),
            count: count(
                gauges.host.reparse.fallbacks_for(*reason),
                source,
                scope,
                Cost::Constant,
            ),
        })
        .collect()
}

fn request_metrics(level: Level, gauges: &Gauges) -> RequestMetrics {
    const SCOPE: &str = "server:request_pool jobs (queued + running)";
    if level < Level::Basic {
        let reason = off_reason();
        let unavailable = || {
            Metric::unavailable(
                reason.clone(),
                Unit::Count,
                "server::pool::TaskPool::stats",
                SCOPE,
                Cost::Constant,
            )
        };
        return RequestMetrics {
            workers: unavailable(),
            pending: unavailable(),
            running: unavailable(),
            queued: unavailable(),
        };
    }
    RequestMetrics {
        workers: count(
            gauges.pool.workers,
            "server::pool::TaskPool::stats",
            SCOPE,
            Cost::Constant,
        ),
        pending: count(
            gauges.pool.pending,
            "server::pool::TaskPool::stats (pending gauge)",
            SCOPE,
            Cost::Constant,
        ),
        running: count(
            gauges.pool.running,
            "server::pool::TaskPool::stats (running gauge)",
            SCOPE,
            Cost::Constant,
        ),
        queued: count(
            gauges.pool.queued(),
            "server::pool::TaskPool::stats (pending - running)",
            SCOPE,
            Cost::Constant,
        ),
    }
}

fn process_metrics(level: Level, gauges: &Gauges) -> ProcessMetrics {
    const SCOPE_PID: &str = "process:hapx (all subsystems)";
    const SCOPE_RSS: &str = "process:hapx resident set (all subsystems, includes startup)";
    const SCOPE_HEAP: &str =
        "process:hapx allocator in-use bytes (all subsystems, allocator's own statistics)";
    if level < Level::Basic {
        let reason = off_reason();
        return ProcessMetrics {
            pid: Metric::unavailable(
                reason.clone(),
                Unit::Count,
                proc::PID_SOURCE,
                SCOPE_PID,
                Cost::Constant,
            ),
            rss_bytes: Metric::unavailable(
                reason.clone(),
                Unit::Bytes,
                proc::RSS_SOURCE,
                SCOPE_RSS,
                Cost::Syscall,
            ),
            heap_in_use_bytes: Metric::unavailable(
                reason.clone(),
                Unit::Bytes,
                proc::HEAP_IN_USE_SOURCE,
                SCOPE_HEAP,
                Cost::Allocator,
            ),
            heap_tracked_live_bytes: Metric::unavailable(
                reason.clone(),
                Unit::Bytes,
                alloc::TRACKED_LIVE_SOURCE,
                alloc::TRACKED_LIVE_SCOPE,
                Cost::Constant,
            ),
            heap_tracked_peak_bytes: Metric::unavailable(
                reason,
                Unit::Bytes,
                alloc::TRACKED_PEAK_SOURCE,
                alloc::TRACKED_PEAK_SCOPE,
                Cost::Constant,
            ),
        };
    }
    let sample = |outcome: &Result<u64, String>,
                  unit: Unit,
                  source: &'static str,
                  scope: &'static str,
                  cost: Cost| {
        match outcome {
            Ok(bytes) => Metric::measured(
                usize::try_from(*bytes).unwrap_or(usize::MAX),
                unit,
                Quantity::Measured,
                source,
                scope,
                cost,
            ),
            Err(reason) => Metric::unavailable(reason.clone(), unit, source, scope, cost),
        }
    };
    ProcessMetrics {
        pid: count(
            gauges.process.pid as usize,
            proc::PID_SOURCE,
            SCOPE_PID,
            Cost::Constant,
        ),
        rss_bytes: sample(
            &gauges.process.rss,
            Unit::Bytes,
            proc::RSS_SOURCE,
            SCOPE_RSS,
            Cost::Syscall,
        ),
        heap_in_use_bytes: sample(
            &gauges.process.heap_in_use,
            Unit::Bytes,
            proc::HEAP_IN_USE_SOURCE,
            SCOPE_HEAP,
            Cost::Allocator,
        ),
        heap_tracked_live_bytes: sample(
            &gauges.process.heap_tracked_live,
            Unit::Bytes,
            alloc::TRACKED_LIVE_SOURCE,
            alloc::TRACKED_LIVE_SCOPE,
            Cost::Constant,
        ),
        heap_tracked_peak_bytes: sample(
            &gauges.process.heap_tracked_peak,
            Unit::Bytes,
            alloc::TRACKED_PEAK_SOURCE,
            alloc::TRACKED_PEAK_SCOPE,
            Cost::Constant,
        ),
    }
}

// ------------------------------------------------------- object lifecycle

/// Why a class has no per-instance account.
fn no_per_instance_account() -> &'static str {
    "a green node is created by the parser without a per-instance account; only \
     the population reachable from the parse cache's resident parses is counted, \
     and only on an explicit deep request"
}

/// Why a class has no enumerable owner collection.
fn snapshot_is_handed_out() -> &'static str {
    "a snapshot is handed out by value to each request and the host keeps no \
     collection of them; the per-instance census is the only count"
}

/// Why a class's bytes are not reportable.
fn snapshot_has_no_bytes() -> &'static str {
    "a snapshot holds no byte account of its own: its inputs, documents and \
     models are Arc-shared with the host, and the retained bytes are reported on \
     the classes that own them"
}

/// Why an interner is not enumerable.
fn interner_is_stack_owned() -> &'static str {
    "a type arena is built per type request and owned by that request's stack; \
     the host keeps no collection of them"
}

/// Why an interner's bytes are not reportable.
fn interner_has_no_bytes() -> &'static str {
    "a type arena is owned by the request's stack, which the host cannot \
     enumerate; the arena keeps no byte account"
}

/// Why a snapshot's references are not enumerable.
fn snapshot_refs_not_enumerable() -> &'static str {
    "the host hands a snapshot to each caller by value and cannot enumerate its \
     clones; the per-instance census counts them instead"
}

/// Why an interner's references are not enumerable.
fn interner_refs_not_enumerable() -> &'static str {
    "a type arena is owned by the request's stack; the host holds no handle to \
     one and cannot count references to it"
}

/// Why the shared SDK model's owners are not enumerable.
fn sdk_owner_not_enumerable() -> &'static str {
    "the host and every snapshot hold the shared model through an Arc the host \
     cannot enumerate; the per-instance census counts the models instead"
}

/// Why the SDK model has no byte account.
fn sdk_model_has_no_bytes() -> &'static str {
    "the SDK model keeps package and declaration-path tables, not a byte \
     account; its retention is bounded by the SDK tree it indexed"
}

/// Why a snapshot-held field has no value right now.
fn no_published_snapshot() -> &'static str {
    "the host holds no published-inputs snapshot for the current revision, so no \
     snapshot pins this class right now"
}

/// Why a cache unit is not snapshot-held.
fn pinned_is_the_parse() -> &'static str {
    "the semantic cache's entry pins the parsed CST (syntax::parser::ParseOutput), \
     not the parse cache's ParsedFile wrapper, so a cache unit is never \
     snapshot-held"
}

/// One lifecycle field of one class, for the tables below.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClassField {
    LogicalEntries,
    Instances,
    References,
    HeldByCache,
    HeldBySnapshot,
    AccountedBytes,
}

/// The owner accessor a class field is read through.
fn class_source(class: LifecycleClass, field: ClassField) -> &'static str {
    use ClassField::{
        AccountedBytes, HeldByCache, HeldBySnapshot, Instances, LogicalEntries, References,
    };
    match (class, field) {
        // The account is read through one accessor, but the construction site it
        // counts is per class: a report has to name where the object is made.
        (_, Instances) => match class {
            LifecycleClass::ParseOutput => {
                "syntax::parser::parse_with_config / syntax::incremental::reparse_after_edit (lifecycle account)"
            }
            LifecycleClass::ParsedFile => {
                "analysis::snapshot::AnalysisSnapshot::parse_cached (lifecycle account)"
            }
            LifecycleClass::AnalysisSnapshot => {
                "analysis::snapshot::AnalysisSnapshot::new (lifecycle account)"
            }
            LifecycleClass::LoweredFile => {
                "analysis::query::LoweredFile::lower_inner (lifecycle account)"
            }
            LifecycleClass::TypeInterner => "analysis::ty::TyInterner::new (lifecycle account)",
            LifecycleClass::SdkModel => {
                "resolution::sdk::SdkModel::load_from / empty (lifecycle account)"
            }
            LifecycleClass::GreenNode => "analysis::query::ParseCache::cst_stats",
        },
        (LifecycleClass::ParseOutput, LogicalEntries | HeldByCache | AccountedBytes) => {
            "analysis::query::ParseCache::stats"
        }
        (LifecycleClass::ParsedFile, LogicalEntries | HeldByCache | AccountedBytes) => {
            "analysis::query::ParseCache::stats"
        }
        (LifecycleClass::ParseOutput, HeldBySnapshot) => {
            "analysis::snapshot::AnalysisSnapshot::lowering_stats (cache-external pins)"
        }
        (LifecycleClass::ParseOutput, References) => {
            "analysis::query::ParseCache::reference_stats (sum of Arc::strong_count over parse outputs)"
        }
        (LifecycleClass::ParsedFile, References) => {
            "analysis::query::ParseCache::reference_stats (sum of Arc::strong_count over cache units)"
        }
        (LifecycleClass::ParsedFile, HeldBySnapshot) => "analysis::query::ParsedFile",
        (LifecycleClass::AnalysisSnapshot, LogicalEntries | HeldBySnapshot) => {
            "analysis::host::AnalysisHost::published_inputs"
        }
        (LifecycleClass::AnalysisSnapshot, _) => "analysis::snapshot::AnalysisSnapshot",
        (LifecycleClass::LoweredFile, _) => "analysis::snapshot::AnalysisSnapshot::lowering_stats",
        (LifecycleClass::TypeInterner, _) => "analysis::ty::TyInterner::new",
        (LifecycleClass::SdkModel, LogicalEntries) => {
            "analysis::host::AnalysisHost::set_sdk (one model per host session)"
        }
        (LifecycleClass::SdkModel, _) => "resolution::sdk::SdkModel",
        (LifecycleClass::GreenNode, _) => "analysis::query::ParseCache::cst_stats",
    }
}

/// What reading a class field costs.
fn class_cost(class: LifecycleClass, field: ClassField) -> Cost {
    use ClassField::{
        AccountedBytes, HeldByCache, HeldBySnapshot, Instances, LogicalEntries, References,
    };
    match (class, field) {
        (LifecycleClass::GreenNode, _) => Cost::Collection,
        (_, Instances) => Cost::Constant,
        (LifecycleClass::LoweredFile, _) => Cost::Entries,
        (_, HeldBySnapshot | References) => Cost::Entries,
        (_, LogicalEntries | HeldByCache | AccountedBytes) => Cost::Constant,
    }
}

/// The lifecycle section: one entry per class in
/// [`LifecycleClass::ALL`](crate::metrics::LifecycleClass::ALL) order.
fn lifecycle_metrics(level: Level, gauges: &Gauges) -> LifecycleMetrics {
    LifecycleMetrics {
        classes: LifecycleClass::ALL
            .iter()
            .map(|class| {
                let reading = gauges
                    .lifecycle
                    .iter()
                    .find(|reading| reading.class == *class);
                object_lifecycle(level, *class, reading)
            })
            .collect(),
    }
}

/// One class's document entry.
///
/// Pure: every reason comes from the level, from the class, or from the
/// [`FieldGauge`] the collection already produced — never from a fresh read.
fn object_lifecycle(
    level: Level,
    class: LifecycleClass,
    gauge: Option<&ClassGauges>,
) -> ObjectLifecycle {
    let scope = class.scope();
    let census = class.coverage() == LifecycleCoverage::Census;
    let fallback;
    let gauge = match gauge {
        Some(gauge) => gauge,
        None => {
            fallback = missing_gauges(class);
            &fallback
        }
    };
    let field = |which: ClassField, gauge: &FieldGauge, unit: Unit, quantity: Quantity| {
        class_field(
            level,
            gauge,
            unit,
            quantity,
            class_source(class, which),
            scope,
            class_cost(class, which),
        )
    };
    let instance_source = class_source(class, ClassField::Instances);
    let instance_cost = class_cost(class, ClassField::Instances);
    let account = |value: usize| {
        if level == Level::Off {
            Metric::unavailable(
                off_reason(),
                Unit::Count,
                instance_source,
                scope,
                instance_cost,
            )
        } else {
            Metric::measured(
                value,
                Unit::Count,
                Quantity::Measured,
                instance_source,
                scope,
                instance_cost,
            )
        }
    };
    let (created, dropped, live, peak) = if census {
        (
            account(as_usize(gauge.reading.created)),
            account(as_usize(gauge.reading.dropped)),
            account(as_usize(gauge.reading.live)),
            account(as_usize(gauge.reading.peak)),
        )
    } else {
        let absent = |label: &str| {
            if level == Level::Off {
                Metric::unavailable(
                    off_reason(),
                    Unit::Count,
                    instance_source,
                    scope,
                    instance_cost,
                )
            } else {
                Metric::unavailable(
                    format!("{label}: {}", no_per_instance_account()),
                    Unit::Count,
                    instance_source,
                    scope,
                    instance_cost,
                )
            }
        };
        (
            absent("created"),
            absent("dropped"),
            field(
                ClassField::Instances,
                &gauge.reachable_live,
                Unit::Count,
                Quantity::Measured,
            ),
            absent("peak"),
        )
    };
    ObjectLifecycle {
        class: class.name().to_owned(),
        scope: scope.to_owned(),
        coverage: class.coverage().name().to_owned(),
        logical_entries: field(
            ClassField::LogicalEntries,
            &gauge.logical_entries,
            Unit::Count,
            Quantity::Measured,
        ),
        instances_created: created,
        instances_dropped: dropped,
        instances_live: live,
        instances_peak: peak,
        references: field(
            ClassField::References,
            &gauge.references,
            Unit::Count,
            Quantity::Measured,
        ),
        held_by_cache: field(
            ClassField::HeldByCache,
            &gauge.held_by_cache,
            Unit::Count,
            Quantity::Measured,
        ),
        held_by_snapshot: field(
            ClassField::HeldBySnapshot,
            &gauge.held_by_snapshot,
            Unit::Count,
            Quantity::Measured,
        ),
        // Every byte figure in this section is a structural estimate with the
        // owner's documented margin, never an allocator reading.
        accounted_bytes: field(
            ClassField::AccountedBytes,
            &gauge.accounted_bytes,
            Unit::Bytes,
            Quantity::Estimated,
        ),
    }
}

/// A class's all-absent reading, for a [`Gauges`] the collection did not fill.
///
/// A production collection always fills every entry of the class list; this
/// keeps [`assemble`] total and honest for a hand-built [`Gauges`], which is
/// what the level-table tests are, and it is built only on that path.
fn missing_gauges(class: LifecycleClass) -> ClassGauges {
    let reason = concat!(
        "no reading was collected for this class at this level; ",
        "a collection always fills every entry of the class list"
    )
    .to_owned();
    ClassGauges {
        class,
        reading: LifecycleReading::default(),
        logical_entries: FieldGauge::Absent(reason.clone()),
        held_by_cache: FieldGauge::Absent(reason.clone()),
        held_by_snapshot: FieldGauge::Absent(reason.clone()),
        accounted_bytes: FieldGauge::Absent(reason.clone()),
        references: FieldGauge::Absent(reason.clone()),
        reachable_live: FieldGauge::Absent(reason),
    }
}

/// One lifecycle field's envelope.
fn class_field(
    level: Level,
    gauge: &FieldGauge,
    unit: Unit,
    quantity: Quantity,
    source: &'static str,
    scope: &'static str,
    cost: Cost,
) -> Metric {
    if level == Level::Off {
        return Metric::unavailable(off_reason(), unit, source, scope, cost);
    }
    match gauge {
        FieldGauge::Value(value) => Metric::measured(*value, unit, quantity, source, scope, cost),
        FieldGauge::Gated(needed) => gated(level, *needed, unit, source, scope, cost),
        FieldGauge::Absent(reason) => {
            Metric::unavailable(reason.clone(), unit, source, scope, cost)
        }
    }
}

/// The owner readings the level-table tests distribute over the classes.
///
/// Values, not a host: exercising [`assemble`]'s table must not require a
/// cache, a snapshot or a parse, and the numbers exist only to make each
/// level's field set distinguishable.
#[cfg(test)]
fn fixture_readings(level: Level) -> LifecycleOwnerReadings {
    LifecycleOwnerReadings {
        cache_entries: 4,
        cache_accounted_bytes: 20_000,
        parse_cache_refs: (level >= Level::Deep).then_some(ParseCacheReferenceStats {
            parsed_file_refs: 9,
            parse_output_refs: 11,
        }),
        parse_cache_cst: (level >= Level::Deep).then_some(ParseCacheCstStats {
            walked_entries: 2,
            nodes_visited: 12,
            distinct_nodes: 8,
            node_handles: 13,
            container_elements: 20,
            tokens: 30,
            estimated_bytes: 40_000,
        }),
        snapshot: (level >= Level::Detailed).then_some(SnapshotPinStats {
            entries: 3,
            resident_bytes: 9_000,
            pinned_parse_bytes: 4_000,
            cache_external_pinned_entries: 2,
            cache_external_pinned_parse_bytes: 2_500,
            lowering_references: 6,
            evictions: 1,
        }),
        sdk_models_held: 1,
    }
}

/// A fully populated reading for tests.
///
/// `#[cfg(test)]` so a production build carries neither it nor its numbers: it
/// exists because exercising [`assemble`]'s whole table needs a `Gauges` whose
/// every optional read is `Some`, and building one from a real host per case
/// would test the host, not the table.
/// The census reading every class carries in the level-table fixture.
///
/// Fixed rather than read from the process-wide accounts: the table tests
/// assert on the shape and the gating, and a number another test's objects can
/// move would make them order-dependent.
#[cfg(test)]
const FIXTURE_READING: LifecycleReading = LifecycleReading {
    created: 100,
    dropped: 40,
    live: 60,
    peak: 80,
};

#[cfg(test)]
impl Gauges {
    /// A reading in which every level-appropriate field has a value.
    pub fn test_fixture(level: Level) -> Gauges {
        let workspace_index = if level >= Level::Basic {
            Some(crate::analysis::workspace_index::WorkspaceIndexStats {
                files: 11,
                edges: 5,
                targets: 3,
                skipped: 1,
                retained_bytes: 4096,
                peak_modules: 7,
                seam_reads: 0,
                complete: true,
            })
        } else {
            None
        };
        let backing_counts = LedgerCounts {
            mapped_files: 3,
            mapped_bytes: 300,
            owned_files: 5,
            owned_bytes: 500,
            reused_generations: 2,
            stale_generations: 1,
            refusals: std::collections::BTreeMap::from([
                (OwnedReason::Empty, 1),
                (OwnedReason::NotUtf8, 2),
            ]),
        };
        let index = if level >= Level::Basic {
            Some(PersistentIndexStats {
                available: true,
                warm_hits: 1,
                rebuilds: 1,
                updates: 2,
                unusable: 1,
                publish_failures: 0,
                last_failure: Some("a shard checksum did not match".to_owned()),
                files: 8,
                modules: 3,
                declarations: 11,
                members: 7,
                heritage_edges: 2,
                shards: 2,
                shard_bytes: 900,
                mapped_bytes: 700,
                resident_bytes: 120,
                sdk_declaration_inputs: 945,
                index_parse_bytes: 107 * 1024 * 1024,
            })
        } else {
            None
        };
        let diagnostics = if level >= Level::Basic {
            Some(WorkspaceDiagnosticReading {
                enumerated: 6390,
                planned: 2048,
                checked: 2048,
                truncated: true,
            })
        } else {
            None
        };
        Gauges {
            timestamp_ms: 1_700_000_000_000,
            revision: 42,
            vfs_known_files: 9,
            vfs_uri_bytes: (level >= Level::Deep).then_some(900),
            inputs: InputsStats {
                files: 8,
                dirs: 2,
                absent_files: 3,
                absent_dirs: 1,
                text_bytes: 1234,
            },
            parse_cache: ParseCacheStats {
                entries: 4,
                accounted_bytes: 20_000,
                budget_bytes: 1_000_000,
                hits: 6,
                evictions: 2,
            },
            parse_cache_segments: (level >= Level::Detailed).then_some(ParseCacheSegmentStats {
                protected_entries: 2,
                protected_bytes: 12_000,
                probationary_entries: 2,
            }),
            surface_token_bytes: None,
            semantic: SemanticCacheStats {
                budget_bytes: 2_000_000,
                entries: 3,
                resident_bytes: 30_000,
                pinned_parse_bytes: 21_000,
                lowering_hits: 7,
                lowering_builds: 2,
                lowering_joined: 1,
                binder_hits: 5,
                binder_builds: 1,
                body_hits: 3,
                body_builds: 1,
                body_joined: 2,
                body_bytes: 4_000,
                type_diagnostics_hits: 2,
                type_diagnostics_builds: 1,
                type_diagnostics_uncacheable: 1,
                diagnostics_bytes: 900,
                private_builds: 0,
                evictions: 1,
                superseded: 2,
                owner_hir_reuse_attempts: 4,
                owner_hir_hits: 9,
                owner_hir_misses: 2,
                owner_hir_fallbacks: 1,
                owner_hir_reuse_bytes: 5_000,
                owner_hir_reuse_entries: 2,
                owner_hir_reuse_evictions: 0,
                owner_hir_reuse_superseded: 3,
            },
            host: HostMetricsStats {
                revision: 42,
                open_documents: 2,
                open_document_text_bytes: 600,
                workspace_index_builds: 3,
                published_inputs_builds: 1,
                export_catalog_builds: 4,
                path_index_builds: 5,
                workspace_index,
                reparse: crate::syntax::incremental::ReparseStats {
                    hits: 5,
                    fallbacks: 2,
                    by_reason: {
                        // `ALL` is in index order, so its first entry is slot
                        // zero.
                        let mut by_reason = [0; FallbackReason::COUNT];
                        by_reason[0] = 2;
                        by_reason
                    },
                },
            },
            pool: RequestGauges::new(4, 3, 1),
            process: ProcessReading {
                pid: 4242,
                rss: Ok(10 * 1024 * 1024),
                heap_in_use: if level >= Level::Detailed {
                    Ok(6 * 1024 * 1024)
                } else {
                    Err(not_read_at_level(level, Level::Detailed))
                },
                heap_tracked_live: if level >= Level::Detailed {
                    Ok(5 * 1024 * 1024)
                } else {
                    Err(not_read_at_level(level, Level::Detailed))
                },
                heap_tracked_peak: if level >= Level::Detailed {
                    Ok(7 * 1024 * 1024)
                } else {
                    Err(not_read_at_level(level, Level::Detailed))
                },
            },
            lifecycle: {
                let mut classes = lifecycle_gauges(level, fixture_readings(level));
                for gauges in &mut classes {
                    gauges.reading = FIXTURE_READING;
                }
                classes
            },
            parse_cache_refs: fixture_readings(level).parse_cache_refs,
            parse_cache_cst: fixture_readings(level).parse_cache_cst,
            snapshot: fixture_readings(level).snapshot,
            backing: BackingGauges {
                policy: Some(BackingPolicy::trusted_files()),
                counts: Some(backing_counts),
                refusals: OwnedReason::ALL
                    .into_iter()
                    .map(|reason| {
                        let count = match reason {
                            OwnedReason::Empty => 1,
                            OwnedReason::NotUtf8 => 2,
                            _ => 0,
                        };
                        (reason, count)
                    })
                    .collect(),
                table: (level >= Level::Detailed).then_some(BackingBytes {
                    owned_files: 5,
                    owned_bytes: 500,
                    mapped_files: 3,
                    mapped_bytes: 300,
                }),
            },
            index,
            diagnostics,
        }
    }

    /// Replace the host's cached-index reading with `index`, keeping everything
    /// else, so `assemble`'s table can be exercised without building an index —
    /// which a snapshot must never do.
    pub fn with_workspace_index(
        mut self,
        index: Option<crate::analysis::workspace_index::WorkspaceIndexStats>,
    ) -> Gauges {
        self.host.workspace_index = index;
        self
    }

    /// Replace the last workspace pull's scope, so the
    /// diagnostics table can be exercised without a server.
    pub fn with_diagnostics(mut self, reading: Option<WorkspaceDiagnosticReading>) -> Gauges {
        self.diagnostics = reading;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gauges(level: Level) -> Gauges {
        Gauges::test_fixture(level)
    }

    #[test]
    fn surface_token_bytes_are_deep_only_and_optional_in_older_documents() {
        let mut readings = gauges(Level::Deep);
        readings.surface_token_bytes = Some(128);
        let basic = assemble(Level::Basic, readings.clone());
        assert_eq!(basic.semantic_cache.surface_token_bytes.value(), None);
        let deep = assemble(Level::Deep, readings);
        assert_eq!(deep.semantic_cache.surface_token_bytes.value(), Some(128));

        let mut legacy = serde_json::to_value(deep).unwrap();
        legacy["semantic_cache"]
            .as_object_mut()
            .unwrap()
            .remove("surface_token_bytes");
        let decoded: RuntimeStats = serde_json::from_value(legacy).unwrap();
        assert_eq!(decoded.semantic_cache.surface_token_bytes.value(), None);
    }

    #[test]
    fn every_level_produces_a_consistent_document_with_the_same_shape() {
        for level in [Level::Off, Level::Basic, Level::Detailed, Level::Deep] {
            let document = assemble(level, gauges(level));
            assert!(document.is_consistent(), "level {level:?}");
            assert_eq!(document.schema_version, SCHEMA_VERSION);
            assert_eq!(document.level, level);
            assert_eq!(document.revision, 42);
            let json = document.to_json().expect("serializes");
            let round_tripped = RuntimeStats::from_json(&json).expect("deserializes");
            assert_eq!(round_tripped, document);
            let value: serde_json::Value = serde_json::from_str(&json).unwrap();
            for field in [
                "schema_version",
                "level",
                "timestamp_ms",
                "revision",
                "consistency",
                "vfs",
                "parse_cache",
                "analysis",
                "lifecycle",
                "requests",
                "process",
                "backing",
                "index",
                "diagnostics",
            ] {
                assert!(value.get(field).is_some(), "missing {field} at {level:?}");
            }
            for section in [
                "vfs",
                "parse_cache",
                "analysis",
                "lifecycle",
                "requests",
                "process",
                "backing",
                "index",
            ] {
                assert!(value[section].is_object(), "{section} at {level:?}");
            }
        }
    }

    #[test]
    fn off_reads_nothing_and_says_so_on_every_field() {
        let document = assemble(Level::Off, gauges(Level::Off));
        assert_eq!(document.vfs.known_files.value(), None);
        assert_eq!(document.parse_cache.entries.value(), None);
        assert_eq!(document.analysis.workspace_index_builds.value(), None);
        assert_eq!(document.requests.pending.value(), None);
        assert_eq!(document.process.rss_bytes.value(), None);
        assert_eq!(document.backing.mapped_files.value(), None);
        assert_eq!(document.index.enabled.value(), None);
        assert!(document.consistency.producers.is_empty());
        let json = document.to_json().unwrap();
        assert!(json.contains("memory statistics are off"), "{json}");
        assert_eq!(document.process.rss_bytes.reason, Some(off_reason()));
    }

    #[test]
    fn off_ignores_gauges_that_were_somehow_collected() {
        // The level, not the gauges, decides: an `off` document can never leak
        // a value that a caller collected by mistake.
        let document = assemble(Level::Off, gauges(Level::Deep));
        assert_eq!(document.vfs.known_files.value(), None);
        assert_eq!(document.parse_cache.hits.value(), None);
        assert_eq!(document.process.pid.value(), None);
        assert!(document.is_consistent());
    }

    #[test]
    fn basic_reads_the_owner_accounts_and_leaves_the_costly_ones_unavailable() {
        let document = assemble(Level::Basic, gauges(Level::Basic));
        assert_eq!(document.vfs.known_files.value(), Some(9));
        assert_eq!(document.vfs.published_files.value(), Some(8));
        assert_eq!(document.vfs.published_file_text_bytes.value(), Some(1234));
        assert_eq!(document.vfs.open_documents.value(), Some(2));
        assert_eq!(document.vfs.open_document_text_bytes.value(), Some(600));
        assert_eq!(document.vfs.absent_file_probes.value(), Some(3));
        assert_eq!(document.parse_cache.entries.value(), Some(4));
        assert_eq!(document.parse_cache.budget_bytes.value(), Some(1_000_000));
        assert_eq!(document.parse_cache.hits.value(), Some(6));
        assert_eq!(document.parse_cache.evictions.value(), Some(2));
        assert_eq!(document.analysis.workspace_index.files.value(), Some(11));
        assert_eq!(document.requests.pending.value(), Some(3));
        assert_eq!(document.requests.running.value(), Some(1));
        assert_eq!(document.requests.queued.value(), Some(2));
        assert_eq!(document.process.rss_bytes.value(), Some(10 * 1024 * 1024));
        assert_eq!(document.backing.mode, "trusted-files");
        assert_eq!(
            document.backing.mapping_limit_bytes.value(),
            Some(64 * 1024 * 1024)
        );
        assert_eq!(document.backing.reused_generations.value(), Some(2));
        assert_eq!(
            document.backing.mapped_files.value(),
            None,
            "the table walk is detailed"
        );
        assert_eq!(
            document
                .backing
                .refusals
                .iter()
                .find(|entry| entry.reason == "empty-file")
                .and_then(|entry| entry.count.value()),
            Some(1)
        );
        assert_eq!(document.index.enabled.value(), Some(1));
        assert_eq!(document.index.available.value(), Some(1));
        assert_eq!(document.index.warm_hits.value(), Some(1));
        assert_eq!(document.index.modules.value(), Some(3));

        assert_eq!(document.vfs.uri_bytes.value(), None);
        assert_eq!(document.parse_cache.protected_entries.value(), None);
        assert_eq!(document.parse_cache.probationary_entries.value(), None);
        assert_eq!(document.process.heap_in_use_bytes.value(), None);
        assert!(
            document
                .parse_cache
                .protected_entries
                .reason
                .as_deref()
                .unwrap()
                .contains("`basic`")
        );
        assert_eq!(document.analysis.reparse_by_reason.len(), 0);
        assert_eq!(document.process.rss_bytes.quantity, Quantity::Measured);
    }

    #[test]
    fn detailed_opens_the_segment_split_and_the_allocator_reading() {
        let document = assemble(Level::Detailed, gauges(Level::Detailed));
        assert_eq!(document.parse_cache.protected_entries.value(), Some(2));
        assert_eq!(document.parse_cache.protected_bytes.value(), Some(12_000));
        assert_eq!(document.parse_cache.probationary_entries.value(), Some(2));
        assert_eq!(
            document.process.heap_in_use_bytes.value(),
            Some(6 * 1024 * 1024)
        );
        assert_eq!(
            document.analysis.workspace_index.peak_modules.value(),
            Some(7)
        );
        assert_eq!(document.analysis.workspace_index.complete.value(), Some(1));
        assert_eq!(document.backing.mapped_files.value(), Some(3));
        assert_eq!(document.backing.mapped_bytes.value(), Some(300));
        assert_eq!(document.backing.owned_files.value(), Some(5));
        assert_eq!(document.index.mapped_bytes.value(), Some(700));
        assert_eq!(
            document.analysis.reparse_by_reason.len(),
            FallbackReason::COUNT
        );
        assert_eq!(document.vfs.uri_bytes.value(), None);
        assert!(
            document
                .vfs
                .uri_bytes
                .reason
                .as_deref()
                .unwrap()
                .contains("`deep`")
        );
    }

    #[test]
    fn deep_adds_the_whole_collection_read_and_names_every_producer() {
        let document = assemble(Level::Deep, gauges(Level::Deep));
        assert_eq!(document.vfs.uri_bytes.value(), Some(900));
        assert_eq!(
            document.process.heap_in_use_bytes.value(),
            Some(6 * 1024 * 1024)
        );
        let producers: Vec<&str> = document
            .consistency
            .producers
            .iter()
            .map(|entry| entry.producer.as_str())
            .collect();
        assert!(
            producers.contains(&"base_db::Vfs::uri_bytes"),
            "{producers:?}"
        );
        assert!(
            producers.contains(&"analysis::query::ParseCache::segment_stats"),
            "{producers:?}"
        );
        assert!(
            producers.contains(&"metrics::proc::heap_in_use_bytes"),
            "{producers:?}"
        );
    }

    #[test]
    fn the_index_switch_off_is_a_measured_zero_and_an_unavailable_shape() {
        let mut gauges = gauges(Level::Detailed);
        gauges.index = None;
        let document = assemble(Level::Detailed, gauges);
        assert_eq!(document.index.enabled.value(), Some(0));
        assert_eq!(document.index.available.value(), Some(0));
        assert_eq!(document.index.warm_hits.value(), Some(0));
        assert_eq!(document.index.modules.value(), None);
        assert!(
            document
                .index
                .modules
                .reason
                .as_deref()
                .unwrap()
                .contains("switch is off")
        );
        assert_eq!(document.index.sdk_declaration_inputs.value(), Some(0));
        assert_eq!(document.index.index_parse_bytes.value(), Some(0));
        assert!(document.is_consistent());
    }

    /// the index's parse attribution is reported with its own
    /// quantities — a measured input count and an **estimated** byte figure in
    /// the parse cache's structural accounting — and the off shape is a
    /// measured zero, never a fabricated shape.
    #[test]
    fn the_index_parse_attribution_is_a_count_and_an_estimate() {
        let document = assemble(Level::Basic, gauges(Level::Basic));
        assert_eq!(document.index.sdk_declaration_inputs.value(), Some(945));
        assert_eq!(
            document.index.sdk_declaration_inputs.quantity,
            Quantity::Measured
        );
        assert_eq!(
            document.index.index_parse_bytes.value(),
            Some(107 * 1024 * 1024)
        );
        assert_eq!(
            document.index.index_parse_bytes.quantity,
            Quantity::Estimated,
            "the cache's per-entry accounting is an estimate, and the field says so"
        );
        assert!(
            document
                .index
                .index_parse_bytes
                .scope
                .contains("persistent_surface"),
            "the bytes are charged to the index's own scope: {:?}",
            document.index.index_parse_bytes.scope
        );
        assert!(document.is_consistent());
    }

    /// a field added to an **existing** section
    /// must leave an older document parseable. The field-level
    /// `#[serde(default)]` on `RuntimeStats::index` only runs when the whole
    /// section is absent; a document written before the two attribution fields
    /// existed carries the section, so `IndexMetrics`' **struct-level** default
    /// is what makes it read the missing fields as `unavailable` instead of
    /// failing to deserialize. The previous round tested only the whole-section
    /// case, which is exactly why this slipped through.
    #[test]
    fn an_older_index_section_missing_the_new_fields_reads_unavailable() {
        let document = assemble(Level::Basic, gauges(Level::Basic));
        let mut value: serde_json::Value =
            serde_json::from_str(&document.to_json().expect("serializes")).expect("json");
        {
            let index = value
                .get_mut("index")
                .and_then(serde_json::Value::as_object_mut)
                .expect("the document carries an index section");
            assert!(index.remove("sdk_declaration_inputs").is_some());
            assert!(index.remove("index_parse_bytes").is_some());
        }
        let older = RuntimeStats::from_json(&serde_json::to_string(&value).expect("json"))
            .expect("a document whose index section predates the fields still deserializes");
        for field in [
            &older.index.sdk_declaration_inputs,
            &older.index.index_parse_bytes,
        ] {
            assert_eq!(field.value(), None, "the missing field is not a zero");
            assert!(
                field
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("predates the persistent-index section"),
                "{field:?}"
            );
        }
        assert!(older.is_consistent());

        // The whole-section case the field-level default covers stays covered:
        // the two defaults are complementary, not interchangeable.
        let mut value: serde_json::Value =
            serde_json::from_str(&document.to_json().expect("serializes")).expect("json");
        value
            .as_object_mut()
            .expect("a document object")
            .remove("index");
        let no_section = RuntimeStats::from_json(&serde_json::to_string(&value).expect("json"))
            .expect("a document without the index section still deserializes");
        for field in [
            &no_section.index.sdk_declaration_inputs,
            &no_section.index.index_parse_bytes,
        ] {
            assert_eq!(
                field.value(),
                None,
                "the whole section defaults to unavailable"
            );
            assert!(
                field
                    .reason
                    .as_deref()
                    .unwrap_or("")
                    .contains("predates the persistent-index section"),
                "{field:?}"
            );
        }
        assert!(no_section.is_consistent());
    }

    /// the diagnostics section reports the **last** pull's scope and
    /// says "no pull has run" instead of publishing zeroes for one that never
    /// did.
    #[test]
    fn the_diagnostics_section_reports_the_last_workspace_pull() {
        let reading = WorkspaceDiagnosticReading {
            enumerated: 6390,
            planned: 2048,
            checked: 2048,
            truncated: true,
        };
        let document = assemble(
            Level::Basic,
            gauges(Level::Basic).with_diagnostics(Some(reading)),
        );
        assert_eq!(document.diagnostics.enumerated.value(), Some(6390));
        assert_eq!(document.diagnostics.planned.value(), Some(2048));
        assert_eq!(document.diagnostics.checked.value(), Some(2048));
        assert_eq!(document.diagnostics.truncated.value(), Some(1));
        assert!(document.is_consistent());

        let none = assemble(Level::Basic, gauges(Level::Basic).with_diagnostics(None));
        for field in [
            &none.diagnostics.enumerated,
            &none.diagnostics.planned,
            &none.diagnostics.checked,
            &none.diagnostics.truncated,
        ] {
            assert_eq!(field.value(), None, "no pull ran, so nothing is reported");
            assert!(
                field
                    .reason
                    .as_deref()
                    .unwrap()
                    .contains("no workspace/diagnostic pull"),
                "{field:?}"
            );
        }
        assert!(none.is_consistent());

        let off = assemble(
            Level::Off,
            gauges(Level::Off).with_diagnostics(Some(reading)),
        );
        assert_eq!(off.diagnostics.truncated.value(), None);
        assert_eq!(
            off.diagnostics.truncated.reason.as_deref(),
            Some(off_reason().as_str())
        );
        assert!(off.is_consistent());
    }

    #[test]
    fn the_backing_section_never_fabricates_a_refusal_count_without_a_decorator() {
        let mut gauges = gauges(Level::Detailed);
        gauges.backing = BackingGauges::default();
        let document = assemble(Level::Detailed, gauges);
        assert_eq!(document.backing.mode, "owned");
        assert_eq!(document.backing.mapped_files.value(), None);
        for entry in &document.backing.refusals {
            assert_eq!(entry.count.value(), None, "{} was fabricated", entry.reason);
            assert!(
                entry
                    .count
                    .reason
                    .as_deref()
                    .unwrap()
                    .contains("no mapped backing decorator")
            );
        }
        assert!(document.is_consistent());
    }

    #[test]
    fn every_refusal_reason_is_present_in_stable_order() {
        for level in [Level::Off, Level::Basic, Level::Detailed] {
            let document = assemble(level, gauges(level));
            let reasons: Vec<&str> = document
                .backing
                .refusals
                .iter()
                .map(|entry| entry.reason.as_str())
                .collect();
            assert_eq!(
                reasons,
                OwnedReason::ALL.map(|reason| reason.as_str()).to_vec(),
                "level {level:?}"
            );
        }
    }

    #[test]
    fn a_producer_that_holds_nothing_is_unavailable_not_zero() {
        let mut gauges = gauges(Level::Deep);
        gauges.host.workspace_index = None;
        let document = assemble(Level::Deep, gauges);
        assert_eq!(document.analysis.workspace_index.files.value(), None);
        assert_eq!(
            document.analysis.workspace_index.retained_bytes.value(),
            None
        );
        let reason = document
            .analysis
            .workspace_index
            .files
            .reason
            .as_deref()
            .unwrap();
        assert!(reason.contains("not held"), "{reason}");
        assert!(reason.contains("never builds"), "{reason}");
    }

    #[test]
    fn a_failed_process_reading_becomes_a_reason_not_a_zero() {
        let mut gauges = gauges(Level::Detailed);
        gauges.process.rss = Err("proc_pidinfo returned 0 bytes".to_owned());
        gauges.process.heap_in_use = Err("mallinfo2 unavailable".to_owned());
        let document = assemble(Level::Detailed, gauges);
        assert_eq!(document.process.rss_bytes.value(), None);
        assert_eq!(
            document.process.rss_bytes.reason.as_deref(),
            Some("proc_pidinfo returned 0 bytes")
        );
        assert_eq!(
            document.process.heap_in_use_bytes.reason.as_deref(),
            Some("mallinfo2 unavailable")
        );
        assert!(document.is_consistent());
    }

    /// The counted-heap pair is a third quantity with its own source and scope,
    /// read with the other heap fields — and at a level that did not read it, it
    /// names the level rather than reporting a zero.
    #[test]
    fn the_counted_heap_pair_is_gated_with_the_other_heap_readings() {
        let detailed = assemble(Level::Detailed, gauges(Level::Detailed));
        assert_eq!(
            detailed.process.heap_tracked_live_bytes.value(),
            Some(5 * 1024 * 1024)
        );
        assert_eq!(
            detailed.process.heap_tracked_peak_bytes.value(),
            Some(7 * 1024 * 1024)
        );
        assert_eq!(
            detailed.process.heap_tracked_live_bytes.quantity,
            Quantity::Measured
        );
        assert_eq!(
            detailed.process.heap_tracked_live_bytes.cost,
            Cost::Constant,
            "the counted reading is two atomic loads, not a system or allocator call"
        );
        for (counted, other) in [
            (
                &detailed.process.heap_tracked_live_bytes,
                &detailed.process.rss_bytes,
            ),
            (
                &detailed.process.heap_tracked_live_bytes,
                &detailed.process.heap_in_use_bytes,
            ),
            (
                &detailed.process.heap_tracked_peak_bytes,
                &detailed.process.heap_tracked_live_bytes,
            ),
        ] {
            assert_ne!(counted.source, other.source, "{counted:?}");
            assert_ne!(counted.scope, other.scope, "{counted:?}");
        }
        assert!(
            detailed
                .process
                .heap_tracked_peak_bytes
                .scope
                .contains("never one request's peak"),
            "the peak refuses the per-request reading"
        );

        let basic = assemble(Level::Basic, gauges(Level::Basic));
        assert_eq!(basic.process.rss_bytes.value(), Some(10 * 1024 * 1024));
        for counted in [
            &basic.process.heap_tracked_live_bytes,
            &basic.process.heap_tracked_peak_bytes,
        ] {
            assert_eq!(counted.value(), None);
            assert!(
                counted
                    .reason
                    .as_deref()
                    .is_some_and(|reason| reason.contains("`detailed`")),
                "{counted:?}"
            );
        }

        let off = assemble(Level::Off, gauges(Level::Off));
        for counted in [
            &off.process.heap_tracked_live_bytes,
            &off.process.heap_tracked_peak_bytes,
        ] {
            assert_eq!(counted.value(), None);
            assert_eq!(counted.reason.as_deref(), Some(off_reason().as_str()));
        }
    }

    #[test]
    fn capacity_entries_is_never_fabricated_at_any_level() {
        for level in [Level::Basic, Level::Detailed, Level::Deep] {
            let document = assemble(level, gauges(level));
            assert_eq!(
                document.parse_cache.capacity_entries.value(),
                None,
                "{level:?} must not invent an entry-count capacity"
            );
            assert!(
                document
                    .parse_cache
                    .capacity_entries
                    .reason
                    .as_deref()
                    .unwrap()
                    .contains("undefined")
            );
        }
    }

    #[test]
    fn queued_never_underflows_even_with_an_impossible_gauge() {
        assert_eq!(RequestGauges::new(1, 0, 0).queued(), 0);
        assert_eq!(RequestGauges::new(1, 0, 3).queued(), 0);
    }

    #[test]
    fn estimates_are_labelled_estimated_and_measurements_measured() {
        let document = assemble(Level::Basic, gauges(Level::Basic));
        assert_eq!(
            document.parse_cache.accounted_bytes.quantity,
            Quantity::Estimated
        );
        assert_eq!(document.parse_cache.entries.quantity, Quantity::Measured);
        assert_eq!(
            document.analysis.workspace_index.retained_bytes.quantity,
            Quantity::Measured
        );
    }

    /// One class's entry from an assembled document.
    fn class_entry(document: &RuntimeStats, class: LifecycleClass) -> &ObjectLifecycle {
        document
            .lifecycle
            .classes
            .iter()
            .find(|entry| entry.class == class.name())
            .unwrap_or_else(|| panic!("{} is in the class list", class.name()))
    }

    #[test]
    fn every_level_names_every_inventoried_class_once() {
        for level in [Level::Off, Level::Basic, Level::Detailed, Level::Deep] {
            let document = assemble(level, gauges(level));
            let names: Vec<&str> = document
                .lifecycle
                .classes
                .iter()
                .map(|entry| entry.class.as_str())
                .collect();
            let expected: Vec<&str> = LifecycleClass::ALL
                .iter()
                .map(|class| class.name())
                .collect();
            assert_eq!(names, expected, "{level:?}");
            for entry in &document.lifecycle.classes {
                assert!(!entry.scope.is_empty(), "{entry:?}");
                assert!(
                    entry.coverage == "per_instance_census"
                        || entry.coverage == "reachable_structural_estimate",
                    "{entry:?}"
                );
            }
        }
    }

    #[test]
    fn off_reports_every_lifecycle_field_unavailable_with_the_off_reason() {
        let document = assemble(Level::Off, gauges(Level::Off));
        for entry in &document.lifecycle.classes {
            for field in [
                &entry.logical_entries,
                &entry.instances_created,
                &entry.instances_dropped,
                &entry.instances_live,
                &entry.instances_peak,
                &entry.references,
                &entry.held_by_cache,
                &entry.held_by_snapshot,
                &entry.accounted_bytes,
            ] {
                assert_eq!(field.value(), None, "{entry:?}");
                assert_eq!(field.reason.as_deref(), Some(off_reason().as_str()));
            }
        }
    }

    #[test]
    fn basic_reads_the_census_and_gates_the_traversals() {
        let document = assemble(Level::Basic, gauges(Level::Basic));
        let parse = class_entry(&document, LifecycleClass::ParseOutput);
        assert_eq!(parse.logical_entries.value(), Some(4));
        assert_eq!(parse.instances_created.value(), Some(100));
        assert_eq!(parse.instances_live.value(), Some(60));
        assert_eq!(parse.instances_peak.value(), Some(80));
        assert_eq!(parse.instances_dropped.value(), Some(40));
        assert_eq!(parse.held_by_cache.value(), Some(4));
        assert_eq!(parse.accounted_bytes.value(), Some(20_000));
        assert_eq!(
            parse.accounted_bytes.quantity,
            Quantity::Estimated,
            "a structural byte walk is an estimate, never an allocation reading"
        );
        // The snapshot-held reading walks a memo, so basic names detailed.
        assert_eq!(parse.held_by_snapshot.value(), None);
        assert!(
            parse
                .held_by_snapshot
                .reason
                .as_deref()
                .unwrap()
                .contains("`detailed`"),
            "{:?}",
            parse.held_by_snapshot.reason
        );
        // References sum strong counts, so basic names deep.
        assert_eq!(parse.references.value(), None);
        assert!(
            parse
                .references
                .reason
                .as_deref()
                .unwrap()
                .contains("`deep`")
        );
    }

    #[test]
    fn detailed_opens_the_snapshot_held_reading_but_not_the_reference_sum() {
        let document = assemble(Level::Detailed, gauges(Level::Detailed));
        let parse = class_entry(&document, LifecycleClass::ParseOutput);
        assert_eq!(parse.held_by_snapshot.value(), Some(2));
        assert_eq!(parse.references.value(), None);
        let lowered = class_entry(&document, LifecycleClass::LoweredFile);
        assert_eq!(lowered.logical_entries.value(), Some(3));
        assert_eq!(lowered.held_by_snapshot.value(), Some(3));
        assert_eq!(lowered.accounted_bytes.value(), Some(5_000));
    }

    #[test]
    fn deep_opens_the_reference_sum_and_the_cst_walk() {
        let document = assemble(Level::Deep, gauges(Level::Deep));
        let parse = class_entry(&document, LifecycleClass::ParseOutput);
        assert_eq!(parse.references.value(), Some(11));
        let file = class_entry(&document, LifecycleClass::ParsedFile);
        assert_eq!(file.references.value(), Some(9));
        let greens = class_entry(&document, LifecycleClass::GreenNode);
        assert_eq!(greens.logical_entries.value(), Some(12));
        assert_eq!(greens.instances_live.value(), Some(8));
        assert_eq!(greens.references.value(), Some(13));
        assert_eq!(greens.held_by_cache.value(), Some(8));
        assert_eq!(greens.accounted_bytes.value(), Some(40_000));
    }

    #[test]
    fn a_structural_class_publishes_its_coverage_and_never_fabricates_lifecycle() {
        let document = assemble(Level::Deep, gauges(Level::Deep));
        let greens = class_entry(&document, LifecycleClass::GreenNode);
        assert_eq!(greens.coverage, "reachable_structural_estimate");
        for field in [
            &greens.instances_created,
            &greens.instances_dropped,
            &greens.instances_peak,
        ] {
            assert_eq!(field.value(), None, "no per-instance account");
            assert!(
                field
                    .reason
                    .as_deref()
                    .unwrap()
                    .contains("without a per-instance account"),
                "{:?}",
                field.reason
            );
        }
        // The reachable population is a count, not an estimate: the estimate is
        // the byte figure, and `coverage` says the population is scoped.
        assert_eq!(greens.instances_live.value(), Some(8));
        assert_eq!(greens.instances_live.quantity, Quantity::Measured);
    }

    #[test]
    fn no_lifecycle_field_claims_a_measured_byte_reading() {
        // Bytes in this section are structural estimates with the owner's
        // documented margin; a "measured" byte figure would be a claim that a
        // metric is an allocator or heap reading, which none of them is.
        for level in [Level::Basic, Level::Detailed, Level::Deep] {
            let document = assemble(level, gauges(level));
            for entry in &document.lifecycle.classes {
                if entry.accounted_bytes.value().is_some() {
                    assert_eq!(
                        entry.accounted_bytes.quantity,
                        Quantity::Estimated,
                        "{} at {level:?}",
                        entry.class
                    );
                }
            }
        }
    }

    #[test]
    fn a_class_with_no_cache_owner_reports_a_real_zero_not_a_reason() {
        let document = assemble(Level::Detailed, gauges(Level::Detailed));
        let snapshot = class_entry(&document, LifecycleClass::AnalysisSnapshot);
        assert_eq!(snapshot.held_by_cache.value(), Some(0));
        assert_eq!(snapshot.held_by_cache.reason, None);
        assert!(
            snapshot.logical_entries.value().is_none(),
            "the host keeps no collection of snapshots"
        );
        assert!(
            snapshot
                .logical_entries
                .reason
                .as_deref()
                .unwrap()
                .contains("handed out by value")
        );
    }

    #[test]
    fn a_census_class_publishes_its_own_account_and_its_scope() {
        let document = assemble(Level::Basic, gauges(Level::Basic));
        let snapshot = class_entry(&document, LifecycleClass::AnalysisSnapshot);
        assert_eq!(snapshot.coverage, "per_instance_census");
        assert_eq!(snapshot.instances_live.value(), Some(60));
        assert_eq!(snapshot.instances_live.unit, Unit::Count);
        assert_eq!(
            snapshot.instances_live.scope,
            LifecycleClass::AnalysisSnapshot.scope()
        );
    }

    #[test]
    fn with_workspace_index_replaces_only_the_index_reading() {
        let gauges = gauges(Level::Basic).with_workspace_index(None);
        assert_eq!(gauges.host.workspace_index, None);
        assert_eq!(gauges.host.open_documents, 2);
        let document = assemble(Level::Basic, gauges);
        assert_eq!(document.analysis.workspace_index.files.value(), None);
    }
}
