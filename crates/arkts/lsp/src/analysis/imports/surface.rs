//! The live public-surface generation behind identifier completion (issue
//!
//! # The problem this cell removes
//!
//! The identifier-completion path (`auto_import_items` and the named-clause
//! path) asks [`AnalysisSnapshot::import_catalog`] for the export catalog. Until
//! this cell, that catalog was **revision-scoped**: every edit installed a fresh
//! cell, so the next completion enumerated every module and assembled every
//! export surface — including the SDK's. A body, comment or whitespace edit that
//! changed no module's public surface still paid that price.
//!
//! [`LiveSurfaceCell`] is the one owner of the live generation. It survives
//! revision moves, and it decides what an edit invalidates from the **semantic**
//! surface of the files that actually moved, never from the global revision:
//!
//! * a text move that leaves a module's published surface byte-identical
//!   (a function body, a comment, indentation) assembles nothing and answers the
//!   same catalog value, recording the new content digest so the next edit
//!   compares against the right predecessor;
//! * a surface move dirties exactly the modules that consumed the moved file —
//!   the dependency record the assembly wrote ([`catalog::CatalogBuild::consumed`])
//!   is the graph — and the wave stops as soon as a reassembled row equals the
//!   previous one, so an unchanged recomputation cannot propagate;
//! * a change no path names (an SDK/project/config replacement, a resource or
//!   dependency surface, a load's completeness claim) is attributed
//!   [`Change::Structural`] by the host and rebuilds the generation from source,
//!   because such a change can move every module's identity.
//!
//! # Semantic identity vs position mapping
//!
//! A module row carries both the meaning of its published names and the ranges
//! they occupy. [`SurfaceDigests`] keeps the two apart: the semantic half hashes
//! names, kinds, spaces, forms, signatures, declaration *files*, `export *`
//! edges and import edges; the position half hashes only declaration ranges.
//! Both are taken from the very rows an assembly produced (never a second
//! export-table walk), so "semantic unchanged" means exactly "the row differs at
//! most in ranges". The counters report the two classes separately
//! ([`SurfaceCounters::module_surface_assemblies`] against
//! [`SurfaceCounters::position_only_assemblies`]).
//!
//! A moved range still reassembles the affected rows, because a re-exported
//! declaration's range is part of the consumer's row identity (candidate dedup
//! keys on the declaration site); what a position-only move never does is claim
//! that the *semantics* moved.
//!
//! # Reuse, not a second truth
//!
//! A full generation is assembled by [`catalog::build_catalog_with_list`], the
//! same single assembly path a cold build and the persistent index use, with the
//! same `assemble_surface`/`collect_exports` projection. A targeted publish
//! applies that same projection to the wave alone
//! ([`catalog::assemble_wave`]) and replaces the wave's rows **in place** in the
//! generation's row table, so the carried rows are the previous generation's
//! own values and no second derivation of a surface exists. The module list is
//! [`enumerate_module_list`] — the path-level derivation the catalog and the
//! path/package index share — cached across edits and re-derived only on a
//! structural change. Nothing here re-derives a symbol or a specifier.
//!
//! # Equivalence and readiness
//!
//! [`SurfaceLimits::force_full_rebuild`] is the oracle/"index off" entry: every
//! ask rebuilds from source through the same assembly path, and the test suite
//! compares the two answers field for field. A generation whose project table is
//! incomplete keeps the catalog's own coverage gaps; the cell never turns an
//! unready or partial table into an empty complete answer.
//!
//! # Cost discipline
//!
//! The keystroke path is `O(paths reported by one edit)`: digest the edited file,
//! compare against the recorded predecessor, and return the held `Arc<ImportCatalog>`
//! when nothing semantic moved. A publish is `O(the wave and its consumers)`:
//! the generation carries the per-module indexes a publish needs (row positions,
//! the two directions of the dependency record, traversal holes, completeness
//! flags and the catalog's accounting), so a fixed local edit replaces its
//! fanout's rows instead of re-deriving every listed module. The only linear
//! publish is the deep-copy fallback, taken when a caller still holds the
//! previous `Arc`; `publish_rows_visited` reports it. Disk, hashing of unrelated
//! files, shard encoding and full-directory verification live in the persistent
//! index ([`crate::index`]), never here: this cell holds rows, not files, and it
//! writes nothing.
//!
//! [`AnalysisSnapshot::import_catalog`]: crate::analysis::snapshot::AnalysisSnapshot::import_catalog
//! [`catalog::CatalogBuild::consumed`]: super::catalog::CatalogBuild

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use super::catalog::{
    CatalogBuild, CatalogModule, CoverageGap, ImportCatalog, ImportCatalogStats, ImportCoverage,
    ModuleTier, SurfaceDigests, assemble_wave, build_catalog_with_list, coverage_from_truncated,
    own_catalog_digests, row_retained_bytes,
};
use super::path_index::{ModuleList, enumerate_module_list};
use crate::analysis::module_graph::ModuleGraph;
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::base_db::path_key;

/// How many revision moves the pending-change log keeps before it collapses to
/// one structural marker.
///
/// The log is how a query that did not run between two revisions learns what
/// moved; a session that edits for a long time without asking is exactly what a
/// collapse must handle without unbounded growth. Collapsing is safe — the next
/// ask rebuilds from source — and bounded, which is what the cell owes a
/// long-lived editor process.
const MAX_PENDING_REVISIONS: usize = 1024;

/// A plain, `Copy` reading of the live public-surface counters.
///
/// Taken without holding the cell's lock: every field is one atomic load and the
/// reading is a value the caller owns. Every number except
/// [`publish_duration_nanos`](Self::publish_duration_nanos) is
/// **request-level deterministic state** — a count of work this session did, in
/// a fixed scenario, so two runs over equal inputs report equal numbers. It is
/// not a sampler metric: no wall clock, no heap sample, no timing enters those
/// counts, and no answer is ever read from any of them. report
/// consumes these values.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SurfaceCounters {
    /// How many times the cell built a catalog **from source**: the cold build,
    /// and every structural/fallback rebuild. A body-only edit leaves this at
    /// zero, which is the measurement the issue exists for.
    pub catalog_builds: usize,
    /// How many module surfaces the cell assembled, cold builds included. It
    /// counts *assemblies*, not modules held: a reused row is not an assembly.
    pub module_surface_assemblies: usize,
    /// The SDK-tier subset of [`module_surface_assemblies`](Self::module_surface_assemblies)
    /// (kit barrels and `@ohos.*` entries). The stable SDK layer is counted
    /// apart from the user overlay precisely so "an unrelated edit assembled no
    /// SDK surface" is observable.
    pub sdk_surface_assemblies: usize,
    /// Module and export rows visited by the assemblies: `1 + exports` for each
    /// assembled module. Reused rows contribute nothing.
    pub rows_visited: usize,
    /// Export entries materialised into a presented catalog view. A cache hit
    /// contributes nothing; a targeted rebuild pays only the rows it assembled,
    /// because the rows it did not assemble move into the replacement generation
    /// When a caller still holds the previous generation the cell
    /// falls back to a deep copy, and that copy's entries are counted too.
    pub entries_materialised: usize,
    /// Catalog acquisitions by candidate-producing features. Each is one
    /// identifier/named-clause completion asking for the live surface.
    pub candidate_queries: usize,
    /// Asks answered from a held generation with no assembly at all.
    pub cache_hits: usize,
    /// Asks that had to build or assemble something.
    pub cache_misses: usize,
    /// Full from-source rebuilds: the cold build and every structural
    /// replacement. Equal to [`catalog_builds`](Self::catalog_builds).
    pub exact_rebuilds: usize,
    /// Asks that could not be answered incrementally and rebuilt from source:
    /// a delta the log could no longer prove, a path the generation did not
    /// know, a file that no longer loads, a stale (older) snapshot.
    pub fallback_rebuilds: usize,
    /// Asks that applied a path-attributed delta and assembled at least one
    /// module.
    pub targeted_rebuilds: usize,
    /// Module assemblies whose **own file** moved only in declaration
    /// positions (the semantic digest was unchanged). A subset of
    /// [`module_surface_assemblies`](Self::module_surface_assemblies).
    ///
    /// A re-exporting consumer is reassembled too when its copied declaration
    /// ranges move — a stale range would make one declaration look like two
    /// candidates — but that consumer's own file did not move, so it is counted
    /// only in [`module_surface_assemblies`](Self::module_surface_assemblies).
    /// `position_only_assemblies` is therefore the attribution of the *move*,
    /// not of every assembly the move reached.
    pub position_only_assemblies: usize,
    /// Generations the cell holds **now**: zero when no generation is held
    /// (before the first ask, or after a cancelled ask consumed the held one),
    /// otherwise exactly one. The cell replaces rather than accumulates, so this
    /// is the bounded state a report can read: it can never exceed one.
    pub resident_generations: usize,
    /// Module rows in the held generation (0 when none is held).
    pub resident_modules: usize,
    /// Export entries in the held generation (0 when none is held).
    pub resident_entries: usize,
    /// Estimated bytes the held generation retains, read from the catalog's own
    /// [`ImportCatalogStats::retained_bytes`] (0 when none is held). An
    /// estimate in the same sense the catalog's own figure is: owned paths,
    /// names and signatures, not an allocator reading.
    pub resident_bytes: usize,
    /// Generations the cell installed: the cold build and every targeted or
    /// structural replacement. A reused generation is not installed again, and
    /// a cancelled ask installs nothing.
    pub generations_installed: usize,
    /// Generations the cell **released**: every installed generation it
    /// replaced, the generation a cancelled ask consumed and did not restore,
    /// and the oracle switch's per-ask replacement. A reused generation is not
    /// released.
    pub generations_released: usize,
    /// Export entries of the released generations, summed. It is the evidence
    /// that a replaced generation's rows left the cell instead of being kept
    /// beside the new one.
    pub released_entries: usize,
    /// Rows the **publish path** processed: the rows of the wave a targeted
    /// publish reassembled, plus the whole row table when the deep-copy
    /// fallback had to clone it. A cold build publishes every row; a fixed
    /// local edit publishes its fanout, never the project.
    ///
    /// It is the counter that makes "the targeted publish does not touch every
    /// listed module" a deterministic assertion instead of a wall-clock claim
    pub publish_rows_visited: usize,
    /// Monotonic total of the wall time spent **publishing** the generations
    /// the cell installed, in nanoseconds.
    ///
    /// It is the one field that is not a deterministic count: one monotonic
    /// clock reading per published generation, never read by an answer and not
    /// asserted by the layered work gate. It starts when the producing call
    /// (`build_full`/`reassemble`) starts and stops at the install that makes
    /// the result the cell's answer, so it covers the work a cold or targeted
    /// publish actually did. A reused generation publishes nothing and adds
    /// zero; a generation a cancelled ask discarded was never published and
    /// adds zero too. The number of samples behind the total is
    /// [`generations_installed`](Self::generations_installed).
    pub publish_duration_nanos: u64,
}

/// The atomic store behind [`SurfaceCounters`].
#[derive(Debug, Default)]
struct CounterStore {
    catalog_builds: AtomicUsize,
    module_surface_assemblies: AtomicUsize,
    sdk_surface_assemblies: AtomicUsize,
    rows_visited: AtomicUsize,
    entries_materialised: AtomicUsize,
    candidate_queries: AtomicUsize,
    cache_hits: AtomicUsize,
    cache_misses: AtomicUsize,
    exact_rebuilds: AtomicUsize,
    fallback_rebuilds: AtomicUsize,
    targeted_rebuilds: AtomicUsize,
    position_only_assemblies: AtomicUsize,
    resident_generations: AtomicUsize,
    resident_modules: AtomicUsize,
    resident_entries: AtomicUsize,
    resident_bytes: AtomicUsize,
    generations_installed: AtomicUsize,
    generations_released: AtomicUsize,
    released_entries: AtomicUsize,
    publish_rows_visited: AtomicUsize,
    publish_duration_nanos: AtomicU64,
}

impl CounterStore {
    fn add(counter: &AtomicUsize, amount: usize) {
        counter.fetch_add(amount, Ordering::Relaxed);
    }

    fn snapshot(&self) -> SurfaceCounters {
        SurfaceCounters {
            catalog_builds: self.catalog_builds.load(Ordering::Relaxed),
            module_surface_assemblies: self.module_surface_assemblies.load(Ordering::Relaxed),
            sdk_surface_assemblies: self.sdk_surface_assemblies.load(Ordering::Relaxed),
            rows_visited: self.rows_visited.load(Ordering::Relaxed),
            entries_materialised: self.entries_materialised.load(Ordering::Relaxed),
            candidate_queries: self.candidate_queries.load(Ordering::Relaxed),
            cache_hits: self.cache_hits.load(Ordering::Relaxed),
            cache_misses: self.cache_misses.load(Ordering::Relaxed),
            exact_rebuilds: self.exact_rebuilds.load(Ordering::Relaxed),
            fallback_rebuilds: self.fallback_rebuilds.load(Ordering::Relaxed),
            targeted_rebuilds: self.targeted_rebuilds.load(Ordering::Relaxed),
            position_only_assemblies: self.position_only_assemblies.load(Ordering::Relaxed),
            resident_generations: self.resident_generations.load(Ordering::Relaxed),
            resident_modules: self.resident_modules.load(Ordering::Relaxed),
            resident_entries: self.resident_entries.load(Ordering::Relaxed),
            resident_bytes: self.resident_bytes.load(Ordering::Relaxed),
            generations_installed: self.generations_installed.load(Ordering::Relaxed),
            generations_released: self.generations_released.load(Ordering::Relaxed),
            released_entries: self.released_entries.load(Ordering::Relaxed),
            publish_rows_visited: self.publish_rows_visited.load(Ordering::Relaxed),
            publish_duration_nanos: self.publish_duration_nanos.load(Ordering::Relaxed),
        }
    }

    /// Record the shape of the generation the cell holds now: exactly one, with
    /// its module/entry/byte accounting, or none at all.
    ///
    /// It is a store, not an addition: a replacement overwrites the previous
    /// reading, which is what makes "the held generation never accumulates"
    /// observable without keeping history.
    fn record_resident(&self, catalog: Option<&ImportCatalog>) {
        let (generations, modules, entries, bytes) = match catalog {
            Some(catalog) => {
                let stats = catalog.stats();
                (1usize, stats.modules, stats.exports, stats.retained_bytes)
            }
            None => (0, 0, 0, 0),
        };
        self.resident_generations
            .store(generations, Ordering::Relaxed);
        self.resident_modules.store(modules, Ordering::Relaxed);
        self.resident_entries.store(entries, Ordering::Relaxed);
        self.resident_bytes.store(bytes, Ordering::Relaxed);
    }

    /// Record one installed generation.
    fn record_install(&self) {
        Self::add(&self.generations_installed, 1);
    }

    /// Record how long producing the generation that was just installed took.
    ///
    /// This is the cell's only wall-clock reading. It is taken from a monotonic
    /// clock, never feeds an answer, and is deliberately not part of the
    /// deterministic gate: a report reads it as a supporting observation, not as
    /// a verdict.
    fn record_publish(&self, started: Instant) {
        let nanos = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        self.publish_duration_nanos
            .fetch_add(nanos, Ordering::Relaxed);
    }

    /// Record that a generation the cell held was released, with the entries it
    /// carried. The caller has already dropped the cell's reference; this is
    /// the cumulative evidence, not a second ownership.
    fn record_release(&self, stats: &ImportCatalogStats) {
        Self::add(&self.generations_released, 1);
        Self::add(&self.released_entries, stats.exports);
    }
}

/// The budget/oracle entry of the live surface cell.
///
/// `force_full_rebuild` is the "optimization off" shape the equivalence oracle
/// compares against: every ask rebuilds the catalog from source through the same
/// assembly path. It is a diagnostic budget entry, not a tuning knob to be set
/// from ordinary configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SurfaceLimits {
    /// Rebuild on every ask, ignoring the held generation.
    pub force_full_rebuild: bool,
}

/// The content/config/surface digests recorded for one path.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Observation {
    /// The digest of the path's effective text (overlay first, then published
    /// input).
    content: String,
    /// The path's `ParseConfig` digest.
    config: String,
    /// The semantic half of its published surface.
    semantic: String,
    /// The position half of its published surface.
    positions: String,
}

/// What one revision move changed, as the pending-change log records it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Change {
    /// Exactly these paths moved.
    Paths(BTreeSet<PathBuf>),
    /// A surface moved that no path names.
    Structural,
}

/// One pending revision and what it changed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ChangeEntry {
    revision: u64,
    change: Change,
}

/// The bounded log of revision moves since the last incorporated generation.
#[derive(Debug, Default)]
struct ChangeLog {
    /// Every change up to and including this revision is already incorporated
    /// in the generation a query holds; the log cannot prove a delta from
    /// before it.
    base: u64,
    entries: Vec<ChangeEntry>,
}

impl ChangeLog {
    /// Record a path-attributed move at `revision`.
    fn note_paths(&mut self, revision: u64, paths: impl IntoIterator<Item = PathBuf>) {
        if revision <= self.base {
            return;
        }
        if let Some(last) = self.entries.last_mut()
            && last.revision == revision
        {
            match &mut last.change {
                Change::Structural => {}
                Change::Paths(existing) => existing.extend(paths),
            }
            return;
        }
        self.entries.push(ChangeEntry {
            revision,
            change: Change::Paths(paths.into_iter().collect()),
        });
        self.collapse_if_needed();
    }

    /// Record a structural move at `revision`, replacing any path attribution
    /// already recorded for the same revision.
    ///
    /// The host records a structural surface (a refreshed resource index, a
    /// rebuilt dependency plan) *after* the revision move it rode, so the same
    /// revision can carry both. Structural dominates: it can move every module.
    fn note_structural(&mut self, revision: u64) {
        if revision <= self.base {
            return;
        }
        if let Some(last) = self.entries.last_mut()
            && last.revision == revision
        {
            last.change = Change::Structural;
            return;
        }
        self.entries.push(ChangeEntry {
            revision,
            change: Change::Structural,
        });
        self.collapse_if_needed();
    }

    /// The merged change between two revisions, or `None` when the log cannot
    /// prove it.
    ///
    /// `None` is the conservative answer and always rebuilds from source. It is
    /// returned for a stale snapshot (`to < from`), a delta older than the log's
    /// base, and a log with a gap (a revision move that was never noted, which a
    /// correct host cannot produce but which a reader must not paper over).
    fn delta(&self, from: u64, to: u64) -> Option<Change> {
        if to < from || from < self.base {
            return None;
        }
        let mut structural = false;
        let mut paths: BTreeSet<PathBuf> = BTreeSet::new();
        let mut expected = from.checked_add(1)?;
        for entry in self.entries.iter().filter(|entry| entry.revision > from) {
            if entry.revision > to {
                break;
            }
            if entry.revision != expected {
                return None;
            }
            expected = entry.revision.checked_add(1)?;
            match &entry.change {
                Change::Structural => structural = true,
                Change::Paths(moved) => paths.extend(moved.iter().cloned()),
            }
        }
        // Every revision between `from` and `to` must have been noted: a gap
        // would let the generation keep a row a change may have moved.
        if expected != to.checked_add(1)? {
            return None;
        }
        if structural {
            return Some(Change::Structural);
        }
        Some(Change::Paths(paths))
    }

    /// Forget everything at or before `revision`, which a generation has now
    /// incorporated.
    fn prune(&mut self, revision: u64) {
        if revision <= self.base {
            return;
        }
        self.base = revision;
        self.entries.retain(|entry| entry.revision > revision);
    }

    /// Replace a log that grew past [`MAX_PENDING_REVISIONS`] with one
    /// structural marker: the next ask rebuilds from source instead of replaying
    /// unbounded history.
    fn collapse_if_needed(&mut self) {
        if self.entries.len() <= MAX_PENDING_REVISIONS {
            return;
        }
        let Some(last_revision) = self.entries.last().map(|entry| entry.revision) else {
            return;
        };
        self.base = last_revision.saturating_sub(1);
        self.entries.clear();
        self.entries.push(ChangeEntry {
            revision: last_revision,
            change: Change::Structural,
        });
    }
}

/// One held generation: the module list, the row table, the per-module indexes a
/// targeted publish reads, the per-path observations and the catalog view
/// clients receive.
///
/// The catalog is the generation's **only** row store: when the
/// cell is its only owner, a targeted publish moves those rows into the
/// replacement and rewrites the wave's entries **in place**, so an unchanged row
/// is neither copied nor re-derived. Everything else held here is an index
/// **over** those rows (positions, consumed edges in both directions, holes,
/// truncated flags, accounting), updated from the wave's own assembly result;
/// a full rebuild is the fallback whenever that update cannot be proved.
#[derive(Debug)]
struct HeldSurface {
    /// The snapshot revision this generation describes exactly.
    revision: u64,
    /// The module list this generation was assembled against. A path-level
    /// fact, so it is reused across edits and re-derived on a structural move.
    list: ModuleList,
    /// Every listed target's position in the held row table. The list order is
    /// the published order and a targeted publish never moves a row, so this
    /// survives the generation and turns a wave target into its row in
    /// `O(log modules)` instead of a scan.
    index: BTreeMap<PathBuf, usize>,
    /// The assembly's dependency record: for each module, the files whose own
    /// surface it read. Carried so a wave can update its module's edges without
    /// re-deriving the record.
    consumed: BTreeMap<PathBuf, Vec<PathBuf>>,
    /// The same record inverted: for each file, the modules that consumed it.
    /// Carried beside `consumed` so a wave finds the consumers of a moved row in
    /// `O(fanout)` instead of walking every module's edges (
    /// acceptance 6). Both maps are updated together, from the same assembly
    /// result; a full rebuild is the fallback whenever they cannot be proved.
    consumers: BTreeMap<PathBuf, BTreeSet<PathBuf>>,
    /// Each module row's own traversal holes (`UnresolvedExport`,
    /// `ReExportDepth`). A hole is not derivable from the row — a module that
    /// could not resolve one re-export publishes the same names as one that
    /// never wrote the clause — so it is carried with the generation and
    /// returned to every targeted build. Losing it would report a truncated
    /// catalog as complete.
    module_gaps: BTreeMap<PathBuf, Vec<CoverageGap>>,
    /// The modules whose own surface is cut (`!CatalogModule::complete`). The
    /// coverage rebuild reads this set instead of every row.
    truncated: BTreeSet<PathBuf>,
    /// The held catalog's own accounting, carried so a targeted publish updates
    /// it by the wave's delta instead of re-summing every row.
    stats: ImportCatalogStats,
    observed: BTreeMap<PathBuf, Observation>,
    catalog: Arc<ImportCatalog>,
    /// When the producing call for this generation started. `None` on a
    /// generation that was reused rather than produced again, so a reuse can
    /// never be timed against an older install.
    publish_started: Option<Instant>,
}

/// The host-owned live public-surface generation.
///
/// Host-owned and shared by every snapshot of one host, exactly like the
/// path/package index cell and the member-candidate cell: a snapshot is a frozen
/// view, and the cell is the one place a derived surface is allowed to survive a
/// revision move. The lock is held for the build/assembly itself — one build per
/// state, which is the "same key, one publication" merge — and the counters are
/// read from atomics, so a metrics reading never waits for a build.
#[derive(Debug)]
pub struct LiveSurfaceCell {
    held: Mutex<Option<HeldSurface>>,
    changes: Mutex<ChangeLog>,
    counters: Arc<CounterStore>,
    force_full: AtomicBool,
}

impl LiveSurfaceCell {
    /// An empty cell answering from a full build on its first ask.
    pub(crate) fn new() -> LiveSurfaceCell {
        LiveSurfaceCell {
            held: Mutex::new(None),
            changes: Mutex::new(ChangeLog::default()),
            counters: Arc::new(CounterStore::default()),
            force_full: AtomicBool::new(SurfaceLimits::default().force_full_rebuild),
        }
    }

    /// Replace the oracle switch (the "optimization off" entry).
    pub(crate) fn set_limits(&self, limits: SurfaceLimits) {
        self.force_full
            .store(limits.force_full_rebuild, Ordering::Relaxed);
    }

    /// A plain reading of the counters, without the generation lock.
    pub(crate) fn counters(&self) -> SurfaceCounters {
        self.counters.snapshot()
    }

    /// Record that a revision move was fully described by `paths`.
    pub(crate) fn note_paths(&self, revision: u64, paths: &[PathBuf]) {
        let paths: BTreeSet<PathBuf> = paths.iter().map(|path| path_key(path)).collect();
        self.lock_changes().note_paths(revision, paths);
    }

    /// Record a revision move no path names (an SDK/project/config/resource
    /// surface replacement).
    pub(crate) fn note_structural(&self, revision: u64) {
        self.lock_changes().note_structural(revision);
    }

    /// The catalog for `snapshot`, built on the first ask and maintained across
    /// revisions.
    pub(crate) fn catalog(&self, snapshot: &AnalysisSnapshot) -> Arc<ImportCatalog> {
        CounterStore::add(&self.counters.candidate_queries, 1);
        let mut held = self.lock_held();
        let force_full = self.force_full.load(Ordering::Relaxed);

        // A cancelled request's reads are already refused (`text_for_path`
        // answers nothing once cancelled), so a generation built from this
        // snapshot would be a degenerate table. The answer is returned to the
        // caller to discard, and **nothing is installed**: the single choke
        // point below covers a cancellation that arrives during a build too.
        if snapshot.cancelled() {
            CounterStore::add(&self.counters.cache_misses, 1);
            return match held.as_ref() {
                Some(previous) => previous.catalog.clone(),
                None => self.build_full(snapshot).catalog,
            };
        }

        // A snapshot older than the held generation cannot be answered from it:
        // the rows describe content that may not be this snapshot's. Build a
        // private generation and do not disturb the cell.
        if let Some(previous) = held.as_ref()
            && previous.revision > snapshot.revision
        {
            CounterStore::add(&self.counters.fallback_rebuilds, 1);
            CounterStore::add(&self.counters.cache_misses, 1);
            return self.build_full(snapshot).catalog;
        }

        let delta = match held.as_ref() {
            Some(previous) if !force_full && previous.revision != snapshot.revision => self
                .lock_changes()
                .delta(previous.revision, snapshot.revision),
            Some(previous) if !force_full => {
                CounterStore::add(&self.counters.cache_hits, 1);
                return previous.catalog.clone();
            }
            _ => None,
        };

        // The previous generation's accounting, captured before the build can
        // consume its rows. The stats are a plain value, so this is not a
        // second reference to the catalog: keeping one would defeat the cell's
        // copy-on-write.
        let previous_stats = held
            .as_ref()
            .map(|previous| previous.catalog.stats().clone());

        let (mut built, replaced) = match (held.take(), delta) {
            (Some(previous), Some(Change::Paths(paths))) if !paths.is_empty() => {
                self.apply_paths(snapshot, previous, paths)
            }
            (Some(mut previous), Some(Change::Paths(_))) => {
                // A revision moved and named no path: nothing a path can name
                // moved either, so the held generation still describes it.
                previous.revision = snapshot.revision;
                previous.publish_started = None;
                CounterStore::add(&self.counters.cache_hits, 1);
                (previous, false)
            }
            (Some(_), Some(Change::Structural)) | (Some(_), None) => {
                // The oracle switch is a deliberate full rebuild, not a
                // fallback: only an incremental attempt that could not prove
                // its answer is counted as one.
                if !force_full {
                    CounterStore::add(&self.counters.fallback_rebuilds, 1);
                }
                CounterStore::add(&self.counters.cache_misses, 1);
                (self.build_full(snapshot), true)
            }
            (None, _) => {
                CounterStore::add(&self.counters.cache_misses, 1);
                (self.build_full(snapshot), true)
            }
        };
        // A **replacement**: the cell's reference to the generation it took is
        // about to be released. `apply_paths` reports its two reuse branches
        // (text moved, no surface did) so a reused generation is not counted as
        // an install. The `Arc` may still be alive because this ask's caller
        // holds it, which is exactly why the counter names the cell's release,
        // not global deallocation.
        if replaced && let Some(stats) = previous_stats.as_ref() {
            self.counters.record_release(stats);
        }
        // The single install choke point: every `build_full`/`apply_paths`/
        // `reassemble` return value passes here, so a cancellation observed
        // mid-build can never publish a generation whose reads were refused.
        // The generation the cancelled ask consumed is dropped rather than
        // restored — the next ask rebuilds from source, which is the safe
        // direction and leaves no stale table behind. The resident reading says
        // so: nothing is held.
        if snapshot.cancelled() {
            // A generation the cancelled ask took is not restored, even when
            // the ask reused its rows: `held` is empty now. Count that release
            // once — the replacement branch above already counted a new value.
            if !replaced && let Some(stats) = previous_stats.as_ref() {
                self.counters.record_release(stats);
            }
            self.counters.record_resident(None);
            return built.catalog;
        }
        if replaced || previous_stats.is_none() {
            self.counters.record_install();
            // `publish_started` is `Some` exactly on a produced generation:
            // `build_full`/`reassemble` set it and the reuse branches clear it,
            // so a reuse installs nothing and records no duration. The clock
            // starts inside the producing call, never on the reuse path, which
            // is why a body-only edit pays no clock read at all.
            if let Some(started) = built.publish_started.take() {
                self.counters.record_publish(started);
            }
        }
        *held = Some(built);
        self.counters
            .record_resident(held.as_ref().map(|held| held.catalog.as_ref()));
        self.lock_changes().prune(snapshot.revision);
        held.as_ref()
            .expect("the built generation was installed")
            .catalog
            .clone()
    }

    /// A full from-source generation over `snapshot`.
    fn build_full(&self, snapshot: &AnalysisSnapshot) -> HeldSurface {
        let publish_started = Instant::now();
        let graph = ModuleGraph::new(snapshot);
        let list = enumerate_module_list(snapshot, &graph);
        let built = build_catalog_with_list(snapshot, &graph, true, None, &list);
        let CatalogBuild {
            modules,
            coverage,
            stats,
            consumed,
            digests,
            module_gaps,
        } = built;
        let mut observed = BTreeMap::new();
        for entry in &list.modules {
            let Some(digests) = digests.get(&entry.target) else {
                continue;
            };
            let Some(observation) = observation_of(snapshot, &entry.target, digests) else {
                continue;
            };
            observed.insert(entry.target.clone(), observation);
        }
        let index: BTreeMap<PathBuf, usize> = list
            .modules
            .iter()
            .enumerate()
            .map(|(position, module)| (module.target.clone(), position))
            .collect();
        let truncated: BTreeSet<PathBuf> = modules
            .iter()
            .filter(|module| !module.complete)
            .map(|module| module.target.clone())
            .collect();
        let consumers = invert_consumed(&consumed);
        self.count_assembly(&modules);
        CounterStore::add(&self.counters.catalog_builds, 1);
        CounterStore::add(&self.counters.exact_rebuilds, 1);
        CounterStore::add(&self.counters.entries_materialised, stats.exports);
        CounterStore::add(&self.counters.publish_rows_visited, modules.len());
        let catalog = Arc::new(catalog_view(modules, coverage, stats.clone()));
        HeldSurface {
            revision: snapshot.revision,
            list,
            index,
            consumed,
            consumers,
            module_gaps,
            truncated,
            stats,
            observed,
            catalog,
            publish_started: Some(publish_started),
        }
    }

    /// Apply a path-attributed delta to `previous`, returning the updated
    /// generation and whether it is a **replacement** (a new generation value)
    /// rather than a reuse.
    ///
    /// The classification is per reported path: content/config digests decide
    /// whether the path was touched at all, the semantic digest decides whether
    /// semantics moved, the position digest whether only ranges did. A path the
    /// generation never observed, or one that no longer loads, cannot be
    /// classified and falls back to a full build — never to a silently reused
    /// row.
    fn apply_paths(
        &self,
        snapshot: &AnalysisSnapshot,
        mut previous: HeldSurface,
        paths: BTreeSet<PathBuf>,
    ) -> (HeldSurface, bool) {
        let graph = ModuleGraph::new(snapshot);
        let mut moved: BTreeSet<PathBuf> = BTreeSet::new();
        let mut position_moved: BTreeSet<PathBuf> = BTreeSet::new();
        let mut touched = false;
        for path in paths {
            let Some(old) = previous.observed.get(&path).cloned() else {
                // A path the generation did not know can be a new module or a
                // manifest: its module-list effect is a structural change.
                CounterStore::add(&self.counters.fallback_rebuilds, 1);
                CounterStore::add(&self.counters.cache_misses, 1);
                return (self.build_full(snapshot), true);
            };
            let Some(text) = current_text(snapshot, &path) else {
                CounterStore::add(&self.counters.fallback_rebuilds, 1);
                CounterStore::add(&self.counters.cache_misses, 1);
                return (self.build_full(snapshot), true);
            };
            let config = config_digest(snapshot, &path);
            let content = content_digest(&text);
            if content == old.content && config == old.config {
                continue;
            }
            let Some(file) = graph.load(&path) else {
                CounterStore::add(&self.counters.fallback_rebuilds, 1);
                CounterStore::add(&self.counters.cache_misses, 1);
                return (self.build_full(snapshot), true);
            };
            touched = true;
            let digests = own_catalog_digests(&graph, &file);
            previous.observed.insert(
                path.clone(),
                Observation {
                    content,
                    config,
                    semantic: digests.semantic.clone(),
                    positions: digests.positions.clone(),
                },
            );
            if digests.semantic != old.semantic {
                moved.insert(path);
            } else if digests.positions != old.positions {
                position_moved.insert(path);
            }
        }
        if !touched {
            // The reported paths' texts are the ones already recorded: the held
            // generation is this snapshot's answer.
            CounterStore::add(&self.counters.cache_hits, 1);
            previous.revision = snapshot.revision;
            previous.publish_started = None;
            return (previous, false);
        }
        if moved.is_empty() && position_moved.is_empty() {
            // Text moved, the published surface did not: the previous
            // generation *is* this observation's answer, and the refreshed
            // content digests are already recorded on it.
            CounterStore::add(&self.counters.cache_hits, 1);
            previous.revision = snapshot.revision;
            previous.publish_started = None;
            return (previous, false);
        }
        self.reassemble(snapshot, &graph, previous, moved, position_moved)
    }

    /// Publish the moved modules and their consumers, replacing only their
    /// rows in the held table.
    ///
    /// The generation's row table is its only row store. When the cell is its
    /// only owner, that table moves into the replacement generation and the
    /// wave's rows are replaced **in place**, so a fixed local edit publishes
    /// its fanout instead of re-deriving every listed module (
    /// acceptance 6). The per-module indexes the publish needs — the row
    /// position, the consumer edges, the holes and the completeness flags —
    /// are carried with the generation and updated from the wave's own assembly
    /// result; nothing here is a second derivation of a surface.
    ///
    /// A caller still holding the previous generation keeps it frozen, so the
    /// cell pays a whole-table copy. That is the one linear publish, and
    /// `publish_rows_visited` reports it instead of hiding it.
    fn reassemble(
        &self,
        snapshot: &AnalysisSnapshot,
        graph: &ModuleGraph<'_>,
        previous: HeldSurface,
        moved: BTreeSet<PathBuf>,
        position_moved: BTreeSet<PathBuf>,
    ) -> (HeldSurface, bool) {
        let publish_started = Instant::now();
        let HeldSurface {
            list,
            index,
            mut consumed,
            mut consumers,
            mut module_gaps,
            mut truncated,
            mut stats,
            mut observed,
            catalog: previous_catalog,
            ..
        } = previous;
        let mut frontier: BTreeSet<PathBuf> = moved
            .iter()
            .chain(position_moved.iter())
            .filter(|path| index.contains_key(*path))
            .cloned()
            .collect();
        if frontier.is_empty() {
            // Every moved path is not a module target (a manifest, an SDK
            // declaration input): the module list itself may have moved, so only
            // a full build can prove the answer.
            CounterStore::add(&self.counters.fallback_rebuilds, 1);
            CounterStore::add(&self.counters.cache_misses, 1);
            return (self.build_full(snapshot), true);
        }
        // Take the previous rows out of the generation when this cell is their
        // only owner. `Arc::try_unwrap` is the copy-on-write switch: a caller
        // holding the old generation keeps it, and this ask clones instead.
        let (mut rows, copied) = match Arc::try_unwrap(previous_catalog) {
            Ok(catalog) => (catalog.into_modules(), false),
            Err(catalog) => (catalog.modules().to_vec(), true),
        };
        if rows.len() != list.modules.len() || index.len() != rows.len() {
            // The carried index no longer describes the row table, so a row
            // cannot be replaced in place with any certainty: rebuild.
            CounterStore::add(&self.counters.fallback_rebuilds, 1);
            CounterStore::add(&self.counters.cache_misses, 1);
            return (self.build_full(snapshot), true);
        }
        if copied {
            // The copy is the one publish whose work is the project, not the
            // fanout; the work counter reports it.
            CounterStore::add(&self.counters.publish_rows_visited, rows.len());
        }
        let mut reassembled: BTreeSet<PathBuf> = BTreeSet::new();
        let mut position_only: BTreeSet<PathBuf> = BTreeSet::new();
        // Entries this rebuild materialised: only the rows a wave assembled. A
        // carried row was already materialised by the generation it came from.
        let mut materialised = 0usize;
        let mut cycles = 0usize;
        loop {
            if frontier.is_empty() {
                break;
            }
            let wave = frontier.clone();
            // A wave target whose file moved only in position is reported as a
            // position-only assembly, never as a semantic rebuild.
            for target in &wave {
                if position_moved.contains(target) && !moved.contains(target) {
                    position_only.insert(target.clone());
                }
            }
            let Some((wave_rows, wave_cycles)) = assemble_wave(graph, &list, &index, &rows, &wave)
            else {
                // A wave target that cannot be spliced (unknown, unloadable, or
                // its package/SDK metadata moved) makes the in-place claim
                // unprovable: rebuild from source, the conservative direction.
                CounterStore::add(&self.counters.fallback_rebuilds, 1);
                CounterStore::add(&self.counters.cache_misses, 1);
                return (self.build_full(snapshot), true);
            };
            cycles = cycles.saturating_add(wave_cycles);
            let mut changed: BTreeSet<PathBuf> = BTreeSet::new();
            for row in wave_rows {
                let target = row.module.target.clone();
                let Some(&position) = index.get(&target) else {
                    CounterStore::add(&self.counters.fallback_rebuilds, 1);
                    CounterStore::add(&self.counters.cache_misses, 1);
                    return (self.build_full(snapshot), true);
                };
                let previous_row = &rows[position];
                let module_changed = previous_row != &row.module;
                materialised += row.module.exports.len();
                if module_changed {
                    stats.exports =
                        stats.exports - previous_row.exports.len() + row.module.exports.len();
                    stats.retained_bytes = stats.retained_bytes + row_retained_bytes(&row.module)
                        - row_retained_bytes(previous_row);
                    changed.insert(target.clone());
                }
                if let Some(observation) = observed.get_mut(&target) {
                    observation.semantic = row.digests.semantic;
                    observation.positions = row.digests.positions;
                }
                if row.gaps.is_empty() {
                    module_gaps.remove(&target);
                } else {
                    module_gaps.insert(target.clone(), row.gaps);
                }
                if row.module.complete {
                    truncated.remove(&target);
                } else {
                    truncated.insert(target.clone());
                }
                update_consumers(&mut consumers, &target, &mut consumed, row.consumed);
                CounterStore::add(&self.counters.module_surface_assemblies, 1);
                CounterStore::add(&self.counters.rows_visited, 1 + row.module.exports.len());
                if matches!(row.module.tier, ModuleTier::SdkKit | ModuleTier::SdkOhos) {
                    CounterStore::add(&self.counters.sdk_surface_assemblies, 1);
                }
                CounterStore::add(&self.counters.publish_rows_visited, 1);
                // The module list order is the published order and this module's
                // tier/identity are the entry's own, so replacing the row at its
                // position keeps the deterministic order without a sort.
                rows[position] = row.module;
            }
            reassembled.extend(wave.iter().cloned());
            if changed.is_empty() {
                // The recomputation reproduced the previous rows: propagation
                // stops here.
                break;
            }
            // Every module that consumed a row that moved is the next wave.
            // `consumers` is the inverse of the assembly's dependency record, so
            // this is the same graph a full build would traverse, restricted to
            // the edges that matter — and found in O(fanout), not O(project).
            let mut next: BTreeSet<PathBuf> = BTreeSet::new();
            for file in &changed {
                if let Some(consumers_of_file) = consumers.get(file) {
                    next.extend(consumers_of_file.iter().cloned());
                }
            }
            next.retain(|target| !reassembled.contains(target));
            frontier = next;
        }
        CounterStore::add(&self.counters.cache_misses, 1);
        CounterStore::add(&self.counters.targeted_rebuilds, 1);
        CounterStore::add(&self.counters.position_only_assemblies, position_only.len());
        // A deep copy of the previous view is the only case that re-materialised
        // rows this wave did not assemble; it reports the whole replacement view,
        // while the moved path reports the wave alone.
        let entries = if copied { stats.exports } else { materialised };
        CounterStore::add(&self.counters.entries_materialised, entries);
        // Measurement state only: the number of `export *` cycles this publish's
        // assemblies found. No answer reads it.
        stats.reexport_cycles = cycles;
        let traversal_gaps: Vec<CoverageGap> = module_gaps.values().flatten().cloned().collect();
        let coverage = coverage_from_truncated(snapshot, &list, &truncated, traversal_gaps);
        let catalog = Arc::new(ImportCatalog::from_parts(rows, coverage, stats.clone()));
        (
            HeldSurface {
                revision: snapshot.revision,
                list,
                index,
                consumed,
                consumers,
                module_gaps,
                truncated,
                stats,
                observed,
                catalog,
                publish_started: Some(publish_started),
            },
            true,
        )
    }

    /// Record one assembly's counters for every row in `modules`.
    fn count_assembly(&self, modules: &[CatalogModule]) {
        let mut rows = 0usize;
        let mut sdk = 0usize;
        for module in modules {
            rows += 1 + module.exports.len();
            if matches!(module.tier, ModuleTier::SdkKit | ModuleTier::SdkOhos) {
                sdk += 1;
            }
        }
        CounterStore::add(&self.counters.module_surface_assemblies, modules.len());
        CounterStore::add(&self.counters.sdk_surface_assemblies, sdk);
        CounterStore::add(&self.counters.rows_visited, rows);
    }

    fn lock_held(&self) -> MutexGuard<'_, Option<HeldSurface>> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_changes(&self) -> MutexGuard<'_, ChangeLog> {
        self.changes.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Default for LiveSurfaceCell {
    fn default() -> LiveSurfaceCell {
        LiveSurfaceCell::new()
    }
}

/// The assembly's dependency record inverted: for each file, the modules whose
/// own surface read it.
///
/// `consumed` and `consumers` are the two directions of **one** record: the
/// same `CatalogBuild::consumed` the assembly wrote, and the same wave
/// `update_consumers` keeps in step. A full rebuild rebuilds both from source,
/// so neither can outlive the generation that produced it.
fn invert_consumed(
    consumed: &BTreeMap<PathBuf, Vec<PathBuf>>,
) -> BTreeMap<PathBuf, BTreeSet<PathBuf>> {
    let mut consumers: BTreeMap<PathBuf, BTreeSet<PathBuf>> = BTreeMap::new();
    for (module, files) in consumed {
        for file in files {
            consumers
                .entry(file.clone())
                .or_default()
                .insert(module.clone());
        }
    }
    consumers
}

/// Replace one module's edges in both directions of the dependency record.
fn update_consumers(
    consumers: &mut BTreeMap<PathBuf, BTreeSet<PathBuf>>,
    target: &PathBuf,
    consumed: &mut BTreeMap<PathBuf, Vec<PathBuf>>,
    next: Vec<PathBuf>,
) {
    let previous = consumed.remove(target).unwrap_or_default();
    for file in &previous {
        if next.contains(file) {
            continue;
        }
        if let Some(modules) = consumers.get_mut(file) {
            modules.remove(target);
            if modules.is_empty() {
                consumers.remove(file);
            }
        }
    }
    for file in &next {
        if previous.contains(file) {
            continue;
        }
        consumers
            .entry(file.clone())
            .or_default()
            .insert(target.clone());
    }
    if !next.is_empty() {
        consumed.insert(target.clone(), next);
    }
}

/// The path's effective text (open overlay first, then published input).
fn current_text(snapshot: &AnalysisSnapshot, path: &Path) -> Option<String> {
    snapshot.text_for_path(path).map(|text| text.to_string())
}

/// The digest of one path's effective text.
fn content_digest(text: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(text.as_bytes());
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// The digest of one path's `ParseConfig`.
fn config_digest(snapshot: &AnalysisSnapshot, path: &Path) -> String {
    use sha2::{Digest, Sha256};
    let config = snapshot.parse_config_for_path(path);
    let digest = Sha256::digest(format!("{config:?}").as_bytes());
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// The observation of one path, from its surface digests and its text/config.
fn observation_of(
    snapshot: &AnalysisSnapshot,
    path: &Path,
    digests: &SurfaceDigests,
) -> Option<Observation> {
    let text = current_text(snapshot, path)?;
    Some(Observation {
        content: content_digest(&text),
        config: config_digest(snapshot, path),
        semantic: digests.semantic.clone(),
        positions: digests.positions.clone(),
    })
}

/// The catalog view of one generation: the same deterministic order a cold
/// build's module vector carries, so a warm and a fresh generation compare value
/// for value.
///
/// It takes the rows by value: the caller has already assembled or moved them,
/// and copying the whole table here is exactly the linear cost
/// removes.
fn catalog_view(
    mut modules: Vec<CatalogModule>,
    coverage: ImportCoverage,
    stats: ImportCatalogStats,
) -> ImportCatalog {
    modules.sort_by(|left, right| {
        left.tier
            .cmp(&right.tier)
            .then_with(|| left.identity.cmp(&right.identity))
            .then_with(|| left.target.cmp(&right.target))
    });
    ImportCatalog::from_parts(modules, coverage, stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(items: &[&str]) -> Vec<PathBuf> {
        items.iter().map(PathBuf::from).collect()
    }

    /// A contiguous log proves exactly the merged delta; a structural note in
    /// the range dominates every path attribution.
    #[test]
    fn the_change_log_proves_contiguous_deltas_and_structural_dominance() {
        let mut log = ChangeLog::default();
        log.note_paths(1, paths(&["/a"]));
        log.note_paths(2, paths(&["/b"]));
        assert_eq!(
            log.delta(0, 2),
            Some(Change::Paths(
                [PathBuf::from("/a"), PathBuf::from("/b")]
                    .into_iter()
                    .collect()
            ))
        );
        log.note_structural(2);
        assert_eq!(log.delta(0, 2), Some(Change::Structural));
        assert_eq!(log.delta(2, 2), Some(Change::Paths(BTreeSet::new())));
    }

    /// An unprovable range answers `None`, never a partial delta: a gap, a
    /// stale snapshot and a delta older than the pruned base all fall back to a
    /// full build.
    #[test]
    fn an_unprovable_delta_is_refused() {
        let mut log = ChangeLog::default();
        log.note_paths(1, paths(&["/a"]));
        log.note_paths(3, paths(&["/c"]));
        assert_eq!(log.delta(0, 3), None, "revision 2 was never noted");
        assert_eq!(log.delta(3, 1), None, "a stale snapshot has no delta");
        log.prune(3);
        assert_eq!(log.delta(0, 3), None, "the base pruned revision 1");
        assert_eq!(log.delta(3, 3), Some(Change::Paths(BTreeSet::new())));
        log.note_paths(4, paths(&["/d"]));
        assert_eq!(
            log.delta(3, 4),
            Some(Change::Paths([PathBuf::from("/d")].into_iter().collect()))
        );
    }

    /// A log that grows without a query collapses to one structural marker
    /// instead of unbounded history.
    #[test]
    fn the_pending_log_is_bounded() {
        let mut log = ChangeLog::default();
        for revision in 1..=(MAX_PENDING_REVISIONS as u64 + 10) {
            log.note_paths(revision, paths(&["/a"]));
        }
        assert!(
            log.entries.len() <= MAX_PENDING_REVISIONS,
            "the log is bounded: {} entries",
            log.entries.len()
        );
        assert_eq!(
            log.entries[0].change,
            Change::Structural,
            "the collapse marker is structural"
        );
        assert_eq!(log.delta(0, 1), None, "the pruned history is unprovable");
    }

    /// The two-file project both cancellation-checkpoint tests use: a page and
    /// a helper, with the helper held open so a `change` can move it.
    fn cancellation_host() -> (crate::analysis::host::AnalysisHost, String) {
        use std::collections::BTreeMap;
        use std::sync::Arc;

        use crate::analysis::host::AnalysisHost;
        use crate::base_db::MemLoaderIo;
        use crate::project::SdkVersions;
        use crate::project::model::{ModuleModel, ProjectModel};
        use crate::resolution::sdk::SdkModel;
        use crate::text::{Document, LanguageKind, path_to_uri};

        const HELPERS: &str = "export function helper(a: number): number {\n  return a + 1;\n}\n";
        let root = PathBuf::from("/workspace/project");
        let page = root.join("entry/src/main/ets/pages/main.ets");
        let helper = root.join("entry/src/main/ets/pages/helpers.ets");
        let io = Arc::new(MemLoaderIo::new());
        io.add_file(
            page.to_str().expect("a UTF-8 page path"),
            "const probe = hel;\n",
        )
        .add_file(helper.to_str().expect("a UTF-8 helper path"), HELPERS);
        let project = Arc::new(ProjectModel {
            effective: Default::default(),
            root: root.clone(),
            workspace_uri: "file:///workspace/project".to_string(),
            modules: vec![ModuleModel {
                name: "entry".to_string(),
                root: root.join("entry"),
                source_root: root.join("entry/src/main/ets"),
                language: LanguageKind::ArkTs,
                dependencies: BTreeMap::new(),
                oh_modules_roots: Vec::new(),
                sdk: None,
            }],
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "surface-cancellation".to_string(),
        });
        let mut host = AnalysisHost::with_loader_io(project, Arc::new(SdkModel::empty()), io);
        host.load_reachable(&[page, helper.clone()]);
        let helper_uri = path_to_uri(&helper);
        host.open(Document::from_path(helper_uri.clone(), &helper, 1, HELPERS));
        (host, helper_uri)
    }

    /// A whole-document replacement change, the shape `host.change` accepts.
    fn full_edit(text: &str) -> lsp_types::TextDocumentContentChangeEvent {
        lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: text.to_string(),
        }
    }

    /// **A cancelled replacement after the top-of-ask check.** A signature edit
    /// moves the helper's surface; the counting token cancels the first path
    /// read, so `apply_paths` falls back to a source build. That build is a
    /// **replacement** (`replaced == true`), and the install choke point refuses
    /// it: the previous generation is released, nothing is resident, and the
    /// next ask installs a fresh generation.
    ///
    /// The token's second read is the first path read, so the stop lands after
    /// the top check and the ask reaches the install check cancelled.
    #[test]
    fn a_cancelled_replacement_after_the_top_check_is_not_installed() {
        use crate::cancel::CancelToken;

        let (mut host, helper_uri) = cancellation_host();
        let cell = host.snapshot().surface_cell();
        let first = host.snapshot();
        let installed = cell.catalog(&first);
        assert!(
            !installed.modules().is_empty(),
            "the cold generation is real"
        );
        let cold = first.surface_counters();
        assert_eq!(cold.generations_installed, 1);
        assert_eq!(cold.resident_generations, 1);

        host.change(
            &helper_uri,
            2,
            &[full_edit(
                "export function helper(a: string): string {\n  return a;\n}\n",
            )],
        )
        .expect("the open helper accepts the edit");

        let cancelled = host.snapshot().with_cancellation(CancelToken::after(2));
        let built = cell.catalog(&cancelled);
        assert!(
            built.modules().is_empty(),
            "a cancelled build is degenerate and must not be installed"
        );
        let counts = cancelled.surface_counters();
        assert_eq!(
            counts.generations_installed, cold.generations_installed,
            "a cancelled ask installs nothing: {counts:?}"
        );
        assert_eq!(
            counts.generations_released,
            cold.generations_released + 1,
            "the generation the cancelled ask consumed was released: {counts:?}"
        );
        assert_eq!(
            counts.released_entries,
            cold.released_entries + cold.resident_entries,
            "its entries are accounted: {counts:?}"
        );
        assert_eq!(
            counts.resident_generations, 0,
            "nothing is held: {counts:?}"
        );
        assert_eq!(counts.resident_modules, 0);
        assert_eq!(counts.resident_entries, 0);
        assert_eq!(counts.resident_bytes, 0);

        // The next ask holds nothing and installs a fresh generation from the
        // same revision.
        let fresh = host.snapshot();
        let rebuilt = cell.catalog(&fresh);
        assert!(
            !rebuilt.modules().is_empty(),
            "the cell rebuilt from source"
        );
        let after = fresh.surface_counters();
        assert_eq!(
            after.generations_installed,
            cold.generations_installed + 1,
            "the next ask installs again: {after:?}"
        );
        assert_eq!(after.resident_generations, 1);
        assert_eq!(after.resident_entries, rebuilt.stats().exports);
    }

    /// **A cancelled reuse after the top-of-ask check.** A comment-only body
    /// edit moves the text and **no** published row, so the ask reuses the held
    /// generation (the very same `Arc`) and takes the `!replaced` release branch
    /// when cancellation arrives at the install checkpoint.
    ///
    /// The install checkpoint is the last `cancelled()` read the ask performs,
    /// so the test calibrates its index on one identical host with a
    /// never-cancelling token, then runs the same edit on a second host with a
    /// token that cancels exactly there. This is the branch the replacement test
    /// above cannot reach, because a refused read there produces a new catalog.
    #[test]
    fn a_cancelled_reuse_after_the_top_check_releases_the_generation_it_took() {
        use std::sync::Arc;

        use crate::cancel::CancelToken;

        const BODY_EDIT: &str = "export function helper(a: number): number {\n  // a body comment\n  return a + 1;\n}\n";

        // Calibration: the same body edit reuses the generation, and the
        // counting token records how many checkpoints the ask performs.
        let reads = {
            let (mut host, helper_uri) = cancellation_host();
            let cell = host.snapshot().surface_cell();
            let cold = cell.catalog(&host.snapshot());
            host.change(&helper_uri, 2, &[full_edit(BODY_EDIT)])
                .expect("the open helper accepts the body edit");
            let token = CancelToken::after(usize::MAX);
            let observer = token.clone();
            let snapshot = host.snapshot().with_cancellation(token);
            let reused = cell.catalog(&snapshot);
            assert!(
                Arc::ptr_eq(&reused, &cold),
                "a comment-only body edit reuses the held generation"
            );
            observer.reads()
        };
        assert!(reads > 1, "the calibration saw the ask's checkpoints");

        // The measured run: the same edit, cancelling on the last checkpoint
        // (the install check), which the calibration located.
        let (mut host, helper_uri) = cancellation_host();
        let cell = host.snapshot().surface_cell();
        let cold_catalog = cell.catalog(&host.snapshot());
        let cold = host.snapshot().surface_counters();
        host.change(&helper_uri, 2, &[full_edit(BODY_EDIT)])
            .expect("the open helper accepts the body edit");

        let cancelled = host.snapshot().with_cancellation(CancelToken::after(reads));
        let built = cell.catalog(&cancelled);
        assert!(
            Arc::ptr_eq(&built, &cold_catalog),
            "the cancelled ask reused the previous generation, not a new build"
        );
        assert!(!built.modules().is_empty());
        let counts = cancelled.surface_counters();
        assert_eq!(
            counts.catalog_builds, cold.catalog_builds,
            "reuse performs no source build: {counts:?}"
        );
        assert_eq!(
            counts.generations_installed, cold.generations_installed,
            "a cancelled ask installs nothing: {counts:?}"
        );
        assert_eq!(
            counts.generations_released,
            cold.generations_released + 1,
            "the reused generation the ask took is still released: {counts:?}"
        );
        assert_eq!(
            counts.released_entries,
            cold.released_entries + cold.resident_entries,
            "its entries are accounted: {counts:?}"
        );
        assert_eq!(
            counts.resident_generations, 0,
            "nothing is held: {counts:?}"
        );
        assert_eq!(counts.resident_modules, 0);
        assert_eq!(counts.resident_entries, 0);
        assert_eq!(counts.resident_bytes, 0);

        // The next ask starts from nothing and installs again.
        let fresh = host.snapshot();
        let rebuilt = cell.catalog(&fresh);
        assert!(!rebuilt.modules().is_empty());
        let after = fresh.surface_counters();
        assert_eq!(after.generations_installed, cold.generations_installed + 1);
        assert_eq!(after.resident_generations, 1);
        assert_eq!(after.resident_entries, rebuilt.stats().exports);
    }

    /// **A generation a caller still holds is never mutated.** When the cell is
    /// not the sole owner of the previous catalog, the targeted rebuild keeps the
    /// existing deep-copy fallback: the caller's value stays the revision it was
    /// built for, the replacement is a new generation with the moved row, and it
    /// still equals a from-source rebuild field for field.
    #[test]
    fn a_held_generation_is_copied_and_never_mutated_in_place() {
        let (mut host, helper_uri) = cancellation_host();
        let cell = host.snapshot().surface_cell();
        let cold_snapshot = host.snapshot();
        let held = cell.catalog(&cold_snapshot);
        let held_modules = held.modules().to_vec();
        let before = cold_snapshot.surface_counters();
        assert_eq!(before.resident_generations, 1);
        assert_eq!(before.entries_materialised, held.stats().exports);

        host.change(
            &helper_uri,
            2,
            &[full_edit(
                "export function helper(a: string): string {\n  return a;\n}\n",
            )],
        )
        .expect("the open helper accepts the edit");

        let edited = host.snapshot();
        let rebuilt = cell.catalog(&edited);
        let counts = edited.surface_counters();
        assert!(
            !Arc::ptr_eq(&held, &rebuilt),
            "the replacement is a new generation"
        );
        assert_eq!(
            counts.generations_installed,
            before.generations_installed + 1,
            "the replacement is published: {counts:?}"
        );
        assert_eq!(
            counts.generations_released,
            before.generations_released + 1,
            "the replaced generation is released: {counts:?}"
        );
        assert_eq!(
            counts.released_entries - before.released_entries,
            before.resident_entries,
            "the replaced generation's entries are accounted: {counts:?}"
        );
        // The fallback copies the whole view because the caller holds it, and
        // reports the whole replacement view (the accounting a deep copy always
        // had), not a wave-sized number.
        assert_eq!(
            counts.entries_materialised - before.entries_materialised,
            rebuilt.stats().exports,
            "the deep-copy fallback materialises the whole view: {counts:?}"
        );
        // The caller's value is frozen at the revision it was built for.
        assert_eq!(
            held.modules(),
            held_modules,
            "the held generation was not mutated in place"
        );
        assert_ne!(
            rebuilt.modules(),
            held_modules,
            "the replacement carries the moved row"
        );
        assert_eq!(counts.resident_generations, 1);
        assert_eq!(counts.resident_entries, rebuilt.stats().exports);

        // The replacement equals a from-source rebuild of the same snapshot.
        let forced = edited.clone().with_surface_limits(SurfaceLimits {
            force_full_rebuild: true,
        });
        let oracle = forced.import_catalog();
        assert_eq!(rebuilt.modules(), oracle.modules(), "every row agrees");
        assert_eq!(rebuilt.coverage(), oracle.coverage(), "coverage agrees");
        assert_eq!(rebuilt.stats(), oracle.stats(), "stats agree");
    }
}
