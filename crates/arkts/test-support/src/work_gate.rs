//! The deterministic work-counter gate for.
//!
//! # Why a work gate next to the wall-clock SLO
//!
//! A wall-clock number is only reproducible on the frozen reference machine.
//! Ordinary CI must still catch the regressions names — a completion that
//! rebuilds the whole catalog, a semantic recompute, a full-table traversal, a
//! candidate materialisation that scanned unrelated files, provider IO, a lock
//! wait — and it must catch them without a stopwatch. Those are **request-level
//! deterministic counters**: the same scenario over the same inputs reports the
//! same numbers on every machine, so they can be an exact gate.
//!
//! This module is the gate's data and its arithmetic. It consumes the existing
//! production counters and defines no second observability system:
//!
//! * [`SurfaceCounters`](arkts_lsp::analysis::imports::SurfaceCounters) — the
//!   live public-surface cell's catalog builds, assemblies, rows visited and
//!   entries materialised;
//! * [`MemberCandidateStats`](arkts_lsp::analysis::member_candidates::MemberCandidateStats)
//!   — candidate visits, materialised paths, lexed bytes/files, class-binding
//!   resolves and conservative full-table fallbacks;
//! * [`QueryCounters`](arkts_lsp::analysis::query::QueryCounters) — semantic
//!   recomputes by query kind;
//! * [`AnalysisSnapshot::provider_reads`] — provider IO;
//! * [`AnalysisSnapshot::parse_cache`] + `ParseCache::lock_waits` — how often a
//!   query found the parse cache's state lock held (advisory, but exact for the
//!   uncontended single-threaded harness: zero);
//! * `AnalysisSnapshot::member_candidate_stats`;
//! * [`TaskPool::task_boundaries`](arkts_lsp::server::TaskPool::task_boundaries)
//!   — how many jobs a request crossed into the scheduler pool as. The
//!   in-process harness answers with no pool at all, which is exactly why the
//!   counter reads zero there and one for the pooled scenario below.
//!
//! # Coverage is enumerated, not implied
//!
//! [`Counter::ALL`] names every quantity the contract lists, and every one of
//! them has a source today: [`Counter::source`] names the accessor, and
//! `every_counter_is_covered_by_a_reading` proves a real observation covers the
//! whole list. A counter a reading omits is reported in
//! [`GateOutcome::missing`] rather than becoming a fabricated zero, so a future
//! accessor that is added to the list but not wired reddens CI instead of
//! silently shrinking coverage.
//!
//! # The gate can fail
//!
//! The budget and the oracle are frozen literals. The negative control
//! (`the_gate_fails_when_a_full_catalog_is_built`) inflates one counter by
//! exactly one and requires the gate to fail, so a gate that compares a value
//! with itself is caught by `cargo test`;
//! `every_budgeted_counter_can_fail_the_gate` does the same for all fourteen,
//! lock waits and task boundaries included.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use arkts_lsp::analysis::query::QueryKind;
use arkts_lsp::server::TaskPool;

use crate::completion_scale::{QueryProbe, ScaleFixture, ScaleSpec};

/// The gate schema name.
pub const GATE_SCHEMA: &str = "arkts-lsp/work-counter-gate";
/// The gate schema version.
pub const GATE_VERSION: u32 = 1;
/// The fixture the frozen budget was measured on.
pub const GATE_FIXTURE_FILES: usize = 256;
/// The fixture's module count.
pub const GATE_FIXTURE_MODULES: usize = 4;
/// The fixture's source subdirectories per module.
pub const GATE_FIXTURE_DIRS_PER_MODULE: usize = 2;
/// Warm-up requests run and discarded before the measured one.
pub const GATE_WARM_RUNS: usize = 1;

/// One deterministic work quantity the gate budgets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Counter {
    /// Catalog builds from source.
    CatalogBuilds,
    /// Module surfaces assembled.
    ModuleSurfaceAssemblies,
    /// Module/export rows visited by assemblies.
    RowsVisited,
    /// Export entries materialised into a presented catalog view.
    EntriesMaterialised,
    /// Semantic recomputes (`ItemTree` + `DefMap` + `SemanticSummary`).
    SemanticRecomputes,
    /// Full-table traversals (the conservative fallback that scans unrelated
    /// files).
    TableTraversals,
    /// Candidate entries visited by posting lookups.
    CandidateVisits,
    /// Candidate paths materialised for member scans.
    CandidateMaterializations,
    /// Text bytes of candidate files a member scan read.
    QueryTextBytes,
    /// Files lexed by the query's token memo.
    QueryLexFiles,
    /// Import bindings resolved by `class_bindings`.
    ClassBindingResolves,
    /// Provider reads outside the snapshot's memo.
    ProviderReads,
    /// Times a query found the parse cache's state lock held.
    LockWaits,
    /// Jobs the session's task pool accepted: how many times a request crossed
    /// the scheduler's task boundary.
    TaskBoundaries,
}

impl Counter {
    /// Every counter the contract lists.
    pub const ALL: [Counter; 14] = [
        Counter::CatalogBuilds,
        Counter::ModuleSurfaceAssemblies,
        Counter::RowsVisited,
        Counter::EntriesMaterialised,
        Counter::SemanticRecomputes,
        Counter::TableTraversals,
        Counter::CandidateVisits,
        Counter::CandidateMaterializations,
        Counter::QueryTextBytes,
        Counter::QueryLexFiles,
        Counter::ClassBindingResolves,
        Counter::ProviderReads,
        Counter::LockWaits,
        Counter::TaskBoundaries,
    ];

    /// The stable spelling.
    pub const fn name(self) -> &'static str {
        match self {
            Counter::CatalogBuilds => "catalog_builds",
            Counter::ModuleSurfaceAssemblies => "module_surface_assemblies",
            Counter::RowsVisited => "rows_visited",
            Counter::EntriesMaterialised => "entries_materialised",
            Counter::SemanticRecomputes => "semantic_recomputes",
            Counter::TableTraversals => "table_traversals",
            Counter::CandidateVisits => "candidate_visits",
            Counter::CandidateMaterializations => "candidate_materializations",
            Counter::QueryTextBytes => "query_text_bytes",
            Counter::QueryLexFiles => "query_lex_files",
            Counter::ClassBindingResolves => "class_binding_resolves",
            Counter::ProviderReads => "provider_reads",
            Counter::LockWaits => "lock_waits",
            Counter::TaskBoundaries => "task_boundaries",
        }
    }

    /// The production accessor this counter is read through.
    ///
    /// Every counter has one, and the doc comment is where a reader checks
    /// that the gate is measuring the shipped quantity rather than a second
    /// instrument invented for the test.
    pub const fn source(self) -> &'static str {
        match self {
            Counter::CatalogBuilds
            | Counter::ModuleSurfaceAssemblies
            | Counter::RowsVisited
            | Counter::EntriesMaterialised => "AnalysisHost::surface_counters",
            Counter::SemanticRecomputes => "AnalysisSnapshot::query_counters",
            Counter::TableTraversals
            | Counter::CandidateVisits
            | Counter::CandidateMaterializations
            | Counter::QueryTextBytes
            | Counter::QueryLexFiles
            | Counter::ClassBindingResolves => "AnalysisSnapshot::member_candidate_stats",
            Counter::ProviderReads => "AnalysisSnapshot::provider_reads",
            Counter::LockWaits => "AnalysisSnapshot::parse_cache::lock_waits",
            Counter::TaskBoundaries => "TaskPool::task_boundaries",
        }
    }
}

/// A reading of every measurable counter.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkCounts {
    /// The readings, keyed by counter. A missing key is "not read", never zero.
    pub values: BTreeMap<Counter, u64>,
}

impl WorkCounts {
    /// No readings.
    pub fn new() -> WorkCounts {
        WorkCounts::default()
    }

    /// Record one counter.
    pub fn set(&mut self, counter: Counter, value: u64) {
        self.values.insert(counter, value);
    }

    /// One counter's value, when it was read.
    pub fn get(&self, counter: Counter) -> Option<u64> {
        self.values.get(&counter).copied()
    }

    /// A reading from `(counter, value)` pairs.
    pub fn of(values: &[(Counter, u64)]) -> WorkCounts {
        WorkCounts {
            values: values.iter().copied().collect(),
        }
    }

    /// The counters this reading covers.
    pub fn covered(&self) -> impl Iterator<Item = Counter> + '_ {
        self.values.keys().copied()
    }

    /// `self - before` for every counter present in both readings.
    ///
    /// A counter that is missing from either reading is absent from the
    /// difference: an unread counter never becomes a fabricated zero.
    pub fn delta(&self, before: &WorkCounts) -> WorkCounts {
        let mut values = BTreeMap::new();
        for (counter, after) in &self.values {
            if let Some(before) = before.values.get(counter) {
                values.insert(*counter, after.saturating_sub(*before));
            }
        }
        WorkCounts { values }
    }
}

/// The per-request upper bounds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkBudget {
    /// The maximum a counter may read in one request.
    pub limits: BTreeMap<Counter, u64>,
}

impl WorkBudget {
    /// A budget from `(counter, limit)` pairs.
    pub fn of(limits: &[(Counter, u64)]) -> WorkBudget {
        WorkBudget {
            limits: limits.iter().copied().collect(),
        }
    }
}

/// The exact counts a scenario must produce.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Oracle {
    /// The expected value of a counter.
    pub expected: BTreeMap<Counter, u64>,
}

impl Oracle {
    /// An oracle from `(counter, expected)` pairs.
    pub fn of(expected: &[(Counter, u64)]) -> Oracle {
        Oracle {
            expected: expected.iter().copied().collect(),
        }
    }
}

/// One failed decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Violation {
    /// The counter read more work than its budget allows.
    OverBudget {
        /// The counter.
        counter: Counter,
        /// The value the budget allows.
        budget: u64,
        /// The value that was measured.
        observed: u64,
    },
    /// The counter disagrees with the oracle.
    OracleMismatch {
        /// The counter.
        counter: Counter,
        /// The value the oracle expects.
        expected: u64,
        /// The value that was measured.
        observed: u64,
    },
}

impl std::fmt::Display for Violation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Violation::OverBudget {
                counter,
                budget,
                observed,
            } => write!(
                formatter,
                "counter={} observed={observed} budget={budget}",
                counter.name()
            ),
            Violation::OracleMismatch {
                counter,
                expected,
                observed,
            } => write!(
                formatter,
                "counter={} observed={observed} oracle={expected}",
                counter.name()
            ),
        }
    }
}

/// The gate's verdict.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateOutcome {
    /// Every failed decision, in counter order.
    pub violations: Vec<Violation>,
    /// Counters the reading covered.
    pub covered: Vec<Counter>,
    /// Counters the reading did **not** cover. Listed, never treated as zero:
    /// the gate only judges what it read.
    pub missing: Vec<Counter>,
}

impl GateOutcome {
    /// Whether every counter the reading covered was inside its budget and its
    /// oracle.
    ///
    /// Coverage is a separate question, answered by
    /// [`is_complete`](Self::is_complete): a reading that never covered a
    /// counter is not a violation (the gate only judges what it read), so a real
    /// gate call must require both. `the_frozen_gates_hold_for_the_observed_work`
    /// asserts both for the frozen scenarios.
    pub fn is_clean(&self) -> bool {
        self.violations.is_empty()
    }

    /// Whether the reading covered every counter the contract lists.
    pub fn is_complete(&self) -> bool {
        self.missing.is_empty()
    }

    /// One line per violation, for the test's message.
    pub fn report_lines(&self) -> Vec<String> {
        self.violations
            .iter()
            .map(|violation| violation.to_string())
            .collect()
    }
}

/// Compare one reading with a budget and an oracle.
///
/// The oracle is checked first: a mismatch means the scenario did different
/// work at all, which is a stronger finding than a budget overrun. Both are
/// reported, not just the first.
pub fn check(observed: &WorkCounts, budget: &WorkBudget, oracle: &Oracle) -> GateOutcome {
    let mut violations = Vec::new();
    for counter in Counter::ALL {
        let Some(observed_value) = observed.get(counter) else {
            continue;
        };
        if let Some(expected) = oracle.expected.get(&counter)
            && *expected != observed_value
        {
            violations.push(Violation::OracleMismatch {
                counter,
                expected: *expected,
                observed: observed_value,
            });
        }
        if let Some(limit) = budget.limits.get(&counter)
            && observed_value > *limit
        {
            violations.push(Violation::OverBudget {
                counter,
                budget: *limit,
                observed: observed_value,
            });
        }
    }
    GateOutcome {
        violations,
        covered: observed.covered().collect(),
        missing: Counter::ALL
            .into_iter()
            .filter(|counter| observed.get(*counter).is_none())
            .collect(),
    }
}

/// One measured completion request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation {
    /// The work the request did.
    pub counts: WorkCounts,
    /// Whether the oracle's candidate was present.
    pub oracle_found: bool,
    /// Whether the engine reported the whole candidate list.
    pub complete: bool,
    /// Candidate items the answer carried.
    pub items: usize,
}

/// The fixture the frozen budget was measured on.
pub const fn gate_fixture_spec() -> ScaleSpec {
    ScaleSpec {
        files: GATE_FIXTURE_FILES,
        modules: GATE_FIXTURE_MODULES,
        dirs_per_module: GATE_FIXTURE_DIRS_PER_MODULE,
        probes: true,
        sdk: true,
    }
}

/// Read every measurable counter.
///
/// `pool` is the session's task pool. A request answered in process crosses no
/// scheduler boundary, so its reading is the pool's unchanged count — not a
/// fabricated zero: the pool really did accept nothing.
fn readings(
    fixture: &mut ScaleFixture,
    snapshot: &arkts_lsp::analysis::snapshot::AnalysisSnapshot,
    pool: &TaskPool,
) -> WorkCounts {
    let mut counts = WorkCounts::new();
    let surface = fixture.host_mut().surface_counters();
    counts.set(
        Counter::CatalogBuilds,
        u64::try_from(surface.catalog_builds).unwrap_or(u64::MAX),
    );
    counts.set(
        Counter::ModuleSurfaceAssemblies,
        u64::try_from(surface.module_surface_assemblies).unwrap_or(u64::MAX),
    );
    counts.set(
        Counter::RowsVisited,
        u64::try_from(surface.rows_visited).unwrap_or(u64::MAX),
    );
    counts.set(
        Counter::EntriesMaterialised,
        u64::try_from(surface.entries_materialised).unwrap_or(u64::MAX),
    );
    let queries = snapshot.query_counters();
    let semantic = queries.executions(QueryKind::ItemTree)
        + queries.executions(QueryKind::DefMap)
        + queries.executions(QueryKind::SemanticSummary);
    counts.set(
        Counter::SemanticRecomputes,
        u64::try_from(semantic).unwrap_or(u64::MAX),
    );
    let member = snapshot.member_candidate_stats();
    counts.set(
        Counter::TableTraversals,
        u64::try_from(member.conservative_fallbacks).unwrap_or(u64::MAX),
    );
    counts.set(
        Counter::CandidateVisits,
        u64::try_from(member.candidate_entries_visited).unwrap_or(u64::MAX),
    );
    counts.set(
        Counter::CandidateMaterializations,
        u64::try_from(member.paths_materialized).unwrap_or(u64::MAX),
    );
    counts.set(
        Counter::QueryTextBytes,
        u64::try_from(member.query_text_bytes).unwrap_or(u64::MAX),
    );
    counts.set(
        Counter::QueryLexFiles,
        u64::try_from(member.query_lex_files).unwrap_or(u64::MAX),
    );
    counts.set(
        Counter::ClassBindingResolves,
        u64::try_from(member.class_binding_resolves).unwrap_or(u64::MAX),
    );
    counts.set(
        Counter::ProviderReads,
        u64::try_from(snapshot.provider_reads()).unwrap_or(u64::MAX),
    );
    counts.set(
        Counter::LockWaits,
        u64::try_from(snapshot.parse_cache().lock_waits()).unwrap_or(u64::MAX),
    );
    counts.set(
        Counter::TaskBoundaries,
        u64::try_from(pool.task_boundaries()).unwrap_or(u64::MAX),
    );
    counts
}

/// Run `warm_runs` discarded answers, then measure one completion request in
/// process (no scheduler boundary).
pub fn observe_completion(
    fixture: &mut ScaleFixture,
    probe: &QueryProbe,
    warm_runs: usize,
    pool: &TaskPool,
) -> Observation {
    let snapshot = fixture.snapshot();
    for _ in 0..warm_runs {
        let _ = fixture.answer(&snapshot, probe);
    }
    let before = readings(fixture, &snapshot, pool);
    let answer = fixture.answer(&snapshot, probe);
    let after = readings(fixture, &snapshot, pool);
    Observation {
        counts: after.delta(&before),
        oracle_found: answer.found,
        complete: answer.complete,
        items: answer.items,
    }
}

/// Measure one completion request submitted through the session's task pool.
///
/// The compute is the production [`completion_outcome`] over the same frozen
/// snapshot the in-process observation uses, so the answer is identical; the
/// difference is the one boundary it crosses. `submissions` exists so the
/// negative control can submit the same request twice and prove the gate
/// notices a second boundary.
///
/// [`completion_outcome`]: arkts_lsp::features::completion::completion_outcome
pub fn observe_pooled_completion(
    fixture: &mut ScaleFixture,
    probe: &QueryProbe,
    pool: &TaskPool,
    submissions: usize,
) -> Observation {
    use arkts_lsp::features::completion::completion_outcome;
    use arkts_lsp::server::JobClass;
    use arkts_lsp::text::path_to_uri;

    use crate::coords::{offset_of, position_at};

    let snapshot = fixture.snapshot();
    let path = fixture.root.join(&probe.document);
    let uri = path_to_uri(&path);
    let text = fixture.corpus.probe_text(probe);
    let at = offset_of(&text, &probe.needle, probe.occurrence) + probe.needle.len();
    let position = position_at(&text, at);
    let marker = probe.marker.clone();
    let contains = probe.contains;
    let before = readings(fixture, &snapshot, pool);
    let mut answer = (false, false, 0usize);
    for _ in 0..submissions {
        let (sender, receiver) = std::sync::mpsc::channel();
        let snapshot = snapshot.clone();
        let uri = uri.clone();
        let marker = marker.clone();
        pool.spawn(
            JobClass::Interactive,
            move || {
                let outcome = completion_outcome(&snapshot, &uri, position);
                let found = outcome.items.iter().any(|item| {
                    let name = item.filter_text.as_deref().unwrap_or(&item.label);
                    if contains {
                        name.contains(&marker)
                    } else {
                        name == marker
                    }
                });
                let _ = sender.send((found, outcome.complete, outcome.items.len()));
            },
            || {},
        )
        .expect("a live pool accepts the request");
        answer = receiver
            .recv()
            .expect("the worker answers the request it accepted");
    }
    let after = readings(fixture, &snapshot, pool);
    Observation {
        counts: after.delta(&before),
        oracle_found: answer.0,
        complete: answer.1,
        items: answer.2,
    }
}

/// One frozen gate: a scenario's upper bounds and its exact-zero oracle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateScenario {
    /// The scenario's name.
    pub name: &'static str,
    /// The per-request upper bounds.
    pub budget: WorkBudget,
    /// Exact counts for the counters that must stay at zero.
    pub oracle: Oracle,
}

/// The counters an unrelated scope completion must never touch.
const MUST_STAY_ZERO: [Counter; 9] = [
    Counter::TableTraversals,
    Counter::CandidateVisits,
    Counter::CandidateMaterializations,
    Counter::QueryTextBytes,
    Counter::QueryLexFiles,
    Counter::ClassBindingResolves,
    Counter::ProviderReads,
    Counter::LockWaits,
    Counter::TaskBoundaries,
];

/// The upper bounds of a cold (first-after-preload) scope completion.
///
/// Measured at the base commit `9cb87332` on [`gate_fixture_spec`]. These are
/// **ceilings**, not targets: a request that does less work is an improvement
/// and still passes; a request that does one unit more fails. The budget may only
/// be tightened by an explicit reviewed edit, never relaxed to bless a result.
///
/// Lock waits and task boundaries join the frozen list at zero: the harness
/// answers in process from one thread, so a contended parse-cache lock or a
/// scheduler job would be a second actor in a measurement that is defined to
/// have one. Both are counted by production accessors (see
/// [`Counter::source`]), not estimated.
pub const COLD_SCOPE_BUDGETS: [(Counter, u64); 14] = [
    (Counter::CatalogBuilds, 1),
    (Counter::ModuleSurfaceAssemblies, 258),
    (Counter::RowsVisited, 764),
    (Counter::EntriesMaterialised, 506),
    (Counter::SemanticRecomputes, 774),
    (Counter::TableTraversals, 0),
    (Counter::CandidateVisits, 0),
    (Counter::CandidateMaterializations, 0),
    (Counter::QueryTextBytes, 0),
    (Counter::QueryLexFiles, 0),
    (Counter::ClassBindingResolves, 0),
    (Counter::ProviderReads, 0),
    (Counter::LockWaits, 0),
    (Counter::TaskBoundaries, 0),
];

/// The upper bounds of a warm (repeated, same snapshot) scope completion.
///
/// A repeated request in the same ready snapshot is a pure cache hit today, so
/// every counter is zero: any nonzero reading is work the warm path invented.
pub const WARM_SCOPE_BUDGETS: [(Counter, u64); 14] = [
    (Counter::CatalogBuilds, 0),
    (Counter::ModuleSurfaceAssemblies, 0),
    (Counter::RowsVisited, 0),
    (Counter::EntriesMaterialised, 0),
    (Counter::SemanticRecomputes, 0),
    (Counter::TableTraversals, 0),
    (Counter::CandidateVisits, 0),
    (Counter::CandidateMaterializations, 0),
    (Counter::QueryTextBytes, 0),
    (Counter::QueryLexFiles, 0),
    (Counter::ClassBindingResolves, 0),
    (Counter::ProviderReads, 0),
    (Counter::LockWaits, 0),
    (Counter::TaskBoundaries, 0),
];

/// The upper bounds of one warm completion submitted through the task pool.
///
/// The compute is the warm one, so every work counter stays at zero; the single
/// allowed unit is the one **task boundary** the pooled request crosses. A
/// second submission is a second boundary and fails, which is what makes this
/// scenario a gate rather than a description.
pub const POOLED_SCOPE_BUDGETS: [(Counter, u64); 14] = [
    (Counter::CatalogBuilds, 0),
    (Counter::ModuleSurfaceAssemblies, 0),
    (Counter::RowsVisited, 0),
    (Counter::EntriesMaterialised, 0),
    (Counter::SemanticRecomputes, 0),
    (Counter::TableTraversals, 0),
    (Counter::CandidateVisits, 0),
    (Counter::CandidateMaterializations, 0),
    (Counter::QueryTextBytes, 0),
    (Counter::QueryLexFiles, 0),
    (Counter::ClassBindingResolves, 0),
    (Counter::ProviderReads, 0),
    (Counter::LockWaits, 0),
    (Counter::TaskBoundaries, 1),
];

/// The cold gate: the first completion after preload.
pub fn cold_scope_gate() -> GateScenario {
    GateScenario {
        name: "cold_scope_completion",
        budget: WorkBudget::of(&COLD_SCOPE_BUDGETS),
        oracle: Oracle::of(&MUST_STAY_ZERO.map(|counter| (counter, 0))),
    }
}

/// The warm gate: a repeated completion in the same snapshot.
pub fn warm_scope_gate() -> GateScenario {
    GateScenario {
        name: "warm_scope_completion",
        budget: WorkBudget::of(&WARM_SCOPE_BUDGETS),
        oracle: Oracle::of(&MUST_STAY_ZERO.map(|counter| (counter, 0))),
    }
}

/// The pooled gate: one warm completion submitted through the task pool.
pub fn pooled_scope_gate() -> GateScenario {
    GateScenario {
        name: "pooled_scope_completion",
        budget: WorkBudget::of(&POOLED_SCOPE_BUDGETS),
        // Exactly one boundary, and the same exact zero everywhere else: the
        // pooled request answers the warm question through the same code.
        oracle: Oracle::of(
            &MUST_STAY_ZERO.map(|counter| (counter, u64::from(counter == Counter::TaskBoundaries))),
        ),
    }
}

/// Compare one reading with one scenario.
pub fn check_scenario(observed: &WorkCounts, scenario: &GateScenario) -> GateOutcome {
    check(observed, &scenario.budget, &scenario.oracle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use arkts_lsp::analysis::loader::LoadBudget;

    use crate::completion_scale::CompletionKind;

    /// The first completion probe of `kind` the gate fixture plants.
    fn probe_of(fixture: &ScaleFixture, kind: CompletionKind) -> QueryProbe {
        fixture
            .corpus
            .probes()
            .iter()
            .find(|probe| probe.kind == kind)
            .cloned()
            .unwrap_or_else(|| panic!("the gate fixture plants a {kind:?} probe"))
    }

    /// A fixture, its scope probe and the session pool the readings come from.
    fn gate_fixture() -> (ScaleFixture, QueryProbe, TaskPool) {
        let fixture = ScaleFixture::with_budget(gate_fixture_spec(), LoadBudget::default());
        let probe = probe_of(&fixture, CompletionKind::Scope);
        // One worker: the pooled scenario must be deterministic, and a single
        // worker is also the server's floor.
        (fixture, probe, TaskPool::new(1))
    }

    /// The two in-process observations the gate judges: cold, then warm on the
    /// same snapshot.
    fn observations() -> (Observation, Observation) {
        let (mut fixture, probe, pool) = gate_fixture();
        let cold = observe_completion(&mut fixture, &probe, 0, &pool);
        let warm = observe_completion(&mut fixture, &probe, 0, &pool);
        (cold, warm)
    }

    /// A primed fixture, then `submissions` warm requests through the pool.
    fn pooled_observation(submissions: usize) -> Observation {
        let (mut fixture, probe, pool) = gate_fixture();
        let primed = observe_completion(&mut fixture, &probe, 0, &pool);
        assert!(primed.oracle_found, "the probe's candidate must be present");
        assert_eq!(primed.counts.get(Counter::TaskBoundaries), Some(0));
        observe_pooled_completion(&mut fixture, &probe, &pool, submissions)
    }

    #[test]
    fn the_frozen_gates_hold_for_the_observed_work() {
        let (cold, warm) = observations();
        assert!(cold.oracle_found, "the probe's candidate must be present");
        assert!(warm.oracle_found);
        let cold_outcome = check_scenario(&cold.counts, &cold_scope_gate());
        assert!(
            cold_outcome.is_clean(),
            "cold gate regressed: {:?}\nobserved={:?}",
            cold_outcome.report_lines(),
            cold.counts
        );
        assert!(cold_outcome.is_complete(), "{:?}", cold_outcome.missing);
        let warm_outcome = check_scenario(&warm.counts, &warm_scope_gate());
        assert!(
            warm_outcome.is_clean(),
            "warm gate regressed: {:?}\nobserved={:?}",
            warm_outcome.report_lines(),
            warm.counts
        );
        assert!(warm_outcome.is_complete(), "{:?}", warm_outcome.missing);
    }

    /// The same fixture measured twice reports the same numbers: the gate is a
    /// deterministic count, not a sample.
    ///
    /// Two independently built fixtures are used, because "the same fixture
    /// twice" would only prove the counters are monotone within one session —
    /// the property CI needs is that a fresh run over the same corpus does the
    /// same work.
    #[test]
    fn a_cold_reading_is_reproducible_across_fixtures() {
        let (mut first, probe, pool) = gate_fixture();
        let before = observe_completion(&mut first, &probe, 0, &pool);
        let (mut second, probe, pool) = gate_fixture();
        let after = observe_completion(&mut second, &probe, 0, &pool);
        assert_eq!(
            before.counts, after.counts,
            "the same fixture must do the same work on every run"
        );
        assert_eq!(
            before.counts.get(Counter::SemanticRecomputes),
            after.counts.get(Counter::SemanticRecomputes)
        );
        assert_eq!(
            before.counts.get(Counter::LockWaits),
            Some(0),
            "a single-threaded request never waits on the parse cache's lock"
        );
    }

    /// A request answered in process crosses no scheduler boundary, and the
    /// pooled request crosses exactly one.
    #[test]
    fn a_pooled_request_crosses_exactly_one_task_boundary() {
        let pooled = pooled_observation(1);
        assert!(pooled.oracle_found, "the pooled request answers the oracle");
        assert_eq!(pooled.counts.get(Counter::TaskBoundaries), Some(1));
        assert_eq!(
            pooled.counts.get(Counter::CatalogBuilds),
            Some(0),
            "a warm request through the pool rebuilds nothing"
        );
        let outcome = check_scenario(&pooled.counts, &pooled_scope_gate());
        assert!(
            outcome.is_clean(),
            "pooled gate regressed: {:?}\nobserved={:?}",
            outcome.report_lines(),
            pooled.counts
        );
    }

    /// The pooled gate can fail: a request submitted twice crosses two
    /// boundaries and is not one request's work.
    #[test]
    fn a_second_submission_fails_the_pooled_gate() {
        let twice = pooled_observation(2);
        assert_eq!(twice.counts.get(Counter::TaskBoundaries), Some(2));
        let outcome = check_scenario(&twice.counts, &pooled_scope_gate());
        assert!(!outcome.is_clean());
        assert!(
            outcome
                .report_lines()
                .iter()
                .any(|line| line.contains("counter=task_boundaries") && line.contains("budget=1")),
            "{:?}",
            outcome.report_lines()
        );
    }

    /// A contended parse-cache lock is work the warm path must not invent: one
    /// unit fails the exact-zero oracle.
    #[test]
    fn a_lock_wait_fails_the_exact_zero_oracle() {
        let (_, warm) = observations();
        let mut inflated = warm.counts.clone();
        inflated.set(Counter::LockWaits, 1);
        let outcome = check_scenario(&inflated, &warm_scope_gate());
        assert!(!outcome.is_clean());
        assert!(
            outcome
                .report_lines()
                .iter()
                .any(|line| line.contains("counter=lock_waits") && line.contains("oracle=0")),
            "{:?}",
            outcome.report_lines()
        );
    }

    /// The gate is not vacuous: one extra catalog build must fail the cold gate.
    #[test]
    fn the_gate_fails_when_a_full_catalog_is_built() {
        let (cold, _) = observations();
        let mut inflated = cold.counts.clone();
        inflated.set(
            Counter::CatalogBuilds,
            cold.counts.get(Counter::CatalogBuilds).unwrap_or(0) + 1,
        );
        let outcome = check_scenario(&inflated, &cold_scope_gate());
        assert!(!outcome.is_clean());
        assert!(
            outcome
                .report_lines()
                .iter()
                .any(|line| line.contains("counter=catalog_builds")),
            "{:?}",
            outcome.report_lines()
        );
    }

    /// A warm request that rebuilds anything fails the warm gate.
    #[test]
    fn the_gate_fails_when_the_warm_path_rebuilds_the_catalog() {
        let (_, warm) = observations();
        let mut inflated = warm.counts.clone();
        inflated.set(Counter::CatalogBuilds, 1);
        let outcome = check_scenario(&inflated, &warm_scope_gate());
        assert!(!outcome.is_clean());
        assert!(
            outcome
                .report_lines()
                .iter()
                .any(|line| line.contains("counter=catalog_builds") && line.contains("budget=0"))
        );
    }

    /// Every budgeted counter is live: inflating any one of them fails.
    #[test]
    fn every_budgeted_counter_can_fail_the_gate() {
        let (cold, _) = observations();
        for (counter, limit) in COLD_SCOPE_BUDGETS {
            let mut inflated = cold.counts.clone();
            inflated.set(counter, limit + 1);
            let outcome = check_scenario(&inflated, &cold_scope_gate());
            assert!(
                !outcome.is_clean(),
                "inflating {} did not fail the gate",
                counter.name()
            );
        }
    }

    /// The exact oracle is separate from the budget: provider IO and an
    /// unrelated-file traversal can never be "within budget" by being small.
    #[test]
    fn a_must_stay_zero_counter_fails_on_its_first_unit() {
        for counter in MUST_STAY_ZERO {
            let observed = WorkCounts::of(&[(counter, 1)]);
            let outcome = check_scenario(&observed, &warm_scope_gate());
            assert!(
                outcome
                    .report_lines()
                    .iter()
                    .any(|line| line.contains(&format!("counter={}", counter.name()))),
                "{} did not fail",
                counter.name()
            );
        }
    }

    /// A missing reading is not a zero and not a pass: the gate only judges what
    /// it read, and the uncovered set is beside the verdict.
    #[test]
    fn a_missing_counter_is_absent_rather_than_zero() {
        let mut partial = WorkCounts::of(&COLD_SCOPE_BUDGETS);
        partial.values.remove(&Counter::CandidateVisits);
        let outcome = check_scenario(&partial, &cold_scope_gate());
        assert!(outcome.is_clean(), "an unread counter is not an overrun");
        assert!(!outcome.covered.contains(&Counter::CandidateVisits));
        assert!(outcome.missing.contains(&Counter::CandidateVisits));
        assert!(!outcome.is_complete());
    }

    /// Every counter names the shipped accessor it is read through, and a real
    /// observation covers all fourteen: no quantity the contract lists is left
    /// unmeasured.
    #[test]
    fn every_counter_is_covered_by_a_reading() {
        let (cold, _) = observations();
        let outcome = check_scenario(&cold.counts, &cold_scope_gate());
        let missing = outcome.missing.clone();
        assert!(missing.is_empty(), "uncovered counters: {missing:?}");
        assert_eq!(outcome.covered.len(), Counter::ALL.len());
        for counter in Counter::ALL {
            assert!(
                !counter.source().is_empty(),
                "{} names no accessor",
                counter.name()
            );
        }
        assert_eq!(
            Counter::LockWaits.source(),
            "AnalysisSnapshot::parse_cache::lock_waits"
        );
        assert_eq!(
            Counter::TaskBoundaries.source(),
            "TaskPool::task_boundaries"
        );
    }

    #[test]
    fn a_delta_never_subtracts_a_counter_it_did_not_read() {
        let mut before = WorkCounts::new();
        before.set(Counter::CatalogBuilds, 5);
        let mut after = WorkCounts::new();
        after.set(Counter::CatalogBuilds, 7);
        after.set(Counter::CandidateVisits, 3);
        let delta = after.delta(&before);
        assert_eq!(delta.get(Counter::CatalogBuilds), Some(2));
        assert_eq!(delta.get(Counter::CandidateVisits), None);
    }

    #[test]
    fn the_gate_names_every_counter_the_contract_lists() {
        assert_eq!(Counter::ALL.len(), 14);
        let names: Vec<&str> = Counter::ALL.iter().map(|counter| counter.name()).collect();
        assert!(names.contains(&"catalog_builds"));
        assert!(names.contains(&"semantic_recomputes"));
        assert!(names.contains(&"table_traversals"));
        assert!(names.contains(&"candidate_visits"));
        assert!(names.contains(&"candidate_materializations"));
        assert!(names.contains(&"provider_reads"));
        assert!(names.contains(&"lock_waits"));
        assert!(names.contains(&"task_boundaries"));
    }
}
