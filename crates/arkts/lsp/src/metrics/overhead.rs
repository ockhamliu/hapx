//! The observation-overhead measurement record.
//!
//! This module turns one four-mode measurement — `off`, `basic`, `detailed` and
//! an explicit `deep` snapshot — into a record a reader can quote: per-mode
//! request latency percentiles and throughput, the latency of one
//! `arkts/runtimeStats` read, the process readings each mode left behind, and
//! the component costs of the always-maintained accounting (the counted
//! allocator, the lifecycle guards, the summary formatting).
//!
//! # This is a measurement record, not a runtime document
//!
//! The one runtime document is
//! [`RuntimeStats`](crate::metrics::contract::RuntimeStats); its fields and
//! [`SCHEMA_VERSION`](crate::metrics::contract::SCHEMA_VERSION) are owned by the
//! contract and unchanged here. An [`OverheadRecord`] is evidence about
//! *observation cost*, produced by the ignored harness
//! (`crates/hapx/tests/observation_overhead.rs`) and read by a human or a
//! script. It carries no per-field envelope, no producer table and no
//! consistency claim, and nothing in the running session reads it.
//!
//! # Numbers are measured or absent, never invented
//!
//! [`Latency::from_samples`] answers `None` for an empty series and every
//! optional reading of [`ModeCost`] stays `None` with a reason in
//! [`ModeCost::unavailable`] when it was not taken. A rendered table says
//! `unavailable` in that cell; it never prints a `0` for a reading nobody took.
//! Percentiles are **nearest-rank** over the sorted samples — a definition, not
//! an interpolation, so the same samples always render the same number.
//!
//! # Wall time is evidence, not a gate
//!
//! Nothing here compares two runs' wall times automatically: a record is
//! produced on one machine under one load, and latency, RSS and the heap move
//! with the machine. Only the deterministic object and cache ceilings of
//! [`crate::metrics::report::Budgets`] may fail a comparison.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::metrics::report::workload_hash;

/// The record format's version.
pub const OVERHEAD_SCHEMA_VERSION: u32 = 1;

/// The report name every record carries.
pub const OVERHEAD_REPORT: &str = "observation_overhead";

/// The file the harness writes the record to.
pub const OVERHEAD_FILE: &str = "overhead.json";

/// The distribution of one series of measurements, in nanoseconds.
///
/// Nearest-rank percentiles over the sorted samples: `p50` of `[1, 2, 3]` is
/// `2`, and `count` is the number of samples the arithmetic saw.
///
/// One type serves both this report and the cross-slice acceptance contract
/// which is why the p99 the acceptance envelope judges is the
/// same nearest-rank arithmetic as the p50 and p95 beside it: two percentile
/// definitions in one repository would let a run pass one report and fail the
/// other over an off-by-one rank.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Latency {
    /// Samples in the series.
    pub count: u64,
    /// The smallest sample.
    pub min_ns: u64,
    /// The 50th percentile.
    pub p50_ns: u64,
    /// The 95th percentile.
    pub p95_ns: u64,
    /// The 99th percentile.
    ///
    /// Additive within [`OVERHEAD_SCHEMA_VERSION`]. A document written before
    /// the field existed carries no `p99_ns`, and the `serde` default reads
    /// that absence back as `0`; a reader of a *stored* record must therefore
    /// treat a literal `0` as "not recorded" rather than as a zero-latency
    /// p99.
    #[serde(default)]
    pub p99_ns: u64,
    /// The largest sample.
    pub max_ns: u64,
    /// The arithmetic mean, rounded down.
    pub mean_ns: u64,
}

impl Latency {
    /// Summarize `samples`, or `None` when there is nothing to summarize.
    ///
    /// An empty series is not a zero-latency series: it is the absence of a
    /// measurement, and the caller records why in its
    /// [`ModeCost::unavailable`] map.
    pub fn from_samples(samples: &[u64]) -> Option<Latency> {
        if samples.is_empty() {
            return None;
        }
        let mut sorted = samples.to_vec();
        sorted.sort_unstable();
        let count = u64::try_from(sorted.len()).unwrap_or(u64::MAX);
        let sum: u128 = sorted.iter().map(|&sample| u128::from(sample)).sum();
        let mean = sum / u128::from(count.max(1));
        Some(Latency {
            count,
            min_ns: sorted[0],
            p50_ns: percentile(&sorted, 50),
            p95_ns: percentile(&sorted, 95),
            p99_ns: percentile(&sorted, 99),
            max_ns: sorted[sorted.len() - 1],
            mean_ns: u64::try_from(mean).unwrap_or(u64::MAX),
        })
    }
}

/// The nearest-rank percentile of an ascending slice.
fn percentile(sorted: &[u64], percent: usize) -> u64 {
    debug_assert!(!sorted.is_empty());
    let rank = (percent * sorted.len()).div_ceil(100).max(1);
    sorted[rank.min(sorted.len()) - 1]
}

/// One mode's cost: its workload latency, its snapshot read and its memory.
///
/// `mode` is the row's label; `session_level` is what `--memory-stats` named;
/// `request_level` is the level its `arkts/runtimeStats` reads asked for. The
/// last two differ for the `deep` row, which runs a `detailed` session and asks
/// for one-shot `deep` snapshots — `deep` is a request level, never a session
/// mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModeCost {
    /// The row's label (`off`, `basic`, `detailed`, `deep`).
    pub mode: String,
    /// The `--memory-stats` level the session ran at.
    pub session_level: String,
    /// The level the measured `arkts/runtimeStats` reads asked for.
    pub request_level: String,
    /// Workload requests measured in this mode.
    pub requests: u64,
    /// The measured wall time of each round, in nanoseconds.
    pub rounds_ns: Vec<u64>,
    /// The workload request latency, when requests were measured.
    #[serde(default)]
    pub latency: Option<Latency>,
    /// The latency of one `arkts/runtimeStats` read at `request_level`.
    #[serde(default)]
    pub sampling: Option<Latency>,
    /// Resident set size of the session's process at the end.
    #[serde(default)]
    pub rss_bytes: Option<u64>,
    /// The allocator's own in-use bytes at the end.
    #[serde(default)]
    pub heap_in_use_bytes: Option<u64>,
    /// The counted live bytes at the end.
    #[serde(default)]
    pub heap_tracked_live_bytes: Option<u64>,
    /// Why a reading above is missing, keyed by the reading's name.
    #[serde(default)]
    pub unavailable: BTreeMap<String, String>,
}

impl ModeCost {
    /// Measured workload requests per second over the measured rounds.
    ///
    /// `None` when no round was timed: a throughput computed from no wall time
    /// would be an invention.
    pub fn throughput_qps(&self) -> Option<u64> {
        let total: u128 = self.rounds_ns.iter().map(|&round| u128::from(round)).sum();
        if total == 0 || self.requests == 0 {
            return None;
        }
        Some(u64::try_from(u128::from(self.requests) * 1_000_000_000 / total).unwrap_or(u64::MAX))
    }

    /// The fastest and slowest round, when any round was timed.
    pub fn round_spread_ns(&self) -> Option<(u64, u64)> {
        let min = self.rounds_ns.iter().copied().min()?;
        let max = self.rounds_ns.iter().copied().max()?;
        Some((min, max))
    }
}

/// One component's cost: what the always-maintained accounting charges.
///
/// `unit` names what one operation is (`one allocator grow+shrink pair`, `one
/// summarised document`, `one lifecycle guard`), so `ns_per_op` is readable
/// without knowing the harness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComponentCost {
    /// The component's stable name.
    pub name: String,
    /// What one operation is.
    pub unit: String,
    /// Timed operations.
    pub iterations: u64,
    /// Their total wall time, in nanoseconds.
    pub total_ns: u64,
}

impl ComponentCost {
    /// Nanoseconds per operation, or `None` when nothing was timed.
    pub fn ns_per_op(&self) -> Option<u64> {
        if self.iterations == 0 {
            return None;
        }
        Some(self.total_ns / self.iterations)
    }
}

/// The machine and build one record describes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Environment {
    /// The commit the harness recorded, or `unknown`.
    pub commit: String,
    /// `debug` or `release`: the harness only measures a release build.
    pub build_profile: String,
    /// The operating system.
    pub os: String,
    /// The architecture.
    pub arch: String,
    /// The CPUs the operating system reported available.
    pub cpus: u64,
    /// Total physical memory in bytes, when the platform reports it.
    ///
    /// Additive within [`OVERHEAD_SCHEMA_VERSION`], like the acceptance
    /// contract's use of this type: a stored record without it reads back as
    /// `None`, which a reader must render as "not reported" rather than as
    /// zero bytes.
    #[serde(default)]
    pub memory_bytes: Option<u64>,
}

/// The fixed workload one record describes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Workload {
    /// The corpus descriptor, for example `corpus:2x4/damaged=1/files=8`.
    pub descriptor: String,
    /// The descriptor's FNV-1a hash, from the same function the time-series
    /// report uses, so the two artifacts never disagree about a workload.
    pub hash: String,
    /// `.ets` files in the corpus.
    pub files: u64,
    /// Damaged files planted in it.
    pub damaged: u64,
    /// Source bytes it holds.
    pub source_bytes: u64,
}

impl Workload {
    /// A workload with its hash derived from its descriptor.
    pub fn new(descriptor: &str, files: u64, damaged: u64, source_bytes: u64) -> Workload {
        Workload {
            descriptor: descriptor.to_owned(),
            hash: workload_hash(descriptor),
            files,
            damaged,
            source_bytes,
        }
    }
}

/// One four-mode measurement: the evidence asks for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverheadRecord {
    /// [`OVERHEAD_SCHEMA_VERSION`].
    pub schema_version: u32,
    /// [`OVERHEAD_REPORT`].
    pub report: String,
    /// The machine and build measured.
    pub environment: Environment,
    /// The workload every mode ran.
    pub workload: Workload,
    /// Measured rounds per mode.
    pub repetitions: u32,
    /// Workload requests per round.
    pub requests_per_round: u32,
    /// The `--memory-stats-interval` a sampling mode ran with.
    pub interval_ms: u64,
    /// One row per mode, in recording order.
    pub modes: Vec<ModeCost>,
    /// The component costs, measured in the harness's own process.
    pub components: Vec<ComponentCost>,
    /// Why a record-level reading is missing, keyed by its name.
    #[serde(default)]
    pub unavailable: BTreeMap<String, String>,
    /// What the numbers do and do not say.
    #[serde(default)]
    pub notes: Vec<String>,
}

impl OverheadRecord {
    /// Render the record as one JSON document.
    pub fn json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }

    /// Render the record as Markdown tables, for a console or a pull request.
    pub fn table(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "workload {} ({} files, {} bytes, hash {}) — {} rounds x {} requests, interval {} ms\n\n",
            self.workload.descriptor,
            self.workload.files,
            self.workload.source_bytes,
            self.workload.hash,
            self.repetitions,
            self.requests_per_round,
            self.interval_ms,
        ));
        out.push_str(
            "| mode | session | request | requests | p50 µs | p95 µs | max µs | req/s | round spread µs | RSS MiB | heap in use KiB | tracked live KiB | sampling p50 µs |\n",
        );
        out.push_str(
            "| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |\n",
        );
        for mode in &self.modes {
            let latency = mode.latency;
            let spread = mode.round_spread_ns();
            out.push_str(&format!(
                "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |\n",
                mode.mode,
                mode.session_level,
                mode.request_level,
                mode.requests,
                micros(latency.map(|latency| latency.p50_ns)),
                micros(latency.map(|latency| latency.p95_ns)),
                micros(latency.map(|latency| latency.max_ns)),
                count(mode.throughput_qps()),
                spread_cell(spread),
                mib(mode.rss_bytes),
                kib(mode.heap_in_use_bytes),
                kib(mode.heap_tracked_live_bytes),
                micros(mode.sampling.map(|sampling| sampling.p50_ns)),
            ));
        }
        if !self.components.is_empty() {
            out.push_str("\n| component | unit | ns/op |\n| --- | --- | --- |\n");
            for component in &self.components {
                out.push_str(&format!(
                    "| {} | {} | {} |\n",
                    component.name,
                    component.unit,
                    per_op(component),
                ));
            }
        }
        out
    }
}

/// A nanosecond reading in microseconds, or `unavailable`.
fn micros(nanos: Option<u64>) -> String {
    match nanos {
        Some(nanos) => (nanos / 1_000).to_string(),
        None => "unavailable".to_owned(),
    }
}

/// A byte reading in MiB, or `unavailable`.
fn mib(bytes: Option<u64>) -> String {
    match bytes {
        Some(bytes) => (bytes / (1024 * 1024)).to_string(),
        None => "unavailable".to_owned(),
    }
}

/// A byte reading in KiB, or `unavailable`.
fn kib(bytes: Option<u64>) -> String {
    match bytes {
        Some(bytes) => (bytes / 1024).to_string(),
        None => "unavailable".to_owned(),
    }
}

/// A per-operation cost with one decimal, or `unavailable`.
///
/// Two relaxed atomics cost about one nanosecond, so an integer division would
/// print `0 ns/op` for a real measurement. `total_ns` and `iterations` stay
/// integers in the record; only the rendered cell carries a tenth.
fn per_op(component: &ComponentCost) -> String {
    if component.iterations == 0 {
        return "unavailable".to_owned();
    }
    let tenths = u128::from(component.total_ns) * 10 / u128::from(component.iterations);
    format!("{}.{}", tenths / 10, tenths % 10)
}

/// A count, or `unavailable`.
fn count(value: Option<u64>) -> String {
    match value {
        Some(value) => value.to_string(),
        None => "unavailable".to_owned(),
    }
}

/// A round spread as `min–max`, or `unavailable`.
fn spread_cell(spread: Option<(u64, u64)>) -> String {
    match spread {
        Some((min, max)) => format!("{}–{}", min / 1_000, max / 1_000),
        None => "unavailable".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode(mode: &str) -> ModeCost {
        ModeCost {
            mode: mode.to_owned(),
            session_level: mode.to_owned(),
            request_level: mode.to_owned(),
            requests: 8,
            rounds_ns: Vec::new(),
            latency: None,
            sampling: None,
            rss_bytes: None,
            heap_in_use_bytes: None,
            heap_tracked_live_bytes: None,
            unavailable: BTreeMap::new(),
        }
    }

    fn record(modes: Vec<ModeCost>) -> OverheadRecord {
        OverheadRecord {
            schema_version: OVERHEAD_SCHEMA_VERSION,
            report: OVERHEAD_REPORT.to_owned(),
            environment: Environment {
                commit: "deadbeef".to_owned(),
                build_profile: "release".to_owned(),
                os: "macos".to_owned(),
                arch: "aarch64".to_owned(),
                cpus: 10,
                memory_bytes: None,
            },
            workload: Workload::new("corpus:1x2/damaged=0/files=2", 2, 0, 2_000),
            repetitions: 5,
            requests_per_round: 8,
            interval_ms: 100,
            modes,
            components: Vec::new(),
            unavailable: BTreeMap::new(),
            notes: Vec::new(),
        }
    }

    #[test]
    fn percentiles_are_nearest_rank_over_the_sorted_samples() {
        let samples: Vec<u64> = (1..=100).collect();
        let latency = Latency::from_samples(&samples).expect("a measured series");
        assert_eq!(latency.count, 100);
        assert_eq!(latency.min_ns, 1);
        assert_eq!(latency.p50_ns, 50);
        assert_eq!(latency.p95_ns, 95);
        assert_eq!(latency.p99_ns, 99);
        assert_eq!(latency.max_ns, 100);
        assert_eq!(latency.mean_ns, 50);
    }

    /// The p99 is the same nearest-rank arithmetic as the two beside it, and a
    /// hundred-sample series cannot see above its own largest sample.
    #[test]
    fn the_p99_never_exceeds_the_largest_sample() {
        let latency = Latency::from_samples(&[10, 20, 30, 40]).expect("a measured series");
        assert_eq!(
            latency.p99_ns, 40,
            "the 99th rank of four samples is the last"
        );
        assert!(latency.p50_ns <= latency.p95_ns);
        assert!(latency.p95_ns <= latency.p99_ns);
        assert!(latency.p99_ns <= latency.max_ns);
    }

    #[test]
    fn a_single_sample_repeats_in_every_percentile() {
        let latency = Latency::from_samples(&[7]).expect("one sample");
        assert_eq!(latency.count, 1);
        assert_eq!(
            (
                latency.min_ns,
                latency.p50_ns,
                latency.p95_ns,
                latency.p99_ns
            ),
            (7, 7, 7, 7)
        );
        assert_eq!((latency.max_ns, latency.mean_ns), (7, 7));
    }

    #[test]
    fn an_empty_series_is_absent_rather_than_zero() {
        assert_eq!(Latency::from_samples(&[]), None);
        let off = mode("off");
        assert_eq!(off.latency, None);
        assert_eq!(off.throughput_qps(), None);
        let table = record(vec![off]).table();
        assert!(table.contains("unavailable"), "{table}");
        assert!(!table.contains("| off | off | off | 8 | 0 |"), "{table}");
    }

    #[test]
    fn throughput_needs_measured_rounds() {
        let mut mode = mode("basic");
        assert_eq!(mode.throughput_qps(), None, "no timed round, no throughput");
        mode.rounds_ns = vec![1_000_000, 1_000_000];
        assert_eq!(mode.throughput_qps(), Some(4_000), "8 requests over 2 ms");
        assert_eq!(mode.round_spread_ns(), Some((1_000_000, 1_000_000)));
        mode.requests = 0;
        assert_eq!(mode.throughput_qps(), None);
    }

    #[test]
    fn a_component_with_no_operation_has_no_per_operation_cost() {
        let unmeasured = ComponentCost {
            name: "accounting".to_owned(),
            unit: "one grow+shrink pair".to_owned(),
            iterations: 0,
            total_ns: 0,
        };
        assert_eq!(unmeasured.ns_per_op(), None);
        let measured = ComponentCost {
            iterations: 4,
            total_ns: 400,
            ..unmeasured
        };
        assert_eq!(measured.ns_per_op(), Some(100));
    }

    #[test]
    fn the_workload_hash_is_the_reports_hash() {
        let workload = Workload::new("corpus:2x4/damaged=1/files=8", 8, 1, 18_542);
        assert_eq!(workload.hash, workload_hash("corpus:2x4/damaged=1/files=8"));
    }

    #[test]
    fn the_record_round_trips_and_renders_the_same_bytes_twice() {
        let mut basic = mode("basic");
        basic.latency = Latency::from_samples(&[1_000, 2_000, 3_000]);
        basic.sampling = Latency::from_samples(&[900]);
        basic.rounds_ns = vec![4_000_000];
        basic.rss_bytes = Some(24 * 1024 * 1024);
        basic.heap_in_use_bytes = Some(2 * 1024 * 1024);
        basic.heap_tracked_live_bytes = Some(512 * 1024);
        let mut off = mode("off");
        off.unavailable.insert(
            "sampling".to_owned(),
            "off has no sampler; the explicit read still answered".to_owned(),
        );
        let mut original = record(vec![off, basic]);
        original.components = vec![ComponentCost {
            name: "summary".to_owned(),
            unit: "one summarised document".to_owned(),
            iterations: 10,
            total_ns: 5_000,
        }];

        let first = original.json().expect("a record serializes");
        let second = original.json().expect("the same record serializes");
        assert_eq!(first, second, "rendering is deterministic");
        let parsed: OverheadRecord = serde_json::from_str(&first).expect("the JSON parses");
        assert_eq!(parsed, original);

        let table = original.table();
        for expected in [
            "| off |",
            "| basic |",
            "unavailable",
            "summary",
            "workload corpus:",
        ] {
            assert!(table.contains(expected), "missing {expected:?}:\n{table}");
        }
        assert!(
            table.contains("| basic | basic | basic | 8 | 2 | 3 | 3 |"),
            "{table}"
        );
    }
}
