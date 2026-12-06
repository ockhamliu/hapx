//! Phased latency and memory attribution for navigation requests.
//!
//! The jump baseline ([`crate::replay`]'s synthetic corpus driven through
//! [`crate::metrics`]'s counting allocator) reports two things `replay_bench`
//! does not:
//!
//! * **per-phase timing** — a jump request is receive → prepare (snapshot,
//!   input validation) → compute (the semantic query) → serialize (wire
//!   encoding). [`PhaseTimer`] measures *prepare*, *compute* and *serialize*
//!   separately, the three boundaries the in-process benchmark can observe
//!   without a transport, so a later transport slice can slot its measurements
//!   around the same compute window;
//! * **latency percentiles** — p50/p95/p99 over at least 30 samples per
//!   scenario; [`LatencyCollector`] sorts once at report time rather than on
//!   every insert.
//!
//! # What this module is not
//!
//! It is not a transport benchmark: it measures the server-side phases only.
//! The client trigger wait (Zed sending the request) and the wire write-back
//! are outside this module's scope; a later slice that drives a real LSP
//! session adds those around the same [`PhaseTimer`] compute window. It is
//! also not a heap profiler: the memory readings come from
//! [`crate::metrics`] (live bytes, peak bytes, RSS) and the parse cache's own
//! accounted bytes, which are four different quantities the report keeps
//! apart.

use std::time::{Duration, Instant};

use crate::metrics;

// -------------------------------------------------------------- phase timer

/// One named measurement point inside a request's lifecycle.
///
/// The three phases the in-process benchmark observes. A transport-level
/// slice adds `receive` (before `prepare`) and `write_back` (after
/// `serialize`) without changing these three.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Snapshot acquisition and input validation before the query runs.
    Prepare,
    /// The semantic query itself (definition, hover, highlight, …).
    Compute,
    /// Encoding the result for the wire (JSON serialization).
    Serialize,
}

impl Phase {
    /// The label printed in report lines.
    pub fn label(self) -> &'static str {
        match self {
            Phase::Prepare => "prepare",
            Phase::Compute => "compute",
            Phase::Serialize => "serialize",
        }
    }
}

/// The three per-request phase durations, in the order they run.
///
/// `total` is the sum of the three; it is stored rather than recomputed so a
/// report line cannot disagree with its parts through rounding.
#[derive(Debug, Clone, Copy)]
pub struct PhaseDurations {
    /// Prepare phase duration.
    pub prepare: Duration,
    /// Compute phase duration.
    pub compute: Duration,
    /// Serialize phase duration.
    pub serialize: Duration,
    /// Sum of the three phases.
    pub total: Duration,
}

/// Time the three phases of one request.
///
/// The timer is started with [`SharedPhaseTimer::start`], advanced through
/// [`SharedPhaseTimer::finish_prepare`] and [`SharedPhaseTimer::finish_compute`], and
/// closed with [`SharedPhaseTimer::finish_serialize`]. The three durations and
/// their sum are returned. A request that skips a phase (for example a
/// serialize that has nothing to encode) still records a zero duration for
/// it, so the report's column layout stays fixed.
pub type PhaseTimer = SharedPhaseTimer;

/// A phased timer that uses interior mutability so the three finish methods
/// can be called through a shared reference (the timer is passed through
/// the request pipeline without requiring `&mut`).
pub struct SharedPhaseTimer {
    started: Instant,
    phase_start: std::cell::Cell<Instant>,
    prepare: std::cell::Cell<Duration>,
    compute: std::cell::Cell<Duration>,
}

impl SharedPhaseTimer {
    /// Start timing from now.
    pub fn start() -> SharedPhaseTimer {
        let now = Instant::now();
        SharedPhaseTimer {
            started: now,
            phase_start: std::cell::Cell::new(now),
            prepare: std::cell::Cell::new(Duration::ZERO),
            compute: std::cell::Cell::new(Duration::ZERO),
        }
    }

    /// Record the end of the prepare phase and start the compute phase.
    /// Returns the prepare duration.
    pub fn finish_prepare(&self) -> Duration {
        let now = Instant::now();
        let duration = now.duration_since(self.phase_start.get());
        self.prepare.set(duration);
        self.phase_start.set(now);
        duration
    }

    /// Record the end of the compute phase and start the serialize phase.
    /// Returns the compute duration.
    pub fn finish_compute(&self) -> Duration {
        let now = Instant::now();
        let duration = now.duration_since(self.phase_start.get());
        self.compute.set(duration);
        self.phase_start.set(now);
        duration
    }

    /// Record the end of the serialize phase and return all durations.
    pub fn finish_serialize(&self) -> PhaseDurations {
        let now = Instant::now();
        let serialize = now.duration_since(self.phase_start.get());
        let prepare = self.prepare.get();
        let compute = self.compute.get();
        let total = now.duration_since(self.started);
        PhaseDurations {
            prepare,
            compute,
            serialize,
            total,
        }
    }
}

// ------------------------------------------------------------ latency collector

/// A scenario the benchmark drives: a name and the method it simulates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JumpMethod {
    /// `textDocument/definition`
    Definition,
    /// `textDocument/hover`
    Hover,
    /// `textDocument/documentHighlight`
    DocumentHighlight,
}

impl JumpMethod {
    /// The label printed in report lines.
    pub fn label(self) -> &'static str {
        match self {
            JumpMethod::Definition => "definition",
            JumpMethod::Hover => "hover",
            JumpMethod::DocumentHighlight => "highlight",
        }
    }
}

/// One collected sample: method, phase durations, and the memory readings
/// at the sample's boundaries.
#[derive(Debug, Clone)]
pub struct JumpSample {
    /// Which method this sample measured.
    pub method: JumpMethod,
    /// The three phase durations.
    pub phases: PhaseDurations,
    /// Live heap bytes before the request.
    pub heap_before_bytes: u64,
    /// Peak heap bytes inside the request window.
    pub heap_peak_bytes: u64,
    /// Live heap bytes after the request.
    pub heap_after_bytes: u64,
    /// RSS bytes, when the platform reports them.
    pub rss_bytes: Option<u64>,
    /// Parse cache accounted bytes at sample time.
    pub cache_accounted_bytes: u64,
    /// Parse cache entries at sample time.
    pub cache_entries: usize,
    /// Whether the query returned a non-empty result.
    pub got_result: bool,
}

/// Collect samples for one method and report latency percentiles.
///
/// The issue asks for p50/p95/p99 over at least 30 samples per scenario.
/// This collector stores every sample (so a report can print the raw
/// numbers) and computes percentiles with nearest-rank at report time.
#[derive(Debug, Clone)]
pub struct LatencyCollector {
    method: JumpMethod,
    samples: Vec<JumpSample>,
}

impl LatencyCollector {
    /// Start collecting for `method`.
    pub fn new(method: JumpMethod) -> LatencyCollector {
        LatencyCollector {
            method,
            samples: Vec::new(),
        }
    }

    /// Add one sample.
    pub fn push(&mut self, sample: JumpSample) {
        self.samples.push(sample);
    }

    /// How many samples have been collected.
    pub fn len(&self) -> usize {
        self.samples.len()
    }

    /// Whether no samples have been collected.
    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    /// The method this collector measures.
    pub const fn method(&self) -> JumpMethod {
        self.method
    }

    /// Access the collected samples.
    pub fn samples(&self) -> &[JumpSample] {
        &self.samples
    }

    /// Compute the latency summary over the total phase durations.
    ///
    /// Returns `None` when no samples have been collected.
    pub fn latency_summary(&self) -> Option<LatencySummary> {
        if self.samples.is_empty() {
            return None;
        }
        let mut totals: Vec<Duration> = self
            .samples
            .iter()
            .map(|sample| sample.phases.total)
            .collect();
        totals.sort();
        let count = totals.len();
        Some(LatencySummary {
            method: self.method,
            samples: count,
            p50: percentile(&totals, 50),
            p95: percentile(&totals, 95),
            p99: percentile(&totals, 99),
            min: totals[0],
            max: totals[count - 1],
        })
    }

    /// Compute a latency summary for one phase.
    pub fn phase_latency_summary(&self, phase: Phase) -> Option<PhaseLatencySummary> {
        if self.samples.is_empty() {
            return None;
        }
        let mut durations: Vec<Duration> = self
            .samples
            .iter()
            .map(|sample| match phase {
                Phase::Prepare => sample.phases.prepare,
                Phase::Compute => sample.phases.compute,
                Phase::Serialize => sample.phases.serialize,
            })
            .collect();
        durations.sort();
        let count = durations.len();
        Some(PhaseLatencySummary {
            method: self.method,
            phase,
            samples: count,
            p50: percentile(&durations, 50),
            p95: percentile(&durations, 95),
            p99: percentile(&durations, 99),
            min: durations[0],
            max: durations[count - 1],
        })
    }

    /// The memory readings across all samples: steady heap before, peak
    /// during, steady heap after, and RSS when available.
    pub fn memory_summary(&self) -> Option<MemorySummary> {
        if self.samples.is_empty() {
            return None;
        }
        let heap_before = self
            .samples
            .iter()
            .map(|s| s.heap_before_bytes)
            .max()
            .unwrap_or(0);
        let heap_peak = self
            .samples
            .iter()
            .map(|s| s.heap_peak_bytes)
            .max()
            .unwrap_or(0);
        let heap_after = self
            .samples
            .iter()
            .map(|s| s.heap_after_bytes)
            .max()
            .unwrap_or(0);
        let rss = self.samples.iter().filter_map(|s| s.rss_bytes).max();
        let cache_accounted = self
            .samples
            .iter()
            .map(|s| s.cache_accounted_bytes)
            .max()
            .unwrap_or(0);
        let cache_entries = self
            .samples
            .iter()
            .map(|s| s.cache_entries)
            .max()
            .unwrap_or(0);
        let results = self.samples.iter().filter(|s| s.got_result).count();
        Some(MemorySummary {
            method: self.method,
            samples: self.samples.len(),
            heap_before_bytes: heap_before,
            heap_peak_bytes: heap_peak,
            heap_after_bytes: heap_after,
            rss_bytes: rss,
            cache_accounted_bytes: cache_accounted,
            cache_entries,
            results_returned: results,
        })
    }
}

/// Latency percentiles for one method's total durations.
#[derive(Debug, Clone)]
pub struct LatencySummary {
    /// The method measured.
    pub method: JumpMethod,
    /// Number of samples.
    pub samples: usize,
    /// 50th percentile.
    pub p50: Duration,
    /// 95th percentile.
    pub p95: Duration,
    /// 99th percentile.
    pub p99: Duration,
    /// Minimum observed.
    pub min: Duration,
    /// Maximum observed.
    pub max: Duration,
}

/// Latency percentiles for one phase of one method.
#[derive(Debug, Clone)]
pub struct PhaseLatencySummary {
    /// The method measured.
    pub method: JumpMethod,
    /// The phase measured.
    pub phase: Phase,
    /// Number of samples.
    pub samples: usize,
    /// 50th percentile.
    pub p50: Duration,
    /// 95th percentile.
    pub p95: Duration,
    /// 99th percentile.
    pub p99: Duration,
    /// Minimum observed.
    pub min: Duration,
    /// Maximum observed.
    pub max: Duration,
}

/// Memory attribution for one method's samples.
#[derive(Debug, Clone)]
pub struct MemorySummary {
    /// The method measured.
    pub method: JumpMethod,
    /// Number of samples.
    pub samples: usize,
    /// Highest steady heap before any sample.
    pub heap_before_bytes: u64,
    /// Highest peak heap observed in any sample window.
    pub heap_peak_bytes: u64,
    /// Highest steady heap after any sample.
    pub heap_after_bytes: u64,
    /// Highest RSS observed, when the platform reports it.
    pub rss_bytes: Option<u64>,
    /// Highest parse cache accounted bytes.
    pub cache_accounted_bytes: u64,
    /// Highest parse cache entry count.
    pub cache_entries: usize,
    /// How many samples returned a non-empty result.
    pub results_returned: usize,
}

/// Nearest-rank percentile over a sorted slice.
///
/// `percentile` is 0..=100. An empty slice is unreachable (the caller
/// checks); a one-element slice returns that element for any percentile.
fn percentile(sorted: &[Duration], percentile: u32) -> Duration {
    debug_assert!(!sorted.is_empty());
    if sorted.len() == 1 {
        return sorted[0];
    }
    let rank = (percentile as usize * sorted.len()).div_ceil(100);
    sorted[rank.saturating_sub(1).min(sorted.len() - 1)]
}

/// Measure one request's phases and memory, returning a [`JumpSample`].
///
/// The caller supplies four closures: `prepare` acquires the snapshot and
/// validates inputs and reports the parse cache's accounted bytes and entry
/// count at that moment, `compute` runs the semantic query, `has_result`
/// classifies the answer (it is evaluated inside the compute window, right
/// after the query returns), and `serialize` encodes **the compute result
/// itself** — never a recomputed query, or the serialize column would hide a
/// second compute. The memory window opens before `prepare` and closes after
/// `serialize`, so the peak covers the whole request.
pub fn measure_one_request<Out>(
    method: JumpMethod,
    prepare: impl FnOnce() -> (u64, usize),
    compute: impl FnOnce() -> Out,
    has_result: impl FnOnce(&Out) -> bool,
    serialize: impl FnOnce(&Out),
) -> JumpSample {
    let ((phases, cache_accounted_bytes, cache_entries, got_result), heap_before, heap_peak) =
        metrics::measure_window_with_baseline(|| {
            let timer = SharedPhaseTimer::start();
            let (cache_accounted_bytes, cache_entries) = prepare();
            timer.finish_prepare();
            let out = compute();
            let got_result = has_result(&out);
            timer.finish_compute();
            serialize(&out);
            (
                timer.finish_serialize(),
                cache_accounted_bytes,
                cache_entries,
                got_result,
            )
        });
    let heap_after = metrics::live_bytes();
    JumpSample {
        method,
        phases,
        heap_before_bytes: heap_before,
        heap_peak_bytes: heap_peak,
        heap_after_bytes: heap_after,
        rss_bytes: metrics::rss_bytes(),
        cache_accounted_bytes,
        cache_entries,
        got_result,
    }
}

/// Format a duration as milliseconds with three decimal places.
pub fn format_ms(duration: Duration) -> String {
    format!("{:.3}", duration.as_secs_f64() * 1000.0)
}

/// Format a byte count as a human-readable string.
pub fn format_bytes(bytes: u64) -> String {
    if bytes >= 1_048_576 {
        format!("{:.1}MB", bytes as f64 / 1_048_576.0)
    } else if bytes >= 1024 {
        format!("{:.1}KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes}B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentile_of_one_element_returns_that_element() {
        let sorted = vec![Duration::from_millis(42)];
        assert_eq!(percentile(&sorted, 50), Duration::from_millis(42));
        assert_eq!(percentile(&sorted, 95), Duration::from_millis(42));
        assert_eq!(percentile(&sorted, 99), Duration::from_millis(42));
    }

    #[test]
    fn percentile_of_ten_elements_uses_nearest_rank() {
        let sorted: Vec<Duration> = (1..=10).map(Duration::from_millis).collect();
        // p50 of 10 elements: rank = (50*10+99)/100 = 5, index 4 → 5ms
        assert_eq!(percentile(&sorted, 50), Duration::from_millis(5));
        // p95 of 10 elements: rank = (95*10+99)/100 = 10, index 9 → 10ms
        assert_eq!(percentile(&sorted, 95), Duration::from_millis(10));
        // p99 of 10 elements: rank = (99*10+99)/100 = 10, index 9 → 10ms
        assert_eq!(percentile(&sorted, 99), Duration::from_millis(10));
    }

    #[test]
    fn latency_collector_reports_none_when_empty() {
        let collector = LatencyCollector::new(JumpMethod::Definition);
        assert!(collector.latency_summary().is_none());
        assert!(collector.memory_summary().is_none());
        assert!(collector.phase_latency_summary(Phase::Compute).is_none());
    }

    #[test]
    fn latency_collector_gathers_samples_and_reports_percentiles() {
        let mut collector = LatencyCollector::new(JumpMethod::Definition);
        for i in 1..=30 {
            collector.push(JumpSample {
                method: JumpMethod::Definition,
                phases: PhaseDurations {
                    prepare: Duration::from_millis(i),
                    compute: Duration::from_millis(i * 2),
                    serialize: Duration::from_millis(1),
                    total: Duration::from_millis(i * 3 + 1),
                },
                heap_before_bytes: 1_000_000,
                heap_peak_bytes: 1_100_000 + i * 1000,
                heap_after_bytes: 1_050_000,
                rss_bytes: Some(50_000_000),
                cache_accounted_bytes: 200_000,
                cache_entries: 100,
                got_result: i % 2 == 0,
            });
        }
        assert_eq!(collector.len(), 30);

        let summary = collector.latency_summary().expect("has samples");
        assert_eq!(summary.method, JumpMethod::Definition);
        assert_eq!(summary.samples, 30);
        assert!(summary.p50 <= summary.p95);
        assert!(summary.p95 <= summary.p99);
        assert!(summary.min <= summary.p50);
        assert!(summary.p99 <= summary.max);

        let phase_summary = collector
            .phase_latency_summary(Phase::Compute)
            .expect("has samples");
        assert_eq!(phase_summary.phase, Phase::Compute);
        assert!(phase_summary.p50 <= phase_summary.p95);

        let memory = collector.memory_summary().expect("has samples");
        assert_eq!(memory.samples, 30);
        assert_eq!(memory.rss_bytes, Some(50_000_000));
        assert_eq!(memory.results_returned, 15);
    }

    #[test]
    fn phase_labels_are_distinct() {
        assert_eq!(Phase::Prepare.label(), "prepare");
        assert_eq!(Phase::Compute.label(), "compute");
        assert_eq!(Phase::Serialize.label(), "serialize");
    }

    #[test]
    fn jump_method_labels_are_distinct() {
        assert_eq!(JumpMethod::Definition.label(), "definition");
        assert_eq!(JumpMethod::Hover.label(), "hover");
        assert_eq!(JumpMethod::DocumentHighlight.label(), "highlight");
    }

    #[test]
    fn format_ms_renders_three_decimal_places() {
        assert_eq!(format_ms(Duration::from_millis(0)), "0.000");
        assert_eq!(format_ms(Duration::from_micros(1500)), "1.500");
    }

    #[test]
    fn format_bytes_uses_appropriate_units() {
        assert_eq!(format_bytes(500), "500B");
        assert_eq!(format_bytes(2048), "2.0KB");
        assert_eq!(format_bytes(2 * 1024 * 1024), "2.0MB");
    }

    #[test]
    fn shared_phase_timer_measures_three_phases() {
        let timer = SharedPhaseTimer::start();
        std::thread::sleep(Duration::from_millis(1));
        let prepare = timer.finish_prepare();
        assert!(prepare >= Duration::from_millis(1));

        std::thread::sleep(Duration::from_millis(1));
        let compute = timer.finish_compute();
        assert!(compute >= Duration::from_millis(1));

        std::thread::sleep(Duration::from_millis(1));
        let durations = timer.finish_serialize();
        assert!(durations.prepare >= Duration::from_millis(1));
        assert!(durations.compute >= Duration::from_millis(1));
        assert!(durations.serialize >= Duration::from_millis(1));
        assert!(durations.total >= durations.prepare + durations.compute + durations.serialize);
    }

    #[test]
    fn measure_one_request_serializes_the_compute_result_not_a_recompute() {
        use std::cell::Cell;
        // `measure_one_request` opens a measurement window, and the window
        // counter and the peak are process-global: this is the same guard every
        // window-opening test in the binary takes, so no concurrent test's
        // window lands inside another's exact-delta pin.
        let _window = crate::metrics::window_test_lock();
        let computes = Cell::new(0u32);
        let serialized = Cell::new(0usize);
        let sample = measure_one_request(
            JumpMethod::Definition,
            || (1_234, 56),
            || {
                computes.set(computes.get() + 1);
                vec![1u32, 2, 3]
            },
            |out| !out.is_empty(),
            |out| serialized.set(out.len()),
        );
        assert_eq!(computes.get(), 1, "the query runs exactly once per request");
        assert_eq!(serialized.get(), 3, "serialize encodes the compute result");
        assert!(sample.got_result);
        assert_eq!(sample.cache_accounted_bytes, 1_234);
        assert_eq!(sample.cache_entries, 56);
        assert_eq!(sample.method, JumpMethod::Definition);
    }

    #[test]
    fn measure_one_request_classifies_an_empty_answer_as_no_result() {
        let _window = crate::metrics::window_test_lock();
        let sample = measure_one_request(
            JumpMethod::Hover,
            || (0, 0),
            Vec::<u8>::new,
            |out: &Vec<u8>| !out.is_empty(),
            |_: &Vec<u8>| {},
        );
        assert!(!sample.got_result);
        assert!(sample.phases.total.as_nanos() > 0);
    }
}
