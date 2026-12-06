//! The production memory-metrics contract.
//!
//! This module is the one place the runtime statistics of a session are
//! defined. It owns the versioned JSON document
//! ([`RuntimeStats`](contract::RuntimeStats)), the envelope every field uses
//! ([`Metric`](contract::Metric)), the runtime level
//! ([`Level`](contract::Level)), the pure assembly of a document
//! ([`collect::assemble`]), the live collection
//! ([`collect::read`]), the object-lifecycle accounts ([`lifecycle`], issue
//! the counting-allocator accounting, the
//! OS/allocator process reader ([`proc`]), the bounded sampling worker
//! ([`sampler`]) and the summary a session logs ([`summary`]).
//!
//! # Ownership: the numbers belong to the modules that keep them
//!
//! The collection gauges are read from their owners and nothing here owns a
//! counter of a collection. The VFS interner's count
//! is [`Vfs::len`](crate::base_db::Vfs::len), the input store's text-byte total
//! is maintained by [`Inputs`](crate::base_db::Inputs), the parse cache's
//! entries, bytes, hits and evictions are
//! [`ParseCache`](crate::analysis::query::ParseCache)'s own, the host's
//! counters and its open-document sum are
//! [`AnalysisHost::metrics_stats`](crate::analysis::host::AnalysisHost::metrics_stats),
//! and the request gauges are the
//! [`TaskPool`](crate::server::pool::TaskPool)'s. This module reads them and
//! shapes them; it adds no global statistics lock and no allocation-path state.
//!
//! The one place the contract **does** own a counter is [`lifecycle`] (issue
//! a class's created/dropped/live/peak account is a process-wide static
//! because a tracked object can outlive the host that made it, and its guard
//! (not this module) records the release. Nothing there formats, locks or logs
//! on a business path.
//!
//! [`alloc`] is the other: the counted live-byte total and its
//! process-lifetime high-water mark are process-wide statics, fed by the one
//! counting global allocator the final `hapx` binary registers. The **library**
//! registers no allocator and never feeds those counters itself — a process that
//! registered none reads `unavailable`, never a zero. The callback path is two
//! relaxed atomics and nothing else (see the module documentation).
//!
//! # Reading a metric never changes an answer
//!
//! Collection is a sequence of reads of already-kept state. It performs no
//! query, builds no workspace index, admits and evicts nothing, fills no cache,
//! walks no syntax tree and makes no provider read. The only IO it may do is the
//! level's own process reading (`/proc/self/status` on Linux, `proc_pidinfo` on
//! macOS) and the sampler's sink write — neither of which is on any answer's
//! path.
//!
//! # `off` is the absence of machinery, not a muted one
//!
//! [`Level::Off`] means no [`Sampler`](sampler::Sampler) is constructed: no
//! worker thread, no queue, no timer, no sink and no log formatting, and
//! [`collect::read`] returns a document whose every field is `unavailable`
//! without touching a producer. What `off` does **not** remove is stated
//! honestly: the always-maintained accounts the owning modules keep for their
//! own purposes (the input store's text-byte scalar, the parse cache's byte
//! total and its hit/eviction counters, the pool's gauges) are still maintained,
//! and the code that reads them is still linked. See
//! `docs/verification.md` for the full cost statement.

pub mod acceptance;
pub mod alloc;
pub mod collect;
pub mod contract;
pub mod lifecycle;
pub mod overhead;
pub mod proc;
pub mod report;
pub mod sampler;
pub mod summary;

pub use acceptance::{
    ACCEPTANCE_FILE, ACCEPTANCE_REPORT, ACCEPTANCE_SCHEMA_VERSION, AcceptanceRecord, CacheProfile,
    CorpusLayer, FROZEN_AT_COMMIT, FROZEN_ON, LayerBudgets, Manifest, Measurement, RepeatPolicy,
    SMALL_CACHE_BYTES, Scenario, ScenarioClass, ScenarioSpec, SlotBudget, Statistic, Target,
    TargetUnit, Verdict, WORKERS_COMPARED, frozen_layers, frozen_targets, judge,
};
pub use alloc::{
    Accounting, NOT_REGISTERED_REASON, PROCESS, TRACKED_LIVE_SCOPE, TRACKED_LIVE_SOURCE,
    TRACKED_PEAK_SCOPE, TRACKED_PEAK_SOURCE,
};
pub use contract::{
    AnalysisMetrics, Availability, Consistency, Cost, DiagnosticsMetrics, Level, Metric,
    ObjectLifecycle, ParseCacheMetrics, ProcessMetrics, Quantity, ReparseReasonMetric,
    RequestMetrics, RuntimeStats, SCHEMA_VERSION, SemanticCacheMetrics, Unit, VfsMetrics,
    WorkspaceDiagnosticReading, WorkspaceIndexMetrics,
};
pub use lifecycle::{
    LifecycleAccount, LifecycleClass, LifecycleCoverage, LifecycleGuard, LifecycleReading,
};
pub use overhead::{
    ComponentCost, Environment, Latency, ModeCost, OVERHEAD_FILE, OVERHEAD_REPORT,
    OVERHEAD_SCHEMA_VERSION, OverheadRecord, Workload,
};
pub use proc::{ProcessReader, ProcessReaderHandle, StdProcessReader};
pub use report::{
    Baseline, BaselineMeta, BaselineMismatch, Budgets, Comparison, HTML_FILE, PhaseSummary,
    Producer, REPORT_SCHEMA_VERSION, Report, RunMeta, SAMPLES_FILE, SUMMARY_FILE, Sample, Summary,
    baseline_of, check_compatible, compare, html, samples_jsonl, summary_json, workload_hash,
};
pub use sampler::{JsonlSink, LogMessageSink, Sampler, SamplerGauges, SamplerStats, Sink, Submit};

/// Milliseconds since the Unix epoch, or `0` when the clock is before it.
///
/// One clock reading per collection, never per field; a snapshot carries the
/// instant its collection began. `0` is only reachable from a system clock set
/// before 1970 and is reported as the timestamp's value, not as a metric.
pub fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_clock_is_monotone_enough_for_a_timestamp() {
        let first = now_millis();
        let second = now_millis();
        assert!(second >= first);
        // The test binary runs after 2020: a smaller reading means the clock is
        // before the epoch, which `now_millis` documents as `0`.
        assert!(first == 0 || first > 1_577_836_800_000);
    }

    #[test]
    fn the_session_names_are_exactly_the_three_modes() {
        assert_eq!(Level::NAMES, &["off", "basic", "detailed"]);
        for name in Level::NAMES {
            assert!(Level::parse_session(name).is_ok(), "{name}");
        }
        assert!(Level::parse_session("deep").is_err());
    }
}
